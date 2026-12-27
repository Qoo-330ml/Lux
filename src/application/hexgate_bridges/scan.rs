//! Bridge 1: Hexgate STRM / Organizer -> Lux Incremental Scan & Ingest Hint Cache.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hexgate_core::{HexError, Result as HexResult, StrmIngestHint};
use hexgate_strm::InProcessScanTrigger;
use uuid::Uuid;

use crate::{
    application::{
        scanner::{IncrementalScanChange, ScanJobService},
        watch::ChangeKind,
    },
    domain::ids::LibraryId,
    storage::Database,
};

const HINT_CACHE_MAX_ENTRIES: usize = 16_384;
const HINT_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

struct CachedHintEntry {
    hint: StrmIngestHint,
    inserted_at: Instant,
}

/// Bounded TTL cache of [`StrmIngestHint`] keyed by normalized local `.strm` path.
///
/// Hexgate pushes structured hints right before triggering Lux incremental scans so Lux's
/// scanner/enricher can populate `size_bytes`, `content_sha1`, `container`, and provider IDs
/// without redundant filesystem probes or TMDB Search calls.
#[derive(Clone, Default)]
pub(crate) struct StrmIngestHintCache {
    inner: Arc<Mutex<HintCacheInner>>,
}

#[derive(Default)]
struct HintCacheInner {
    entries: HashMap<String, CachedHintEntry>,
    order: VecDeque<String>,
}

impl StrmIngestHintCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn insert_batch(&self, hints: &[StrmIngestHint]) {
        if hints.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        for hint in hints {
            let key = normalize_lexical_path(&hint.local_strm_path);
            if key.is_empty() {
                continue;
            }
            if !guard.entries.contains_key(&key) {
                guard.order.push_back(key.clone());
            }
            guard.entries.insert(
                key,
                CachedHintEntry {
                    hint: hint.clone(),
                    inserted_at: now,
                },
            );
        }
        Self::evict_locked(&mut guard, now);
    }

    #[allow(dead_code)]
    pub(crate) fn get(&self, local_strm_path: &str) -> Option<StrmIngestHint> {
        let key = normalize_lexical_path(local_strm_path);
        if key.is_empty() {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let now = Instant::now();
        let fresh = guard
            .entries
            .get(&key)
            .filter(|entry| now.saturating_duration_since(entry.inserted_at) <= HINT_CACHE_TTL)
            .map(|entry| entry.hint.clone());
        if fresh.is_none() {
            guard.entries.remove(&key);
        }
        fresh
    }

    fn evict_locked(inner: &mut HintCacheInner, now: Instant) {
        while inner.entries.len() > HINT_CACHE_MAX_ENTRIES {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            inner.entries.remove(&oldest);
        }
        while let Some(front) = inner.order.front() {
            let expired = inner.entries.get(front).is_none_or(|entry| {
                now.saturating_duration_since(entry.inserted_at) > HINT_CACHE_TTL
            });
            if expired {
                if let Some(key) = inner.order.pop_front() {
                    inner.entries.remove(&key);
                }
            } else {
                break;
            }
        }
    }
}

/// Bridges Hexgate's `MediaServerNotifier` directly into Lux's `ScanJobService` without any
/// loopback HTTP call or redundant filesystem watcher.
#[derive(Clone)]
pub(crate) struct LuxScanBridge {
    database: Database,
    scan_jobs: ScanJobService,
    hint_cache: StrmIngestHintCache,
}

impl LuxScanBridge {
    pub(crate) fn new(database: Database, scan_jobs: ScanJobService) -> Self {
        Self {
            database,
            scan_jobs,
            hint_cache: StrmIngestHintCache::new(),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn with_hint_cache(mut self, hint_cache: StrmIngestHintCache) -> Self {
        self.hint_cache = hint_cache;
        self
    }

    async fn resolve_enabled_roots(&self) -> HexResult<Vec<(LibraryId, String, String, String)>> {
        let rows = self
            .database
            .list_all_enabled_library_roots()
            .await
            .map_err(|err| HexError::Other(format!("list Lux library roots failed: {err}")))?;
        let mut roots_out = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(library_uuid) = Uuid::parse_str(&row.library_id) else {
                continue;
            };
            roots_out.push((
                LibraryId::from(library_uuid),
                row.root_id,
                normalize_lexical_path(&row.canonical_path),
                normalize_lexical_path(&row.display_path),
            ));
        }
        Ok(roots_out)
    }
}

#[async_trait]
impl InProcessScanTrigger for LuxScanBridge {
    async fn trigger_paths(
        &self,
        created_or_modified: &[String],
        deleted: &[String],
    ) -> HexResult<()> {
        let roots = self.resolve_enabled_roots().await?;
        if roots.is_empty() {
            return Ok(());
        }

        let mut per_library: BTreeMap<String, (LibraryId, Vec<IncrementalScanChange>)> =
            BTreeMap::new();

        for (raw_path, kind) in created_or_modified
            .iter()
            .map(|p| (p.as_str(), ChangeKind::Modify))
            .chain(deleted.iter().map(|p| (p.as_str(), ChangeKind::Remove)))
        {
            let normalized = normalize_lexical_path(raw_path);
            if normalized.is_empty() {
                continue;
            }
            if let Some((library_id, root_id, relative_path)) =
                match_longest_root(&roots, &normalized)
            {
                let entry = per_library
                    .entry(library_id.to_string())
                    .or_insert_with(|| (library_id, Vec::new()));
                entry.1.push(IncrementalScanChange {
                    root_id,
                    relative_path,
                    kind,
                });
            }
        }

        for (_lib_key, (library_id, changes)) in per_library {
            if changes.is_empty() {
                continue;
            }
            if let Err(err) = self
                .scan_jobs
                .enqueue_incremental_changes(library_id, changes)
                .await
            {
                tracing::warn!(
                    library_id = %library_id,
                    error = %err,
                    "embedded Hexgate incremental scan enqueue failed"
                );
            }
        }
        Ok(())
    }

    async fn trigger_with_hints(
        &self,
        hints: &[StrmIngestHint],
        deleted: &[String],
    ) -> HexResult<()> {
        self.hint_cache.insert_batch(hints);
        let created_or_modified: Vec<String> = hints
            .iter()
            .map(|hint| hint.local_strm_path.clone())
            .filter(|path| !path.trim().is_empty())
            .collect();
        self.trigger_paths(&created_or_modified, deleted).await
    }

    async fn trigger_full(&self, library_id: Option<&str>) -> HexResult<()> {
        let libraries = self
            .database
            .list_libraries()
            .await
            .map_err(|err| HexError::Other(format!("list Lux libraries failed: {err}")))?;
        for library in libraries {
            if !library.is_enabled {
                continue;
            }
            if let Some(target_id) = library_id
                && !target_id.trim().is_empty()
                && library.id != target_id.trim()
            {
                continue;
            }
            let Ok(library_uuid) = Uuid::parse_str(&library.id) else {
                continue;
            };
            let lib_id = LibraryId::from(library_uuid);
            if let Err(err) = self.scan_jobs.create_library_root_scan_job(lib_id).await {
                tracing::warn!(
                    library_id = %lib_id,
                    error = %err,
                    "embedded Hexgate full library scan enqueue failed"
                );
            }
        }
        Ok(())
    }
}

pub(crate) fn normalize_lexical_path(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return String::new();
    }
    let is_abs = trimmed.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for component in Path::new(&trimmed).components() {
        match component {
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            Component::Normal(segment) => {
                if let Some(text) = segment.to_str()
                    && !text.is_empty()
                {
                    parts.push(text);
                }
            }
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else {
        parts.join("/")
    }
}

fn relative_under_root(root: &str, path: &str) -> Option<String> {
    if root.is_empty() {
        return None;
    }
    if path == root {
        return Some(".".to_owned());
    }
    if root == "/" {
        return path
            .strip_prefix('/')
            .filter(|rel| !rel.is_empty())
            .map(str::to_owned);
    }
    path.strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rel| !rel.is_empty())
        .map(str::to_owned)
}

fn match_longest_root(
    roots: &[(LibraryId, String, String, String)],
    normalized_path: &str,
) -> Option<(LibraryId, String, String)> {
    let mut best: Option<(usize, LibraryId, String, String)> = None;
    for (library_id, root_id, canonical_root, display_root) in roots {
        for candidate_root in [canonical_root.as_str(), display_root.as_str()] {
            if let Some(relative_path) = relative_under_root(candidate_root, normalized_path) {
                let score = candidate_root.len();
                if best.as_ref().is_none_or(|(best_len, ..)| score > *best_len) {
                    best = Some((score, *library_id, root_id.clone(), relative_path));
                }
            }
        }
    }
    best.map(|(_, library_id, root_id, relative_path)| (library_id, root_id, relative_path))
}
