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
        hexgate::EmbeddedHexgateHandle,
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

fn extract_media_container_ext(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    Path::new(trimmed)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.trim().to_ascii_lowercase())
        .filter(|ext| !ext.is_empty() && ext != "strm")
}

/// Persistent fallback when [`StrmIngestHintCache`] misses (e.g. after a restart or during a full
/// library scan): parses the `.strm` target URL and resolves cached cloud metadata (`sha1`,
/// `file_size`, `container_ext`) plus the latest succeeded organizer record (`tmdb_id`,
/// `media_type`, `season`, `episode`) directly from Hexgate's `hex.db`.
pub(crate) async fn resolve_strm_ingest_hint_from_hexgate(
    hexgate: &EmbeddedHexgateHandle,
    local_strm_path: &str,
    external_url: &str,
) -> Option<StrmIngestHint> {
    let raw_url = external_url.trim();
    if raw_url.is_empty() {
        return None;
    }
    let system_host = {
        let cfg = hexgate.state().config.read();
        cfg.system.host.clone()
    };
    let target =
        hexgate_server::redirect302::parse_embedded_playback_target(raw_url, &system_host)?;
    let store = &hexgate.state().store;

    let driver_name = target.storage.trim().to_owned();
    let target_pick_code = target
        .pick_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let target_remote_path = if target.path.trim().is_empty() {
        String::new()
    } else {
        hexgate_core::normalize_cloud_path(&target.path)
    };

    let cached_file = if !target_pick_code.is_empty() {
        store
            .get_remote_file_by_pick_code(target_pick_code)
            .await
            .ok()
            .flatten()
    } else if !target_remote_path.is_empty() {
        match store
            .get_remote_file_by_path(&driver_name, &target_remote_path)
            .await
            .ok()
            .flatten()
        {
            Some(row) => Some(row),
            None if !driver_name.is_empty() => store
                .get_remote_file_by_path("", &target_remote_path)
                .await
                .ok()
                .flatten(),
            None => None,
        }
    } else {
        None
    };

    let resolved_pick_code = if !target_pick_code.is_empty() {
        target_pick_code.to_owned()
    } else {
        cached_file
            .as_ref()
            .map(|row| row.pick_code.trim().to_owned())
            .unwrap_or_default()
    };
    let resolved_remote_path = if let Some(row) = cached_file.as_ref()
        && !row.path.trim().is_empty()
    {
        row.path.trim().to_owned()
    } else {
        target_remote_path
    };
    let cached_sha1 = cached_file
        .as_ref()
        .map(|row| row.sha1.trim().to_owned())
        .unwrap_or_default();

    let organizer_row = store
        .find_latest_succeeded_organizer_record_for_strm(
            &resolved_pick_code,
            &resolved_remote_path,
            &cached_sha1,
        )
        .await
        .ok()
        .flatten();

    let sha1 = if !cached_sha1.is_empty() {
        cached_sha1
    } else {
        organizer_row
            .as_ref()
            .map(|row| row.sha1.trim().to_owned())
            .unwrap_or_default()
    };
    let file_size = cached_file
        .as_ref()
        .map(|row| row.size)
        .filter(|&sz| sz > 0)
        .or_else(|| {
            organizer_row
                .as_ref()
                .map(|row| row.file_size)
                .filter(|&sz| sz > 0)
        })
        .unwrap_or(0);
    let container_ext = extract_media_container_ext(&resolved_remote_path)
        .or_else(|| {
            organizer_row
                .as_ref()
                .and_then(|row| extract_media_container_ext(&row.target_path))
        })
        .or_else(|| {
            organizer_row
                .as_ref()
                .and_then(|row| extract_media_container_ext(&row.current_path))
        })
        .unwrap_or_default();
    let tmdb_id = organizer_row
        .as_ref()
        .map(|row| row.tmdb_id)
        .filter(|&id| id > 0);
    let media_type = organizer_row
        .as_ref()
        .map(|row| row.media_type.trim().to_owned())
        .filter(|s| !s.is_empty());
    let season = organizer_row
        .as_ref()
        .filter(|row| row.season > 0)
        .and_then(|row| i32::try_from(row.season).ok());
    let episode = organizer_row
        .as_ref()
        .filter(|row| row.episode > 0)
        .and_then(|row| i32::try_from(row.episode).ok());

    if sha1.is_empty() && file_size <= 0 && container_ext.is_empty() && tmdb_id.is_none() {
        return None;
    }

    Some(StrmIngestHint {
        local_strm_path: local_strm_path.to_owned(),
        remote_path: resolved_remote_path,
        driver_name: cached_file
            .as_ref()
            .map(|row| row.driver_name.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or(driver_name),
        pick_code: resolved_pick_code,
        file_id: cached_file
            .as_ref()
            .map(|row| row.file_id.trim().to_owned())
            .unwrap_or_default(),
        sha1,
        file_size,
        container_ext,
        media_type,
        tmdb_id,
        imdb_id: None,
        douban_id: None,
        season,
        episode,
        edition_name: None,
        quality_label: organizer_row
            .as_ref()
            .map(|row| row.quality.trim().to_owned())
            .filter(|s| !s.is_empty()),
        video_codec: organizer_row
            .as_ref()
            .map(|row| row.video_codec.trim().to_owned())
            .filter(|s| !s.is_empty()),
        audio_codec: None,
        dynamic_range: None,
        duration_seconds: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::hexgate::{EmbeddedHexgateConfig, EmbeddedHexgateHandle},
        storage::{StrmIngestHintUpdate, test_database},
    };
    use hexgate_db::RemoteFileCacheRow;

    #[tokio::test]
    async fn resolve_strm_ingest_hint_falls_back_to_hex_db_and_clones_probe_and_tmdb() {
        let (tmp, lux_db) = test_database().await.expect("test lux db");
        let hex_cfg = EmbeddedHexgateConfig::from_lux_config_dir(&tmp.path().join("config"));
        let hexgate = EmbeddedHexgateHandle::prepare(hex_cfg)
            .await
            .expect("prepare embedded hexgate");
        let store = &hexgate.state().store;

        store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "115".into(),
                file_id: "fid-99".into(),
                pick_code: "pc_abc123".into(),
                path: "/Movies/Inception (2010)/Inception.2010.2160p.mkv".into(),
                size: 12_345_678,
                sha1: "DEADBEEF0123456789".into(),
                ..Default::default()
            })
            .await
            .expect("seed remote_file_cache");
        sqlx::query(
            r#"INSERT INTO organizer_records
               (pipeline_job_id, task_index, media_type, status, current_path, target_path, pick_code, sha1, file_size, tmdb_id, season, episode, message)
               VALUES (1, 0, 'movie', 'success', '/raw/in.mkv', '/Movies/Inception (2010)/Inception.2010.2160p.mkv', 'pc_abc123', 'deadbeef0123456789', 12345678, 27205, 0, 0, 'ok')"#,
        )
        .execute(store.pool())
        .await
        .expect("seed organizer_records");

        let external_url = "hexgate://pickcode/pc_abc123";
        let hint = resolve_strm_ingest_hint_from_hexgate(
            &hexgate,
            "/media/movies/Inception (2010)/Inception.strm",
            external_url,
        )
        .await
        .expect("resolve hint from hex.db by pickcode");
        assert_eq!(hint.sha1.to_ascii_lowercase(), "deadbeef0123456789");
        assert_eq!(hint.file_size, 12_345_678);
        assert_eq!(hint.container_ext, "mkv");
        assert_eq!(hint.tmdb_id, Some(27205));

        let path_url = "hexgate://d/115/Movies/Inception%20(2010)/Inception.2010.2160p.mkv";
        let hint_by_path = resolve_strm_ingest_hint_from_hexgate(
            &hexgate,
            "/media/movies/Inception (2010)/Inception.strm",
            path_url,
        )
        .await
        .expect("resolve hint from hex.db by path");
        assert_eq!(hint_by_path.pick_code, "pc_abc123");
        assert_eq!(hint_by_path.tmdb_id, Some(27205));

        // Seed Lux library + donor READY source + target PENDING STRM source and apply fallback hint.
        let lib_id = Uuid::now_v7().to_string();
        let root_id = Uuid::now_v7().to_string();
        let donor_item_id = Uuid::now_v7().to_string();
        let donor_fe_id = Uuid::now_v7().to_string();
        let donor_src_id = Uuid::now_v7().to_string();
        let target_item_id = Uuid::now_v7().to_string();
        let target_fe_id = Uuid::now_v7().to_string();
        let target_src_id = Uuid::now_v7().to_string();

        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled) VALUES (?, 'Movies', 'MOVIE', 1)",
        )
        .bind(&lib_id)
        .execute(lux_db.pool())
        .await
        .expect("insert library");
        sqlx::query("INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable) VALUES (?, ?, '/media/movies', '/media/movies', 1, 1)")
            .bind(&root_id)
            .bind(&lib_id)
            .execute(lux_db.pool())
            .await
            .expect("insert root");

        sqlx::query("INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status) VALUES (?, ?, 'MOVIE', 'Donor', 'donor', 'LOCAL_CONFIRMED')")
            .bind(&donor_item_id)
            .bind(&lib_id)
            .execute(lux_db.pool())
            .await
            .expect("insert donor item");
        sqlx::query("INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation, is_missing) VALUES (?, ?, 'donor.strm', 'FILE', 100, 1, 'gen-1', 0)")
            .bind(&donor_fe_id)
            .bind(&root_id)
            .execute(lux_db.pool())
            .await
            .expect("insert donor fe");
        sqlx::query("INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, container, size, external_url, strm_target_kind, is_default, probe_status, duration_ticks, bitrate, content_sha1) VALUES (?, ?, 'STRM_URL', ?, 'mkv', 12345678, 'hexgate://pickcode/other', 'URL', 1, 'READY', 88800000000, 15000000, 'deadbeef0123456789')")
            .bind(&donor_src_id)
            .bind(&donor_item_id)
            .bind(&donor_fe_id)
            .execute(lux_db.pool())
            .await
            .expect("insert donor source");
        sqlx::query("INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec, language, title, details_json, is_external, is_default, is_forced) VALUES (?, ?, 0, 'VIDEO', 'hevc', 'und', '4K', '{}', 0, 1, 0)")
            .bind(Uuid::now_v7().to_string())
            .bind(&donor_src_id)
            .execute(lux_db.pool())
            .await
            .expect("insert donor stream");

        sqlx::query("INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status) VALUES (?, ?, 'MOVIE', 'Inception', 'inception', 'PENDING')")
            .bind(&target_item_id)
            .bind(&lib_id)
            .execute(lux_db.pool())
            .await
            .expect("insert target item");
        sqlx::query("INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation, is_missing) VALUES (?, ?, 'Inception (2010)/Inception.strm', 'FILE', 25, 1, 'gen-1', 0)")
            .bind(&target_fe_id)
            .bind(&root_id)
            .execute(lux_db.pool())
            .await
            .expect("insert target fe");
        sqlx::query("INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, container, size, external_url, strm_target_kind, is_default, probe_status) VALUES (?, ?, 'STRM_URL', ?, 'strm', 25, ?, 'URL', 1, 'PENDING')")
            .bind(&target_src_id)
            .bind(&target_item_id)
            .bind(&target_fe_id)
            .bind(external_url)
            .execute(lux_db.pool())
            .await
            .expect("insert target source");

        let loaded_url = lux_db
            .load_strm_external_url_for_path(&root_id, "Inception (2010)/Inception.strm")
            .await
            .expect("load url");
        assert_eq!(loaded_url.as_deref(), Some(external_url));

        let applied = lux_db
            .apply_strm_ingest_hint_and_clone_probe(
                &root_id,
                "Inception (2010)/Inception.strm",
                &StrmIngestHintUpdate {
                    sha1: Some(hint.sha1.as_str()),
                    file_size: Some(hint.file_size),
                    container_ext: Some(hint.container_ext.as_str()),
                    tmdb_id: hint.tmdb_id,
                    imdb_id: None,
                },
            )
            .await
            .expect("apply hint");
        assert!(applied.cloned_probe);
        assert!(applied.seeded_provider_ids);
    }
}
