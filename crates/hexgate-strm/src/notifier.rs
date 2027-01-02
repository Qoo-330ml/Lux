use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
pub use hexgate_core::StrmIngestHint;
use hexgate_core::{EmbyConfig, HexError, LuxIntegrationConfig, Result};
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Deserialize;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const EMBY_UPDATE_CHUNK_SIZE: usize = 100;
pub const EMBY_MEDIA_FOLDERS_CACHE_TTL: Duration = Duration::from_secs(60);
pub const DEFAULT_EMBY_WATCHER_DEBOUNCE_MS: u64 = 400;
pub const DEFAULT_EMBY_WATCHER_MAX_BATCH: usize = 100;

/// Optional in-process media server scan trigger used when Hexgate is embedded inside Lux.
///
/// When registered on [`MediaServerNotifier`], STRM generation and organizer notifications bypass
/// external HTTP calls and enqueue incremental or full scans directly against Lux's scanner.
#[async_trait]
pub trait InProcessScanTrigger: Send + Sync {
    /// Notify the host media server about created/modified and deleted local file paths.
    async fn trigger_paths(&self, created_or_modified: &[String], deleted: &[String])
    -> Result<()>;

    /// Notify the host media server with structured [`StrmIngestHint`] payloads (carrying
    /// `file_size`, `sha1`, `pick_code`, and optional organizer TMDB/IMDb/season/episode IDs)
    /// alongside any deleted local paths. Defaults to extracting `local_strm_path` and calling
    /// [`Self::trigger_paths`] so simple test doubles continue to work unchanged.
    async fn trigger_with_hints(&self, hints: &[StrmIngestHint], deleted: &[String]) -> Result<()> {
        let created: Vec<String> = hints
            .iter()
            .map(|h| h.local_strm_path.clone())
            .filter(|p| !p.trim().is_empty())
            .collect();
        self.trigger_paths(&created, deleted).await
    }

    /// Trigger a full scan for one library (when `library_id` is `Some`) or all enabled libraries.
    async fn trigger_full(&self, library_id: Option<&str>) -> Result<()>;
}

/// Emby `/emby/Library/Media/Updated` event kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmbyUpdateType {
    Created,
    Modified,
    Deleted,
}

impl EmbyUpdateType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Modified => "Modified",
            Self::Deleted => "Deleted",
        }
    }
}

/// Normalize a filesystem path lexically (cleaning `.` and `..` without hitting disk)
/// so container prefix mapping works identically on macOS/Linux/Docker paths.
fn normalize_lexical_path(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return String::new();
    }
    let is_abs = trimmed.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for comp in Path::new(&trimmed).components() {
        match comp {
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                if !parts.is_empty() && *parts.last().unwrap() != ".." {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            Component::Normal(s) => {
                if let Some(st) = s.to_str()
                    && !st.is_empty()
                {
                    parts.push(st);
                }
            }
            Component::Prefix(_) => {}
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// Replace container path prefix `from_root` with `to_root` (matching Go `mapPath`).
/// Leaves paths outside `from_root` unchanged.
pub fn map_strm_path(path: &str, from_root: &str, to_root: &str) -> String {
    let clean_path = normalize_lexical_path(path);
    let clean_from = normalize_lexical_path(from_root);
    let clean_to = normalize_lexical_path(to_root);
    if clean_path.is_empty()
        || clean_from.is_empty()
        || clean_from == "."
        || clean_to.is_empty()
        || clean_to == "."
    {
        return clean_path;
    }

    let rel = if clean_path == clean_from {
        Some(String::new())
    } else if clean_from == "/" {
        clean_path.strip_prefix('/').map(str::to_owned)
    } else {
        clean_path
            .strip_prefix(&format!("{clean_from}/"))
            .map(str::to_owned)
    };

    let Some(rel) = rel else {
        return clean_path;
    };

    if rel.is_empty() {
        clean_to
    } else if clean_to == "/" {
        format!("/{rel}")
    } else {
        format!("{clean_to}/{rel}")
    }
}

/// Map a Hexgate-side local STRM path to the path visible inside Emby container.
pub fn map_hexgate_path_to_emby(cfg: &EmbyConfig, path: &str) -> String {
    map_strm_path(path, &cfg.hexgate_strm_path, &cfg.emby_strm_path)
}

/// Map an Emby-side STRM path back to Hexgate's local filesystem path.
pub fn map_emby_path_to_hexgate(cfg: &EmbyConfig, path: &str) -> String {
    map_strm_path(path, &cfg.emby_strm_path, &cfg.hexgate_strm_path)
}

/// Group local `.strm` file paths by their parent directory (or keep directories as-is),
/// map through `hexgate_strm_path -> emby_strm_path`, and deduplicate while preserving order.
pub fn map_and_group_emby_paths(
    cfg: &EmbyConfig,
    local_paths: &[String],
    group_by_parent_dir: bool,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in local_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let target = if group_by_parent_dir && is_strm_path_str(trimmed) {
            Path::new(trimmed)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| trimmed.to_owned())
        } else {
            trimmed.to_owned()
        };
        let mapped = map_hexgate_path_to_emby(cfg, &target);
        if !mapped.is_empty() && seen.insert(mapped.clone()) {
            out.push(mapped);
        }
    }
    out
}

fn is_lexical_path_within(path: &str, parent: &str) -> bool {
    let clean_path = normalize_lexical_path(path);
    let clean_parent = normalize_lexical_path(parent);
    if clean_path.is_empty() || clean_parent.is_empty() || clean_path == clean_parent {
        return false;
    }
    if clean_parent == "/" {
        return clean_path.starts_with('/') && clean_path.len() > 1;
    }
    clean_path
        .strip_prefix(&clean_parent)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Return `true` if `path` matches, lies inside, or is an ancestor of any configured Emby/Jellyfin
/// library root path (matching Go `embyPathMatchesLibrary`).
pub fn emby_path_matches_library(path: &str, library_roots: &[String]) -> bool {
    let clean_path = normalize_lexical_path(path);
    if clean_path.is_empty() {
        return false;
    }
    library_roots.iter().any(|root| {
        let clean_root = normalize_lexical_path(root);
        !clean_root.is_empty()
            && (clean_root == clean_path
                || is_lexical_path_within(&clean_path, &clean_root)
                || is_lexical_path_within(&clean_root, &clean_path))
    })
}

fn is_strm_path_str(p: &str) -> bool {
    Path::new(p)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
}

fn is_strm_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
}

#[derive(Debug, Clone)]
struct EmbyTargetServer {
    name: String,
    base_url: String,
    api_key: String,
    is_primary: bool,
}

impl EmbyTargetServer {
    fn cache_key(&self) -> String {
        format!("{}\0{}", self.base_url, self.api_key)
    }

    fn base_has_emby_suffix(&self) -> bool {
        let lower = self.base_url.to_ascii_lowercase();
        lower == "/emby" || lower.ends_with("/emby")
    }

    fn base_without_emby_suffix(&self) -> &str {
        if self.base_has_emby_suffix() {
            let trimmed = &self.base_url[..self.base_url.len() - 5];
            trimmed.trim_end_matches('/')
        } else {
            &self.base_url
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmbyApiPrefix {
    /// Call `{base_url}/emby{endpoint}` first, falling back to `{base_url}{endpoint}` on 404.
    EmbySubpath,
    /// Call `{base_url}{endpoint}` directly (Jellyfin / root-mounted servers).
    Direct,
}

#[derive(Debug, Clone)]
struct CachedMediaFolders {
    roots: Vec<String>,
    expires_at: Instant,
}

#[derive(Debug, Deserialize)]
struct RawVirtualFolder {
    #[serde(default, rename = "Path")]
    path: String,
    #[serde(default, rename = "Locations")]
    locations: Vec<String>,
    #[serde(default, rename = "LibraryOptions")]
    library_options: Option<RawVirtualFolderLibraryOptions>,
}

#[derive(Debug, Deserialize)]
struct RawVirtualFolderLibraryOptions {
    #[serde(default, rename = "PathInfos")]
    path_infos: Vec<RawVirtualFolderPathInfo>,
}

#[derive(Debug, Deserialize)]
struct RawVirtualFolderPathInfo {
    #[serde(default, rename = "Path")]
    path: String,
}

#[derive(Debug, Deserialize)]
struct RawLegacyMediaFoldersResponse {
    #[serde(default, rename = "Items")]
    items: Vec<RawLegacyMediaFolderItem>,
}

#[derive(Debug, Deserialize)]
struct RawLegacyMediaFolderItem {
    #[serde(default, rename = "Path")]
    path: String,
    #[serde(default, rename = "Locations")]
    locations: Vec<String>,
    #[serde(default, rename = "PhysicalLocations")]
    physical_locations: Vec<String>,
}

fn push_unique_non_empty(dst: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
        dst.push(trimmed.to_owned());
    }
}

fn collect_emby_targets(cfg: &EmbyConfig) -> Vec<EmbyTargetServer> {
    let mut targets = Vec::new();
    if !cfg.url.trim().is_empty() && !cfg.api_key.trim().is_empty() {
        targets.push(EmbyTargetServer {
            name: "primary".into(),
            base_url: cfg.url.trim().trim_end_matches('/').to_owned(),
            api_key: cfg.api_key.trim().to_owned(),
            is_primary: true,
        });
    }
    for extra in &cfg.additional_servers {
        if !extra.enabled || extra.url.trim().is_empty() || extra.api_key.trim().is_empty() {
            continue;
        }
        let name = if extra.name.trim().is_empty() {
            extra.url.trim().to_owned()
        } else {
            extra.name.trim().to_owned()
        };
        targets.push(EmbyTargetServer {
            name,
            base_url: extra.url.trim().trim_end_matches('/').to_owned(),
            api_key: extra.api_key.trim().to_owned(),
            is_primary: false,
        });
    }
    targets
}

/// Triggers Lux, Jellyfin, or Emby incremental library refresh right after STRM generation or deletion.
/// - Authenticates via `X-Emby-Token` header (never leaks `?api_key=` in URLs).
/// - Automatically detects Jellyfin/root servers when `/emby/...` responds 404.
/// - Caches `MediaFolders` library roots for 60s and skips unmapped update paths when fetched cleanly.
/// - Splits `/Library/Media/Updated` payloads into 100-item chunks and falls back to `POST /Library/Refresh` on 404.
#[derive(Clone)]
pub struct MediaServerNotifier {
    http: reqwest::Client,
    direct_http: reqwest::Client,
    folders_cache: Arc<Mutex<HashMap<String, CachedMediaFolders>>>,
    prefix_cache: Arc<Mutex<HashMap<String, EmbyApiPrefix>>>,
    in_process_trigger: Arc<RwLock<Option<Arc<dyn InProcessScanTrigger>>>>,
}

impl MediaServerNotifier {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        let direct_http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .build()
            .unwrap_or_default();
        Self {
            http,
            direct_http,
            folders_cache: Arc::new(Mutex::new(HashMap::new())),
            prefix_cache: Arc::new(Mutex::new(HashMap::new())),
            in_process_trigger: Arc::new(RwLock::new(None)),
        }
    }

    /// Installs an in-process scan trigger (used when Hexgate runs embedded inside Lux).
    pub fn set_in_process_trigger(&self, trigger: Arc<dyn InProcessScanTrigger>) {
        if let Ok(mut guard) = self.in_process_trigger.write() {
            *guard = Some(trigger);
        }
    }

    /// Returns the currently installed in-process scan trigger, if any.
    pub fn in_process_trigger(&self) -> Option<Arc<dyn InProcessScanTrigger>> {
        self.in_process_trigger
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Returns `true` when an in-process host media server trigger (e.g. Lux `LuxScanBridge`) is
    /// registered, meaning callers should dispatch notifications even when external Emby/Lux HTTP
    /// configs are disabled.
    pub fn has_in_process_trigger(&self) -> bool {
        self.in_process_trigger().is_some()
    }

    /// Send structured [`StrmIngestHint`] entries plus deleted paths to the in-process host trigger
    /// (if installed), falling back to grouped Emby notifications in standalone mode.
    pub async fn notify_with_hints(
        &self,
        emby_cfg: &EmbyConfig,
        hints: &[StrmIngestHint],
        deleted_local_paths: &[String],
    ) -> Result<()> {
        if hints.is_empty() && deleted_local_paths.is_empty() {
            return Ok(());
        }
        if let Some(trigger) = self.in_process_trigger() {
            return trigger.trigger_with_hints(hints, deleted_local_paths).await;
        }
        let created_paths: Vec<String> = hints
            .iter()
            .map(|h| h.local_strm_path.clone())
            .filter(|p| !p.trim().is_empty())
            .collect();
        self.notify_emby_grouped(emby_cfg, &created_paths, deleted_local_paths)
            .await
    }

    fn client_for_url(&self, url: &str) -> &reqwest::Client {
        if hexgate_core::is_private_or_local_url(url) {
            &self.direct_http
        } else {
            &self.http
        }
    }

    /// Clear all cached 60s `MediaFolders` entries (e.g. after Emby/Jellyfin config changes).
    pub fn invalidate_media_folders_cache(&self) {
        if let Ok(mut guard) = self.folders_cache.lock() {
            guard.clear();
        }
    }

    fn candidate_urls(
        &self,
        target: &EmbyTargetServer,
        endpoint: &str,
    ) -> Vec<(String, EmbyApiPrefix)> {
        let ep = if endpoint.starts_with('/') {
            endpoint.to_owned()
        } else {
            format!("/{endpoint}")
        };
        if target.base_has_emby_suffix() {
            let mut out = vec![(format!("{}{ep}", target.base_url), EmbyApiPrefix::Direct)];
            let stripped = target.base_without_emby_suffix();
            if !stripped.is_empty() && stripped != target.base_url {
                out.push((format!("{stripped}{ep}"), EmbyApiPrefix::Direct));
            }
            return out;
        }
        let cached_prefix = self
            .prefix_cache
            .lock()
            .ok()
            .and_then(|g| g.get(&target.cache_key()).copied());
        match cached_prefix {
            Some(EmbyApiPrefix::Direct) => {
                vec![(format!("{}{ep}", target.base_url), EmbyApiPrefix::Direct)]
            }
            _ => vec![
                (
                    format!("{}/emby{ep}", target.base_url),
                    EmbyApiPrefix::EmbySubpath,
                ),
                (format!("{}{ep}", target.base_url), EmbyApiPrefix::Direct),
            ],
        }
    }

    fn remember_prefix(&self, target: &EmbyTargetServer, prefix: EmbyApiPrefix) {
        if let Ok(mut guard) = self.prefix_cache.lock() {
            guard.insert(target.cache_key(), prefix);
        }
    }

    /// Execute a `GET` against an Emby/Jellyfin endpoint using `X-Emby-Token` with automatic
    /// `/emby/...` -> `/...` 404 fallback for Jellyfin servers.
    async fn emby_get_with_fallback(
        &self,
        target: &EmbyTargetServer,
        endpoint: &str,
    ) -> std::result::Result<reqwest::Response, HexError> {
        let candidates = self.candidate_urls(target, endpoint);
        let mut last_resp: Option<reqwest::Response> = None;
        for (idx, (url, prefix)) in candidates.iter().enumerate() {
            let resp = self
                .client_for_url(url)
                .get(url)
                .header("X-Emby-Token", &target.api_key)
                .send()
                .await
                .map_err(|e| {
                    HexError::Network(format!("emby GET {endpoint} ({}): {e}", target.name))
                })?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND && idx + 1 < candidates.len() {
                last_resp = Some(resp);
                continue;
            }
            if resp.status().is_success() {
                self.remember_prefix(target, *prefix);
            }
            return Ok(resp);
        }
        last_resp.ok_or_else(|| {
            HexError::Network(format!(
                "emby GET {endpoint} ({}): no candidate URL",
                target.name
            ))
        })
    }

    /// Execute a `POST` against an Emby/Jellyfin endpoint using `X-Emby-Token` with automatic
    /// `/emby/...` -> `/...` 404 fallback for Jellyfin servers.
    async fn emby_post_with_fallback(
        &self,
        target: &EmbyTargetServer,
        endpoint: &str,
        body: Option<&serde_json::Value>,
    ) -> std::result::Result<reqwest::Response, HexError> {
        let candidates = self.candidate_urls(target, endpoint);
        let mut last_resp: Option<reqwest::Response> = None;
        for (idx, (url, prefix)) in candidates.iter().enumerate() {
            let mut req = self
                .client_for_url(url)
                .post(url)
                .header("X-Emby-Token", &target.api_key);
            if let Some(payload) = body {
                req = req.json(payload);
            }
            let resp = req.send().await.map_err(|e| {
                HexError::Network(format!("emby POST {endpoint} ({}): {e}", target.name))
            })?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND && idx + 1 < candidates.len() {
                last_resp = Some(resp);
                continue;
            }
            if resp.status().is_success() {
                self.remember_prefix(target, *prefix);
            }
            return Ok(resp);
        }
        last_resp.ok_or_else(|| {
            HexError::Network(format!(
                "emby POST {endpoint} ({}): no candidate URL",
                target.name
            ))
        })
    }

    /// Fetch configured library root paths from `/Library/VirtualFolders` (falling back to
    /// `/Library/MediaFolders`), cached for 60 seconds per `(base_url, api_key)`.
    /// Returns `(Some(roots), from_cache)` when fetched cleanly with >= 1 root path,
    /// or `(None, false)` on fetch/parse error so callers degrade gracefully.
    async fn get_media_folder_roots(
        &self,
        target: &EmbyTargetServer,
        force_refresh: bool,
    ) -> (Option<Vec<String>>, bool) {
        let key = target.cache_key();
        if !force_refresh
            && let Ok(guard) = self.folders_cache.lock()
            && let Some(entry) = guard.get(&key)
            && Instant::now() < entry.expires_at
        {
            return (Some(entry.roots.clone()), true);
        }

        let mut roots = Vec::new();
        let mut seen = HashSet::new();

        if let Ok(resp) = self
            .emby_get_with_fallback(target, "/Library/VirtualFolders")
            .await
            && resp.status().is_success()
            && let Ok(items) = resp.json::<Vec<RawVirtualFolder>>().await
        {
            for folder in items {
                for loc in &folder.locations {
                    push_unique_non_empty(&mut roots, &mut seen, loc);
                }
                if let Some(opts) = folder.library_options {
                    for pi in &opts.path_infos {
                        push_unique_non_empty(&mut roots, &mut seen, &pi.path);
                    }
                }
                push_unique_non_empty(&mut roots, &mut seen, &folder.path);
            }
        }

        if roots.is_empty()
            && let Ok(resp) = self
                .emby_get_with_fallback(target, "/Library/MediaFolders")
                .await
            && resp.status().is_success()
            && let Ok(raw) = resp.json::<RawLegacyMediaFoldersResponse>().await
        {
            for item in raw.items {
                for loc in &item.locations {
                    push_unique_non_empty(&mut roots, &mut seen, loc);
                }
                for loc in &item.physical_locations {
                    push_unique_non_empty(&mut roots, &mut seen, loc);
                }
                push_unique_non_empty(&mut roots, &mut seen, &item.path);
            }
        }

        if roots.is_empty() {
            return (None, false);
        }

        if let Ok(mut guard) = self.folders_cache.lock() {
            guard.insert(
                key,
                CachedMediaFolders {
                    roots: roots.clone(),
                    expires_at: Instant::now() + EMBY_MEDIA_FOLDERS_CACHE_TTL,
                },
            );
        }
        (Some(roots), false)
    }

    pub async fn notify_lux(
        &self,
        cfg: &LuxIntegrationConfig,
        library_id: Option<&str>,
    ) -> Result<()> {
        if let Some(trigger) = self.in_process_trigger() {
            return trigger.trigger_full(library_id).await;
        }
        if !cfg.enabled || cfg.url.trim().is_empty() {
            return Ok(());
        }
        let base = cfg.url.trim_end_matches('/');
        let url = match library_id {
            Some(id) if !id.is_empty() => format!("{base}/api/libraries/{id}/scan"),
            _ => format!("{base}/api/libraries/scan"),
        };
        let mut req = self.client_for_url(&url).post(&url);
        if !cfg.api_token.trim().is_empty() {
            req = req.bearer_auth(cfg.api_token.trim());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("lux scan notify failed: {e}")))?;
        if resp.status().is_success() {
            info!(url = %url, "triggered Lux library scan");
            Ok(())
        } else {
            let status = resp.status();
            warn!(url = %url, status = %status, "Lux scan trigger returned non-2xx");
            Err(HexError::upstream(format!("Lux scan HTTP {status}")))
        }
    }

    pub async fn notify_emby(&self, cfg: &EmbyConfig) -> Result<()> {
        self.notify_emby_paths(cfg, &[]).await
    }

    /// Prefer targeted Emby/Jellyfin incremental path updates (`POST /Library/Media/Updated`)
    /// with `hexgate_strm_path -> emby_strm_path` prefix mapping and fanout to enabled
    /// `additional_servers`; falls back to full library refresh when no paths are given.
    pub async fn notify_emby_paths(&self, cfg: &EmbyConfig, paths: &[String]) -> Result<()> {
        self.notify_emby_updates(cfg, paths, EmbyUpdateType::Created)
            .await
    }

    /// Send typed (`Created` / `Modified` / `Deleted`) incremental updates to primary Emby/Jellyfin
    /// and all enabled `additional_servers`.
    /// - For `Created` / `Modified`, `.strm` file paths are grouped by parent directory to minimize scans.
    /// - For `Deleted`, exact mapped `.strm` paths are sent so the server removes the deleted entries.
    pub async fn notify_emby_updates(
        &self,
        cfg: &EmbyConfig,
        local_paths: &[String],
        update_type: EmbyUpdateType,
    ) -> Result<()> {
        if let Some(trigger) = self.in_process_trigger() {
            if local_paths.is_empty() {
                return trigger.trigger_full(None).await;
            }
            return match update_type {
                EmbyUpdateType::Deleted => trigger.trigger_paths(&[], local_paths).await,
                EmbyUpdateType::Created | EmbyUpdateType::Modified => {
                    trigger.trigger_paths(local_paths, &[]).await
                }
            };
        }
        let targets = collect_emby_targets(cfg);
        if targets.is_empty() {
            return Ok(());
        }

        let group_by_dir = !matches!(update_type, EmbyUpdateType::Deleted);
        let mapped = map_and_group_emby_paths(cfg, local_paths, group_by_dir);
        let updates: Vec<serde_json::Value> = mapped
            .into_iter()
            .map(|p| {
                serde_json::json!({
                    "Path": p,
                    "UpdateType": update_type.as_str(),
                })
            })
            .collect();

        self.dispatch_emby_updates(&targets, &updates).await
    }

    /// Send both `Created` (grouped by parent directory) and `Deleted` (exact mapped paths)
    /// updates in a single batch to primary Emby/Jellyfin and all enabled `additional_servers`.
    pub async fn notify_emby_grouped(
        &self,
        cfg: &EmbyConfig,
        created_local_paths: &[String],
        deleted_local_paths: &[String],
    ) -> Result<()> {
        if let Some(trigger) = self.in_process_trigger() {
            if created_local_paths.is_empty() && deleted_local_paths.is_empty() {
                return Ok(());
            }
            return trigger
                .trigger_paths(created_local_paths, deleted_local_paths)
                .await;
        }
        let targets = collect_emby_targets(cfg);
        if targets.is_empty() {
            return Ok(());
        }

        let mut updates = Vec::new();
        for p in map_and_group_emby_paths(cfg, created_local_paths, true) {
            updates.push(serde_json::json!({
                "Path": p,
                "UpdateType": EmbyUpdateType::Created.as_str(),
            }));
        }
        for p in map_and_group_emby_paths(cfg, deleted_local_paths, false) {
            updates.push(serde_json::json!({
                "Path": p,
                "UpdateType": EmbyUpdateType::Deleted.as_str(),
            }));
        }

        if updates.is_empty() {
            return Ok(());
        }

        self.dispatch_emby_updates(&targets, &updates).await
    }

    async fn dispatch_emby_updates(
        &self,
        targets: &[EmbyTargetServer],
        updates: &[serde_json::Value],
    ) -> Result<()> {
        let mut primary_err: Option<HexError> = None;
        for target in targets {
            let res = self.send_emby_target(target, updates).await;
            if let Err(err) = res {
                if target.is_primary {
                    primary_err = Some(err);
                } else {
                    warn!(
                        server = %target.name,
                        error = %err,
                        "failed to notify additional Emby server"
                    );
                }
            }
        }
        if let Some(err) = primary_err {
            return Err(err);
        }
        Ok(())
    }

    async fn send_emby_target(
        &self,
        target: &EmbyTargetServer,
        updates: &[serde_json::Value],
    ) -> Result<()> {
        if !updates.is_empty() {
            // 60s MediaFolders path-validation cache: skip unmapped paths when MediaFolders fetched cleanly.
            let mut effective_updates: Vec<serde_json::Value> = updates.to_vec();
            let (roots_opt, from_cache) = self.get_media_folder_roots(target, false).await;
            if let Some(roots) = roots_opt {
                let mut matched = Vec::with_capacity(updates.len());
                let mut unmatched = Vec::new();
                for item in updates {
                    let path_str = item.get("Path").and_then(|v| v.as_str()).unwrap_or("");
                    if emby_path_matches_library(path_str, &roots) {
                        matched.push(item.clone());
                    } else {
                        unmatched.push(item.clone());
                    }
                }
                // Refresh cache once if any path missed a cached MediaFolders snapshot.
                if !unmatched.is_empty()
                    && from_cache
                    && let (Some(fresh_roots), _) = self.get_media_folder_roots(target, true).await
                {
                    let mut still_unmatched = Vec::new();
                    for item in unmatched {
                        let path_str = item.get("Path").and_then(|v| v.as_str()).unwrap_or("");
                        if emby_path_matches_library(path_str, &fresh_roots) {
                            matched.push(item);
                        } else {
                            still_unmatched.push(item);
                        }
                    }
                    unmatched = still_unmatched;
                }
                if !unmatched.is_empty() {
                    debug!(
                        server = %target.name,
                        skipped = unmatched.len(),
                        matched = matched.len(),
                        "skipping Emby/Jellyfin update notification for unmapped paths outside MediaFolders"
                    );
                }
                if matched.is_empty() {
                    return Ok(());
                }
                effective_updates = matched;
            }

            let mut need_full_refresh_fallback = false;
            for chunk in effective_updates.chunks(EMBY_UPDATE_CHUNK_SIZE) {
                let payload = serde_json::json!({ "Updates": chunk });
                let resp = self
                    .emby_post_with_fallback(target, "/Library/Media/Updated", Some(&payload))
                    .await?;
                if resp.status().is_success() {
                    continue;
                }
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    // Compatible servers (e.g. Lux/Jellyfin) may return 404 on /Library/Media/Updated;
                    // fall back to full library refresh once.
                    need_full_refresh_fallback = true;
                    break;
                }
                return Err(HexError::upstream(format!(
                    "Emby update ({}) HTTP {}",
                    target.name,
                    resp.status()
                )));
            }
            if !need_full_refresh_fallback {
                info!(
                    server = %target.name,
                    count = effective_updates.len(),
                    "triggered Emby incremental path refresh"
                );
                return Ok(());
            }
        }

        let resp = self
            .emby_post_with_fallback(target, "/Library/Refresh", None)
            .await?;
        if resp.status().is_success() {
            info!(server = %target.name, "triggered Emby library refresh");
            Ok(())
        } else {
            Err(HexError::upstream(format!(
                "Emby refresh ({}) HTTP {}",
                target.name,
                resp.status()
            )))
        }
    }
}

impl Default for MediaServerNotifier {
    fn default() -> Self {
        Self::new()
    }
}

/// Configuration for [`EmbyStrmWatcher`].
#[derive(Debug, Clone)]
pub struct EmbyStrmWatcherConfig {
    pub debounce: Duration,
    pub max_batch: usize,
}

impl Default for EmbyStrmWatcherConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(DEFAULT_EMBY_WATCHER_DEBOUNCE_MS),
            max_batch: DEFAULT_EMBY_WATCHER_MAX_BATCH,
        }
    }
}

/// Batched STRM filesystem events emitted after debounce.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbyStrmChangeBatch {
    pub created: Vec<String>,
    pub deleted: Vec<String>,
}

impl EmbyStrmChangeBatch {
    pub fn is_empty(&self) -> bool {
        self.created.is_empty() && self.deleted.is_empty()
    }
}

#[derive(Debug, Clone)]
enum RawStrmEvent {
    Created(PathBuf),
    Deleted(PathBuf),
}

/// Filesystem watcher for STRM output directories that debounces create/delete/rename events
/// and triggers Emby incremental updates (`Created` / `Deleted`) with cooperative cancellation
/// and runtime directory hot-reload.
pub struct EmbyStrmWatcher {
    watcher: Arc<Mutex<RecommendedWatcher>>,
    watched_dirs: Arc<Mutex<BTreeSet<PathBuf>>>,
    stop_tx: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl EmbyStrmWatcher {
    /// Start watching `dirs` and invoke `on_batch` for every debounced batch of `.strm` changes.
    pub fn start_with_callback<F, Fut>(
        dirs: &[PathBuf],
        config: EmbyStrmWatcherConfig,
        on_batch: F,
    ) -> Result<Self>
    where
        F: Fn(EmbyStrmChangeBatch) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (raw_tx, mut raw_rx) = mpsc::channel::<RawStrmEvent>(1024);
        let (stop_tx, mut stop_rx) = watch::channel(false);

        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            match event.kind {
                EventKind::Create(_) => {
                    for p in event.paths {
                        if is_strm_path(&p) {
                            let _ = raw_tx.try_send(RawStrmEvent::Created(p));
                        }
                    }
                }
                EventKind::Remove(_) => {
                    for p in event.paths {
                        if is_strm_path(&p) {
                            let _ = raw_tx.try_send(RawStrmEvent::Deleted(p));
                        }
                    }
                }
                EventKind::Modify(ModifyKind::Name(_)) => {
                    for p in event.paths {
                        if !is_strm_path(&p) {
                            continue;
                        }
                        // On rename events, existence on disk disambiguates destination vs source.
                        if p.exists() {
                            let _ = raw_tx.try_send(RawStrmEvent::Created(p));
                        } else {
                            let _ = raw_tx.try_send(RawStrmEvent::Deleted(p));
                        }
                    }
                }
                _ => {}
            }
        })
        .map_err(|e| HexError::Other(format!("create Emby STRM watcher failed: {e}")))?;

        let watcher = Arc::new(Mutex::new(watcher));
        let watched_dirs = Arc::new(Mutex::new(BTreeSet::new()));
        let instance = Self {
            watcher: watcher.clone(),
            watched_dirs: watched_dirs.clone(),
            stop_tx,
            task: Mutex::new(None),
        };
        instance.update_dirs(dirs)?;

        let debounce = if config.debounce.is_zero() {
            Duration::from_millis(DEFAULT_EMBY_WATCHER_DEBOUNCE_MS)
        } else {
            config.debounce
        };
        let max_batch = config.max_batch.max(1);
        let callback = Arc::new(on_batch);
        let (dispatch_tx, mut dispatch_rx) = mpsc::channel::<EmbyStrmChangeBatch>(32);
        let dispatcher_cb = callback.clone();
        let dispatcher_handle = tokio::spawn(async move {
            while let Some(batch) = dispatch_rx.recv().await {
                (dispatcher_cb)(batch).await;
            }
        });

        let handle = tokio::spawn(async move {
            let mut pending_created: BTreeSet<String> = BTreeSet::new();
            let mut pending_deleted: BTreeSet<String> = BTreeSet::new();
            let mut flush_deadline: Option<tokio::time::Instant> = None;

            let try_enqueue =
                |pending_created: &mut BTreeSet<String>,
                 pending_deleted: &mut BTreeSet<String>,
                 flush_deadline: &mut Option<tokio::time::Instant>| {
                    let batch = drain_batch(pending_created, pending_deleted);
                    if batch.is_empty() {
                        return;
                    }
                    match dispatch_tx.try_send(batch) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(returned)) => {
                            for p in returned.created {
                                pending_deleted.remove(&p);
                                pending_created.insert(p);
                            }
                            for p in returned.deleted {
                                pending_created.remove(&p);
                                pending_deleted.insert(p);
                            }
                            *flush_deadline = Some(tokio::time::Instant::now() + debounce);
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {}
                    }
                };

            loop {
                let current_deadline = flush_deadline;
                let sleep_fut = async move {
                    match current_deadline {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::pin!(sleep_fut);

                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            let batch = drain_batch(&mut pending_created, &mut pending_deleted);
                            if !batch.is_empty() {
                                let _ = dispatch_tx.send(batch).await;
                            }
                            break;
                        }
                    }
                    _ = &mut sleep_fut => {
                        flush_deadline = None;
                        try_enqueue(
                            &mut pending_created,
                            &mut pending_deleted,
                            &mut flush_deadline,
                        );
                    }
                    maybe_ev = raw_rx.recv() => {
                        let Some(ev) = maybe_ev else {
                            let batch = drain_batch(&mut pending_created, &mut pending_deleted);
                            if !batch.is_empty() {
                                let _ = dispatch_tx.send(batch).await;
                            }
                            break;
                        };
                        match ev {
                            RawStrmEvent::Created(p) => {
                                let s = p.to_string_lossy().into_owned();
                                pending_deleted.remove(&s);
                                pending_created.insert(s);
                            }
                            RawStrmEvent::Deleted(p) => {
                                let s = p.to_string_lossy().into_owned();
                                pending_created.remove(&s);
                                pending_deleted.insert(s);
                            }
                        }
                        if pending_created.len() + pending_deleted.len() >= max_batch {
                            flush_deadline = None;
                            try_enqueue(
                                &mut pending_created,
                                &mut pending_deleted,
                                &mut flush_deadline,
                            );
                        } else {
                            flush_deadline = Some(tokio::time::Instant::now() + debounce);
                        }
                    }
                }
            }
            drop(dispatch_tx);
            let _ = dispatcher_handle.await;
            debug!("EmbyStrmWatcher event loop exited cleanly");
        });

        *instance.task.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        Ok(instance)
    }

    /// Start watching `dirs` and automatically invoke [`MediaServerNotifier::notify_emby_grouped`]
    /// using the provided `emby_cfg_provider` closure (supports live config reloads).
    pub fn start_with_notifier<P>(
        dirs: &[PathBuf],
        notifier: MediaServerNotifier,
        emby_cfg_provider: P,
        config: EmbyStrmWatcherConfig,
    ) -> Result<Self>
    where
        P: Fn() -> EmbyConfig + Send + Sync + 'static,
    {
        let provider = Arc::new(emby_cfg_provider);
        Self::start_with_callback(dirs, config, move |batch| {
            let notifier = notifier.clone();
            let provider = provider.clone();
            async move {
                let cfg = (provider)();
                if let Err(err) = notifier
                    .notify_emby_grouped(&cfg, &batch.created, &batch.deleted)
                    .await
                {
                    warn!(error = %err, "EmbyStrmWatcher failed to notify Emby");
                }
            }
        })
    }

    /// Hot-reload the watched STRM output directories without restarting the watcher loop.
    pub fn update_dirs(&self, dirs: &[PathBuf]) -> Result<()> {
        let mut desired: BTreeSet<PathBuf> = BTreeSet::new();
        for d in dirs {
            if d.is_dir() {
                desired.insert(d.clone());
            }
        }
        let mut w = self.watcher.lock().unwrap_or_else(|e| e.into_inner());
        let mut current = self.watched_dirs.lock().unwrap_or_else(|e| e.into_inner());

        let to_remove: Vec<PathBuf> = current.difference(&desired).cloned().collect();
        for old in to_remove {
            let _ = w.unwatch(&old);
            current.remove(&old);
        }
        let to_add: Vec<PathBuf> = desired.difference(&current).cloned().collect();
        for new_dir in to_add {
            w.watch(&new_dir, RecursiveMode::Recursive).map_err(|e| {
                HexError::Other(format!("watch STRM dir {} failed: {e}", new_dir.display()))
            })?;
            current.insert(new_dir);
        }
        Ok(())
    }

    /// List currently watched directories.
    pub fn watched_dirs(&self) -> Vec<PathBuf> {
        self.watched_dirs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Signal cooperative cancellation and await clean background task termination.
    pub async fn stop(&self) {
        let _ = self.stop_tx.send(true);
        let handle = self.task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

impl Drop for EmbyStrmWatcher {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
    }
}

fn drain_batch(
    created: &mut BTreeSet<String>,
    deleted: &mut BTreeSet<String>,
) -> EmbyStrmChangeBatch {
    EmbyStrmChangeBatch {
        created: std::mem::take(created).into_iter().collect(),
        deleted: std::mem::take(deleted).into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_core::EmbyAdditionalServerConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn maps_container_paths_bidirectionally() {
        let cfg = EmbyConfig {
            hexgate_strm_path: "/app/data/strm".into(),
            emby_strm_path: "/media/strm".into(),
            ..Default::default()
        };
        assert_eq!(
            map_hexgate_path_to_emby(&cfg, "/app/data/strm/Movies/Dune.strm"),
            "/media/strm/Movies/Dune.strm"
        );
        assert_eq!(
            map_hexgate_path_to_emby(&cfg, "/app/data/strm"),
            "/media/strm"
        );
        assert_eq!(
            map_emby_path_to_hexgate(&cfg, "/media/strm/Movies/Dune.strm"),
            "/app/data/strm/Movies/Dune.strm"
        );
        // Unrelated path remains untouched
        assert_eq!(
            map_hexgate_path_to_emby(&cfg, "/other/path/file.strm"),
            "/other/path/file.strm"
        );
        // Grouping by parent dir deduplicates multiple .strm files in the same folder
        let grouped = map_and_group_emby_paths(
            &cfg,
            &[
                "/app/data/strm/TV/Show/S01E01.strm".into(),
                "/app/data/strm/TV/Show/S01E02.strm".into(),
            ],
            true,
        );
        assert_eq!(grouped, vec!["/media/strm/TV/Show".to_owned()]);
    }

    async fn spawn_capture_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let bodies_srv = bodies.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let bodies_inner = bodies_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut expected_total: Option<usize> = None;
                    while let Ok(n) = sock.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if expected_total.is_none()
                            && let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let header_str = String::from_utf8_lossy(&raw[..hdr_end]);
                            let content_len = header_str
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(hdr_end + 4 + content_len);
                        }
                        if let Some(total) = expected_total
                            && raw.len() >= total
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw).into_owned();
                    bodies_inner.lock().unwrap().push(req);
                    let resp =
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), bodies)
    }

    #[tokio::test]
    async fn notifies_primary_and_additional_emby_servers_with_mapped_paths() {
        let (primary_url, primary_reqs) = spawn_capture_server().await;
        let (extra_url, extra_reqs) = spawn_capture_server().await;

        let cfg = EmbyConfig {
            url: primary_url,
            api_key: "primary-key".into(),
            hexgate_strm_path: "/hexgate/strm".into(),
            emby_strm_path: "/emby/strm".into(),
            additional_servers: vec![
                EmbyAdditionalServerConfig {
                    name: "backup-emby".into(),
                    enabled: true,
                    url: extra_url,
                    api_key: "extra-key".into(),
                    ..Default::default()
                },
                EmbyAdditionalServerConfig {
                    name: "disabled-emby".into(),
                    enabled: false,
                    url: "http://127.0.0.1:1".into(),
                    api_key: "never".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let notifier = MediaServerNotifier::new();
        notifier
            .notify_emby_grouped(
                &cfg,
                &[
                    "/hexgate/strm/Movies/A.strm".into(),
                    "/hexgate/strm/Movies/B.strm".into(),
                ],
                &["/hexgate/strm/Movies/Old.strm".into()],
            )
            .await
            .unwrap();

        let p_posts: Vec<String> = primary_reqs
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("POST "))
            .cloned()
            .collect();
        let e_posts: Vec<String> = extra_reqs
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("POST "))
            .cloned()
            .collect();
        assert_eq!(p_posts.len(), 1);
        assert_eq!(e_posts.len(), 1);
        assert!(
            p_posts[0]
                .to_ascii_lowercase()
                .contains("x-emby-token: primary-key")
        );
        assert!(
            e_posts[0]
                .to_ascii_lowercase()
                .contains("x-emby-token: extra-key")
        );
        for req in [&p_posts[0], &e_posts[0]] {
            assert!(req.contains("POST /emby/Library/Media/Updated "));
            assert!(
                !req.contains("api_key="),
                "must use X-Emby-Token header instead of query param"
            );
            assert!(req.contains("\"/emby/strm/Movies\""));
            assert!(req.contains("\"Created\""));
            assert!(req.contains("\"/emby/strm/Movies/Old.strm\""));
            assert!(req.contains("\"Deleted\""));
        }
    }

    async fn spawn_custom_media_server<F>(handler: F) -> (String, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let reqs_srv = reqs.clone();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let reqs_inner = reqs_srv.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut expected_total: Option<usize> = None;
                    while let Ok(n) = sock.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if expected_total.is_none()
                            && let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let header_str = String::from_utf8_lossy(&raw[..hdr_end]);
                            let content_len = header_str
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(hdr_end + 4 + content_len);
                        }
                        if let Some(total) = expected_total
                            && raw.len() >= total
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw).into_owned();
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    reqs_inner.lock().unwrap().push(req.clone());
                    let (status, body) = (handler)(method, path);
                    let reason = match status {
                        200 => "OK",
                        204 => "No Content",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), reqs)
    }

    #[tokio::test]
    async fn jellyfin_falls_back_from_emby_prefix_uses_token_header_and_caches_media_folders() {
        let (jf_url, reqs) = spawn_custom_media_server(|method, path| {
            // Jellyfin returns 404 for ANY /emby/... path!
            if path.starts_with("/emby/") {
                return (404, String::new());
            }
            match (method, path) {
                ("GET", "/Library/VirtualFolders") => (
                    200,
                    r#"[{"ItemId":"lib-1","Name":"Movies","Locations":["/media/strm/Movies"]}]"#
                        .to_owned(),
                ),
                ("POST", "/Library/Media/Updated") => (204, String::new()),
                _ => (404, String::new()),
            }
        })
        .await;

        let cfg = EmbyConfig {
            url: jf_url,
            api_key: "jf-secret-token".into(),
            hexgate_strm_path: "/hexgate/strm".into(),
            emby_strm_path: "/media/strm".into(),
            ..Default::default()
        };
        let notifier = MediaServerNotifier::new();

        // 1. First notify discovers Jellyfin root prefix and caches MediaFolders for 60s
        notifier
            .notify_emby_paths(&cfg, &["/hexgate/strm/Movies/Dune.strm".into()])
            .await
            .unwrap();

        {
            let log = reqs.lock().unwrap();
            assert!(log.iter().all(|r| !r.contains("api_key=")));
            assert!(log.iter().all(|r| {
                r.to_ascii_lowercase()
                    .contains("x-emby-token: jf-secret-token")
            }));
            assert!(
                log.iter()
                    .any(|r| r.starts_with("POST /Library/Media/Updated "))
            );
        }

        // 2. Second mapped notify hits BOTH prefix cache and 60s MediaFolders cache (only 1 POST!)
        let count_before = reqs.lock().unwrap().len();
        notifier
            .notify_emby_paths(&cfg, &["/hexgate/strm/Movies/Arrival.strm".into()])
            .await
            .unwrap();
        {
            let log = reqs.lock().unwrap();
            let delta = &log[count_before..];
            assert_eq!(
                delta.len(),
                1,
                "expected cached prefix + cached MediaFolders -> 1 POST"
            );
            assert!(delta[0].starts_with("POST /Library/Media/Updated "));
        }

        // 3. Unmapped path refreshes MediaFolders once and skips sending POST /Library/Media/Updated!
        let count_before_unmapped = reqs.lock().unwrap().len();
        notifier
            .notify_emby_paths(&cfg, &["/other/unmapped/Secret.strm".into()])
            .await
            .unwrap();
        {
            let log = reqs.lock().unwrap();
            let delta = &log[count_before_unmapped..];
            assert_eq!(
                delta.len(),
                1,
                "expected 1 VirtualFolders refresh and 0 POSTs"
            );
            assert!(delta[0].starts_with("GET /Library/VirtualFolders "));
        }
    }

    #[tokio::test]
    async fn splits_media_updated_into_100_item_batches_and_falls_back_to_library_refresh_on_404() {
        // Part 1: 250 mapped paths -> 3 POST batches of 100, 100, 50
        let (emby_url, emby_reqs) =
            spawn_custom_media_server(|method, path| match (method, path) {
                ("GET", "/emby/Library/VirtualFolders") => (
                    200,
                    r#"[{"ItemId":"lib-1","Name":"Movies","Locations":["/media/strm"]}]"#
                        .to_owned(),
                ),
                ("POST", "/emby/Library/Media/Updated") => (204, String::new()),
                _ => (404, String::new()),
            })
            .await;

        let cfg = EmbyConfig {
            url: emby_url,
            api_key: "batch-key".into(),
            hexgate_strm_path: "/hexgate/strm".into(),
            emby_strm_path: "/media/strm".into(),
            ..Default::default()
        };
        let paths: Vec<String> = (0..250)
            .map(|i| format!("/hexgate/strm/Movies/Film_{i:03}/movie.strm"))
            .collect();
        let notifier = MediaServerNotifier::new();
        notifier.notify_emby_paths(&cfg, &paths).await.unwrap();

        let post_bodies: Vec<serde_json::Value> = emby_reqs
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("POST /emby/Library/Media/Updated "))
            .map(|r| {
                let (_, body) = r.split_once("\r\n\r\n").unwrap();
                serde_json::from_str::<serde_json::Value>(body).unwrap()
            })
            .collect();
        assert_eq!(post_bodies.len(), 3);
        assert_eq!(post_bodies[0]["Updates"].as_array().unwrap().len(), 100);
        assert_eq!(post_bodies[1]["Updates"].as_array().unwrap().len(), 100);
        assert_eq!(post_bodies[2]["Updates"].as_array().unwrap().len(), 50);

        // Part 2: Lux/Jellyfin returns 404 on /Library/Media/Updated -> falls back to POST /Library/Refresh
        let (lux_url, lux_reqs) = spawn_custom_media_server(|method, path| match (method, path) {
            ("GET", "/Library/VirtualFolders") => (
                200,
                r#"[{"ItemId":"lux-1","Name":"All","Locations":["/media/strm"]}]"#.to_owned(),
            ),
            ("POST", "/Library/Refresh") => (204, String::new()),
            _ => (404, String::new()),
        })
        .await;
        let lux_cfg = EmbyConfig {
            url: lux_url,
            api_key: "lux-key".into(),
            hexgate_strm_path: "/hexgate/strm".into(),
            emby_strm_path: "/media/strm".into(),
            ..Default::default()
        };
        notifier
            .notify_emby_paths(&lux_cfg, &["/hexgate/strm/Movies/Dune.strm".into()])
            .await
            .unwrap();
        let lux_log = lux_reqs.lock().unwrap();
        assert!(
            lux_log
                .iter()
                .any(|r| r.starts_with("POST /Library/Refresh ")
                    && r.to_ascii_lowercase().contains("x-emby-token: lux-key")
                    && !r.contains("api_key="))
        );
    }

    #[tokio::test]
    async fn emby_strm_watcher_debounces_create_rename_and_delete_events() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel::<EmbyStrmChangeBatch>(16);

        let watcher = EmbyStrmWatcher::start_with_callback(
            &[dir.path().to_path_buf()],
            EmbyStrmWatcherConfig {
                debounce: Duration::from_millis(120),
                max_batch: 50,
            },
            move |batch| {
                let tx = tx.clone();
                async move {
                    let _ = tx.send(batch).await;
                }
            },
        )
        .unwrap();

        let f1 = dir.path().join("Movie1.strm");
        let f2 = dir.path().join("Movie2.strm");
        tokio::fs::write(&f1, "http://127.0.0.1:2083/strm/api/302?pickcode=1")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let mut seen_created = false;
        while let Ok(batch) = rx.try_recv() {
            if batch.created.iter().any(|p| p.ends_with("Movie1.strm")) {
                seen_created = true;
            }
        }
        assert!(seen_created, "expected Movie1.strm creation event");

        // Rename Movie1.strm -> Movie2.strm, then delete Movie2.strm
        tokio::fs::rename(&f1, &f2).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        tokio::fs::remove_file(&f2).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let mut seen_deleted = false;
        while let Ok(batch) = rx.try_recv() {
            if batch.deleted.iter().any(|p| p.ends_with("Movie2.strm")) {
                seen_deleted = true;
            }
        }
        assert!(seen_deleted, "expected Movie2.strm deletion event");

        watcher.stop().await;
    }

    #[test]
    fn wave26_d2_notifier_bypasses_env_proxy_for_local_urls() {
        for local_url in [
            "http://127.0.0.1:8096",
            "http://[::1]:8096",
            "http://localhost:8096/emby/Library/Refresh",
            "http://emby.localhost:8096",
            "http://nas.local:8096",
            "http://emby:8096",
            "http://lux:3000/api/libraries/scan",
            "http://10.0.0.5:8096",
            "http://172.16.0.10:8096",
            "http://192.168.1.50:8096",
            "http://169.254.10.20:8096",
            "http://100.64.0.1:8096",
            "http://[fd00::1]:8096",
            "http://[fe80::1]:8096",
        ] {
            assert!(
                hexgate_core::is_private_or_local_url(local_url),
                "expected local/private URL to bypass proxy: {local_url}"
            );
        }

        for public_url in [
            "https://emby.example.com",
            "https://1.1.1.1:8920",
            "https://[2606:4700:4700::1111]:8920",
            "not-a-valid-url",
        ] {
            assert!(
                !hexgate_core::is_private_or_local_url(public_url),
                "expected public/invalid URL to use default client: {public_url}"
            );
        }

        let notifier = MediaServerNotifier::new();
        assert!(std::ptr::eq(
            notifier.client_for_url("http://127.0.0.1:8096"),
            &notifier.direct_http
        ));
        assert!(std::ptr::eq(
            notifier.client_for_url("http://emby:8096"),
            &notifier.direct_http
        ));
        assert!(std::ptr::eq(
            notifier.client_for_url("http://192.168.1.10:3000/api/libraries/scan"),
            &notifier.direct_http
        ));
        assert!(std::ptr::eq(
            notifier.client_for_url("https://emby.example.com/emby/Library/Refresh"),
            &notifier.http
        ));
    }

    #[test]
    fn wave27_d2_notifier_local_direct_url_matrix() {
        let notifier = MediaServerNotifier::new();
        for local_url in [
            "http://host.docker.internal:8096",
            "http://emby.lan:8096",
            "http://100.64.1.2:8096",
            "http://emby:8096",
            "http://[fe80::1%eth0]:8096",
            "http://[fe80::1%25eth0]:8096",
            "http://jellyfin.internal:8096",
        ] {
            assert!(
                hexgate_core::is_private_or_local_url(local_url),
                "expected local/private URL to match: {local_url}"
            );
            assert!(
                std::ptr::eq(notifier.client_for_url(local_url), &notifier.direct_http),
                "expected MediaServerNotifier to select direct_http for: {local_url}"
            );
        }

        for public_url in [
            "https://emby.example.com:8920",
            "https://1.1.1.1:8920",
            "http://100.63.255.254:8096",
            "http://100.128.0.1:8096",
            "https://[2606:4700:4700::1111]:8920",
        ] {
            assert!(
                !hexgate_core::is_private_or_local_url(public_url),
                "expected public URL to return false: {public_url}"
            );
            assert!(
                std::ptr::eq(notifier.client_for_url(public_url), &notifier.http),
                "expected MediaServerNotifier to select default http client for: {public_url}"
            );
        }
    }
}
