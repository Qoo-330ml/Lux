use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use dashmap::DashMap;
use hexgate_core::{
    CategoryPolicyConfig, EventBus, HexError, OrganizerConfig, OrganizerTaskConfig, Result,
    StorageDriver, VfsFile, VfsKind, normalize_cloud_path,
};
use hexgate_db::{
    DownloadEpisodePlanRow, MediaPipelineJobRow, OrganizerRecordRow, OrganizerResultCommitItem,
    RemoteFileCacheRow, ShareTransferOriginalNameRow, ShareTransferSnapshotRow, Store,
    normalize_organizer_correction_title,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::confidence::{
    CONFIDENCE_CORRECTION, CONFIDENCE_DOUBAN_FALLBACK, CONFIDENCE_LOCKED,
    assess_match_confidence_with_tmdb_configured,
};
use crate::douban::DoubanClient;
use crate::episode_plan::{
    EpisodePlanBuildInput, EpisodePlanFileInput, EpisodePlanIndex, build_download_episode_plan,
    mark_episode_plan_status,
};
use crate::media_context::{MEDIA_ERROR_IDENTITY, MEDIA_ERROR_SNAPSHOT_MISSING, MediaHint};
use crate::naming::{
    category_dest_path_with_media, format_episode_filename_with_fields,
    format_extra_filename_with_fields, format_movie_filename_with_fields, movie_base_name,
    normalize_default_tv_template, render_target_path, render_target_path_with_context,
    resolve_task_target_path_with_naming, sanitize_category_path, season_dir_name,
    work_dir_name_with_policy,
};
use crate::parser::{
    MediaKind, ParsedMedia, contains_cjk, has_explicit_season_marker, is_extra_or_sample_video,
    is_generic_container_dir, is_hard_sample_or_trailer, is_video_file, parse_media_filename,
    parse_media_with_context, should_archive_to_extras, should_skip_episode,
};
use crate::remote_record_resolver::{
    is_path_based_file_id, organizer_record_paths, resolve_remote_organizer_record_file_with_store,
};
use crate::tmdb::{TmdbClient, TmdbMatch, normalized_tmdb_title};
use crate::variety::normalize_episode_sequence_for_match;

const BATCH_RENAME_CHUNK: usize = 100;
const DEFAULT_INBOX_SCAN_TTL: Duration = Duration::from_secs(90);
const DEFAULT_115_MOVE_THROTTLE: Duration = Duration::from_secs(2);
const MAX_TARGETED_SUBTREE_DIR_COUNT: usize = 3;

fn is_fatal_cloud_err(err: &HexError) -> bool {
    err.is_rate_limited_or_risk()
        || err.is_auth()
        || matches!(
            err,
            HexError::RateLimitCooldown { .. } | HexError::DailyBudgetExceeded { .. }
        )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrganizePlanItem {
    pub file: VfsFile,
    pub parsed: ParsedMedia,
    pub tmdb: Option<TmdbMatch>,
    pub target_path: String,
    pub target_dir: String,
    pub target_name: String,
    #[serde(default)]
    pub record_id: i64,
    #[serde(default)]
    pub episode_plan_id: i64,
    #[serde(default)]
    pub confidence: String,
    #[serde(default)]
    pub needs_review: bool,
    #[serde(default)]
    pub review_reason: String,
    #[serde(default)]
    pub ambiguous_count: i64,
    #[serde(default)]
    pub archive_to_extras: bool,
    #[serde(default)]
    pub move_root: bool,
    #[serde(default)]
    pub move_root_source_dir: String,
    #[serde(default)]
    pub move_root_dest_category: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrganizeRunReport {
    pub task_name: String,
    pub scanned: usize,
    pub planned: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub dry_run: bool,
    pub items: Vec<OrganizePlanItem>,
    pub errors: Vec<String>,
    #[serde(default)]
    pub skipped: usize,
    #[serde(default)]
    pub needs_review: usize,
    #[serde(default)]
    pub deduped: usize,
    #[serde(default)]
    pub moved_roots: usize,
    #[serde(default)]
    pub strm_paths: Vec<String>,
    #[serde(default)]
    pub cancelled: bool,
}

/// Complete closed-loop outcome of [`OrganizerEngine::reorganize_record`], carrying old & new
/// paths so Stage 3 routes can refresh STRM files and Emby libraries without rescanning.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReorganizeResult {
    pub record_id: i64,
    pub old_path: String,
    pub new_path: String,
    pub old_name: String,
    pub new_name: String,
    pub media_type: String,
    pub tmdb_id: i64,
    pub tmdb_title: String,
    pub tmdb_year: i64,
    pub season: i64,
    pub episode: i64,
    pub pick_code: String,
    pub remote_file_id: String,
    pub status: String,
}

impl std::fmt::Display for ReorganizeResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.new_path)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrganizeRunOptions {
    pub task_index: i64,
    pub task_config: Option<OrganizerTaskConfig>,
    pub movie_policy: Option<CategoryPolicyConfig>,
    pub tv_policy: Option<CategoryPolicyConfig>,
    pub hint: Option<MediaHint>,
    pub plan_key: Option<String>,
    pub overwrite_existing: bool,
    pub enable_move_root: bool,
    pub min_video_size_mb: u64,
    /// Optional cooperative cancellation token checked between files/directories/moves.
    #[serde(skip)]
    pub cancel: Option<Arc<AtomicBool>>,
    /// When `Some`, strictly organize ONLY files matching these paths (or inside these selected directories).
    #[serde(default)]
    pub only_source_paths: Option<HashSet<String>>,
    /// When `Some`, strictly organize ONLY files matching these file/parent IDs.
    #[serde(default)]
    pub only_source_ids: Option<HashSet<String>>,
}

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn normalize_cloud_filter_paths(raw: Option<&HashSet<String>>) -> Option<HashSet<String>> {
    raw.map(|set| {
        set.iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(normalize_cloud_path)
            .collect()
    })
}

fn normalize_id_filter(raw: Option<&HashSet<String>>) -> Option<HashSet<String>> {
    raw.map(|set| {
        set.iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

fn matches_cloud_source_filter(
    file: &VfsFile,
    norm_paths: Option<&HashSet<String>>,
    ids: Option<&HashSet<String>>,
) -> bool {
    if norm_paths.is_none() && ids.is_none() {
        return true;
    }
    if let Some(paths) = norm_paths {
        let fp = normalize_cloud_path(&file.path);
        for sel in paths {
            if sel == "/" || fp == *sel || fp.starts_with(&format!("{sel}/")) {
                return true;
            }
        }
    }
    if let Some(id_set) = ids {
        let fid = file.id.trim();
        let pid = file.parent_id.trim();
        if (!fid.is_empty() && id_set.contains(fid)) || (!pid.is_empty() && id_set.contains(pid)) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManualReorganizeRequest {
    pub media_type: String,
    pub tmdb_id: i64,
    pub corrected_title: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub task_config: Option<OrganizerTaskConfig>,
    pub movie_policy: Option<CategoryPolicyConfig>,
    pub tv_policy: Option<CategoryPolicyConfig>,
}

// =============================================================================
// 90s Inbox Scan Cache (aligned with Go `service_inbox_cache.go`)
// =============================================================================

#[derive(Clone)]
struct InboxScanSnapshot {
    source_id: String,
    files: Vec<VfsFile>,
    fetched_at: Instant,
}

pub struct InboxScanCache {
    ttl: Duration,
    entries: DashMap<String, InboxScanSnapshot>,
}

impl Default for InboxScanCache {
    fn default() -> Self {
        Self::new(DEFAULT_INBOX_SCAN_TTL)
    }
}

/// Create a thread-safe shared [`InboxScanCache`] handle with the default 90s TTL
/// so multiple [`OrganizerEngine`] runs on the same inbox reuse recent tree scans.
pub fn new_shared_inbox_cache() -> Arc<InboxScanCache> {
    Arc::new(InboxScanCache::default())
}

impl InboxScanCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: DashMap::new(),
        }
    }

    /// Create a thread-safe shared [`InboxScanCache`] with a custom TTL.
    pub fn shared(ttl: Duration) -> Arc<Self> {
        Arc::new(Self::new(ttl))
    }

    fn key(driver_name: &str, source_path: &str) -> String {
        format!(
            "{}|{}",
            driver_name.trim(),
            normalize_cloud_path(source_path)
        )
    }

    pub fn get(
        &self,
        driver_name: &str,
        source_path: &str,
        source_id: &str,
    ) -> Option<Vec<VfsFile>> {
        let key = Self::key(driver_name, source_path);
        self.entries
            .get(&key)
            .filter(|snap| snap.source_id == source_id && snap.fetched_at.elapsed() < self.ttl)
            .map(|snap| snap.files.clone())
    }

    /// Look up cached entries for a targeted snapshot (`top_level` names under `source_path`).
    /// Returns `Some(matching_entries)` ONLY when an unexpired snapshot for `source_id` exists
    /// and contains every requested top-level entry (aligned with Go `lookupInboxScanForTopLevel`).
    pub fn get_for_top_level(
        &self,
        driver_name: &str,
        source_path: &str,
        source_id: &str,
        top_level: &[String],
    ) -> Option<Vec<VfsFile>> {
        if top_level.is_empty() || source_id.is_empty() {
            return None;
        }
        let clean_root = normalize_cloud_path(source_path);
        let cleaned_targets: Vec<String> = top_level
            .iter()
            .map(|raw| raw.trim().trim_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if cleaned_targets.is_empty() {
            return None;
        }
        let entries = self.get(driver_name, source_path, source_id)?;
        let target_paths: Vec<String> = cleaned_targets
            .iter()
            .map(|name| {
                if clean_root == "/" {
                    normalize_cloud_path(&format!("/{name}"))
                } else {
                    normalize_cloud_path(&format!("{clean_root}/{name}"))
                }
            })
            .collect();

        // Every requested top-level item must be represented in the cached snapshot.
        for target in &target_paths {
            let prefix = format!("{target}/");
            let found = entries.iter().any(|e| {
                let ep = normalize_cloud_path(&e.path);
                ep == *target || ep.starts_with(&prefix)
            });
            if !found {
                return None;
            }
        }

        let matched: Vec<VfsFile> = entries
            .into_iter()
            .filter(|e| {
                let ep = normalize_cloud_path(&e.path);
                target_paths
                    .iter()
                    .any(|t| ep == *t || ep.starts_with(&format!("{t}/")))
            })
            .collect();
        (!matched.is_empty()).then_some(matched)
    }

    pub fn store(
        &self,
        driver_name: &str,
        source_path: &str,
        source_id: &str,
        files: Vec<VfsFile>,
    ) {
        let key = Self::key(driver_name, source_path);
        self.entries.insert(
            key,
            InboxScanSnapshot {
                source_id: source_id.to_owned(),
                files,
                fetched_at: Instant::now(),
            },
        );
    }

    /// Merge targeted subtree/list entries into an existing unexpired inbox snapshot
    /// without poisoning a cold cache with a partial listing (aligned with Go `mergeInboxScanEntries`).
    pub fn merge_entries(
        &self,
        driver_name: &str,
        source_path: &str,
        source_id: &str,
        additions: &[VfsFile],
    ) {
        if source_id.is_empty() || additions.is_empty() {
            return;
        }
        let key = Self::key(driver_name, source_path);
        let Some(mut snap) = self.entries.get_mut(&key) else {
            return;
        };
        if snap.source_id != source_id || snap.fetched_at.elapsed() >= self.ttl {
            return;
        }
        let mut index_by_path: HashMap<String, usize> = HashMap::with_capacity(snap.files.len());
        for (i, f) in snap.files.iter().enumerate() {
            let p = normalize_cloud_path(&f.path);
            if p != "/" {
                index_by_path.insert(p, i);
            }
        }
        for add in additions {
            let p = normalize_cloud_path(&add.path);
            if p == "/" {
                continue;
            }
            if let Some(&idx) = index_by_path.get(&p) {
                snap.files[idx] = add.clone();
            } else {
                index_by_path.insert(p, snap.files.len());
                snap.files.push(add.clone());
            }
        }
    }

    pub fn evict_paths(&self, driver_name: &str, source_path: &str, mutated_paths: &[String]) {
        if mutated_paths.is_empty() {
            return;
        }
        let key = Self::key(driver_name, source_path);
        let norm_targets: Vec<String> = mutated_paths
            .iter()
            .map(|p| normalize_cloud_path(p))
            .collect();
        if let Some(mut snap) = self.entries.get_mut(&key) {
            snap.files.retain(|f| {
                let fp = normalize_cloud_path(&f.path);
                !norm_targets
                    .iter()
                    .any(|t| fp == *t || fp.starts_with(&format!("{t}/")))
            });
        }
    }

    pub fn evict_paths_any_root(&self, driver_name: &str, mutated_paths: &[String]) {
        if mutated_paths.is_empty() {
            return;
        }
        let prefix = format!("{}|", driver_name.trim());
        let norm_targets: Vec<String> = mutated_paths
            .iter()
            .map(|p| normalize_cloud_path(p))
            .collect();
        for mut entry in self.entries.iter_mut() {
            if entry.key().starts_with(&prefix) {
                entry.value_mut().files.retain(|f| {
                    let fp = normalize_cloud_path(&f.path);
                    !norm_targets
                        .iter()
                        .any(|t| fp == *t || fp.starts_with(&format!("{t}/")))
                });
            }
        }
    }

    pub fn invalidate(&self, driver_name: &str, source_path: &str) {
        self.entries.remove(&Self::key(driver_name, source_path));
    }
}

pub struct OrganizerEngine {
    store: Store,
    events: EventBus,
    tmdb: Arc<TmdbClient>,
    douban: Arc<DoubanClient>,
    cfg: OrganizerConfig,
    movie_policy: CategoryPolicyConfig,
    tv_policy: CategoryPolicyConfig,
    inbox_cache: Arc<InboxScanCache>,
    move_throttle: Duration,
}

impl OrganizerEngine {
    pub fn new(store: Store, events: EventBus, cfg: OrganizerConfig) -> Self {
        let tmdb = Arc::new(TmdbClient::with_options(
            &cfg.tmdb_api_key,
            &cfg.tmdb_language,
            &cfg.region,
            None,
        ));
        Self {
            store,
            events,
            tmdb,
            douban: Arc::new(DoubanClient::new()),
            cfg,
            movie_policy: CategoryPolicyConfig::default(),
            tv_policy: CategoryPolicyConfig::default(),
            inbox_cache: Arc::new(InboxScanCache::new(DEFAULT_INBOX_SCAN_TTL)),
            move_throttle: DEFAULT_115_MOVE_THROTTLE,
        }
    }

    pub fn with_policies(
        mut self,
        movie_policy: CategoryPolicyConfig,
        tv_policy: CategoryPolicyConfig,
    ) -> Self {
        self.movie_policy = movie_policy;
        self.tv_policy = tv_policy;
        self
    }

    pub fn with_tmdb_client(mut self, tmdb: Arc<TmdbClient>) -> Self {
        self.tmdb = tmdb;
        self
    }

    pub fn with_douban_client(mut self, douban: Arc<DoubanClient>) -> Self {
        self.douban = douban;
        self
    }

    pub fn with_move_throttle(mut self, throttle: Duration) -> Self {
        self.move_throttle = throttle;
        self
    }

    pub fn with_inbox_cache_ttl(mut self, ttl: Duration) -> Self {
        self.inbox_cache = Arc::new(InboxScanCache::new(ttl));
        self
    }

    /// Create a thread-safe shared [`InboxScanCache`] handle with the default 90s TTL.
    pub fn new_shared_inbox_cache() -> Arc<InboxScanCache> {
        new_shared_inbox_cache()
    }

    /// Attach a shared [`InboxScanCache`] handle so repeated organizer runs reuse recent scans.
    pub fn with_shared_inbox_cache(mut self, cache: Arc<InboxScanCache>) -> Self {
        self.inbox_cache = cache;
        self
    }

    /// Return a clone of this engine's [`InboxScanCache`] handle for sharing across runs.
    pub fn inbox_cache(&self) -> Arc<InboxScanCache> {
        self.inbox_cache.clone()
    }

    /// Check whether a distinct original share-transfer filename has already been recorded in `store`.
    pub async fn is_share_transfer_original_name_processed(&self, file_name: &str) -> Result<bool> {
        if !is_distinct_share_transfer_original_name(file_name) {
            return Ok(false);
        }
        Ok(self
            .store
            .find_share_transfer_original_name(file_name)
            .await?
            .is_some())
    }

    pub fn tmdb_client(&self) -> Arc<TmdbClient> {
        self.tmdb.clone()
    }

    pub fn douban_client(&self) -> Arc<DoubanClient> {
        self.douban.clone()
    }

    pub fn invalidate_inbox_cache(&self, account_name: &str, source_dir: &str) {
        self.inbox_cache.invalidate(account_name, source_dir);
    }

    /// Organize a cloud/VFS directory (backward-compatible entrypoint).
    pub async fn organize_directory(
        &self,
        driver: Arc<dyn StorageDriver>,
        task_name: &str,
        source_dir: &str,
        dry_run: bool,
    ) -> Result<OrganizeRunReport> {
        self.organize_with_options(
            driver,
            task_name,
            source_dir,
            dry_run,
            OrganizeRunOptions::default(),
        )
        .await
    }

    /// Organize a cloud/VFS directory with full Go-parity options (task config, category policies,
    /// locked `MediaHint`, 3-coord `EpisodePlan`, SHA1/size dedupe, `overwrite_existing`,
    /// 90s inbox cache, 2s 115 move throttle, and single-work whole-dir `MoveRoot` / merge).
    pub async fn organize_with_options(
        &self,
        driver: Arc<dyn StorageDriver>,
        task_name: &str,
        source_dir: &str,
        dry_run: bool,
        options: OrganizeRunOptions,
    ) -> Result<OrganizeRunReport> {
        let mut report = OrganizeRunReport {
            task_name: task_name.to_owned(),
            dry_run,
            ..Default::default()
        };

        let hint = options.hint.as_ref();
        if let Some(h) = hint {
            h.effective_context().validate()?;
        }
        let overwrite_existing =
            options.overwrite_existing || hint.is_some_and(|h| h.overwrite_existing);
        let pipeline_job_id = hint.map(|h| h.pipeline_job_id).unwrap_or(0);
        let movie_policy = options.movie_policy.as_ref().unwrap_or(&self.movie_policy);
        let tv_policy = options.tv_policy.as_ref().unwrap_or(&self.tv_policy);
        let min_bytes = (options.min_video_size_mb * 1024 * 1024) as i64;
        let cancel_ref = options.cancel.as_ref();
        let norm_only_paths = normalize_cloud_filter_paths(options.only_source_paths.as_ref());
        let norm_only_ids = normalize_id_filter(options.only_source_ids.as_ref());
        let selective_mode = norm_only_paths.is_some() || norm_only_ids.is_some();

        if is_cancelled(cancel_ref) {
            report.cancelled = true;
            self.events.publish(
                "organize.cancelled",
                serde_json::json!({ "task_name": task_name, "succeeded": 0 }),
            );
            return Ok(report);
        }

        let src_norm = normalize_cloud_path(source_dir);
        let is_locked_hint = hint.is_some_and(|h| h.effective_context().is_locked());
        let has_snapshot_id = hint.is_some_and(|h| h.snapshot_id > 0);
        let has_explicit_path_scope = norm_only_paths.as_ref().is_some_and(|paths| {
            !paths.is_empty() && paths.iter().all(|p| p != "/" && p != &src_norm)
        });
        let has_explicit_id_scope = norm_only_ids.as_ref().is_some_and(|ids| !ids.is_empty());
        let has_explicit_scope = has_explicit_path_scope || has_explicit_id_scope;

        // Load 3-coordinate EpisodePlanIndex BEFORE any source scan so locked pipeline jobs
        // without a snapshot can be validated for explicit plan scoping before touching the inbox.
        let ep_plan_index = self
            .load_episode_plan_index(options.plan_key.as_deref(), pipeline_job_id)
            .await;
        let has_episode_plan_scope = ep_plan_index.has_selected_entries();

        // P0-5 core safety barrier (aligned with Go `media_pipeline.go` SNAPSHOT_MISSING):
        // A locked-identity run with NO valid snapshot AND NO explicit path/ID/plan scope
        // MUST NEVER fall through to scanning the entire inbox root and stamping unrelated files
        // with the locked TMDB identity.
        if is_locked_hint && !has_snapshot_id && !has_explicit_scope && !has_episode_plan_scope {
            warn!(
                task_name = %task_name,
                source_dir = %src_norm,
                pipeline_job_id,
                "blocked locked-identity organize without valid snapshot or explicit target scope"
            );
            return Err(HexError::InvalidInput(format!(
                "{MEDIA_ERROR_IDENTITY}: {MEDIA_ERROR_SNAPSHOT_MISSING}: 锁定身份媒体流水线缺少资源快照或明确目标范围，已阻止扫描收件箱 ({src_norm})"
            )));
        }

        let root_dir = driver.get_dir_by_path(&src_norm).await?;

        // 1. Scan source directory using 90s inbox cache (with targeted snapshot fast-path)
        let files = self
            .scan_source_tree_cached(&driver, &root_dir, &src_norm, options.task_index, hint)
            .await?;
        report.scanned = files.len();

        if is_cancelled(cancel_ref) {
            report.cancelled = true;
            self.events.publish(
                "organize.cancelled",
                serde_json::json!({ "task_name": task_name, "succeeded": 0 }),
            );
            return Ok(report);
        }

        // Filter protected locked-pipeline top-level entries for unhinted runs
        let protected_tops = if hint.is_none() {
            self.load_protected_top_levels(&src_norm, options.task_index)
                .await
        } else {
            HashSet::new()
        };

        // Collect valid video files (strictly applying selective `only_source_paths`/`only_source_ids` first!)
        // Also track full-subtree video counts and protected/excluded descendants across ALL scanned
        // files (before filtering) so MoveRoot NEVER sweeps sibling subdirectories or unselected files.
        let require_episode_plan_match =
            is_locked_hint && !has_snapshot_id && !has_explicit_scope && has_episode_plan_scope;
        let allow_episode_plan_bare_basename = !require_episode_plan_match;
        let mut subtree_video_counts: HashMap<String, usize> = HashMap::new();
        let mut subtree_unsafe_dirs: HashSet<String> = HashSet::new();
        let mut candidate_files: Vec<VfsFile> = Vec::new();
        for file in files {
            if file.is_dir {
                continue;
            }
            let file_is_video = is_video_file(&file.name);
            let mut mark_ancestors = |mark_video: bool, mark_unsafe: bool| {
                let mut cur = Path::new(&file.path).parent();
                while let Some(p) = cur {
                    let anc = normalize_cloud_path(&p.to_string_lossy());
                    if anc == "/" || anc == src_norm {
                        break;
                    }
                    if mark_video {
                        *subtree_video_counts.entry(anc.clone()).or_insert(0) += 1;
                    }
                    if mark_unsafe {
                        subtree_unsafe_dirs.insert(anc);
                    }
                    cur = p.parent();
                }
            };
            if file_is_video {
                mark_ancestors(true, false);
            }

            if selective_mode
                && !matches_cloud_source_filter(
                    &file,
                    norm_only_paths.as_ref(),
                    norm_only_ids.as_ref(),
                )
            {
                mark_ancestors(false, true);
                continue;
            }
            if require_episode_plan_match
                && !ep_plan_index
                    .match_file_with_options(
                        &file.path,
                        &file.name,
                        allow_episode_plan_bare_basename,
                    )
                    .is_some_and(|row| row.selected)
            {
                mark_ancestors(false, true);
                continue;
            }
            if !protected_tops.is_empty()
                && let Some(top) = top_level_segment_under(&src_norm, &file.path)
                && protected_tops.contains(top)
            {
                mark_ancestors(false, true);
                report.skipped += 1;
                continue;
            }
            if !file_is_video {
                report.skipped += 1;
                continue;
            }
            if min_bytes > 0 && file.size > 0 && file.size < min_bytes {
                mark_ancestors(false, true);
                report.skipped += 1;
                continue;
            }
            if is_hard_sample_or_trailer(&file.name) {
                report.skipped += 1;
                continue;
            }
            candidate_files.push(file);
        }

        // Validate locked media context against discovered video paths
        if let Some(h) = hint {
            let paths: Vec<String> = candidate_files.iter().map(|f| f.path.clone()).collect();
            h.effective_context().validate_files(&paths)?;
        }

        // Load active pending share-transfer snapshots (hinted snapshot or unhinted non-pipeline snapshots).
        // Avoid auto-binding unrelated pending snapshots during unhinted selective subset runs.
        let active_snapshots = if selective_mode && hint.is_none() {
            Vec::new()
        } else {
            self.load_active_share_transfer_snapshots(&src_norm, options.task_index, hint)
                .await?
        };
        let mut snapshot_top_share_codes: HashMap<String, String> = HashMap::new();
        for snap in &active_snapshots {
            for name in decode_snapshot_top_levels(&snap.top_level_json) {
                let trimmed = name.trim_matches('/').to_owned();
                if !trimmed.is_empty() {
                    snapshot_top_share_codes
                        .entry(trimmed)
                        .or_insert_with(|| snap.share_code.clone());
                }
            }
        }

        // Share-transfer original filename deduplication via Stage 1a Store APIs:
        // avoid re-organizing or misnaming files whose distinct original share-transfer filename
        // was already processed (unless `overwrite_existing` explicitly requests re-processing).
        let mut share_dedup_evict_paths: Vec<String> = Vec::new();
        let mut share_dedup_deleted_count: usize = 0;
        let mut share_snapshot_kept_files: Vec<(VfsFile, String)> = Vec::new();
        if !overwrite_existing && !candidate_files.is_empty() {
            let distinct_names: Vec<String> = candidate_files
                .iter()
                .filter(|f| is_distinct_share_transfer_original_name(&f.name))
                .map(|f| f.name.clone())
                .collect();
            let existing_names = if !distinct_names.is_empty() {
                self.store
                    .existing_share_transfer_original_names(&distinct_names)
                    .await
                    .unwrap_or_default()
            } else {
                HashSet::new()
            };

            if !existing_names.is_empty() {
                let mut kept: Vec<VfsFile> = Vec::with_capacity(candidate_files.len());
                let mut snapshot_dup_files: Vec<VfsFile> = Vec::new();

                for file in candidate_files {
                    let norm_name = normalize_share_transfer_original_name(&file.name);
                    if is_distinct_share_transfer_original_name(&file.name)
                        && existing_names.contains(&norm_name)
                    {
                        let matched_row = self
                            .store
                            .find_share_transfer_original_name(&file.name)
                            .await
                            .ok()
                            .flatten();
                        debug!(
                            file = %file.name,
                            share_code = matched_row
                                .as_ref()
                                .map(|r| r.share_code.as_str())
                                .unwrap_or(""),
                            "skipping already-processed share-transfer original filename"
                        );
                        report.deduped += 1;
                        report.skipped += 1;
                        let in_active_snapshot = !snapshot_top_share_codes.is_empty()
                            && top_level_segment_under(&src_norm, &file.path)
                                .is_some_and(|seg| snapshot_top_share_codes.contains_key(seg));
                        if in_active_snapshot {
                            snapshot_dup_files.push(file);
                        }
                        continue;
                    }
                    kept.push(file);
                }

                if !dry_run && !snapshot_dup_files.is_empty() {
                    let dup_ids: Vec<String> = snapshot_dup_files
                        .iter()
                        .filter(|f| !f.id.trim().is_empty())
                        .map(|f| f.id.clone())
                        .collect();
                    if !dup_ids.is_empty() && driver.delete_files(&dup_ids).await.is_ok() {
                        share_dedup_deleted_count = dup_ids.len();
                        for dup in &snapshot_dup_files {
                            let old_p = normalize_cloud_path(&dup.path);
                            let _ = self
                                .store
                                .delete_remote_file_by_path(driver.account_name(), &old_p)
                                .await;
                            share_dedup_evict_paths.push(old_p);
                        }
                    }
                }
                candidate_files = kept;
            }
        }

        if !active_snapshots.is_empty() {
            for f in &candidate_files {
                if let Some(top) = top_level_segment_under(&src_norm, &f.path)
                    && let Some(sc) = snapshot_top_share_codes.get(top)
                {
                    share_snapshot_kept_files.push((f.clone(), sc.clone()));
                }
            }
            if !dry_run {
                let payload_files: Vec<serde_json::Value> = share_snapshot_kept_files
                    .iter()
                    .map(|(f, sc)| {
                        serde_json::json!({
                            "path": normalize_cloud_path(&f.path),
                            "name": f.name,
                            "share_code": sc,
                        })
                    })
                    .collect();
                let payload_json =
                    serde_json::to_string(&payload_files).unwrap_or_else(|_| "[]".to_owned());
                for snap in &active_snapshots {
                    let _ = self
                        .store
                        .prepare_share_transfer_snapshot(
                            snap.id,
                            &payload_json,
                            share_dedup_deleted_count as i64,
                            share_snapshot_kept_files.len() as i64,
                        )
                        .await;
                }
            }
        }

        // Parse + apply LockedMediaContext + 3-coordinate EpisodePlan overrides
        struct StagedFile {
            file: VfsFile,
            parsed: ParsedMedia,
            media_type: String,
            episode_plan_id: i64,
            forced_lib_season: Option<i32>,
            forced_lib_episode: Option<i32>,
        }

        let mut staged: Vec<StagedFile> = Vec::with_capacity(candidate_files.len());
        for file in candidate_files {
            let mut parsed = parse_media_with_context(&file.path);
            if let Some(h) = hint {
                parsed = h
                    .effective_context()
                    .apply_season_fallback(&file.path, parsed);
            }

            let mut episode_plan_id = 0i64;
            let mut forced_lib_season = None;
            let mut forced_lib_episode = None;
            if let Some(plan_row) = ep_plan_index.match_file_with_options(
                &file.path,
                &file.name,
                allow_episode_plan_bare_basename,
            ) {
                if !plan_row.selected {
                    report.skipped += 1;
                    if !dry_run {
                        mark_episode_plan_status(
                            &self.store,
                            &ep_plan_index,
                            plan_row.id,
                            "skipped",
                            "",
                            "三坐标计划已取消选中",
                        )
                        .await;
                    }
                    continue;
                }
                episode_plan_id = plan_row.id;
                if plan_row.library_season > 0 {
                    parsed.season = Some(plan_row.library_season as i32);
                    parsed.season_explicit = true;
                    forced_lib_season = Some(plan_row.library_season as i32);
                }
                if plan_row.library_episode > 0 {
                    parsed.episode = Some(plan_row.library_episode as i32);
                    forced_lib_episode = Some(plan_row.library_episode as i32);
                }
            }

            let archive_extra = should_archive_to_extras(&parsed, &file.name);
            if !archive_extra
                && (should_skip_episode(&parsed)
                    || (hint.is_some_and(|h| h.effective_context().is_locked())
                        && is_extra_or_sample_video(&file.name)))
            {
                report.skipped += 1;
                if !dry_run && episode_plan_id > 0 {
                    mark_episode_plan_status(
                        &self.store,
                        &ep_plan_index,
                        episode_plan_id,
                        "skipped",
                        "",
                        "非正片附加内容",
                    )
                    .await;
                }
                continue;
            }

            let media_type = if let Some(h) = hint
                && h.effective_context().is_locked()
            {
                h.effective_context().media_type.clone()
            } else {
                match parsed.kind.unwrap_or(MediaKind::Movie) {
                    MediaKind::Tv | MediaKind::Anime => "tv".to_owned(),
                    MediaKind::Movie | MediaKind::Unknown => "movie".to_owned(),
                }
            };

            staged.push(StagedFile {
                file,
                parsed,
                media_type,
                episode_plan_id,
                forced_lib_season,
                forced_lib_episode,
            });
        }

        // Resolve TMDB/Correction/Douban match per unique `(media_type, norm_title, year)`
        let mut match_cache: HashMap<
            (String, String, i32),
            std::result::Result<Option<TmdbMatch>, String>,
        > = HashMap::new();
        for sf in &staged {
            if is_cancelled(cancel_ref) {
                report.cancelled = true;
                self.events.publish(
                    "organize.cancelled",
                    serde_json::json!({ "task_name": task_name, "succeeded": 0 }),
                );
                return Ok(report);
            }
            let key = (
                sf.media_type.clone(),
                normalized_tmdb_title(&sf.parsed.title),
                sf.parsed.year.unwrap_or(0),
            );
            if let std::collections::hash_map::Entry::Vacant(e) = match_cache.entry(key) {
                let resolved = self
                    .resolve_media_match(&sf.media_type, &sf.parsed, hint)
                    .await
                    .map_err(|err| err.to_string());
                e.insert(resolved);
            }
        }

        // Run 4-tier variety alignment per TV show batch
        let mut tv_batches: HashMap<(String, i32), Vec<usize>> = HashMap::new();
        for (idx, sf) in staged.iter().enumerate() {
            if sf.media_type == "tv" {
                tv_batches
                    .entry((
                        normalized_tmdb_title(&sf.parsed.title),
                        sf.parsed.year.unwrap_or(0),
                    ))
                    .or_default()
                    .push(idx);
            }
        }
        for ((norm_t, yr), idxs) in tv_batches {
            if is_cancelled(cancel_ref) {
                report.cancelled = true;
                self.events.publish(
                    "organize.cancelled",
                    serde_json::json!({ "task_name": task_name, "succeeded": 0 }),
                );
                return Ok(report);
            }
            let key = ("tv".to_owned(), norm_t, yr);
            let batch_parsed: Vec<ParsedMedia> =
                idxs.iter().map(|&i| staged[i].parsed.clone()).collect();
            if let Some(Ok(Some(m))) = match_cache.get_mut(&key) {
                self.tmdb.enrich_variety_seasons(m, &batch_parsed).await;
            }
            let tmdb_ref = match_cache
                .get(&key)
                .and_then(|res| res.as_ref().ok())
                .and_then(|opt| opt.as_ref());
            let aligned = normalize_episode_sequence_for_match(&batch_parsed, tmdb_ref);
            for (&idx, mut aligned_ep) in idxs.iter().zip(aligned) {
                // Preserve explicit 3-coordinate library overrides if present
                if let Some(ls) = staged[idx].forced_lib_season {
                    aligned_ep.season = Some(ls);
                    aligned_ep.season_explicit = true;
                }
                if let Some(le) = staged[idx].forced_lib_episode {
                    aligned_ep.episode = Some(le);
                }
                staged[idx].parsed = aligned_ep;
            }
        }

        // Build OrganizePlanItems
        for sf in staged {
            let key = (
                sf.media_type.clone(),
                normalized_tmdb_title(&sf.parsed.title),
                sf.parsed.year.unwrap_or(0),
            );
            let tmdb_match = match match_cache.get(&key) {
                Some(Err(api_err)) => {
                    let msg = format!("TMDB API 查询失败，已中止归档: {api_err}");
                    report.errors.push(msg.clone());
                    report.failed += 1;
                    if !dry_run {
                        let _ = self
                            .store
                            .insert_organizer_record(&OrganizerRecordRow {
                                id: 0,
                                pipeline_job_id,
                                task_index: options.task_index,
                                task_name: task_name.to_owned(),
                                media_type: sf.media_type.clone(),
                                status: "failed".to_owned(),
                                original_name: sf.file.name.clone(),
                                original_path: sf.file.path.clone(),
                                current_path: sf.file.path.clone(),
                                remote_file_id: sf.file.id.clone(),
                                pick_code: sf.file.pick_code.clone(),
                                sha1: sf.file.sha1.clone(),
                                file_size: sf.file.size,
                                target_name: String::new(),
                                target_path: String::new(),
                                tmdb_id: 0,
                                tmdb_title: sf.parsed.title.clone(),
                                tmdb_year: sf.parsed.year.unwrap_or(0) as i64,
                                season: sf.parsed.season.unwrap_or(0) as i64,
                                episode: sf.parsed.episode.unwrap_or(0) as i64,
                                quality: sf.parsed.resolution.clone(),
                                source: sf.parsed.source.clone(),
                                video_codec: sf.parsed.video_codec.clone(),
                                message: msg.clone(),
                                manual_override: false,
                                created_at: String::new(),
                                updated_at: String::new(),
                            })
                            .await;
                        if sf.episode_plan_id > 0 {
                            mark_episode_plan_status(
                                &self.store,
                                &ep_plan_index,
                                sf.episode_plan_id,
                                "failed",
                                "",
                                &msg,
                            )
                            .await;
                        }
                    }
                    continue;
                }
                Some(Ok(m)) => m.clone(),
                None => None,
            };
            let assessment = assess_match_confidence_with_tmdb_configured(
                tmdb_match.as_ref(),
                &sf.parsed,
                &sf.media_type,
                sf.file.size,
                self.tmdb.is_configured(),
            );
            let archive_extra = should_archive_to_extras(&sf.parsed, &sf.file.name);

            let (target_path, target_dir, target_name) =
                if let Some(ref task_cfg) = options.task_config {
                    match resolve_task_target_path_with_naming(
                        task_cfg,
                        &self.cfg.naming,
                        movie_policy,
                        tv_policy,
                        &sf.media_type,
                        &sf.parsed,
                        tmdb_match.as_ref(),
                        &sf.file.name,
                    ) {
                        Ok(plan) => (plan.target_path, plan.target_dir, plan.target_name),
                        Err(e) => {
                            let msg = e.to_string();
                            report.errors.push(msg.clone());
                            report.failed += 1;
                            if !dry_run && sf.episode_plan_id > 0 {
                                mark_episode_plan_status(
                                    &self.store,
                                    &ep_plan_index,
                                    sf.episode_plan_id,
                                    "failed",
                                    "",
                                    &msg,
                                )
                                .await;
                            }
                            continue;
                        }
                    }
                } else {
                    self.compute_default_target_path(
                        &sf.media_type,
                        &sf.parsed,
                        tmdb_match.as_ref(),
                        &sf.file.name,
                        movie_policy,
                        tv_policy,
                        archive_extra,
                    )
                };

            // Determine single-work whole-directory MoveRoot eligibility for movies
            let src_parent = Path::new(&sf.file.path)
                .parent()
                .map(|p| normalize_cloud_path(&p.to_string_lossy()))
                .unwrap_or_else(|| "/".to_owned());
            let src_parent_name = Path::new(&src_parent)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let parent_explicitly_selected = norm_only_paths
                .as_ref()
                .is_some_and(|set| set.contains(&src_parent));
            let can_move_root = options.enable_move_root
                && (!selective_mode || parent_explicitly_selected)
                && !assessment.needs_review
                && sf.media_type == "movie"
                && src_parent != src_norm
                && src_parent != "/"
                && !is_generic_container_dir(src_parent_name)
                && subtree_video_counts.get(&src_parent).copied().unwrap_or(0) == 1
                && !subtree_unsafe_dirs.contains(&src_parent);

            let move_root_dest_category = if can_move_root {
                Path::new(&target_dir)
                    .parent()
                    .map(|p| normalize_cloud_path(&p.to_string_lossy()))
                    .unwrap_or_else(|| "/".to_owned())
            } else {
                String::new()
            };

            report.items.push(OrganizePlanItem {
                file: sf.file,
                parsed: sf.parsed,
                tmdb: tmdb_match,
                target_path,
                target_dir,
                target_name,
                record_id: 0,
                episode_plan_id: sf.episode_plan_id,
                confidence: assessment.confidence,
                needs_review: assessment.needs_review,
                review_reason: assessment.review_reason,
                ambiguous_count: assessment.ambiguous_count,
                archive_to_extras: archive_extra,
                move_root: can_move_root,
                move_root_source_dir: if can_move_root {
                    src_parent
                } else {
                    String::new()
                },
                move_root_dest_category,
            });
        }
        report.planned = report.items.len();

        if dry_run || report.items.is_empty() {
            if !dry_run {
                if !share_dedup_evict_paths.is_empty() {
                    self.inbox_cache.evict_paths(
                        driver.account_name(),
                        &src_norm,
                        &share_dedup_evict_paths,
                    );
                }
                if !active_snapshots.is_empty() && report.failed == 0 && report.needs_review == 0 {
                    for snap in &active_snapshots {
                        let _ = self
                            .store
                            .complete_share_transfer_snapshot(
                                snap.id,
                                "",
                                share_dedup_deleted_count as i64,
                                0,
                            )
                            .await;
                    }
                }
            }
            return Ok(report);
        }

        // Execute safely with:
        // - `needs_review` items held back and persisted with meta
        // - Single-work movie `MoveRoot` / directory merge optimization
        // - SHA1/size duplicate cleanup & `overwrite_existing` replacement
        // - 2s 115 move throttle between multi-directory moves
        // - Path-keyed ID tracking (Local/WebDAV/OpenList)
        let path_keyed_driver = driver.kind().is_path_keyed();
        let mut dir_cache: HashMap<String, String> = HashMap::new();
        let mut target_entries_cache: HashMap<String, HashMap<String, VfsFile>> = HashMap::new();
        let mut failed_reasons: HashMap<String, String> = HashMap::new();
        let mut skipped_reasons: HashMap<String, String> = HashMap::new();
        let mut succeeded_indices: HashSet<usize> = HashSet::new();
        let mut processed_review_indices: HashSet<usize> = HashSet::new();
        let mut succeeded_parent_ids: HashMap<usize, String> = HashMap::new();
        let mut claimed_targets: HashSet<String> = HashSet::new();
        let mut mutated_paths: Vec<String> = Vec::new();
        let mut prepared: Vec<(usize, String)> = Vec::new();
        let mut deferred_overwrites: HashMap<usize, String> = HashMap::new();
        let mut move_calls_made = 0usize;

        for idx in 0..report.items.len() {
            if is_cancelled(cancel_ref) {
                report.cancelled = true;
                break;
            }
            if report.items[idx].needs_review {
                report.needs_review += 1;
                processed_review_indices.insert(idx);
                continue;
            }

            let norm_target = normalize_cloud_path(&report.items[idx].target_path);
            if !claimed_targets.insert(norm_target.clone()) {
                let msg = format!("target collision skipped: {norm_target}");
                report.errors.push(msg.clone());
                failed_reasons.insert(report.items[idx].file.id.clone(), msg);
                continue;
            }

            // Fast-path: Single-work whole-directory MoveRoot / Merge
            if report.items[idx].move_root {
                match self
                    .execute_move_root_or_merge(
                        &driver,
                        &mut dir_cache,
                        &report.items[idx],
                        overwrite_existing,
                        path_keyed_driver,
                        &mut move_calls_made,
                    )
                    .await
                {
                    Ok(MoveRootOutcome::Moved(dst_parent_id)) => {
                        report.moved_roots += 1;
                        succeeded_indices.insert(idx);
                        if !dst_parent_id.is_empty() {
                            succeeded_parent_ids.insert(idx, dst_parent_id);
                        }
                        mutated_paths.push(report.items[idx].move_root_source_dir.clone());
                        report.strm_paths.push(norm_target);
                    }
                    Ok(MoveRootOutcome::Deduped) => {
                        report.deduped += 1;
                        report.skipped += 1;
                        let old_p = normalize_cloud_path(&report.items[idx].file.path);
                        let _ = self
                            .store
                            .delete_remote_file_by_path(driver.account_name(), &old_p)
                            .await;
                        mutated_paths.push(report.items[idx].file.path.clone());
                        skipped_reasons
                            .insert(report.items[idx].file.id.clone(), "目标电影已存在".into());
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        report.errors.push(msg.clone());
                        failed_reasons.insert(report.items[idx].file.id.clone(), msg);
                    }
                }
                continue;
            }

            let (dst_dir_id, newly_created) = match ensure_cloud_dir(
                &driver,
                &mut dir_cache,
                &report.items[idx].target_dir,
            )
            .await
            {
                Ok(res) => res,
                Err(e) => {
                    let msg = format!("mkdir {}: {e}", report.items[idx].target_dir);
                    report.errors.push(msg.clone());
                    failed_reasons.insert(report.items[idx].file.id.clone(), msg);
                    continue;
                }
            };

            if newly_created {
                target_entries_cache.entry(dst_dir_id.clone()).or_default();
            } else if !target_entries_cache.contains_key(&dst_dir_id) {
                let mut map = HashMap::new();
                match driver.list_dir(&dst_dir_id).await {
                    Ok(entries) => {
                        for e in entries {
                            if !e.is_dir {
                                map.insert(e.name.to_ascii_lowercase(), e);
                            }
                        }
                    }
                    Err(e) if is_fatal_cloud_err(&e) => {
                        let msg = format!("list target dir {}: {e}", report.items[idx].target_dir);
                        report.errors.push(msg.clone());
                        failed_reasons.insert(report.items[idx].file.id.clone(), msg);
                        continue;
                    }
                    Err(_) => {}
                }
                target_entries_cache.insert(dst_dir_id.clone(), map);
            }

            let target_lc = report.items[idx].target_name.to_ascii_lowercase();
            let existing_opt = target_entries_cache
                .get(&dst_dir_id)
                .and_then(|m| m.get(&target_lc))
                .cloned();

            if let Some(existing) = existing_opt {
                if existing.id == report.items[idx].file.id {
                    if report.items[idx].file.name == report.items[idx].target_name {
                        skipped_reasons
                            .insert(report.items[idx].file.id.clone(), "目标文件已在位".into());
                        report.skipped += 1;
                        continue;
                    }
                } else {
                    let same_sha1 = !existing.sha1.trim().is_empty()
                        && !report.items[idx].file.sha1.trim().is_empty()
                        && existing
                            .sha1
                            .trim()
                            .eq_ignore_ascii_case(report.items[idx].file.sha1.trim())
                        && (existing.size <= 0
                            || report.items[idx].file.size <= 0
                            || existing.size == report.items[idx].file.size);

                    if same_sha1 {
                        // Duplicate source with identical SHA1 -> delete duplicate source file
                        match driver
                            .delete_files(std::slice::from_ref(&report.items[idx].file.id))
                            .await
                        {
                            Ok(()) => {
                                report.deduped += 1;
                                report.skipped += 1;
                                let old_p = normalize_cloud_path(&report.items[idx].file.path);
                                let _ = self
                                    .store
                                    .delete_remote_file_by_path(driver.account_name(), &old_p)
                                    .await;
                                mutated_paths.push(report.items[idx].file.path.clone());
                                skipped_reasons.insert(
                                    report.items[idx].file.id.clone(),
                                    "目标已存在 SHA1 一致文件，已清理重复源".into(),
                                );
                            }
                            Err(e) => {
                                let msg = format!("删除重复源文件失败: {e}");
                                report.errors.push(msg.clone());
                                failed_reasons.insert(report.items[idx].file.id.clone(), msg);
                            }
                        }
                        continue;
                    } else if overwrite_existing {
                        // Defer deleting the existing library file until AFTER `batch_rename`
                        // succeeds and cancellation is re-checked, immediately before moving,
                        // so a failed rename or cancelled run never deletes the live library file.
                        deferred_overwrites.insert(idx, existing.id.clone());
                        if let Some(entries) = target_entries_cache.get_mut(&dst_dir_id) {
                            entries.remove(&target_lc);
                        }
                    } else {
                        let msg = format!("remote target already exists: {norm_target}");
                        report.errors.push(msg.clone());
                        failed_reasons.insert(report.items[idx].file.id.clone(), msg);
                        continue;
                    }
                }
            }

            if let Some(entries) = target_entries_cache.get_mut(&dst_dir_id) {
                entries.insert(target_lc, report.items[idx].file.clone());
            }
            prepared.push((idx, dst_dir_id));
        }

        if !report.cancelled {
            let mut fatal_aborted = false;
            if path_keyed_driver {
                for (idx, dst_dir_id) in prepared {
                    if is_cancelled(cancel_ref) {
                        report.cancelled = true;
                        break;
                    }
                    let item = &report.items[idx];
                    let mut current_id = item.file.id.clone();
                    let initial_src_parent = Path::new(&current_id)
                        .parent()
                        .map(|p| normalize_cloud_path(&p.to_string_lossy()))
                        .unwrap_or_else(|| "/".into());
                    let is_in_place = initial_src_parent == normalize_cloud_path(&dst_dir_id);
                    if is_in_place
                        && let Some(old_id) = deferred_overwrites.remove(&idx)
                        && let Err(e) = driver.delete_files(std::slice::from_ref(&old_id)).await
                    {
                        let msg = format!("洗版覆盖删除旧文件失败: {e}");
                        report.errors.push(msg.clone());
                        failed_reasons.insert(item.file.id.clone(), msg);
                        if is_fatal_cloud_err(&e) {
                            fatal_aborted = true;
                            break;
                        }
                        continue;
                    }
                    if item.file.name != item.target_name {
                        let mut single = HashMap::new();
                        single.insert(current_id.clone(), item.target_name.clone());
                        if let Err(e) = driver.batch_rename(&single).await {
                            let msg = format!("rename {}: {e}", item.file.name);
                            report.errors.push(msg.clone());
                            failed_reasons.insert(item.file.id.clone(), msg);
                            if is_fatal_cloud_err(&e) {
                                fatal_aborted = true;
                                break;
                            }
                            continue;
                        }
                        let parent = Path::new(&current_id)
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "/".into());
                        current_id =
                            normalize_cloud_path(&format!("{parent}/{}", item.target_name));
                    }
                    let src_parent = Path::new(&current_id)
                        .parent()
                        .map(|p| normalize_cloud_path(&p.to_string_lossy()))
                        .unwrap_or_else(|| "/".into());
                    if is_cancelled(cancel_ref) {
                        report.cancelled = true;
                        break;
                    }
                    if let Some(old_id) = deferred_overwrites.get(&idx)
                        && let Err(e) = driver.delete_files(std::slice::from_ref(old_id)).await
                    {
                        let msg = format!("洗版覆盖删除旧文件失败: {e}");
                        report.errors.push(msg.clone());
                        failed_reasons.insert(item.file.id.clone(), msg);
                        if is_fatal_cloud_err(&e) {
                            fatal_aborted = true;
                            break;
                        }
                        continue;
                    }
                    if src_parent != normalize_cloud_path(&dst_dir_id)
                        && let Err(e) = driver.move_files(&dst_dir_id, &[current_id]).await
                    {
                        let msg = format!("move to {dst_dir_id}: {e}");
                        report.errors.push(msg.clone());
                        failed_reasons.insert(item.file.id.clone(), msg);
                        if is_fatal_cloud_err(&e) {
                            fatal_aborted = true;
                            break;
                        }
                        continue;
                    }
                    succeeded_indices.insert(idx);
                    succeeded_parent_ids.insert(idx, dst_dir_id);
                    mutated_paths.push(item.file.path.clone());
                    report
                        .strm_paths
                        .push(normalize_cloud_path(&item.target_path));
                }
            } else {
                let mut renames: Vec<(usize, String, String)> = Vec::new();
                let mut in_place_renamed: Vec<(usize, String)> = Vec::new();
                let mut moves_by_dir: HashMap<String, Vec<(usize, String, String, String)>> =
                    HashMap::new();
                let mut move_dir_order: Vec<String> = Vec::new();
                for (idx, dst_dir_id) in prepared {
                    let item = &report.items[idx];
                    if item.file.parent_id == dst_dir_id {
                        if let Some(old_id) = deferred_overwrites.remove(&idx) {
                            if is_cancelled(cancel_ref) {
                                report.cancelled = true;
                                break;
                            }
                            if let Err(e) = driver.delete_files(std::slice::from_ref(&old_id)).await
                            {
                                let msg = format!("洗版覆盖删除旧文件失败: {e}");
                                report.errors.push(msg.clone());
                                failed_reasons.insert(item.file.id.clone(), msg);
                                if is_fatal_cloud_err(&e) {
                                    fatal_aborted = true;
                                    break;
                                }
                                continue;
                            }
                        }
                        if item.file.name != item.target_name {
                            renames.push((idx, item.file.id.clone(), item.target_name.clone()));
                        }
                        in_place_renamed.push((idx, dst_dir_id));
                    } else {
                        if item.file.name != item.target_name {
                            renames.push((idx, item.file.id.clone(), item.target_name.clone()));
                        }
                        if !moves_by_dir.contains_key(&dst_dir_id) {
                            move_dir_order.push(dst_dir_id.clone());
                        }
                        moves_by_dir.entry(dst_dir_id).or_default().push((
                            idx,
                            item.file.id.clone(),
                            item.file.path.clone(),
                            normalize_cloud_path(&item.target_path),
                        ));
                    }
                }
                let mut renamed_indices: HashSet<usize> = HashSet::new();
                if !fatal_aborted && !report.cancelled {
                    for chunk in renames.chunks(BATCH_RENAME_CHUNK) {
                        if is_cancelled(cancel_ref) {
                            report.cancelled = true;
                            break;
                        }
                        let chunk_map: HashMap<String, String> = chunk
                            .iter()
                            .map(|(_, fid, name)| (fid.clone(), name.clone()))
                            .collect();
                        if let Err(e) = driver.batch_rename(&chunk_map).await {
                            let msg = format!("batch_rename: {e}");
                            report.errors.push(msg.clone());
                            for (_, fid, _) in chunk {
                                failed_reasons.insert(fid.clone(), msg.clone());
                            }
                            if is_fatal_cloud_err(&e) {
                                fatal_aborted = true;
                                break;
                            }
                        } else {
                            for (idx, _, _) in chunk {
                                renamed_indices.insert(*idx);
                            }
                        }
                    }
                }
                const OVERWRITE_DELETE_BATCH_SIZE: usize = 50;
                if !fatal_aborted && !report.cancelled {
                    let mut eligible_in_place: Vec<(usize, String)> =
                        Vec::with_capacity(in_place_renamed.len());
                    let mut overwrite_pairs: Vec<(usize, String, String)> = Vec::new();
                    for (idx, dst_dir_id) in in_place_renamed {
                        let item = &report.items[idx];
                        if failed_reasons.contains_key(&item.file.id) {
                            continue;
                        }
                        let needed_rename = item.file.name != item.target_name;
                        if needed_rename && !renamed_indices.contains(&idx) {
                            continue;
                        }
                        if let Some(old_id) = deferred_overwrites.get(&idx) {
                            overwrite_pairs.push((idx, item.file.id.clone(), old_id.clone()));
                        }
                        eligible_in_place.push((idx, dst_dir_id));
                    }
                    for del_chunk in overwrite_pairs.chunks(OVERWRITE_DELETE_BATCH_SIZE) {
                        if is_cancelled(cancel_ref) {
                            report.cancelled = true;
                            break;
                        }
                        let del_ids: Vec<String> = del_chunk
                            .iter()
                            .map(|(_, _, old_id)| old_id.clone())
                            .collect();
                        if let Err(e) = driver.delete_files(&del_ids).await {
                            let msg = format!("洗版覆盖删除旧文件失败: {e}");
                            report.errors.push(msg.clone());
                            for (_, fid, _) in del_chunk {
                                failed_reasons.insert(fid.clone(), msg.clone());
                            }
                            if is_fatal_cloud_err(&e) {
                                fatal_aborted = true;
                                break;
                            }
                        }
                    }
                    if !fatal_aborted && !report.cancelled {
                        for (idx, dst_dir_id) in eligible_in_place {
                            let item = &report.items[idx];
                            if failed_reasons.contains_key(&item.file.id) {
                                continue;
                            }
                            succeeded_indices.insert(idx);
                            succeeded_parent_ids.insert(idx, dst_dir_id);
                            mutated_paths.push(item.file.path.clone());
                            report
                                .strm_paths
                                .push(normalize_cloud_path(&item.target_path));
                        }
                    }
                }
                if !fatal_aborted && !report.cancelled {
                    for dst_id in move_dir_order {
                        if is_cancelled(cancel_ref) {
                            report.cancelled = true;
                            break;
                        }
                        let entries = &moves_by_dir[&dst_id];
                        let pending: Vec<&(usize, String, String, String)> = entries
                            .iter()
                            .filter(|(idx, fid, _, _)| {
                                if failed_reasons.contains_key(fid) {
                                    return false;
                                }
                                let item = &report.items[*idx];
                                item.file.name == item.target_name || renamed_indices.contains(idx)
                            })
                            .collect();
                        if pending.is_empty() {
                            continue;
                        }
                        // 2s 115 move throttle between move RPCs
                        if move_calls_made > 0
                            && driver.kind() == VfsKind::P115
                            && !self.move_throttle.is_zero()
                        {
                            tokio::time::sleep(self.move_throttle).await;
                            if is_cancelled(cancel_ref) {
                                report.cancelled = true;
                                break;
                            }
                        }
                        let overwrite_batch: Vec<(String, String)> = pending
                            .iter()
                            .filter_map(|(idx, fid, _, _)| {
                                deferred_overwrites
                                    .get(idx)
                                    .map(|old_id| (fid.clone(), old_id.clone()))
                            })
                            .collect();
                        for del_chunk in overwrite_batch.chunks(OVERWRITE_DELETE_BATCH_SIZE) {
                            if is_cancelled(cancel_ref) {
                                report.cancelled = true;
                                break;
                            }
                            let del_ids: Vec<String> =
                                del_chunk.iter().map(|(_, old_id)| old_id.clone()).collect();
                            if let Err(e) = driver.delete_files(&del_ids).await {
                                let msg = format!("洗版覆盖删除旧文件失败: {e}");
                                report.errors.push(msg.clone());
                                for (fid, _) in del_chunk {
                                    failed_reasons.insert(fid.clone(), msg.clone());
                                }
                                if is_fatal_cloud_err(&e) {
                                    fatal_aborted = true;
                                    break;
                                }
                            }
                        }
                        if fatal_aborted || report.cancelled {
                            break;
                        }
                        let ready_to_move: Vec<&(usize, String, String, String)> = pending
                            .into_iter()
                            .filter(|(_, fid, _, _)| !failed_reasons.contains_key(fid))
                            .collect();
                        if ready_to_move.is_empty() {
                            continue;
                        }
                        let pending_ids: Vec<String> = ready_to_move
                            .iter()
                            .map(|(_, fid, _, _)| fid.clone())
                            .collect();
                        if let Err(e) = driver.move_files(&dst_id, &pending_ids).await {
                            let msg = format!("move to {dst_id}: {e}");
                            report.errors.push(msg.clone());
                            for fid in pending_ids {
                                failed_reasons.insert(fid, msg.clone());
                            }
                            if is_fatal_cloud_err(&e) {
                                fatal_aborted = true;
                                break;
                            }
                        } else {
                            move_calls_made += 1;
                            for (idx, _, orig_path, target_path) in ready_to_move {
                                succeeded_indices.insert(*idx);
                                succeeded_parent_ids.insert(*idx, dst_id.clone());
                                mutated_paths.push(orig_path.clone());
                                report.strm_paths.push(target_path.clone());
                            }
                        }
                    }
                }
            }
            let _ = fatal_aborted;
        }

        if !share_dedup_evict_paths.is_empty() {
            mutated_paths.extend(share_dedup_evict_paths);
        }
        if !mutated_paths.is_empty() {
            self.inbox_cache
                .evict_paths(driver.account_name(), &src_norm, &mutated_paths);
        }

        report.failed += failed_reasons.len();
        let driver_acct = driver.account_name();
        let mut commit_indices: Vec<usize> = Vec::with_capacity(report.items.len());
        let mut commit_items: Vec<OrganizerResultCommitItem> =
            Vec::with_capacity(report.items.len());
        for (idx, item) in report.items.iter().enumerate() {
            let (status, current_path, message) = if item.needs_review {
                if !processed_review_indices.contains(&idx) {
                    continue;
                }
                (
                    "needs_review".to_owned(),
                    item.file.path.clone(),
                    item.review_reason.clone(),
                )
            } else if let Some(err_msg) = failed_reasons.get(&item.file.id) {
                ("failed".to_owned(), item.file.path.clone(), err_msg.clone())
            } else if let Some(skip_msg) = skipped_reasons.get(&item.file.id) {
                (
                    "skipped".to_owned(),
                    item.target_path.clone(),
                    skip_msg.clone(),
                )
            } else if succeeded_indices.contains(&idx) {
                report.succeeded += 1;
                (
                    "success".to_owned(),
                    item.target_path.clone(),
                    String::new(),
                )
            } else {
                // Unexecuted item skipped because run was cancelled before reaching it
                continue;
            };

            let effective_file_id = if status == "success" && path_keyed_driver {
                normalize_cloud_path(&item.target_path)
            } else {
                item.file.id.clone()
            };
            let effective_pick_code = if status == "success"
                && path_keyed_driver
                && is_path_based_file_id(&item.file.pick_code)
            {
                normalize_cloud_path(&item.target_path)
            } else {
                item.file.pick_code.clone()
            };

            let (remote_file_delete, remote_file_upsert) = if status == "success" {
                let parent_id = succeeded_parent_ids
                    .get(&idx)
                    .cloned()
                    .or_else(|| {
                        dir_cache
                            .get(&normalize_cloud_path(&item.target_dir))
                            .cloned()
                    })
                    .unwrap_or_default();
                let old_norm = normalize_cloud_path(&item.file.path);
                let new_norm = normalize_cloud_path(&item.target_path);
                let parent_norm = normalize_cloud_path(&item.target_dir);
                let del = (old_norm != "/" && old_norm != new_norm)
                    .then(|| (driver_acct.to_owned(), old_norm));
                let upsert = (new_norm != "/" && !effective_file_id.trim().is_empty()).then(|| {
                    RemoteFileCacheRow {
                        id: 0,
                        driver_name: driver_acct.to_owned(),
                        parent_path: parent_norm,
                        path: new_norm,
                        file_id: effective_file_id.clone(),
                        parent_id,
                        name: item.target_name.clone(),
                        is_dir: false,
                        size: item.file.size,
                        modified_at: item
                            .file
                            .modified_at
                            .map(|t| t.timestamp())
                            .unwrap_or_else(|| Utc::now().timestamp()),
                        pick_code: effective_pick_code.clone(),
                        sha1: item.file.sha1.clone(),
                        updated_at: String::new(),
                    }
                });
                (del, upsert)
            } else {
                (None, None)
            };

            let episode_plan_upsert = if item.episode_plan_id > 0 {
                ep_plan_index
                    .get_by_id(item.episode_plan_id)
                    .map(|existing| {
                        let (plan_status, plan_target, plan_note) = match status.as_str() {
                            "success" => ("completed", item.target_path.as_str(), ""),
                            "skipped" => ("skipped", current_path.as_str(), message.as_str()),
                            "needs_review" => ("needs_review", "", message.as_str()),
                            _ => ("failed", "", message.as_str()),
                        };
                        let mut updated = existing.clone();
                        updated.organize_status = plan_status.to_owned();
                        let trimmed_target = plan_target.trim();
                        if !trimmed_target.is_empty() {
                            updated.target_path = trimmed_target.to_owned();
                        }
                        let trimmed_note = plan_note.trim();
                        if !trimmed_note.is_empty() || updated.organize_status == "completed" {
                            updated.note = trimmed_note.to_owned();
                        }
                        updated
                    })
            } else {
                None
            };

            commit_indices.push(idx);
            commit_items.push(OrganizerResultCommitItem {
                record: OrganizerRecordRow {
                    id: 0,
                    pipeline_job_id,
                    task_index: options.task_index,
                    task_name: task_name.to_owned(),
                    media_type: item
                        .tmdb
                        .as_ref()
                        .map(|t| t.media_type.clone())
                        .unwrap_or_else(|| match item.parsed.kind.unwrap_or(MediaKind::Movie) {
                            MediaKind::Tv | MediaKind::Anime => "tv".into(),
                            _ => "movie".into(),
                        }),
                    status,
                    original_name: item.file.name.clone(),
                    original_path: item.file.path.clone(),
                    current_path,
                    remote_file_id: effective_file_id,
                    pick_code: effective_pick_code,
                    sha1: item.file.sha1.clone(),
                    file_size: item.file.size,
                    target_name: item.target_name.clone(),
                    target_path: item.target_path.clone(),
                    tmdb_id: item.tmdb.as_ref().map(|t| t.tmdb_id).unwrap_or(0),
                    tmdb_title: item
                        .tmdb
                        .as_ref()
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| item.parsed.title.clone()),
                    tmdb_year: item
                        .tmdb
                        .as_ref()
                        .and_then(|t| t.year)
                        .or(item.parsed.year)
                        .unwrap_or(0) as i64,
                    season: item.parsed.season.unwrap_or(0) as i64,
                    episode: item.parsed.episode.unwrap_or(0) as i64,
                    quality: item.parsed.resolution.clone(),
                    source: item.parsed.source.clone(),
                    video_codec: item.parsed.video_codec.clone(),
                    message,
                    manual_override: false,
                    created_at: String::new(),
                    updated_at: String::new(),
                },
                confidence: item.confidence.clone(),
                review_reason: item.review_reason.clone(),
                ambiguous_count: item.ambiguous_count,
                remote_file_delete,
                remote_file_upsert,
                episode_plan_upsert,
            });
        }

        if !commit_items.is_empty() {
            match self
                .store
                .commit_organizer_results_batch(&commit_items)
                .await
            {
                Ok(record_ids) => {
                    for (idx, rec_id) in commit_indices.into_iter().zip(record_ids) {
                        report.items[idx].record_id = rec_id;
                    }
                }
                Err(e) => {
                    warn!(error = %e, count = commit_items.len(), "failed to batch commit organizer results");
                }
            }
        }

        if !report.cancelled && !active_snapshots.is_empty() {
            if report.failed == 0 && report.needs_review == 0 {
                if !share_snapshot_kept_files.is_empty() {
                    let records: Vec<ShareTransferOriginalNameRow> = share_snapshot_kept_files
                        .iter()
                        .map(|(f, sc)| ShareTransferOriginalNameRow {
                            id: 0,
                            original_name: f.name.clone(),
                            normalized_name: normalize_share_transfer_original_name(&f.name),
                            original_path: normalize_cloud_path(&f.path),
                            share_code: sc.clone(),
                            save_path: src_norm.clone(),
                            created_at: String::new(),
                            updated_at: String::new(),
                        })
                        .collect();
                    let _ = self
                        .store
                        .batch_record_share_transfer_original_names(&records)
                        .await;
                }
                for snap in &active_snapshots {
                    let _ = self
                        .store
                        .complete_share_transfer_snapshot(
                            snap.id,
                            "",
                            share_dedup_deleted_count as i64,
                            share_snapshot_kept_files.len() as i64,
                        )
                        .await;
                }
            } else if report.failed > 0 {
                for snap in &active_snapshots {
                    let _ = self.store.fail_share_transfer_snapshot(snap.id).await;
                }
            }
        }

        let event_topic = if report.cancelled {
            "organize.cancelled"
        } else {
            "organize.completed"
        };
        self.events.publish(
            event_topic,
            serde_json::json!({
                "task_name": task_name,
                "succeeded": report.succeeded,
                "skipped": report.skipped,
                "needs_review": report.needs_review,
                "failed": report.failed,
                "cancelled": report.cancelled,
            }),
        );

        info!(
            task = task_name,
            succeeded = report.succeeded,
            skipped = report.skipped,
            needs_review = report.needs_review,
            failed = report.failed,
            cancelled = report.cancelled,
            "organizer run completed"
        );
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn sync_remote_file_cache_after_move(
        &self,
        driver_name: &str,
        old_path: &str,
        new_path: &str,
        new_dir: &str,
        new_parent_id: &str,
        new_name: &str,
        file_id: &str,
        size: i64,
        modified_at: i64,
        pick_code: &str,
        sha1: &str,
    ) {
        let old_norm = normalize_cloud_path(old_path);
        let new_norm = normalize_cloud_path(new_path);
        let parent_norm = normalize_cloud_path(new_dir);
        if old_norm != "/" && old_norm != new_norm {
            let _ = self
                .store
                .delete_remote_file_by_path(driver_name, &old_norm)
                .await;
        }
        if new_norm == "/" || file_id.trim().is_empty() {
            return;
        }
        let _ = self
            .store
            .upsert_remote_file(&RemoteFileCacheRow {
                id: 0,
                driver_name: driver_name.trim().to_owned(),
                parent_path: parent_norm,
                path: new_norm,
                file_id: file_id.trim().to_owned(),
                parent_id: new_parent_id.trim().to_owned(),
                name: new_name.trim().to_owned(),
                is_dir: false,
                size,
                modified_at,
                pick_code: pick_code.trim().to_owned(),
                sha1: sha1.trim().to_owned(),
                updated_at: String::new(),
            })
            .await;
    }

    async fn execute_move_root_or_merge(
        &self,
        driver: &Arc<dyn StorageDriver>,
        dir_cache: &mut HashMap<String, String>,
        item: &OrganizePlanItem,
        overwrite_existing: bool,
        path_keyed_driver: bool,
        move_calls_made: &mut usize,
    ) -> Result<MoveRootOutcome> {
        let src_dir_path = normalize_cloud_path(&item.move_root_source_dir);
        let src_dir = driver.get_dir_by_path(&src_dir_path).await?;
        let target_dir_norm = normalize_cloud_path(&item.target_dir);
        let target_dir_name = Path::new(&target_dir_norm)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned();

        // 1. Ensure parent category directory exists and check target existence/conflicts
        //    BEFORE mutating `src_dir` or renaming the source video.
        let (cat_dir_id, _) =
            ensure_cloud_dir(driver, dir_cache, &item.move_root_dest_category).await?;

        let mut video_id = item.file.id.clone();

        // 2. Check whether target movie folder already exists -> merge or move whole root!
        if let Ok(existing_dir) = driver.get_dir_by_path(&target_dir_norm).await
            && existing_dir.is_dir
            && existing_dir.id != src_dir.id
        {
            // Target directory already exists -> check conflict on primary video BEFORE mutating source!
            let existing_entries = driver.list_dir(&existing_dir.id).await.unwrap_or_default();
            if let Some(existing_video) = existing_entries
                .iter()
                .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(&item.target_name))
            {
                let same_id = existing_video.id == video_id;
                let same_sha1 = !existing_video.sha1.trim().is_empty()
                    && !item.file.sha1.trim().is_empty()
                    && existing_video
                        .sha1
                        .trim()
                        .eq_ignore_ascii_case(item.file.sha1.trim());
                if same_id || same_sha1 {
                    if !same_id {
                        let _ = driver.delete_files(std::slice::from_ref(&video_id)).await;
                    }
                    return Ok(MoveRootOutcome::Deduped);
                }
                if overwrite_existing {
                    driver
                        .delete_files(std::slice::from_ref(&existing_video.id))
                        .await?;
                } else {
                    return Err(HexError::InvalidInput(format!(
                        "目标路径已存在不同文件: {}",
                        item.target_path
                    )));
                }
            }
            // Safe to rename primary video inside source dir now that target conflict is resolved.
            if item.file.name != item.target_name {
                let mut rename_map = HashMap::new();
                rename_map.insert(video_id.clone(), item.target_name.clone());
                driver.batch_rename(&rename_map).await?;
                if path_keyed_driver {
                    video_id =
                        normalize_cloud_path(&format!("{src_dir_path}/{}", item.target_name));
                }
            }
            let _ = video_id;
            let children = driver.list_dir(&src_dir.id).await?;
            let child_ids: Vec<String> = children.into_iter().map(|c| c.id).collect();
            if !child_ids.is_empty() {
                if *move_calls_made > 0
                    && driver.kind() == VfsKind::P115
                    && !self.move_throttle.is_zero()
                {
                    tokio::time::sleep(self.move_throttle).await;
                }
                driver.move_files(&existing_dir.id, &child_ids).await?;
                *move_calls_made += 1;
            }
            // Remove now-empty source folder after clean merge so inbox isn't littered with empty shells.
            if driver
                .list_dir(&src_dir.id)
                .await
                .map(|rem| rem.is_empty())
                .unwrap_or(false)
            {
                let _ = driver.delete_files(std::slice::from_ref(&src_dir.id)).await;
            }
            return Ok(MoveRootOutcome::Moved(existing_dir.id));
        }

        // Target directory does NOT exist -> rename primary video inside source dir, rename
        // source dir to `Title (Year)`, and move whole dir!
        if item.file.name != item.target_name {
            let mut rename_map = HashMap::new();
            rename_map.insert(video_id.clone(), item.target_name.clone());
            driver.batch_rename(&rename_map).await?;
        }
        let mut dir_id = src_dir.id.clone();
        if src_dir.name != target_dir_name && !target_dir_name.is_empty() {
            let mut rename_dir = HashMap::new();
            rename_dir.insert(dir_id.clone(), target_dir_name.clone());
            driver.batch_rename(&rename_dir).await?;
            if path_keyed_driver {
                let parent = Path::new(&dir_id)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/".into());
                dir_id = normalize_cloud_path(&format!("{parent}/{target_dir_name}"));
            }
        }
        if *move_calls_made > 0 && driver.kind() == VfsKind::P115 && !self.move_throttle.is_zero() {
            tokio::time::sleep(self.move_throttle).await;
        }
        driver.move_files(&cat_dir_id, &[dir_id.clone()]).await?;
        *move_calls_made += 1;
        let final_parent_id = if path_keyed_driver {
            target_dir_norm
        } else {
            dir_id
        };
        Ok(MoveRootOutcome::Moved(final_parent_id))
    }

    async fn scan_source_tree_cached(
        &self,
        driver: &Arc<dyn StorageDriver>,
        root_dir: &VfsFile,
        src_norm: &str,
        task_index: i64,
        hint: Option<&MediaHint>,
    ) -> Result<Vec<VfsFile>> {
        let acct = driver.account_name();

        // 1. Targeted Snapshot fast-path & strict safety barrier (aligned with Go
        //    `scanOrganizerSourceTree` + `applyShareTransferOriginalNameFilter`):
        //    Whenever `hint.snapshot_id > 0`, the run MUST stay strictly inside that snapshot's
        //    top-level boundary and NEVER fall through to an unscoped full-inbox scan.
        if let Some(h) = hint
            && h.snapshot_id > 0
        {
            let Some(snap) = self
                .find_pending_share_transfer_snapshot_compat(h.snapshot_id, src_norm, task_index)
                .await?
            else {
                warn!(
                    snapshot_id = h.snapshot_id,
                    pipeline_job_id = h.pipeline_job_id,
                    source_dir = %src_norm,
                    "blocked snapshot-scoped organize: pending snapshot missing or expired"
                );
                return Err(HexError::InvalidInput(format!(
                    "{MEDIA_ERROR_IDENTITY}: {MEDIA_ERROR_SNAPSHOT_MISSING}: 快照 {} 不存在或已失效，已阻止扫描收件箱 ({src_norm})",
                    h.snapshot_id
                )));
            };

            if h.pipeline_job_id > 0
                && snap.pipeline_job_id > 0
                && snap.pipeline_job_id != h.pipeline_job_id
            {
                return Err(HexError::InvalidInput(format!(
                    "{MEDIA_ERROR_IDENTITY}: 快照 {} 未绑定到媒体流水线任务 {}",
                    snap.id, h.pipeline_job_id
                )));
            }

            let top_names = decode_snapshot_top_levels(&snap.top_level_json);
            if top_names.is_empty() {
                warn!(
                    snapshot_id = snap.id,
                    pipeline_job_id = h.pipeline_job_id,
                    source_dir = %src_norm,
                    "blocked snapshot-scoped organize: top_level_json is empty"
                );
                return Err(HexError::InvalidInput(format!(
                    "{MEDIA_ERROR_IDENTITY}: {MEDIA_ERROR_SNAPSHOT_MISSING}: 快照 {} 缺少有效顶层条目 (top_level_json 为空)，已阻止扫描收件箱 ({src_norm})",
                    snap.id
                )));
            }

            if let Some(cached) =
                self.inbox_cache
                    .get_for_top_level(acct, src_norm, &root_dir.id, &top_names)
            {
                return Ok(cached);
            }

            if let Some(direct_names) = normalize_direct_top_level_names(&top_names)
                && let Ok(children) = driver.list_dir(&root_dir.id).await
            {
                let by_name: HashMap<String, VfsFile> = children
                    .into_iter()
                    .filter(|c| !c.name.is_empty())
                    .map(|c| (c.name.clone(), c))
                    .collect();
                let mut matched_files: Vec<VfsFile> = Vec::new();
                let mut matched_dirs: Vec<VfsFile> = Vec::new();
                for name in &direct_names {
                    let Some(mut child) = by_name.get(name).cloned() else {
                        continue;
                    };
                    child.path = if src_norm == "/" {
                        normalize_cloud_path(&format!("/{name}"))
                    } else {
                        normalize_cloud_path(&format!("{src_norm}/{name}"))
                    };
                    if child.is_dir {
                        matched_dirs.push(child);
                    } else {
                        matched_files.push(child);
                    }
                }

                // Direct listing succeeded and NONE of the snapshot top-levels exist -> abort
                // immediately without falling back to a full inbox `list_flat_tree`.
                if matched_files.is_empty() && matched_dirs.is_empty() {
                    return Err(HexError::NotFound(format!(
                        "快照 {} 的文件不在待整理目录中 ({src_norm})",
                        snap.id
                    )));
                }

                if matched_dirs.is_empty() && !matched_files.is_empty() {
                    self.inbox_cache
                        .merge_entries(acct, src_norm, &root_dir.id, &matched_files);
                    return Ok(matched_files);
                }

                if !matched_dirs.is_empty() && matched_dirs.len() <= MAX_TARGETED_SUBTREE_DIR_COUNT
                {
                    let mut targeted_entries =
                        Vec::with_capacity(matched_files.len() + matched_dirs.len());
                    targeted_entries.extend(matched_files);
                    let mut subtree_ok = true;
                    for dir in matched_dirs {
                        let dir_id = dir.id.clone();
                        let dir_path = dir.path.clone();
                        targeted_entries.push(dir);
                        match driver.list_flat_tree(&dir_id, &dir_path, Some(4)).await {
                            Ok(sub_entries) => targeted_entries.extend(sub_entries),
                            Err(_) => {
                                subtree_ok = false;
                                break;
                            }
                        }
                    }
                    if subtree_ok {
                        self.inbox_cache.merge_entries(
                            acct,
                            src_norm,
                            &root_dir.id,
                            &targeted_entries,
                        );
                        return Ok(targeted_entries);
                    }
                }
            }

            // Fallback (only for >3 subdirs, nested paths, or list_dir failure):
            // scan or reuse cache, then filter strictly to snapshot top-levels.
            let all_files = if let Some(cached) = self.inbox_cache.get(acct, src_norm, &root_dir.id)
            {
                cached
            } else {
                let scanned = driver
                    .list_flat_tree(&root_dir.id, src_norm, Some(4))
                    .await?;
                self.inbox_cache
                    .store(acct, src_norm, &root_dir.id, scanned.clone());
                scanned
            };
            let filtered: Vec<VfsFile> = all_files
                .into_iter()
                .filter(|f| matches_snapshot_top_levels(src_norm, &f.path, &top_names))
                .collect();
            if filtered.is_empty() {
                return Err(HexError::NotFound(format!(
                    "快照 {} 的文件不在待整理目录中 ({src_norm})",
                    snap.id
                )));
            }
            return Ok(filtered);
        }

        // 2. Standard full inbox scan with shared 90s cache reuse
        if let Some(cached) = self.inbox_cache.get(acct, src_norm, &root_dir.id) {
            return Ok(cached);
        }

        let files = driver
            .list_flat_tree(&root_dir.id, src_norm, Some(4))
            .await?;
        self.inbox_cache
            .store(acct, src_norm, &root_dir.id, files.clone());
        Ok(files)
    }

    async fn find_pending_share_transfer_snapshot_compat(
        &self,
        snapshot_id: i64,
        src_norm: &str,
        task_index: i64,
    ) -> Result<Option<ShareTransferSnapshotRow>> {
        if let Some(snap) = self
            .store
            .find_pending_share_transfer_snapshot(snapshot_id, src_norm, task_index)
            .await?
        {
            return Ok(Some(snap));
        }
        let trimmed = src_norm.trim_start_matches('/');
        if !trimmed.is_empty() && trimmed != src_norm {
            return self
                .store
                .find_pending_share_transfer_snapshot(snapshot_id, trimmed, task_index)
                .await;
        }
        Ok(None)
    }

    async fn load_active_share_transfer_snapshots(
        &self,
        src_norm: &str,
        task_index: i64,
        hint: Option<&MediaHint>,
    ) -> Result<Vec<ShareTransferSnapshotRow>> {
        if let Some(h) = hint {
            if h.snapshot_id > 0 {
                if let Some(snap) = self
                    .find_pending_share_transfer_snapshot_compat(
                        h.snapshot_id,
                        src_norm,
                        task_index,
                    )
                    .await?
                {
                    return Ok(vec![snap]);
                }
                return Ok(Vec::new());
            }
            if h.effective_context().is_locked() || h.pipeline_job_id > 0 {
                // Locked / pipeline runs without a snapshot must never hijack or complete
                // unrelated pending share-transfer snapshots sitting in the same inbox.
                return Ok(Vec::new());
            }
        }
        let mut list = self
            .store
            .list_pending_share_transfer_snapshots(src_norm, task_index)
            .await
            .unwrap_or_default();
        if list.is_empty() {
            let trimmed = src_norm.trim_start_matches('/');
            if !trimmed.is_empty() && trimmed != src_norm {
                list = self
                    .store
                    .list_pending_share_transfer_snapshots(trimmed, task_index)
                    .await
                    .unwrap_or_default();
            }
        }
        Ok(list)
    }

    async fn load_protected_top_levels(&self, save_path: &str, task_index: i64) -> HashSet<String> {
        let mut protected = HashSet::new();
        let _ = self
            .store
            .expire_stale_share_transfer_snapshots(24 * 3600)
            .await;
        let Ok(snaps) = self
            .store
            .list_protected_pipeline_snapshots(save_path, task_index)
            .await
        else {
            return protected;
        };
        for snap in snaps {
            if snap.pipeline_job_id > 0
                && let Ok(Some(job)) = self
                    .store
                    .get_media_pipeline_job(snap.pipeline_job_id)
                    .await
                && matches!(
                    job.status.as_str(),
                    "succeeded" | "done" | "failed" | "cancelled"
                )
            {
                let _ = self.store.fail_share_transfer_snapshot(snap.id).await;
                continue;
            }
            if let Ok(names) = serde_json::from_str::<Vec<String>>(&snap.top_level_json) {
                for n in names {
                    let trimmed = n.trim_matches('/');
                    if !trimmed.is_empty() {
                        protected.insert(trimmed.to_owned());
                    }
                }
            }
        }
        protected
    }

    async fn load_episode_plan_index(
        &self,
        plan_key: Option<&str>,
        pipeline_job_id: i64,
    ) -> EpisodePlanIndex {
        let trimmed_key = plan_key.map(str::trim).unwrap_or("");
        if trimmed_key.is_empty() && pipeline_job_id <= 0 {
            return EpisodePlanIndex::default();
        }
        let Ok(rows) = self
            .store
            .list_episode_plans_for_target(trimmed_key, pipeline_job_id)
            .await
        else {
            return EpisodePlanIndex::default();
        };
        EpisodePlanIndex::from_rows(rows)
    }

    async fn resolve_media_match(
        &self,
        media_type: &str,
        parsed: &ParsedMedia,
        hint: Option<&MediaHint>,
    ) -> Result<Option<TmdbMatch>> {
        // 1. LockedMediaContext (highest authority — never drift)
        if let Some(h) = hint {
            let ctx = h.effective_context();
            if ctx.is_locked() {
                if self.tmdb.is_configured() {
                    match self.tmdb.get_by_id(&ctx.media_type, ctx.tmdb_id).await {
                        Ok(Some(mut m)) => {
                            if !ctx.canonical_title.trim().is_empty() {
                                m.title = ctx.canonical_title.trim().to_owned();
                            }
                            if ctx.year.is_some() {
                                m.year = ctx.year;
                            }
                            m.confidence = CONFIDENCE_LOCKED.to_owned();
                            return Ok(Some(m));
                        }
                        Ok(None) => {}
                        Err(e) => {
                            warn!(
                                tmdb_id = ctx.tmdb_id,
                                media_type = %ctx.media_type,
                                subscription_id = ctx.subscription_id,
                                error = %e,
                                "TMDB get_by_id failed for locked media context; falling back to persisted metadata"
                            );
                        }
                    }
                }
                let mut fallback = TmdbMatch {
                    tmdb_id: ctx.tmdb_id,
                    title: ctx.canonical_title.clone(),
                    original_title: ctx.original_title.clone(),
                    year: ctx.year,
                    media_type: ctx.media_type.clone(),
                    confidence: CONFIDENCE_LOCKED.to_owned(),
                    ..Default::default()
                };
                hydrate_tmdb_match_from_store(
                    &self.store,
                    &ctx.media_type,
                    ctx.tmdb_id,
                    ctx.subscription_id,
                    &mut fallback,
                )
                .await;
                return Ok(Some(fallback));
            }
        }

        // 2. Human correction memory (normalized via Stage 1B `normalize_organizer_correction_title`)
        let norm_title = normalize_organizer_correction_title(&parsed.title);
        let parsed_year = parsed.year.unwrap_or(0) as i64;
        if !norm_title.is_empty()
            && let Ok(Some(corr)) = self
                .store
                .find_organizer_correction(&norm_title, parsed_year, media_type)
                .await
        {
            if self.tmdb.is_configured()
                && corr.corrected_tmdb_id > 0
                && let Ok(Some(mut m)) = self
                    .tmdb
                    .get_by_id(media_type, corr.corrected_tmdb_id)
                    .await
            {
                m.confidence = CONFIDENCE_CORRECTION.to_owned();
                return Ok(Some(m));
            }
            let mut fallback = TmdbMatch {
                tmdb_id: corr.corrected_tmdb_id,
                title: corr.corrected_title,
                original_title: parsed.title.clone(),
                year: parsed.year,
                media_type: media_type.to_owned(),
                confidence: CONFIDENCE_CORRECTION.to_owned(),
                ..Default::default()
            };
            if corr.corrected_tmdb_id > 0 {
                hydrate_tmdb_match_from_store(
                    &self.store,
                    media_type,
                    corr.corrected_tmdb_id,
                    0,
                    &mut fallback,
                )
                .await;
            }
            return Ok(Some(fallback));
        }

        // 3. Explicit `{tmdb-123}` / `[tmdbid=123]` tag in filename or parent path
        if let Some(tid) = parsed.tmdb_id_hint
            && self.tmdb.is_configured()
            && let Some(mut m) = self.tmdb.get_by_id(media_type, tid).await?
        {
            m.confidence = CONFIDENCE_LOCKED.to_owned();
            return Ok(Some(m));
        }

        // 4. TMDB search (multi-candidate scoring + 3-language fallback)
        if !self.tmdb.is_configured() {
            return Ok(None);
        }
        let found = if media_type == "tv" {
            self.tmdb.search_tv(&parsed.title, parsed.year).await?
        } else {
            self.tmdb.search_parsed_movie(parsed).await?
        };
        if found.is_some() {
            return Ok(found);
        }

        // 5. Douban fallback when TMDB misses a CJK title
        if contains_cjk(&parsed.title)
            && let Ok(Some(subj)) = self.douban.search_subject(&parsed.title, media_type).await
        {
            let search_year = parsed.year.or(subj.year);
            for cand in [subj.original_title.as_str(), subj.title.as_str()] {
                let c = cand.trim();
                if c.is_empty() || normalized_tmdb_title(c) == normalized_tmdb_title(&parsed.title)
                {
                    continue;
                }
                if let Some(mut m) = self.tmdb.search(media_type, c, search_year).await? {
                    m.confidence = CONFIDENCE_DOUBAN_FALLBACK.to_owned();
                    return Ok(Some(m));
                }
            }
        }

        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_default_target_path(
        &self,
        media_type: &str,
        parsed: &ParsedMedia,
        tmdb: Option<&TmdbMatch>,
        file_name: &str,
        movie_policy: &CategoryPolicyConfig,
        tv_policy: &CategoryPolicyConfig,
        archive_extra: bool,
    ) -> (String, String, String) {
        let is_tv = media_type == "tv";
        let (base_dir, template, policy) = if is_tv {
            let dir =
                if parsed.kind == Some(MediaKind::Anime) && !self.cfg.anime_target_dir.is_empty() {
                    self.cfg.anime_target_dir.as_str()
                } else if !self.cfg.tv_target_dir.is_empty() {
                    self.cfg.tv_target_dir.as_str()
                } else if parsed.kind == Some(MediaKind::Anime) {
                    "/Media/Anime"
                } else {
                    "/Media/TV"
                };
            (
                dir,
                normalize_default_tv_template(&self.cfg.tv_template),
                tv_policy,
            )
        } else {
            let dir = if self.cfg.movie_target_dir.is_empty() {
                "/Media/Movies"
            } else {
                self.cfg.movie_target_dir.as_str()
            };
            (dir, self.cfg.movie_template.as_str(), movie_policy)
        };

        let effective_base = if !policy.is_empty() {
            category_dest_path_with_media(base_dir, tmdb, Some(parsed), policy)
        } else {
            base_dir.to_owned()
        };

        let target_path = if is_tv && archive_extra {
            let title = tmdb
                .map(|t| t.title.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&parsed.title);
            let original_title = tmdb
                .map(|t| t.original_title.as_str())
                .filter(|s| !s.is_empty());
            let year = tmdb.and_then(|t| t.year).or(parsed.year);
            let tmdb_id = tmdb.map(|t| t.tmdb_id).filter(|&id| id > 0);
            let show_folder =
                work_dir_name_with_policy(title, original_title, year, tmdb_id, &self.cfg.naming);
            let extras_folder = sanitize_category_path(&self.cfg.naming.extras_dir_name);
            let extras_folder = if extras_folder.is_empty() {
                "extras".to_owned()
            } else {
                extras_folder
            };
            let ext = Path::new(file_name)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{s}"))
                .unwrap_or_else(|| parsed.ext.clone());
            let extra_name = format_extra_filename_with_fields(title, parsed, &ext, &[]);
            normalize_cloud_path(&format!(
                "{}/{show_folder}/{extras_folder}/{extra_name}",
                effective_base.trim_end_matches('/')
            ))
        } else {
            render_target_path_with_context(
                &effective_base,
                template,
                parsed,
                tmdb,
                None,
                &self.cfg.naming,
            )
        };

        let target_dir = Path::new(&target_path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());
        let target_name = Path::new(&target_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| file_name.to_owned());

        (target_path, target_dir, target_name)
    }

    /// Persist a manual TMDB match correction so future runs remember the human override.
    pub async fn save_manual_correction(
        &self,
        raw_title: &str,
        year: i64,
        media_type: &str,
        bad_tmdb_id: i64,
        corrected_tmdb_id: i64,
        corrected_title: &str,
    ) -> Result<i64> {
        let norm = normalize_organizer_correction_title(raw_title);
        self.store
            .upsert_organizer_correction(
                &norm,
                year,
                media_type,
                bad_tmdb_id,
                corrected_tmdb_id,
                corrected_title,
            )
            .await
    }

    /// Generate and persist a 3-coordinate download episode plan preview for a set of files.
    pub async fn preview_episode_plan(
        &self,
        plan_key: &str,
        media_title: &str,
        tmdb_id: i64,
        media_type: &str,
        files: &[(String, i64)],
    ) -> Result<Vec<DownloadEpisodePlanRow>> {
        let mut season_episodes = HashMap::new();
        if media_type.eq_ignore_ascii_case("tv")
            && tmdb_id > 0
            && self.tmdb.is_configured()
            && let Ok(Some(m)) = self.tmdb.get_by_id("tv", tmdb_id).await
        {
            for s in m.seasons {
                if s.number > 0 && s.episode_count > 0 {
                    season_episodes.insert(s.number, s.episode_count);
                }
            }
        }

        let input = EpisodePlanBuildInput {
            plan_key: plan_key.to_owned(),
            tmdb_id,
            media_type: media_type.to_owned(),
            media_title: media_title.to_owned(),
            season_episodes,
            files: files
                .iter()
                .enumerate()
                .map(|(idx, (path, size))| EpisodePlanFileInput {
                    index: idx as i64,
                    path: path.clone(),
                    size: *size,
                })
                .collect(),
            ..Default::default()
        };

        let built = build_download_episode_plan(&input)?;
        let base_dir = if media_type.eq_ignore_ascii_case("tv") {
            if self.cfg.tv_target_dir.is_empty() {
                "/Media/TV"
            } else {
                self.cfg.tv_target_dir.as_str()
            }
        } else if self.cfg.movie_target_dir.is_empty() {
            "/Media/Movies"
        } else {
            self.cfg.movie_target_dir.as_str()
        };
        let template = if media_type.eq_ignore_ascii_case("tv") {
            normalize_default_tv_template(&self.cfg.tv_template)
        } else {
            self.cfg.movie_template.as_str()
        };

        let mut plans = Vec::with_capacity(built.items.len());
        for mut row in built.items {
            let mut parsed = parse_media_with_context(&row.file_path);
            if row.library_season > 0 {
                parsed.season = Some(row.library_season as i32);
            }
            if row.library_episode > 0 {
                parsed.episode = Some(row.library_episode as i32);
            }
            let tmdb_hint = TmdbMatch {
                tmdb_id,
                title: media_title.to_owned(),
                original_title: media_title.to_owned(),
                year: parsed.year,
                media_type: media_type.to_owned(),
                ..Default::default()
            };
            row.target_path = render_target_path(base_dir, template, &parsed, Some(&tmdb_hint));
            let id = self.store.upsert_episode_plan(&row).await?;
            row.id = id;
            plans.push(row);
        }
        Ok(plans)
    }

    /// Manually reorganize an existing `organizer_records` entry with complete closed-loop verification:
    /// remote locate & SHA1/size verify -> move & rename -> DB record + meta + pickcode update
    /// -> correction memory write -> return [`ReorganizeResult`] (old/new paths for Stage 3 STRM/Emby).
    #[allow(clippy::too_many_arguments)]
    pub async fn reorganize_record(
        &self,
        driver: Arc<dyn StorageDriver>,
        record_id: i64,
        corrected_tmdb_id: i64,
        corrected_title: &str,
        season: Option<i32>,
        episode: Option<i32>,
    ) -> Result<ReorganizeResult> {
        let req = ManualReorganizeRequest {
            media_type: String::new(),
            tmdb_id: corrected_tmdb_id,
            corrected_title: corrected_title.to_owned(),
            season,
            episode,
            task_config: None,
            movie_policy: None,
            tv_policy: None,
        };
        self.reorganize_record_with_request(driver, record_id, &req)
            .await
    }

    pub async fn reorganize_record_with_request(
        &self,
        driver: Arc<dyn StorageDriver>,
        record_id: i64,
        req: &ManualReorganizeRequest,
    ) -> Result<ReorganizeResult> {
        let rec = self
            .store
            .get_organizer_record(record_id)
            .await?
            .ok_or_else(|| HexError::NotFound(format!("organizer record {record_id} not found")))?;

        let old_path = organizer_record_paths(&rec)
            .into_iter()
            .next()
            .unwrap_or_else(|| rec.current_path.clone());
        let old_name = if !rec.target_name.trim().is_empty() {
            rec.target_name.clone()
        } else {
            rec.original_name.clone()
        };

        let mut parsed = parse_media_filename(&rec.original_name);
        if let Some(s) = req.season {
            parsed.season = Some(s);
            parsed.season_explicit = true;
            parsed.kind = Some(MediaKind::Tv);
        }
        if let Some(e) = req.episode {
            parsed.episode = Some(e);
            parsed.kind = Some(MediaKind::Tv);
            if parsed.season.is_none() && !has_explicit_season_marker(&rec.original_name) {
                parsed.season = Some(1);
            }
        }

        let media_type = if !req.media_type.trim().is_empty() {
            req.media_type.trim().to_ascii_lowercase()
        } else if parsed.kind == Some(MediaKind::Tv) || rec.media_type.eq_ignore_ascii_case("tv") {
            "tv".to_owned()
        } else {
            "movie".to_owned()
        };
        if media_type != "movie" && media_type != "tv" {
            return Err(HexError::InvalidInput(format!(
                "类型必须是 movie 或 tv: {media_type}"
            )));
        }
        if media_type == "tv" {
            if parsed.season.is_none() && rec.season > 0 {
                parsed.season = Some(rec.season as i32);
            }
            if parsed.episode.unwrap_or(0) <= 0 {
                if rec.episode > 0 {
                    parsed.episode = Some(rec.episode as i32);
                    if parsed.season.is_none() {
                        parsed.season = Some(if rec.season > 0 { rec.season as i32 } else { 1 });
                    }
                } else {
                    return Err(HexError::InvalidInput("剧集必须填写集数".into()));
                }
            }
        }

        let tmdb_match = if self.tmdb.is_configured() && req.tmdb_id > 0 {
            match self.tmdb.get_by_id(&media_type, req.tmdb_id).await {
                Ok(Some(mut m)) => {
                    if !req.corrected_title.trim().is_empty() {
                        m.title = req.corrected_title.trim().to_owned();
                    }
                    m
                }
                _ => TmdbMatch {
                    tmdb_id: req.tmdb_id,
                    title: req.corrected_title.clone(),
                    original_title: req.corrected_title.clone(),
                    year: if rec.tmdb_year > 0 {
                        Some(rec.tmdb_year as i32)
                    } else {
                        parsed.year
                    },
                    media_type: media_type.clone(),
                    ..Default::default()
                },
            }
        } else {
            TmdbMatch {
                tmdb_id: req.tmdb_id,
                title: req.corrected_title.clone(),
                original_title: req.corrected_title.clone(),
                year: if rec.tmdb_year > 0 {
                    Some(rec.tmdb_year as i32)
                } else {
                    parsed.year
                },
                media_type: media_type.clone(),
                ..Default::default()
            }
        };

        let movie_policy = req.movie_policy.as_ref().unwrap_or(&self.movie_policy);
        let tv_policy = req.tv_policy.as_ref().unwrap_or(&self.tv_policy);

        let (new_target, new_dir, new_name) = if let Some(ref task_cfg) = req.task_config {
            let plan = resolve_task_target_path_with_naming(
                task_cfg,
                &self.cfg.naming,
                movie_policy,
                tv_policy,
                &media_type,
                &parsed,
                Some(&tmdb_match),
                &rec.original_name,
            )?;
            (plan.target_path, plan.target_dir, plan.target_name)
        } else {
            self.compute_default_target_path(
                &media_type,
                &parsed,
                Some(&tmdb_match),
                &rec.original_name,
                movie_policy,
                tv_policy,
                false,
            )
        };

        // 1. Remote file resolution (path + remote_file_id / pick_code DB cache) & SHA1/size/ID verification
        let resolved_file =
            match resolve_remote_organizer_record_file_with_store(&driver, Some(&self.store), &rec)
                .await
            {
                Ok(f) => Some(f),
                Err(HexError::InvalidInput(msg)) => {
                    // Hard identity mismatch (SHA1/size/file_id conflict) -> abort immediately!
                    return Err(HexError::InvalidInput(msg));
                }
                Err(_)
                    if !rec.remote_file_id.trim().is_empty()
                        && !is_path_based_file_id(&rec.remote_file_id) =>
                {
                    // Opaque 115 file_id fallback when path changed externally (or minimal mock driver)
                    None
                }
                Err(e) if rec.remote_file_id.trim().is_empty() => return Err(e),
                Err(e) => return Err(e),
            };

        let mut file_id = resolved_file
            .as_ref()
            .map(|f| f.id.clone())
            .unwrap_or_else(|| rec.remote_file_id.clone());
        let current_remote_name = resolved_file
            .as_ref()
            .map(|f| f.name.clone())
            .unwrap_or_else(|| old_name.clone());
        let mut pick_code = resolved_file
            .as_ref()
            .map(|f| f.pick_code.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| rec.pick_code.clone());
        let file_sha1 = resolved_file
            .as_ref()
            .map(|f| f.sha1.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| rec.sha1.clone());
        let file_size = resolved_file
            .as_ref()
            .map(|f| f.size)
            .filter(|&s| s > 0)
            .unwrap_or(rec.file_size);

        // 2. Remote directory ensure -> collision check -> rename -> move
        if !file_id.trim().is_empty() {
            let path_keyed = driver.kind().is_path_keyed();
            let mut dir_cache = HashMap::new();
            let (dst_dir_id, _) = ensure_cloud_dir(&driver, &mut dir_cache, &new_dir).await?;
            if let Ok(Some(existing)) = driver.search_file_in_dir(&dst_dir_id, &new_name).await
                && !existing.is_dir
                && existing.id != file_id
            {
                let same_sha1 = !existing.sha1.trim().is_empty()
                    && !file_sha1.trim().is_empty()
                    && existing.sha1.trim().eq_ignore_ascii_case(file_sha1.trim());
                if !same_sha1 {
                    return Err(HexError::InvalidInput(format!(
                        "目标路径已存在不同文件: {new_target}"
                    )));
                }
            }
            if new_name != current_remote_name {
                let mut rename_map = HashMap::new();
                rename_map.insert(file_id.clone(), new_name.clone());
                driver.batch_rename(&rename_map).await?;
                if path_keyed {
                    let parent = Path::new(&file_id)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "/".into());
                    file_id = normalize_cloud_path(&format!("{parent}/{new_name}"));
                }
            }
            let src_parent_id = resolved_file
                .as_ref()
                .map(|f| f.parent_id.clone())
                .unwrap_or_default();
            if src_parent_id.is_empty() || src_parent_id != dst_dir_id {
                driver.move_files(&dst_dir_id, &[file_id.clone()]).await?;
            }
            if path_keyed {
                file_id = new_target.clone();
                if is_path_based_file_id(&pick_code) {
                    pick_code = new_target.clone();
                }
            }

            // Sync `remote_file_cache`, `path_pickcode`, and `inbox_cache` so future Emby delete /
            // 302 playback / inbox scans always reflect the moved path.
            self.sync_remote_file_cache_after_move(
                driver.account_name(),
                &old_path,
                &new_target,
                &new_dir,
                &dst_dir_id,
                &new_name,
                &file_id,
                file_size,
                Utc::now().timestamp(),
                &pick_code,
                &file_sha1,
            )
            .await;
            let old_norm = normalize_cloud_path(&old_path);
            let new_norm = normalize_cloud_path(&new_target);
            if old_norm != "/" && old_norm != new_norm {
                let _ = self.store.delete_path_pickcode_by_path(&old_norm).await;
            }
            if new_norm != "/" && !pick_code.trim().is_empty() {
                let binding_gen = self
                    .store
                    .get_binding_generation_high_water()
                    .await
                    .unwrap_or(1)
                    .max(1);
                let _ = self
                    .store
                    .upsert_path_pickcodes_batch(&[(new_norm, pick_code.clone())], binding_gen)
                    .await;
            }
            if !old_path.trim().is_empty() {
                self.inbox_cache
                    .evict_paths_any_root(driver.account_name(), std::slice::from_ref(&old_path));
            }
        }

        // 3. DB update (`status = "success"`, aligned with Go) + `organizer_record_metas`
        let season_i64 = parsed.season.unwrap_or(0) as i64;
        let episode_i64 = parsed.episode.unwrap_or(0) as i64;
        let final_title = tmdb_match.title.clone();
        let final_year = tmdb_match.year.map(|y| y as i64).unwrap_or(rec.tmdb_year);

        self.store
            .update_organizer_record_reorganized_full(
                record_id,
                &media_type,
                &new_target,
                &new_name,
                &new_target,
                req.tmdb_id,
                &final_title,
                final_year,
                season_i64,
                episode_i64,
                &file_id,
                &pick_code,
                &file_sha1,
                file_size,
                "success",
                "手动重新整理完成",
            )
            .await?;

        let _ = self
            .store
            .upsert_organizer_record_meta(record_id, CONFIDENCE_LOCKED, "", 0)
            .await;

        // 4. Write manual correction memory for future runs (keyed by parsed source year)
        let corr_title = if !parsed.title.trim().is_empty() {
            parsed.title.as_str()
        } else {
            rec.original_name.as_str()
        };
        let _ = self
            .save_manual_correction(
                corr_title,
                parsed.year.unwrap_or(0) as i64,
                &media_type,
                rec.tmdb_id,
                req.tmdb_id,
                &final_title,
            )
            .await;

        // 5. Publish event for STRM / Emby subscribers
        self.events.publish(
            "organize.reorganized",
            serde_json::json!({
                "record_id": record_id,
                "old_path": old_path,
                "new_path": new_target,
                "tmdb_id": req.tmdb_id,
                "media_type": media_type,
            }),
        );

        Ok(ReorganizeResult {
            record_id,
            old_path,
            new_path: new_target,
            old_name,
            new_name,
            media_type,
            tmdb_id: req.tmdb_id,
            tmdb_title: final_title,
            tmdb_year: final_year,
            season: season_i64,
            episode: episode_i64,
            pick_code,
            remote_file_id: file_id,
            status: "success".to_owned(),
        })
    }

    pub async fn create_pipeline_job(&self, job: &MediaPipelineJobRow) -> Result<i64> {
        self.store.create_media_pipeline_job(job).await
    }

    pub async fn retry_pipeline_job(&self, job_id: i64) -> Result<()> {
        self.store
            .update_media_pipeline_job_state(job_id, "organize", "queued", "", true)
            .await
    }

    pub async fn release_pipeline_job(&self, job_id: i64) -> Result<()> {
        self.store
            .update_media_pipeline_job_state(
                job_id,
                "released",
                "completed",
                "released by user",
                false,
            )
            .await
    }
}

enum MoveRootOutcome {
    Moved(String),
    Deduped,
}

fn top_level_segment_under<'a>(root_norm: &str, full_path: &'a str) -> Option<&'a str> {
    let trimmed_root = root_norm.trim_matches('/');
    let trimmed_full = full_path.trim().trim_start_matches('/');
    let rest = if trimmed_root.is_empty() {
        trimmed_full
    } else {
        trimmed_full
            .strip_prefix(trimmed_root)
            .and_then(|r| r.strip_prefix('/'))?
    };
    rest.split('/').next().filter(|s| !s.is_empty())
}

fn normalize_share_transfer_original_name(name: &str) -> String {
    name.trim().to_lowercase()
}

fn is_distinct_share_transfer_original_name(name: &str) -> bool {
    let file_name = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name)
        .trim();
    if stem.chars().count() < 6 {
        return false;
    }
    // Avoid matching generic episode-only names like "S01E01.mkv", "EP01.mkv", "01.mkv", "第01集.mkv"
    // across unrelated shows (aligned with Go `isDistinctShareTransferOriginalName`).
    let parsed = parse_media_filename(file_name);
    !parsed.title.trim().is_empty()
}

fn decode_snapshot_top_levels(payload: &str) -> Vec<String> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(values) = serde_json::from_str::<Vec<String>>(trimmed) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(values.len());
    for raw in values {
        let cleaned = raw.trim().replace('\\', "/");
        let cleaned = cleaned.trim_matches('/').to_owned();
        if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
            out.push(cleaned);
        }
    }
    out.sort();
    out
}

fn normalize_direct_top_level_names(top_level: &[String]) -> Option<Vec<String>> {
    if top_level.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(top_level.len());
    let mut seen = HashSet::with_capacity(top_level.len());
    for raw in top_level {
        let name = raw.trim().trim_matches('/');
        if name.is_empty() || name.contains('/') {
            return None;
        }
        if seen.insert(name.to_owned()) {
            out.push(name.to_owned());
        }
    }
    (!out.is_empty()).then_some(out)
}

fn matches_snapshot_top_levels(root_norm: &str, file_path: &str, top_names: &[String]) -> bool {
    let ep = normalize_cloud_path(file_path);
    let clean_root = normalize_cloud_path(root_norm);
    for raw in top_names {
        let trimmed = raw.trim().replace('\\', "/");
        let name = trimmed.trim_matches('/');
        if name.is_empty() {
            continue;
        }
        let target = if clean_root == "/" {
            normalize_cloud_path(&format!("/{name}"))
        } else {
            normalize_cloud_path(&format!("{clean_root}/{name}"))
        };
        if ep == target || ep.starts_with(&format!("{target}/")) {
            return true;
        }
    }
    false
}

/// Format an explicit Go-style path helper for callers that want direct access without templates.
pub fn format_go_media_target(
    base_dir: &str,
    policy: &CategoryPolicyConfig,
    media_type: &str,
    parsed: &ParsedMedia,
    tmdb: Option<&TmdbMatch>,
    naming_fields: &[String],
    file_name: &str,
) -> String {
    let title = tmdb
        .map(|t| t.title.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed.title);
    let year = tmdb.and_then(|t| t.year).or(parsed.year);
    let cat_root = category_dest_path_with_media(base_dir, tmdb, Some(parsed), policy);
    let base_name = movie_base_name(title, year);
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_else(|| parsed.ext.clone());

    if media_type.eq_ignore_ascii_case("tv") {
        let show_dir = format!("{}/{base_name}", cat_root.trim_end_matches('/'));
        if should_archive_to_extras(parsed, file_name) {
            let name = format_extra_filename_with_fields(title, parsed, &ext, naming_fields);
            normalize_cloud_path(&format!("{show_dir}/extras/{name}"))
        } else {
            let s_dir = season_dir_name(parsed.season.unwrap_or(1));
            let name = format_episode_filename_with_fields(title, parsed, &ext, naming_fields);
            normalize_cloud_path(&format!("{show_dir}/{s_dir}/{name}"))
        }
    } else {
        let name = format_movie_filename_with_fields(title, year, parsed, &ext, naming_fields);
        normalize_cloud_path(&format!(
            "{}/{base_name}/{name}",
            cat_root.trim_end_matches('/')
        ))
    }
}

/// Ensure a cloud directory path exists, returning `(dir_id, was_newly_created)`.
async fn ensure_cloud_dir(
    driver: &Arc<dyn StorageDriver>,
    cache: &mut HashMap<String, String>,
    remote_path: &str,
) -> Result<(String, bool)> {
    let root_id = if driver.kind().is_path_keyed() {
        "/"
    } else {
        "0"
    };
    let norm = normalize_cloud_path(remote_path);
    if let Some(id) = cache.get(&norm) {
        return Ok((id.clone(), false));
    }
    if norm == "/" {
        cache.insert("/".into(), root_id.into());
        return Ok((root_id.into(), false));
    }
    match driver.get_dir_by_path(&norm).await {
        Ok(d) => {
            cache.insert(norm, d.id.clone());
            return Ok((d.id, false));
        }
        Err(e) if is_fatal_cloud_err(&e) => return Err(e),
        Err(_) => {}
    }

    let mut cur = root_id.to_owned();
    let mut built = String::new();
    let mut created_any = false;
    for seg in norm
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
    {
        built.push('/');
        built.push_str(seg);
        if let Some(c) = cache.get(&built) {
            cur = c.clone();
            continue;
        }
        if created_any {
            cur = driver.mkdir(&cur, seg).await?;
        } else {
            cur = match driver.get_dir_by_path(&built).await {
                Ok(d) => d.id,
                Err(e) if is_fatal_cloud_err(&e) => return Err(e),
                Err(_) => {
                    created_any = true;
                    driver.mkdir(&cur, seg).await?
                }
            };
        }
        cache.insert(built.clone(), cur.clone());
    }
    Ok((cur, created_any))
}

pub(crate) async fn hydrate_tmdb_match_from_store(
    store: &Store,
    media_type: &str,
    tmdb_id: i64,
    subscription_id: i64,
    target: &mut TmdbMatch,
) {
    let Ok(Some(meta)) = store
        .get_media_item_category_meta(media_type, tmdb_id, subscription_id)
        .await
    else {
        return;
    };
    if target.genre_ids.is_empty() && !meta.genre_ids.is_empty() {
        target.genre_ids = meta.genre_ids;
    }
    if target.origin_country.is_empty() && !meta.origin_countries.is_empty() {
        target.origin_country = meta.origin_countries;
    }
    if target.original_language.trim().is_empty() && !meta.original_language.trim().is_empty() {
        target.original_language = meta.original_language;
    }
    if target.imdb_id.trim().is_empty() && !meta.imdb_id.trim().is_empty() {
        target.imdb_id = meta.imdb_id;
    }
    if target.title.trim().is_empty() && !meta.title.trim().is_empty() {
        target.title = meta.title;
    }
    if target.original_title.trim().is_empty() && !meta.original_title.trim().is_empty() {
        target.original_title = meta.original_title;
    }
    if target.year.is_none() && meta.year.is_some() {
        target.year = meta.year;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hexgate_core::{BehaviorEvent, DownloadInfo, SpaceInfo, UploadOutcome, VfsKind};
    use hexgate_db::Database;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockOrgDriver {
        moves: Mutex<Vec<(String, Vec<String>)>>,
        renames: Mutex<HashMap<String, String>>,
    }

    #[async_trait]
    impl StorageDriver for MockOrgDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "mock115"
        }
        async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
            Ok(VfsFile {
                id: format!("dir:{path}"),
                name: "dir".into(),
                path: path.into(),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
            Ok(vec![])
        }
        async fn list_flat_tree(&self, _d: &str, _r: &str, _t: Option<u8>) -> Result<Vec<VfsFile>> {
            Ok(vec![])
        }
        async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
            unreachable!()
        }
        async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
            Ok(format!("dir:{n}"))
        }
        async fn move_files(&self, d: &str, ids: &[String]) -> Result<()> {
            self.moves
                .lock()
                .unwrap()
                .push((d.to_owned(), ids.to_vec()));
            Ok(())
        }
        async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
            self.renames.lock().unwrap().extend(r.clone());
            Ok(())
        }
        async fn delete_files(&self, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
            unreachable!()
        }
        async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
            Ok(vec![])
        }
        async fn space_info(&self) -> Result<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    #[tokio::test]
    async fn previews_episode_plans_reorganizes_with_correction_memory_and_manages_pipelines() {
        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_move_throttle(Duration::ZERO);

        let plans = engine
            .preview_episode_plan(
                "plan-sev-s02",
                "Severance",
                95396,
                "tv",
                &[
                    (
                        "/downloads/Severance.S02E01.2160p.mkv".into(),
                        3_000_000_000,
                    ),
                    (
                        "/downloads/Severance.S02E02.2160p.mkv".into(),
                        3_200_000_000,
                    ),
                ],
            )
            .await
            .unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].library_episode, 1);
        assert!(plans[0].target_path.contains("/Season 2/"));

        let patched = db
            .store()
            .patch_episode_plan(
                "plan-sev-s02",
                "/downloads/Severance.S02E02.2160p.mkv",
                false,
                2,
                3,
                "remap ep",
            )
            .await
            .unwrap();
        assert_eq!(patched, 1);

        let rec_id = db
            .store()
            .insert_organizer_record(&OrganizerRecordRow {
                id: 0,
                pipeline_job_id: 0,
                task_index: 0,
                task_name: "default".into(),
                media_type: "movie".into(),
                status: "success".into(),
                original_name: "Wrong.Name.2020.1080p.mkv".into(),
                original_path: "/Inbox/Wrong.Name.2020.1080p.mkv".into(),
                current_path: "/Media/Movies/Wrong Name (2020)/Wrong Name (2020).mkv".into(),
                remote_file_id: "fid-99".into(),
                pick_code: "pc99".into(),
                sha1: "SHA".into(),
                file_size: 1234,
                target_name: "Wrong Name (2020).mkv".into(),
                target_path: "/Media/Movies/Wrong Name (2020)/Wrong Name (2020).mkv".into(),
                tmdb_id: 111,
                tmdb_title: "Wrong Name".into(),
                tmdb_year: 2020,
                season: 0,
                episode: 0,
                quality: "1080p".into(),
                source: String::new(),
                video_codec: String::new(),
                message: String::new(),
                manual_override: false,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let driver = Arc::new(MockOrgDriver {
            moves: Mutex::new(vec![]),
            renames: Mutex::new(HashMap::new()),
        });
        let res = engine
            .reorganize_record(driver.clone(), rec_id, 27205, "Inception", None, None)
            .await
            .unwrap();
        assert_eq!(res.status, "success");
        assert!(res.old_path.contains("Wrong Name"));
        assert!(res.new_path.contains("Inception"));
        assert_eq!(driver.moves.lock().unwrap().len(), 1);
        assert!(driver.renames.lock().unwrap().contains_key("fid-99"));

        let meta = db
            .store()
            .get_organizer_record_meta(rec_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(meta.identity_confidence, CONFIDENCE_LOCKED);

        let corr = db
            .store()
            .find_organizer_correction("wrong name", 2020, "movie")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(corr.corrected_tmdb_id, 27205);

        let job_id = engine
            .create_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "corr-1".into(),
                identity_mode: "tmdb".into(),
                origin: "share".into(),
                subscription_id: 0,
                media_request_id: 0,
                media_type: "movie".into(),
                tmdb_id: 27205,
                canonical_title: "Inception".into(),
                original_title: "Inception".into(),
                media_year: 2010,
                season_number: None,
                start_episode_number: 0,
                total_episode_count: 1,
                organizer_task_index: 0,
                strm_task_indexes_json: "[0]".into(),
                auto_organize: true,
                auto_generate_strm: true,
                overwrite_existing: false,
                snapshot_id: 0,
                stage: "ingest".into(),
                status: "failed".into(),
                error_code: "E1".into(),
                error_message: "timeout".into(),
                attempts: 1,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        engine.retry_pipeline_job(job_id).await.unwrap();
        let retried = db
            .store()
            .get_media_pipeline_job(job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried.attempts, 2);
        assert_eq!(retried.status, "queued");

        engine.release_pipeline_job(job_id).await.unwrap();
        let released = db
            .store()
            .get_media_pipeline_job(job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(released.stage, "released");
    }

    #[tokio::test]
    async fn organize_directory_counts_move_failure_and_marks_db_record_failed() {
        struct FailingMoveDriver {
            files: Vec<VfsFile>,
            renames: Mutex<HashMap<String, String>>,
        }

        #[async_trait]
        impl StorageDriver for FailingMoveDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "fail115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: format!("dir:{path}"),
                    name: "dir".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:{n}"))
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Err(HexError::upstream("move denied by 115"))
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                self.renames.lock().unwrap().extend(r.clone());
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_move_throttle(Duration::ZERO);
        let driver = Arc::new(FailingMoveDriver {
            files: vec![VfsFile {
                id: "fid-fail-1".into(),
                parent_id: "dir:/Inbox".into(),
                name: "Inception.2010.2160p.WEB-DL.mkv".into(),
                path: "/Inbox/Inception.2010.2160p.WEB-DL.mkv".into(),
                size: 5_000_000_000,
                is_dir: false,
                pick_code: "pc_fail".into(),
                ..Default::default()
            }],
            renames: Mutex::new(HashMap::new()),
        });

        let report = engine
            .organize_directory(driver.clone(), "fail-check", "/Inbox", false)
            .await
            .unwrap();
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed, 1);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("move denied by 115"))
        );
        assert!(driver.renames.lock().unwrap().contains_key("fid-fail-1"));

        let records = db.store().list_organizer_records(10).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "failed");
        assert!(records[0].message.contains("move denied by 115"));
        assert_eq!(
            records[0].current_path,
            "/Inbox/Inception.2010.2160p.WEB-DL.mkv"
        );
    }

    #[tokio::test]
    async fn organize_directory_path_keyed_driver_renames_updates_id_and_moves_cleanly() {
        struct PathKeyedMockDriver {
            files: Mutex<HashSet<String>>,
            dirs: Mutex<HashSet<String>>,
        }

        #[async_trait]
        impl StorageDriver for PathKeyedMockDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::Local
            }
            fn account_name(&self) -> &str {
                "local-mock"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                if norm == "/" || self.dirs.lock().unwrap().contains(&norm) {
                    Ok(VfsFile {
                        id: norm.clone(),
                        name: Path::new(&norm)
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "/".into()),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(norm))
                }
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self
                    .files
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|p| VfsFile {
                        id: p.clone(),
                        name: Path::new(p)
                            .file_name()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                        path: p.clone(),
                        size: 1024,
                        ..Default::default()
                    })
                    .collect())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                let p = normalize_cloud_path(&format!("{parent_id}/{name}"));
                self.dirs.lock().unwrap().insert(p.clone());
                Ok(p)
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                let mut set = self.files.lock().unwrap();
                for (old_id, new_name) in renames {
                    if !set.remove(old_id) {
                        return Err(HexError::NotFound(old_id.clone()));
                    }
                    let parent = Path::new(old_id)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "/".into());
                    set.insert(normalize_cloud_path(&format!("{parent}/{new_name}")));
                }
                Ok(())
            }
            async fn move_files(&self, dst_dir_id: &str, ids: &[String]) -> Result<()> {
                let mut set = self.files.lock().unwrap();
                for id in ids {
                    if !set.remove(id) {
                        return Err(HexError::NotFound(id.clone()));
                    }
                    let fname = Path::new(id)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    set.insert(normalize_cloud_path(&format!("{dst_dir_id}/{fname}")));
                }
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        );
        let driver = Arc::new(PathKeyedMockDriver {
            files: Mutex::new(HashSet::from([
                "/Inbox/Inception.2010.2160p.mkv".to_owned(),
                // Non-video & sample must be ignored on non-115 drivers!
                "/Inbox/Inception.2010.srt".to_owned(),
                "/Inbox/Inception.2010.Sample.mkv".to_owned(),
            ])),
            dirs: Mutex::new(HashSet::from(["/Inbox".to_owned()])),
        });

        let report = engine
            .organize_directory(driver.clone(), "local-test", "/Inbox", false)
            .await
            .unwrap();
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.skipped, 2);
        assert_eq!(report.failed, 0);
        let records = db.store().list_organizer_records(10).await.unwrap();
        assert_eq!(records[0].status, "success");
        assert!(
            driver
                .files
                .lock()
                .unwrap()
                .contains("/Media/Movies/Inception (2010)/Inception (2010).mkv")
        );
        // Subtitle and sample left untouched!
        assert!(
            driver
                .files
                .lock()
                .unwrap()
                .contains("/Inbox/Inception.2010.srt")
        );
    }

    #[tokio::test]
    async fn organize_directory_handles_sha1_dedupe_overwrite_and_avoids_redundant_probes() {
        struct ConflictAndProbeDriver {
            dir_probes: AtomicUsize,
            mkdir_calls: AtomicUsize,
            list_calls: AtomicUsize,
            renames: Mutex<HashMap<String, String>>,
            moves: Mutex<Vec<(String, Vec<String>)>>,
            deletes: Mutex<Vec<String>>,
            existing_target_dir: String,
            existing_target_files: Vec<VfsFile>,
            source_files: Vec<VfsFile>,
        }

        #[async_trait]
        impl StorageDriver for ConflictAndProbeDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "probe115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.dir_probes.fetch_add(1, Ordering::SeqCst);
                let norm = normalize_cloud_path(path);
                if norm == "/Inbox" || norm == self.existing_target_dir {
                    Ok(VfsFile {
                        id: format!("dir:{norm}"),
                        name: norm.clone(),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(norm))
                }
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                if dir_id == format!("dir:{}", self.existing_target_dir) {
                    Ok(self.existing_target_files.clone())
                } else {
                    Ok(vec![])
                }
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.source_files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                self.mkdir_calls.fetch_add(1, Ordering::SeqCst);
                Ok(format!("dir:new:{n}"))
            }
            async fn move_files(&self, dst: &str, ids: &[String]) -> Result<()> {
                self.moves
                    .lock()
                    .unwrap()
                    .push((dst.to_owned(), ids.to_vec()));
                Ok(())
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                self.renames.lock().unwrap().extend(r.clone());
                Ok(())
            }
            async fn delete_files(&self, ids: &[String]) -> Result<()> {
                self.deletes.lock().unwrap().extend(ids.iter().cloned());
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_move_throttle(Duration::ZERO);
        let driver = Arc::new(ConflictAndProbeDriver {
            dir_probes: AtomicUsize::new(0),
            mkdir_calls: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            renames: Mutex::new(HashMap::new()),
            moves: Mutex::new(Vec::new()),
            deletes: Mutex::new(Vec::new()),
            existing_target_dir: "/Media/Movies/Inception (2010)".into(),
            existing_target_files: vec![VfsFile {
                id: "fid-existing".into(),
                parent_id: "dir:/Media/Movies/Inception (2010)".into(),
                name: "Inception (2010).mkv".into(),
                path: "/Media/Movies/Inception (2010)/Inception (2010).mkv".into(),
                size: 4_000_000_000,
                sha1: "AAA111".into(),
                ..Default::default()
            }],
            source_files: vec![
                // Different SHA1 -> blocked without overwrite_existing
                VfsFile {
                    id: "fid-dup".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "Inception.2010.2160p.mkv".into(),
                    path: "/Inbox/Inception.2010.2160p.mkv".into(),
                    size: 5_000_000_000,
                    sha1: "BBB222".into(),
                    ..Default::default()
                },
                VfsFile {
                    id: "fid-fresh".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "Dune.2021.2160p.mkv".into(),
                    path: "/Inbox/Dune.2021.2160p.mkv".into(),
                    size: 6_000_000_000,
                    sha1: "CCC333".into(),
                    ..Default::default()
                },
            ],
        });

        let report = engine
            .organize_directory(driver.clone(), "wave5-check", "/Inbox", false)
            .await
            .unwrap();
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed, 1);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("remote target already exists"))
        );
        assert!(!driver.renames.lock().unwrap().contains_key("fid-dup"));
        assert!(driver.renames.lock().unwrap().contains_key("fid-fresh"));
        assert_eq!(driver.list_calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.mkdir_calls.load(Ordering::SeqCst), 3);

        // Now test SHA1 dedupe: identical SHA1 deletes duplicate source!
        engine.invalidate_inbox_cache("probe115", "/Inbox");
        let dedupe_driver = Arc::new(ConflictAndProbeDriver {
            dir_probes: AtomicUsize::new(0),
            mkdir_calls: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            renames: Mutex::new(HashMap::new()),
            moves: Mutex::new(Vec::new()),
            deletes: Mutex::new(Vec::new()),
            existing_target_dir: "/Media/Movies/Inception (2010)".into(),
            existing_target_files: vec![VfsFile {
                id: "fid-existing".into(),
                name: "Inception (2010).mkv".into(),
                size: 4_000_000_000,
                sha1: "SAMEHASH".into(),
                ..Default::default()
            }],
            source_files: vec![VfsFile {
                id: "fid-same-src".into(),
                parent_id: "dir:/Inbox".into(),
                name: "Inception.2010.2160p.mkv".into(),
                path: "/Inbox/Inception.2010.2160p.mkv".into(),
                size: 4_000_000_000,
                sha1: "samehash".into(),
                ..Default::default()
            }],
        });
        let dedupe_rep = engine
            .organize_with_options(
                dedupe_driver.clone(),
                "sha1-dedupe",
                "/Inbox",
                false,
                OrganizeRunOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(dedupe_rep.deduped, 1);
        assert_eq!(dedupe_rep.skipped, 1);
        assert_eq!(
            dedupe_driver.deletes.lock().unwrap().as_slice(),
            &["fid-same-src"]
        );

        // Now test overwrite_existing (洗版覆盖): deletes old target and moves new file in!
        engine.invalidate_inbox_cache("probe115", "/Inbox");
        let overwrite_driver = Arc::new(ConflictAndProbeDriver {
            dir_probes: AtomicUsize::new(0),
            mkdir_calls: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            renames: Mutex::new(HashMap::new()),
            moves: Mutex::new(Vec::new()),
            deletes: Mutex::new(Vec::new()),
            existing_target_dir: "/Media/Movies/Inception (2010)".into(),
            existing_target_files: vec![VfsFile {
                id: "fid-old-1080p".into(),
                name: "Inception (2010).mkv".into(),
                size: 4_000_000_000,
                sha1: "OLDHASH".into(),
                ..Default::default()
            }],
            source_files: vec![VfsFile {
                id: "fid-new-4k".into(),
                parent_id: "dir:/Inbox".into(),
                name: "Inception.2010.2160p.REMUX.mkv".into(),
                path: "/Inbox/Inception.2010.2160p.REMUX.mkv".into(),
                size: 50_000_000_000,
                sha1: "NEWHASH".into(),
                ..Default::default()
            }],
        });
        let overwrite_rep = engine
            .organize_with_options(
                overwrite_driver.clone(),
                "overwrite-upgrade",
                "/Inbox",
                false,
                OrganizeRunOptions {
                    overwrite_existing: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(overwrite_rep.succeeded, 1);
        assert_eq!(overwrite_rep.failed, 0);
        assert_eq!(
            overwrite_driver.deletes.lock().unwrap().as_slice(),
            &["fid-old-1080p"]
        );
        assert_eq!(overwrite_driver.moves.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn organize_with_options_supports_move_root_needs_review_and_douban_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Spawn combined mock TMDB + Douban HTTP server
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");

                    let body = if path.starts_with("/douban/search") {
                        serde_json::json!({
                            "subjects": {
                                "items": [{
                                    "target_type": "movie",
                                    "target": {
                                        "id": "999001",
                                        "title": "盗梦秘境",
                                        "original_title": "Inception",
                                        "year": "2010"
                                    }
                                }]
                            }
                        })
                        .to_string()
                    } else if path.starts_with("/3/search/movie") && path.contains("Inception") {
                        serde_json::json!({
                            "results": [{
                                "id": 27205,
                                "title": "盗梦空间",
                                "original_title": "Inception",
                                "release_date": "2010-07-16",
                                "popularity": 80.0,
                                "vote_average": 8.4
                            }]
                        })
                        .to_string()
                    } else if path.starts_with("/3/search/movie") && path.contains("ShortSample") {
                        serde_json::json!({
                            "results": [{
                                "id": 30001,
                                "title": "ShortSample",
                                "original_title": "ShortSample",
                                "release_date": "2023-01-01",
                                "popularity": 50.0,
                                "vote_average": 7.0
                            }]
                        })
                        .to_string()
                    } else if path.starts_with("/3/movie/27205") {
                        serde_json::json!({
                            "id": 27205,
                            "title": "盗梦空间",
                            "original_title": "Inception",
                            "release_date": "2010-07-16",
                            "runtime": 148,
                            "original_language": "en",
                            "genres": [{"id": 878}]
                        })
                        .to_string()
                    } else if path.starts_with("/3/movie/30001") {
                        serde_json::json!({
                            "id": 30001,
                            "title": "ShortSample",
                            "original_title": "ShortSample",
                            "release_date": "2023-01-01",
                            "runtime": 130,
                            "original_language": "en"
                        })
                        .to_string()
                    } else {
                        r#"{"results":[]}"#.to_owned()
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        struct MoveRootDriver {
            files: Vec<VfsFile>,
            renames: Mutex<HashMap<String, String>>,
            moves: Mutex<Vec<(String, Vec<String>)>>,
        }

        #[async_trait]
        impl StorageDriver for MoveRootDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "moveroot115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                if norm == "/Inbox" || norm == "/Inbox/盗梦秘境.2010" || norm == "/Media/Movies"
                {
                    Ok(VfsFile {
                        id: format!("dir:{norm}"),
                        name: Path::new(&norm)
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "/".into()),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(norm))
                }
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:new:{n}"))
            }
            async fn move_files(&self, dst: &str, ids: &[String]) -> Result<()> {
                self.moves
                    .lock()
                    .unwrap()
                    .push((dst.to_owned(), ids.to_vec()));
                Ok(())
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                self.renames.lock().unwrap().extend(r.clone());
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let tmdb = Arc::new(
            TmdbClient::new("test-key", "zh-CN").with_base_urls(vec![format!("http://{addr}/3")]),
        );
        let douban = Arc::new(DoubanClient::new().with_base_url(format!("http://{addr}/douban")));
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_tmdb_client(tmdb)
        .with_douban_client(douban)
        .with_move_throttle(Duration::ZERO);

        let drv = Arc::new(MoveRootDriver {
            files: vec![
                // Douban fallback -> matches Inception (27205), single-work folder MoveRoot!
                VfsFile {
                    id: "fid-db-1".into(),
                    parent_id: "dir:/Inbox/盗梦秘境.2010".into(),
                    name: "盗梦秘境.2010.2160p.mkv".into(),
                    path: "/Inbox/盗梦秘境.2010/盗梦秘境.2010.2160p.mkv".into(),
                    size: 12_000_000_000,
                    ..Default::default()
                },
                // 130-min movie with only 50MB file -> triggers needs_review!
                VfsFile {
                    id: "fid-tiny".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "ShortSample.2023.1080p.mkv".into(),
                    path: "/Inbox/ShortSample.2023.1080p.mkv".into(),
                    size: 50 * 1024 * 1024,
                    ..Default::default()
                },
            ],
            renames: Mutex::new(HashMap::new()),
            moves: Mutex::new(Vec::new()),
        });

        let rep = engine
            .organize_with_options(
                drv.clone(),
                "douban-moveroot-review",
                "/Inbox",
                false,
                OrganizeRunOptions {
                    enable_move_root: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(rep.succeeded, 1);
        assert_eq!(rep.moved_roots, 1);
        assert_eq!(rep.needs_review, 1);
        assert_eq!(rep.failed, 0);

        // Verify whole directory was moved to /Media/Movies
        {
            let moves = drv.moves.lock().unwrap();
            assert_eq!(moves.len(), 1);
            assert_eq!(moves[0].0, "dir:/Media/Movies");
            assert_eq!(moves[0].1, vec!["dir:/Inbox/盗梦秘境.2010"]);
        }

        // Verify DB statuses & metas
        let recs = db.store().list_organizer_records(10).await.unwrap();
        assert_eq!(recs.len(), 2);
        let review_rec = recs
            .iter()
            .find(|r| r.remote_file_id == "fid-tiny")
            .unwrap();
        assert_eq!(review_rec.status, "needs_review");
        let review_meta = db
            .store()
            .get_organizer_record_meta(review_rec.id)
            .await
            .unwrap()
            .unwrap();
        assert!(review_meta.review_reason.contains("130 分钟"));

        let ok_rec = recs
            .iter()
            .find(|r| r.remote_file_id == "fid-db-1")
            .unwrap();
        assert_eq!(ok_rec.status, "success");
        assert_eq!(ok_rec.tmdb_id, 27205);
        let ok_meta = db
            .store()
            .get_organizer_record_meta(ok_rec.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ok_meta.identity_confidence, CONFIDENCE_DOUBAN_FALLBACK);

        server_handle.abort();
    }

    #[tokio::test]
    async fn organize_with_options_applies_3coord_episode_plan_and_inbox_cache() {
        struct CountingDriver {
            tree_scans: AtomicUsize,
            files: Vec<VfsFile>,
            renames: Mutex<HashMap<String, String>>,
        }

        #[async_trait]
        impl StorageDriver for CountingDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "cache115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: format!("dir:{path}"),
                    name: "dir".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.tree_scans.fetch_add(1, Ordering::SeqCst);
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:{n}"))
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                self.renames.lock().unwrap().extend(r.clone());
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_move_throttle(Duration::ZERO);

        // Persist a 3-coord episode plan remapping S01E01 -> S02E05 and deselecting S01E02
        let _ = engine
            .preview_episode_plan(
                "plan-remap",
                "Severance",
                95396,
                "tv",
                &[
                    ("/Inbox/Severance.S01E01.mkv".into(), 2_000_000_000),
                    ("/Inbox/Severance.S01E02.mkv".into(), 2_000_000_000),
                ],
            )
            .await
            .unwrap();
        db.store()
            .patch_episode_plan(
                "plan-remap",
                "/Inbox/Severance.S01E01.mkv",
                true,
                2,
                5,
                "remap",
            )
            .await
            .unwrap();
        db.store()
            .patch_episode_plan(
                "plan-remap",
                "/Inbox/Severance.S01E02.mkv",
                false,
                1,
                2,
                "skip",
            )
            .await
            .unwrap();

        let drv = Arc::new(CountingDriver {
            tree_scans: AtomicUsize::new(0),
            files: vec![
                VfsFile {
                    id: "f1".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "Severance.S01E01.mkv".into(),
                    path: "/Inbox/Severance.S01E01.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
                VfsFile {
                    id: "f2".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "Severance.S01E02.mkv".into(),
                    path: "/Inbox/Severance.S01E02.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
            ],
            renames: Mutex::new(HashMap::new()),
        });

        let opts = OrganizeRunOptions {
            plan_key: Some("plan-remap".into()),
            ..Default::default()
        };
        // First dry-run scans inbox and populates 90s cache
        let dry = engine
            .organize_with_options(drv.clone(), "plan-run", "/Inbox", true, opts.clone())
            .await
            .unwrap();
        assert_eq!(dry.planned, 1);
        assert_eq!(dry.skipped, 1);
        assert_eq!(dry.items[0].parsed.season, Some(2));
        assert_eq!(dry.items[0].parsed.episode, Some(5));
        assert!(
            dry.items[0]
                .target_path
                .contains("/Season 2/Severance S02E05.mkv")
        );
        assert_eq!(drv.tree_scans.load(Ordering::SeqCst), 1);

        // Second run within 90s hits inbox cache (0 extra tree scans!)
        let exec = engine
            .organize_with_options(drv.clone(), "plan-run", "/Inbox", false, opts)
            .await
            .unwrap();
        assert_eq!(exec.succeeded, 1);
        assert_eq!(drv.tree_scans.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn locked_plan_only_run_without_snapshot_blocks_bare_basename_hijack() {
        struct PlanOnlyDriver {
            files: Vec<VfsFile>,
        }

        #[async_trait]
        impl StorageDriver for PlanOnlyDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "planonly115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: format!("dir:{path}"),
                    name: "dir".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:{n}"))
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_move_throttle(Duration::ZERO);

        let _ = engine
            .preview_episode_plan(
                "plan-strict-scope",
                "Severance",
                95396,
                "tv",
                &[("ShowA/Season 1/S01E01.mkv".into(), 2_000_000_000)],
            )
            .await
            .unwrap();

        let drv = Arc::new(PlanOnlyDriver {
            files: vec![
                VfsFile {
                    id: "f-right".into(),
                    parent_id: "dir:/Inbox/ShowA/Season 1".into(),
                    name: "S01E01.mkv".into(),
                    path: "/Inbox/ShowA/Season 1/S01E01.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
                VfsFile {
                    id: "f-unrelated".into(),
                    parent_id: "dir:/Inbox/OtherShow".into(),
                    name: "S01E01.mkv".into(),
                    path: "/Inbox/OtherShow/S01E01.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
            ],
        });

        let opts = OrganizeRunOptions {
            plan_key: Some("plan-strict-scope".into()),
            hint: Some(crate::media_context::MediaHint {
                snapshot_id: 0,
                context: crate::media_context::LockedMediaContext::locked("tv", 95396, "Severance")
                    .with_season(1),
                ..Default::default()
            }),
            ..Default::default()
        };
        let dry = engine
            .organize_with_options(drv, "plan-strict-run", "/Inbox", true, opts)
            .await
            .unwrap();
        assert_eq!(dry.planned, 1);
        assert_eq!(dry.items[0].file.id, "f-right");
    }

    #[tokio::test]
    async fn organize_with_options_honors_cancel_selective_source_filter_and_upserts_remote_file_cache()
     {
        struct RecordingDriver {
            files: Vec<VfsFile>,
            moves: Mutex<Vec<(String, Vec<String>)>>,
            renames: Mutex<HashMap<String, String>>,
            cancel_after_first_rename: Option<Arc<AtomicBool>>,
        }

        #[async_trait]
        impl StorageDriver for RecordingDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115-test"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: format!("dir:{path}"),
                    name: Path::new(path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("/")
                        .to_owned(),
                    path: normalize_cloud_path(path),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:{n}"))
            }
            async fn move_files(&self, d: &str, ids: &[String]) -> Result<()> {
                self.moves
                    .lock()
                    .unwrap()
                    .push((d.to_owned(), ids.to_vec()));
                Ok(())
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                self.renames.lock().unwrap().extend(r.clone());
                if let Some(ref flag) = self.cancel_after_first_rename {
                    flag.store(true, Ordering::Release);
                }
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let engine =
            OrganizerEngine::new(store.clone(), EventBus::new(16), OrganizerConfig::default())
                .with_move_throttle(Duration::ZERO);

        // Pre-seed stale remote_file_cache row at old inbox path
        store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "115-test".into(),
                parent_path: "/Inbox".into(),
                path: "/Inbox/Inception.2010.2160p.mkv".into(),
                file_id: "fid-sel-1".into(),
                parent_id: "dir:/Inbox".into(),
                name: "Inception.2010.2160p.mkv".into(),
                is_dir: false,
                size: 4_000_000_000,
                pick_code: "pc_sel_1".into(),
                sha1: "SHA_SEL_1".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let files = vec![
            VfsFile {
                id: "fid-sel-1".into(),
                parent_id: "dir:/Inbox".into(),
                name: "Inception.2010.2160p.mkv".into(),
                path: "/Inbox/Inception.2010.2160p.mkv".into(),
                size: 4_000_000_000,
                pick_code: "pc_sel_1".into(),
                sha1: "SHA_SEL_1".into(),
                ..Default::default()
            },
            VfsFile {
                id: "fid-sibling-2".into(),
                parent_id: "dir:/Inbox".into(),
                name: "Interstellar.2014.2160p.mkv".into(),
                path: "/Inbox/Interstellar.2014.2160p.mkv".into(),
                size: 5_000_000_000,
                pick_code: "pc_sib_2".into(),
                sha1: "SHA_SIB_2".into(),
                ..Default::default()
            },
            VfsFile {
                id: "fid-dir-ep1".into(),
                parent_id: "dir:/Inbox/ShowA".into(),
                name: "Severance.S01E01.2160p.mkv".into(),
                path: "/Inbox/ShowA/Severance.S01E01.2160p.mkv".into(),
                size: 3_000_000_000,
                pick_code: "pc_ep_1".into(),
                sha1: "SHA_EP_1".into(),
                ..Default::default()
            },
            VfsFile {
                id: "fid-otherdir-ep1".into(),
                parent_id: "dir:/Inbox/ShowA_Other".into(),
                name: "Dune.2021.2160p.mkv".into(),
                path: "/Inbox/ShowA_Other/Dune.2021.2160p.mkv".into(),
                size: 3_500_000_000,
                pick_code: "pc_other_1".into(),
                sha1: "SHA_OTH_1".into(),
                ..Default::default()
            },
        ];

        // 1. Selective filter: select single file + directory `/Inbox/ShowA`;
        //    unselected sibling `Interstellar` and prefix-trap `/Inbox/ShowA_Other` MUST NOT be touched!
        let drv = Arc::new(RecordingDriver {
            files: files.clone(),
            moves: Mutex::new(vec![]),
            renames: Mutex::new(HashMap::new()),
            cancel_after_first_rename: None,
        });
        let selective_opts = OrganizeRunOptions {
            only_source_paths: Some(HashSet::from([
                "/Inbox/Inception.2010.2160p.mkv".to_owned(),
                "/Inbox/ShowA".to_owned(),
            ])),
            enable_move_root: true,
            ..Default::default()
        };
        let rep = engine
            .organize_with_options(drv.clone(), "selective", "/Inbox", false, selective_opts)
            .await
            .unwrap();
        assert!(!rep.cancelled);
        assert_eq!(rep.planned, 2);
        assert_eq!(rep.succeeded, 2);
        let moved_ids: HashSet<String> = drv
            .moves
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, ids)| ids.iter().cloned())
            .collect();
        assert!(moved_ids.contains("fid-sel-1"));
        assert!(moved_ids.contains("fid-dir-ep1"));
        assert!(!moved_ids.contains("fid-sibling-2"));
        assert!(!moved_ids.contains("fid-otherdir-ep1"));

        // Verify `remote_file_cache` deleted stale old inbox path and upserted new organized target path!
        assert!(
            store
                .get_remote_file_by_path("115-test", "/Inbox/Inception.2010.2160p.mkv")
                .await
                .unwrap()
                .is_none()
        );
        let new_target = rep
            .items
            .iter()
            .find(|i| i.file.id == "fid-sel-1")
            .unwrap()
            .target_path
            .clone();
        let cached = store
            .get_remote_file_by_path("115-test", &new_target)
            .await
            .unwrap()
            .expect("cloud organize must upsert remote_file_cache");
        assert_eq!(cached.file_id, "fid-sel-1");
        assert_eq!(cached.pick_code, "pc_sel_1");
        assert_eq!(
            store
                .resolve_remote_file_id_by_path("115-test", &new_target)
                .await
                .unwrap()
                .as_deref(),
            Some("fid-sel-1")
        );

        // 2. Cooperative cancellation token: mid-run cancel stops move phase & marks cancelled=true
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let drv_cancel = Arc::new(RecordingDriver {
            files: files.clone(),
            moves: Mutex::new(vec![]),
            renames: Mutex::new(HashMap::new()),
            cancel_after_first_rename: Some(cancel_flag.clone()),
        });
        let cancel_opts = OrganizeRunOptions {
            cancel: Some(cancel_flag.clone()),
            only_source_ids: Some(HashSet::from(["fid-sibling-2".to_owned()])),
            ..Default::default()
        };
        let rep_c = engine
            .organize_with_options(
                drv_cancel.clone(),
                "cancel-mid",
                "/Inbox",
                false,
                cancel_opts,
            )
            .await
            .unwrap();
        assert!(rep_c.cancelled);
        assert_eq!(rep_c.succeeded, 0);
        assert!(drv_cancel.moves.lock().unwrap().is_empty());

        // Pre-cancelled token exits immediately before scanning
        let rep_pre = engine
            .organize_with_options(
                drv_cancel.clone(),
                "cancel-pre",
                "/Inbox",
                false,
                OrganizeRunOptions {
                    cancel: Some(cancel_flag),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(rep_pre.cancelled);
        assert_eq!(rep_pre.scanned, 0);
    }

    #[tokio::test]
    async fn shared_inbox_cache_reuses_scans_across_engines_and_supports_targeted_subtree_fast_scan()
     {
        struct SubtreeCountingDriver {
            list_dir_calls: AtomicUsize,
            tree_scan_dirs: Mutex<Vec<String>>,
            direct_children: Vec<VfsFile>,
            trees_by_dir_id: HashMap<String, Vec<VfsFile>>,
        }

        #[async_trait]
        impl StorageDriver for SubtreeCountingDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "shared115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                Ok(VfsFile {
                    id: format!("dir:{norm}"),
                    name: Path::new(&norm)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("/")
                        .to_owned(),
                    path: norm,
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.list_dir_calls.fetch_add(1, Ordering::SeqCst);
                if dir_id == "dir:/Inbox" {
                    Ok(self.direct_children.clone())
                } else {
                    Ok(vec![])
                }
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                _root: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.tree_scan_dirs.lock().unwrap().push(dir_id.to_owned());
                Ok(self
                    .trees_by_dir_id
                    .get(dir_id)
                    .cloned()
                    .unwrap_or_default())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:new:{n}"))
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let shared_cache = new_shared_inbox_cache();

        let drv = Arc::new(SubtreeCountingDriver {
            list_dir_calls: AtomicUsize::new(0),
            tree_scan_dirs: Mutex::new(Vec::new()),
            direct_children: vec![
                VfsFile {
                    id: "f_ep1".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "Severance.S01E01.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
                VfsFile {
                    id: "f_ep2".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "Severance.S01E02.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
                VfsFile {
                    id: "cid_showpack".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "ShowPack".into(),
                    is_dir: true,
                    ..Default::default()
                },
            ],
            trees_by_dir_id: HashMap::from([
                (
                    "cid_showpack".into(),
                    vec![VfsFile {
                        id: "f_pack1".into(),
                        parent_id: "cid_showpack".into(),
                        name: "Dune.2021.2160p.mkv".into(),
                        path: "/Inbox/ShowPack/Dune.2021.2160p.mkv".into(),
                        size: 5_000_000_000,
                        ..Default::default()
                    }],
                ),
                (
                    "dir:/Inbox".into(),
                    vec![
                        VfsFile {
                            id: "f_ep1".into(),
                            parent_id: "dir:/Inbox".into(),
                            name: "Severance.S01E01.mkv".into(),
                            path: "/Inbox/Severance.S01E01.mkv".into(),
                            size: 2_000_000_000,
                            ..Default::default()
                        },
                        VfsFile {
                            id: "f_ep2".into(),
                            parent_id: "dir:/Inbox".into(),
                            name: "Severance.S01E02.mkv".into(),
                            path: "/Inbox/Severance.S01E02.mkv".into(),
                            size: 2_000_000_000,
                            ..Default::default()
                        },
                        VfsFile {
                            id: "f_pack1".into(),
                            parent_id: "cid_showpack".into(),
                            name: "Dune.2021.2160p.mkv".into(),
                            path: "/Inbox/ShowPack/Dune.2021.2160p.mkv".into(),
                            size: 5_000_000_000,
                            ..Default::default()
                        },
                    ],
                ),
            ]),
        });

        // 1. Cold cache + single-file snapshot -> targeted_list (1 list_dir, 0 list_flat_tree!)
        let snap_file = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                share_code: "sc_file".into(),
                save_path: "/Inbox".into(),
                task_index: 0,
                top_level_json: r#"["Severance.S01E01.mkv"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let engine1 =
            OrganizerEngine::new(store.clone(), EventBus::new(16), OrganizerConfig::default())
                .with_shared_inbox_cache(shared_cache.clone())
                .with_move_throttle(Duration::ZERO);

        let rep1 = engine1
            .organize_with_options(
                drv.clone(),
                "snap-file",
                "/Inbox",
                true,
                OrganizeRunOptions {
                    hint: Some(MediaHint {
                        snapshot_id: snap_file,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep1.planned, 1);
        assert_eq!(drv.list_dir_calls.load(Ordering::SeqCst), 1);
        assert!(drv.tree_scan_dirs.lock().unwrap().is_empty());

        // 2. Cold cache + single-subdir snapshot -> targeted_subtree ONLY on `cid_showpack`!
        let snap_dir = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                share_code: "sc_dir".into(),
                save_path: "/Inbox".into(),
                task_index: 0,
                top_level_json: r#"["ShowPack"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let rep2 = engine1
            .organize_with_options(
                drv.clone(),
                "snap-dir",
                "/Inbox",
                true,
                OrganizeRunOptions {
                    hint: Some(MediaHint {
                        snapshot_id: snap_dir,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep2.planned, 1);
        assert_eq!(
            drv.tree_scan_dirs.lock().unwrap().as_slice(),
            &["cid_showpack"]
        );

        // 3. Full unhinted run on engine1 populates shared cache; engine2 sharing the same
        //    Arc<InboxScanCache> reuses it for BOTH unhinted and snapshot-hinted runs (0 extra RPCs!)
        let full_rep = engine1
            .organize_directory(drv.clone(), "full-prime", "/Inbox", true)
            .await
            .unwrap();
        assert_eq!(full_rep.planned, 3);
        let list_before = drv.list_dir_calls.load(Ordering::SeqCst);
        let scans_before = drv.tree_scan_dirs.lock().unwrap().len();

        let engine2 =
            OrganizerEngine::new(store.clone(), EventBus::new(16), OrganizerConfig::default())
                .with_shared_inbox_cache(shared_cache.clone())
                .with_move_throttle(Duration::ZERO);

        let snap_ep2 = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                share_code: "sc_ep2".into(),
                save_path: "/Inbox".into(),
                task_index: 0,
                top_level_json: r#"["Severance.S01E02.mkv"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let cached_rep = engine2
            .organize_with_options(
                drv.clone(),
                "engine2-cached",
                "/Inbox",
                true,
                OrganizeRunOptions {
                    hint: Some(MediaHint {
                        snapshot_id: snap_ep2,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(cached_rep.planned, 1);
        assert_eq!(cached_rep.items[0].file.id, "f_ep2");
        assert_eq!(drv.list_dir_calls.load(Ordering::SeqCst), list_before);
        assert_eq!(drv.tree_scan_dirs.lock().unwrap().len(), scans_before);
    }

    #[tokio::test]
    async fn cloud_organize_dedupes_existing_share_transfer_original_names_and_records_new_ones() {
        struct ShareDedupeDriver {
            files: Vec<VfsFile>,
            deletes: Mutex<Vec<String>>,
            moves: Mutex<Vec<(String, Vec<String>)>>,
            renames: Mutex<HashMap<String, String>>,
        }

        #[async_trait]
        impl StorageDriver for ShareDedupeDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "share115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                Ok(VfsFile {
                    id: format!("dir:{norm}"),
                    name: Path::new(&norm)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("/")
                        .to_owned(),
                    path: norm,
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:new:{n}"))
            }
            async fn move_files(&self, dst: &str, ids: &[String]) -> Result<()> {
                self.moves
                    .lock()
                    .unwrap()
                    .push((dst.to_owned(), ids.to_vec()));
                Ok(())
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                self.renames.lock().unwrap().extend(r.clone());
                Ok(())
            }
            async fn delete_files(&self, ids: &[String]) -> Result<()> {
                self.deletes.lock().unwrap().extend(ids.iter().cloned());
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let engine =
            OrganizerEngine::new(store.clone(), EventBus::new(16), OrganizerConfig::default())
                .with_move_throttle(Duration::ZERO);

        // Pre-seed processed share-transfer original name
        store
            .upsert_share_transfer_original_name(&ShareTransferOriginalNameRow {
                original_name: "Dune.Part.Two.2024.2160p.mkv".into(),
                original_path: "/Inbox/Batch1/Dune.Part.Two.2024.2160p.mkv".into(),
                share_code: "sc_prev".into(),
                save_path: "/Inbox".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            engine
                .is_share_transfer_original_name_processed("Dune.Part.Two.2024.2160p.mkv")
                .await
                .unwrap()
        );
        assert!(
            !engine
                .is_share_transfer_original_name_processed("S01E01.mkv")
                .await
                .unwrap()
        );

        let snap_id = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                share_code: "sc_batch2".into(),
                save_path: "/Inbox".into(),
                task_index: 0,
                top_level_json: r#"["Batch2"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let drv = Arc::new(ShareDedupeDriver {
            files: vec![
                VfsFile {
                    id: "fid-dup-dune".into(),
                    parent_id: "dir:/Inbox/Batch2".into(),
                    name: "Dune.Part.Two.2024.2160p.mkv".into(),
                    path: "/Inbox/Batch2/Dune.Part.Two.2024.2160p.mkv".into(),
                    size: 8_000_000_000,
                    ..Default::default()
                },
                VfsFile {
                    id: "fid-new-opp".into(),
                    parent_id: "dir:/Inbox/Batch2".into(),
                    name: "Oppenheimer.2023.2160p.mkv".into(),
                    path: "/Inbox/Batch2/Oppenheimer.2023.2160p.mkv".into(),
                    size: 9_000_000_000,
                    ..Default::default()
                },
            ],
            deletes: Mutex::new(Vec::new()),
            moves: Mutex::new(Vec::new()),
            renames: Mutex::new(HashMap::new()),
        });

        let rep = engine
            .organize_with_options(
                drv.clone(),
                "share-dedupe-run",
                "/Inbox",
                false,
                OrganizeRunOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(rep.deduped, 1);
        assert_eq!(rep.skipped, 1);
        assert_eq!(rep.succeeded, 1);
        assert_eq!(rep.failed, 0);
        // Active-snapshot duplicate deleted from cloud; new file organized & recorded!
        assert_eq!(drv.deletes.lock().unwrap().as_slice(), &["fid-dup-dune"]);
        assert!(drv.renames.lock().unwrap().contains_key("fid-new-opp"));
        assert!(!drv.renames.lock().unwrap().contains_key("fid-dup-dune"));
        assert!(
            store
                .find_share_transfer_original_name("Oppenheimer.2023.2160p.mkv")
                .await
                .unwrap()
                .is_some()
        );
        let snap = store
            .get_share_transfer_snapshot(snap_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap.status, "completed");

        // Subsequent unhinted run without a snapshot skips already-processed file without deleting
        engine.invalidate_inbox_cache("share115", "/Inbox");
        let drv2 = Arc::new(ShareDedupeDriver {
            files: vec![VfsFile {
                id: "fid-opp-again".into(),
                parent_id: "dir:/Inbox".into(),
                name: "Oppenheimer.2023.2160p.mkv".into(),
                path: "/Inbox/Oppenheimer.2023.2160p.mkv".into(),
                size: 9_000_000_000,
                ..Default::default()
            }],
            deletes: Mutex::new(Vec::new()),
            moves: Mutex::new(Vec::new()),
            renames: Mutex::new(HashMap::new()),
        });
        let rep2 = engine
            .organize_directory(drv2.clone(), "no-snap-dedupe", "/Inbox", false)
            .await
            .unwrap();
        assert_eq!(rep2.deduped, 1);
        assert_eq!(rep2.skipped, 1);
        assert_eq!(rep2.succeeded, 0);
        assert!(drv2.deletes.lock().unwrap().is_empty());
        assert!(drv2.moves.lock().unwrap().is_empty());

        // overwrite_existing bypasses original-name dedupe
        engine.invalidate_inbox_cache("share115", "/Inbox");
        let rep3 = engine
            .organize_with_options(
                drv2.clone(),
                "overwrite-bypass",
                "/Inbox",
                false,
                OrganizeRunOptions {
                    overwrite_existing: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep3.deduped, 0);
        assert_eq!(rep3.succeeded, 1);
    }

    #[tokio::test]
    async fn locked_identity_without_snapshot_or_empty_top_level_never_scans_or_touches_unrelated_inbox()
     {
        use crate::media_context::LockedMediaContext;
        use std::sync::atomic::AtomicUsize;

        struct BarrierInboxDriver {
            list_dir_calls: AtomicUsize,
            tree_scan_dirs: Mutex<Vec<String>>,
            moves: Mutex<Vec<(String, Vec<String>)>>,
            renames: Mutex<HashMap<String, String>>,
            root_children: Vec<VfsFile>,
            trees_by_dir_id: HashMap<String, Vec<VfsFile>>,
        }

        #[async_trait]
        impl StorageDriver for BarrierInboxDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "barrier115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                Ok(VfsFile {
                    id: format!("dir:{norm}"),
                    name: Path::new(&norm)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("/")
                        .to_owned(),
                    path: norm,
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                if dir_id == "dir:/HexGate收件箱" {
                    self.list_dir_calls.fetch_add(1, Ordering::SeqCst);
                    return Ok(self.root_children.clone());
                }
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                _root: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.tree_scan_dirs.lock().unwrap().push(dir_id.to_owned());
                Ok(self
                    .trees_by_dir_id
                    .get(dir_id)
                    .cloned()
                    .unwrap_or_default())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:new:{n}"))
            }
            async fn move_files(&self, dst: &str, ids: &[String]) -> Result<()> {
                self.moves
                    .lock()
                    .unwrap()
                    .push((dst.to_owned(), ids.to_vec()));
                Ok(())
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                self.renames.lock().unwrap().extend(r.clone());
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let engine =
            OrganizerEngine::new(store.clone(), EventBus::new(16), OrganizerConfig::default())
                .with_move_throttle(Duration::ZERO);

        let unrelated_ep = VfsFile {
            id: "f_unrelated_tv".into(),
            parent_id: "dir:/HexGate收件箱".into(),
            name: "Unrelated.Show.S01E01.1080p.mkv".into(),
            path: "/HexGate收件箱/Unrelated.Show.S01E01.1080p.mkv".into(),
            size: 2_000_000_000,
            ..Default::default()
        };
        let unrelated_movie = VfsFile {
            id: "f_unrelated_movie".into(),
            parent_id: "dir:/HexGate收件箱".into(),
            name: "Other.Movie.2024.2160p.mkv".into(),
            path: "/HexGate收件箱/Other.Movie.2024.2160p.mkv".into(),
            size: 8_000_000_000,
            ..Default::default()
        };
        let scoped_ep = VfsFile {
            id: "f_scoped_e1".into(),
            parent_id: "cid_locked_target".into(),
            name: "Severance.S01E01.2160p.WEB-DL.mkv".into(),
            path: "/HexGate收件箱/LockedTarget/Severance.S01E01.2160p.WEB-DL.mkv".into(),
            size: 4_000_000_000,
            ..Default::default()
        };
        let direct_scoped_ep = VfsFile {
            id: "f_direct_e2".into(),
            parent_id: "dir:/HexGate收件箱".into(),
            name: "Severance.S01E02.2160p.WEB-DL.mkv".into(),
            path: "/HexGate收件箱/Severance.S01E02.2160p.WEB-DL.mkv".into(),
            size: 4_000_000_000,
            ..Default::default()
        };

        let drv = Arc::new(BarrierInboxDriver {
            list_dir_calls: AtomicUsize::new(0),
            tree_scan_dirs: Mutex::new(Vec::new()),
            moves: Mutex::new(Vec::new()),
            renames: Mutex::new(HashMap::new()),
            root_children: vec![
                unrelated_ep.clone(),
                unrelated_movie.clone(),
                direct_scoped_ep.clone(),
                VfsFile {
                    id: "cid_locked_target".into(),
                    parent_id: "dir:/HexGate收件箱".into(),
                    name: "LockedTarget".into(),
                    path: "/HexGate收件箱/LockedTarget".into(),
                    is_dir: true,
                    ..Default::default()
                },
            ],
            trees_by_dir_id: HashMap::from([
                ("cid_locked_target".into(), vec![scoped_ep.clone()]),
                (
                    "dir:/HexGate收件箱".into(),
                    vec![
                        unrelated_ep.clone(),
                        unrelated_movie.clone(),
                        scoped_ep.clone(),
                        direct_scoped_ep.clone(),
                    ],
                ),
            ]),
        });

        let locked_ctx = LockedMediaContext::locked("tv", 95396, "Severance")
            .with_year(2022)
            .with_season(1);

        // 1. Locked identity with snapshot_id == 0 and no explicit scope -> MUST fail before scanning inbox!
        let err_zero = engine
            .organize_with_options(
                drv.clone(),
                "locked-no-snap",
                "/HexGate收件箱",
                false,
                OrganizeRunOptions {
                    hint: Some(MediaHint {
                        context: locked_ctx.clone(),
                        snapshot_id: 0,
                        pipeline_job_id: 101,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        let msg_zero = err_zero.to_string();
        assert!(msg_zero.contains(MEDIA_ERROR_IDENTITY), "err={msg_zero}");
        assert!(
            msg_zero.contains(MEDIA_ERROR_SNAPSHOT_MISSING),
            "err={msg_zero}"
        );
        assert_eq!(drv.list_dir_calls.load(Ordering::SeqCst), 0);
        assert!(drv.tree_scan_dirs.lock().unwrap().is_empty());
        assert!(drv.moves.lock().unwrap().is_empty());
        assert!(drv.renames.lock().unwrap().is_empty());

        // 2. Locked identity with snapshot_id > 0 but top_level_json == "[]" or "" -> MUST fail before scanning!
        for raw_top in ["[]", ""] {
            let empty_snap = store
                .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                    pipeline_job_id: 102,
                    share_code: "sc_empty".into(),
                    save_path: "/HexGate收件箱".into(),
                    task_index: 0,
                    top_level_json: raw_top.into(),
                    status: "pending".into(),
                    ..Default::default()
                })
                .await
                .unwrap();
            let err_empty = engine
                .organize_with_options(
                    drv.clone(),
                    "locked-empty-top",
                    "/HexGate收件箱",
                    false,
                    OrganizeRunOptions {
                        hint: Some(MediaHint {
                            context: locked_ctx.clone(),
                            snapshot_id: empty_snap,
                            pipeline_job_id: 102,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            let msg_empty = err_empty.to_string();
            assert!(msg_empty.contains(MEDIA_ERROR_IDENTITY), "err={msg_empty}");
            assert!(
                msg_empty.contains(MEDIA_ERROR_SNAPSHOT_MISSING),
                "err={msg_empty}"
            );
        }
        assert_eq!(drv.list_dir_calls.load(Ordering::SeqCst), 0);
        assert!(drv.tree_scan_dirs.lock().unwrap().is_empty());

        // 3. Locked identity with non-existent snapshot_id -> MUST NOT fall through to full inbox scan!
        let err_missing = engine
            .organize_with_options(
                drv.clone(),
                "locked-missing-snap",
                "/HexGate收件箱",
                false,
                OrganizeRunOptions {
                    hint: Some(MediaHint {
                        context: locked_ctx.clone(),
                        snapshot_id: 999_999,
                        pipeline_job_id: 103,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            err_missing
                .to_string()
                .contains(MEDIA_ERROR_SNAPSHOT_MISSING)
        );
        assert_eq!(drv.list_dir_calls.load(Ordering::SeqCst), 0);
        assert!(drv.tree_scan_dirs.lock().unwrap().is_empty());

        // 4. Snapshot whose top_level entry is absent from root list_dir -> MUST NOT call list_flat_tree on inbox!
        let vanished_snap = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                pipeline_job_id: 104,
                share_code: "sc_vanished".into(),
                save_path: "/HexGate收件箱".into(),
                task_index: 0,
                top_level_json: r#"["VanishedFolder"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let err_vanished = engine
            .organize_with_options(
                drv.clone(),
                "locked-vanished",
                "/HexGate收件箱",
                false,
                OrganizeRunOptions {
                    hint: Some(MediaHint {
                        context: locked_ctx.clone(),
                        snapshot_id: vanished_snap,
                        pipeline_job_id: 104,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err_vanished.to_string().contains("不在待整理目录中"));
        assert!(drv.tree_scan_dirs.lock().unwrap().is_empty());

        // 5. Valid scoped snapshot organizes ONLY LockedTarget and NEVER scans inbox root or touches unrelated files!
        let valid_snap = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                pipeline_job_id: 105,
                share_code: "sc_valid".into(),
                save_path: "/HexGate收件箱".into(),
                task_index: 0,
                top_level_json: r#"["LockedTarget"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let rep_ok = engine
            .organize_with_options(
                drv.clone(),
                "locked-valid-snap",
                "/HexGate收件箱",
                false,
                OrganizeRunOptions {
                    hint: Some(MediaHint {
                        context: locked_ctx.clone(),
                        snapshot_id: valid_snap,
                        pipeline_job_id: 105,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep_ok.succeeded, 1);
        assert_eq!(rep_ok.items.len(), 1);
        assert_eq!(rep_ok.items[0].file.id, "f_scoped_e1");
        assert_eq!(
            drv.tree_scan_dirs.lock().unwrap().as_slice(),
            &["cid_locked_target"],
            "scoped snapshot must scan ONLY its own subdir, never the full inbox root"
        );
        let moved_ids: Vec<String> = drv
            .moves
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, ids)| ids.iter().cloned())
            .collect();
        assert_eq!(moved_ids, vec!["f_scoped_e1".to_owned()]);
        assert!(!moved_ids.contains(&"f_unrelated_tv".to_owned()));
        assert!(!moved_ids.contains(&"f_unrelated_movie".to_owned()));

        // 6. Locked identity with snapshot_id == 0 + explicit only_source_paths organizes ONLY that exact path!
        let rep_explicit = engine
            .organize_with_options(
                drv.clone(),
                "locked-explicit-path",
                "/HexGate收件箱",
                false,
                OrganizeRunOptions {
                    hint: Some(MediaHint {
                        context: locked_ctx,
                        snapshot_id: 0,
                        pipeline_job_id: 106,
                        ..Default::default()
                    }),
                    only_source_paths: Some(HashSet::from([
                        "/HexGate收件箱/Severance.S01E02.2160p.WEB-DL.mkv".to_owned(),
                    ])),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep_explicit.succeeded, 1);
        assert_eq!(rep_explicit.items[0].file.id, "f_direct_e2");
        let all_moved: Vec<String> = drv
            .moves
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, ids)| ids.iter().cloned())
            .collect();
        assert!(!all_moved.contains(&"f_unrelated_tv".to_owned()));
        assert!(!all_moved.contains(&"f_unrelated_movie".to_owned()));
    }

    #[tokio::test]
    async fn cloud_organize_updates_episode_plan_status_and_target_path() {
        struct EpPlanDriver {
            files: Vec<VfsFile>,
            moves: Mutex<Vec<(String, Vec<String>)>>,
        }

        #[async_trait]
        impl StorageDriver for EpPlanDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "epplan115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                if norm == "/Inbox" {
                    Ok(VfsFile {
                        id: "dir:inbox".into(),
                        name: "Inbox".into(),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(norm))
                }
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:{n}"))
            }
            async fn move_files(&self, dst: &str, ids: &[String]) -> Result<()> {
                self.moves
                    .lock()
                    .unwrap()
                    .push((dst.to_owned(), ids.to_vec()));
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let plan_key = "cloud-ep-plan-1";

        store
            .upsert_episode_plan(&DownloadEpisodePlanRow {
                plan_key: plan_key.into(),
                file_path: "/Inbox/Severance.S01E01.1080p.mkv".into(),
                media_type: "tv".into(),
                media_title: "Severance".into(),
                source_season: 1,
                source_episode: 1,
                library_season: 1,
                library_episode: 1,
                selected: false,
                organize_status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .upsert_episode_plan(&DownloadEpisodePlanRow {
                plan_key: plan_key.into(),
                file_path: "/Inbox/Severance.S01E02.1080p.mkv".into(),
                media_type: "tv".into(),
                media_title: "Severance".into(),
                source_season: 1,
                source_episode: 2,
                library_season: 2,
                library_episode: 4,
                selected: true,
                organize_status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let engine =
            OrganizerEngine::new(store.clone(), EventBus::new(16), OrganizerConfig::default())
                .with_move_throttle(Duration::ZERO);
        let drv = Arc::new(EpPlanDriver {
            files: vec![
                VfsFile {
                    id: "f1".into(),
                    parent_id: "dir:inbox".into(),
                    name: "Severance.S01E01.1080p.mkv".into(),
                    path: "/Inbox/Severance.S01E01.1080p.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
                VfsFile {
                    id: "f2".into(),
                    parent_id: "dir:inbox".into(),
                    name: "Severance.S01E02.1080p.mkv".into(),
                    path: "/Inbox/Severance.S01E02.1080p.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
            ],
            moves: Mutex::new(Vec::new()),
        });

        let rep = engine
            .organize_with_options(
                drv,
                "cloud-ep-plan",
                "/Inbox",
                false,
                OrganizeRunOptions {
                    plan_key: Some(plan_key.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep.succeeded, 1);
        assert_eq!(rep.skipped, 1);

        let plans = store
            .list_episode_plans_for_target(plan_key, 0)
            .await
            .unwrap();
        let p1 = plans.iter().find(|p| p.source_episode == 1).unwrap();
        let p2 = plans.iter().find(|p| p.source_episode == 2).unwrap();
        assert_eq!(p1.organize_status, "skipped");
        assert_eq!(p2.organize_status, "completed");
        assert!(
            p2.target_path.ends_with("S02E04.mkv"),
            "expected completed target_path with remapped S02E04, got {}",
            p2.target_path
        );
    }

    #[tokio::test]
    async fn cloud_organize_overwrite_existing_does_not_delete_existing_file_when_batch_rename_fails()
     {
        struct FailingRenameOverwriteDriver {
            existing_target_dir: String,
            existing_target_files: Vec<VfsFile>,
            source_files: Vec<VfsFile>,
            deletes: Mutex<Vec<String>>,
            moves: Mutex<Vec<(String, Vec<String>)>>,
        }

        #[async_trait]
        impl StorageDriver for FailingRenameOverwriteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "failrename115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                if norm == "/Inbox" || norm == self.existing_target_dir {
                    Ok(VfsFile {
                        id: format!("dir:{norm}"),
                        name: norm.clone(),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(norm))
                }
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                if dir_id == format!("dir:{}", self.existing_target_dir) {
                    Ok(self.existing_target_files.clone())
                } else {
                    Ok(vec![])
                }
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.source_files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:new:{n}"))
            }
            async fn move_files(&self, dst: &str, ids: &[String]) -> Result<()> {
                self.moves
                    .lock()
                    .unwrap()
                    .push((dst.to_owned(), ids.to_vec()));
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Err(HexError::upstream("simulated batch_rename failure"))
            }
            async fn delete_files(&self, ids: &[String]) -> Result<()> {
                self.deletes.lock().unwrap().extend(ids.iter().cloned());
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_move_throttle(Duration::ZERO);
        let drv = Arc::new(FailingRenameOverwriteDriver {
            existing_target_dir: "/Media/Movies/Inception (2010)".into(),
            existing_target_files: vec![VfsFile {
                id: "fid-existing-live".into(),
                parent_id: "dir:/Media/Movies/Inception (2010)".into(),
                name: "Inception (2010).mkv".into(),
                path: "/Media/Movies/Inception (2010)/Inception (2010).mkv".into(),
                size: 4_000_000_000,
                sha1: "AAA111".into(),
                ..Default::default()
            }],
            source_files: vec![VfsFile {
                id: "fid-upgrade".into(),
                parent_id: "dir:/Inbox".into(),
                name: "Inception.2010.2160p.REMUX.mkv".into(),
                path: "/Inbox/Inception.2010.2160p.REMUX.mkv".into(),
                size: 8_000_000_000,
                sha1: "BBB222".into(),
                ..Default::default()
            }],
            deletes: Mutex::new(Vec::new()),
            moves: Mutex::new(Vec::new()),
        });

        let rep = engine
            .organize_with_options(
                drv.clone(),
                "overwrite-rename-fail",
                "/Inbox",
                false,
                OrganizeRunOptions {
                    overwrite_existing: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(rep.succeeded, 0);
        assert_eq!(rep.failed, 1);
        assert!(
            drv.deletes.lock().unwrap().is_empty(),
            "existing library file MUST NOT be deleted when batch_rename fails"
        );
        assert!(
            drv.moves.lock().unwrap().is_empty(),
            "failed rename item MUST NOT be moved"
        );
    }

    #[tokio::test]
    async fn cloud_organize_tmdb_api_error_fails_closed_and_unmatched_quarantines() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct RecordingDriver {
            files: Vec<VfsFile>,
            moves: Mutex<Vec<(String, Vec<String>)>>,
            renames: Mutex<Vec<HashMap<String, String>>>,
        }

        #[async_trait]
        impl StorageDriver for RecordingDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "tmdbguard115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                if norm == "/Inbox" {
                    Ok(VfsFile {
                        id: "dir:/Inbox".into(),
                        name: "Inbox".into(),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(norm))
                }
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:new:{n}"))
            }
            async fn move_files(&self, dst: &str, ids: &[String]) -> Result<()> {
                self.moves
                    .lock()
                    .unwrap()
                    .push((dst.to_owned(), ids.to_vec()));
                Ok(())
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                self.renames.lock().unwrap().push(r.clone());
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let resp = if path.contains("RateLimitedFilm") {
                        let body = r#"{"status_code":25,"status_message":"Too Many Requests"}"#;
                        format!(
                            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        let body = r#"{"results":[]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let tmdb = Arc::new(
            TmdbClient::new("test-key", "zh-CN").with_base_urls(vec![format!("http://{addr}/3")]),
        );
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_tmdb_client(tmdb)
        .with_move_throttle(Duration::ZERO);

        let drv = Arc::new(RecordingDriver {
            files: vec![
                VfsFile {
                    id: "fid-429".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "RateLimitedFilm.2024.1080p.mkv".into(),
                    path: "/Inbox/RateLimitedFilm.2024.1080p.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
                VfsFile {
                    id: "fid-unmatched".into(),
                    parent_id: "dir:/Inbox".into(),
                    name: "UnmatchedGhostMovie.2024.1080p.mkv".into(),
                    path: "/Inbox/UnmatchedGhostMovie.2024.1080p.mkv".into(),
                    size: 2_000_000_000,
                    ..Default::default()
                },
            ],
            moves: Mutex::new(Vec::new()),
            renames: Mutex::new(Vec::new()),
        });

        let rep = engine
            .organize_with_options(
                drv.clone(),
                "tmdb-fail-closed",
                "/Inbox",
                false,
                OrganizeRunOptions::default(),
            )
            .await
            .unwrap();
        srv.abort();

        assert_eq!(
            rep.succeeded, 0,
            "neither API error nor unmatched file may be archived"
        );
        assert_eq!(
            rep.failed, 1,
            "HTTP 429 TMDB error must be recorded as failed"
        );
        assert_eq!(
            rep.needs_review, 1,
            "TMDB-configured unmatched file must be quarantined as needs_review"
        );
        assert!(
            drv.moves.lock().unwrap().is_empty(),
            "must never move files on TMDB error/miss"
        );
        assert!(
            drv.renames.lock().unwrap().is_empty(),
            "must never rename files on TMDB error/miss"
        );
    }

    #[tokio::test]
    async fn cloud_organize_in_place_overwrite_existing_deletes_before_batch_rename() {
        struct InPlaceOverwriteDriver {
            dir_id: String,
            existing_name: String,
            existing_id: String,
            source_file: VfsFile,
            deleted: Mutex<HashSet<String>>,
            ops: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl StorageDriver for InPlaceOverwriteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "inplace115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                if norm == "/Media/Movies/Inception (2010)" {
                    Ok(VfsFile {
                        id: self.dir_id.clone(),
                        name: "Inception (2010)".into(),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(norm))
                }
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                if dir_id == self.dir_id {
                    Ok(vec![
                        VfsFile {
                            id: self.existing_id.clone(),
                            parent_id: self.dir_id.clone(),
                            name: self.existing_name.clone(),
                            path: format!("/Media/Movies/Inception (2010)/{}", self.existing_name),
                            size: 4_000_000_000,
                            sha1: "OLD111".into(),
                            ..Default::default()
                        },
                        self.source_file.clone(),
                    ])
                } else {
                    Ok(vec![])
                }
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(vec![self.source_file.clone()])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("dir:new:{n}"))
            }
            async fn move_files(&self, _dst: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, r: &HashMap<String, String>) -> Result<()> {
                // Simulate real cloud storage rejecting rename when same-dir target still exists
                if r.values().any(|n| n == &self.existing_name)
                    && !self.deleted.lock().unwrap().contains(&self.existing_id)
                {
                    return Err(HexError::upstream("target filename already exists in dir"));
                }
                self.ops.lock().unwrap().push("rename".into());
                Ok(())
            }
            async fn delete_files(&self, ids: &[String]) -> Result<()> {
                for id in ids {
                    self.deleted.lock().unwrap().insert(id.clone());
                }
                self.ops.lock().unwrap().push("delete".into());
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_move_throttle(Duration::ZERO);

        let dir_id = "dir:/Media/Movies/Inception (2010)".to_owned();
        let drv = Arc::new(InPlaceOverwriteDriver {
            dir_id: dir_id.clone(),
            existing_name: "Inception (2010).mkv".into(),
            existing_id: "fid-old".into(),
            source_file: VfsFile {
                id: "fid-new".into(),
                parent_id: dir_id,
                name: "Inception.2010.2160p.REMUX.mkv".into(),
                path: "/Media/Movies/Inception (2010)/Inception.2010.2160p.REMUX.mkv".into(),
                size: 8_000_000_000,
                sha1: "NEW222".into(),
                ..Default::default()
            },
            deleted: Mutex::new(HashSet::new()),
            ops: Mutex::new(Vec::new()),
        });

        let rep = engine
            .organize_with_options(
                drv.clone(),
                "inplace-overwrite",
                "/Media/Movies/Inception (2010)",
                false,
                OrganizeRunOptions {
                    overwrite_existing: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(
            rep.succeeded, 1,
            "in-place overwrite must succeed: {:?}",
            rep.errors
        );
        assert_eq!(rep.failed, 0);
        assert_eq!(
            *drv.ops.lock().unwrap(),
            vec!["delete".to_owned(), "rename".to_owned()],
            "in-place overwrite must delete existing target before calling batch_rename"
        );
    }

    #[tokio::test]
    async fn default_tv_template_organize_variety_upper_lower_produces_distinct_part_names() {
        let db = Database::open_in_memory().await.unwrap();
        let engine = OrganizerEngine::new(
            db.store().clone(),
            EventBus::new(16),
            OrganizerConfig::default(),
        )
        .with_move_throttle(Duration::ZERO);

        let mut p1 = parse_media_filename("再见爱人.第4季.20241107.第03期上.1080p.mp4");
        p1.season = Some(4);
        p1.episode = Some(3);
        p1.keep_episode_part = true;
        p1.episode_part_num = 1;

        let mut p2 = parse_media_filename("再见爱人.第4季.20241107.第03期下.1080p.mp4");
        p2.season = Some(4);
        p2.episode = Some(3);
        p2.keep_episode_part = true;
        p2.episode_part_num = 2;

        let tm = TmdbMatch {
            tmdb_id: 2,
            title: "再见爱人".into(),
            original_title: "再见爱人".into(),
            year: Some(2021),
            media_type: "tv".into(),
            ..Default::default()
        };

        let (path1, _, name1) = engine.compute_default_target_path(
            "tv",
            &p1,
            Some(&tm),
            "再见爱人.第4季.20241107.第03期上.1080p.mp4",
            &CategoryPolicyConfig::default(),
            &CategoryPolicyConfig::default(),
            false,
        );
        let (path2, _, name2) = engine.compute_default_target_path(
            "tv",
            &p2,
            Some(&tm),
            "再见爱人.第4季.20241107.第03期下.1080p.mp4",
            &CategoryPolicyConfig::default(),
            &CategoryPolicyConfig::default(),
            false,
        );

        assert_eq!(name1, "再见爱人 S04E03 - part1.mp4");
        assert_eq!(name2, "再见爱人 S04E03 - part2.mp4");
        assert_ne!(path1, path2);
        assert_eq!(
            path1,
            "/Media/TV/再见爱人 (2021)/Season 4/再见爱人 S04E03 - part1.mp4"
        );
        assert_eq!(
            path2,
            "/Media/TV/再见爱人 (2021)/Season 4/再见爱人 S04E03 - part2.mp4"
        );
    }

    #[tokio::test]
    async fn locked_context_falls_back_to_persisted_media_metadata_when_tmdb_unavailable() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();

        // Seed `media_items` + `__subscription_meta__` preference (matching production subscription setup)
        let media_id = store
            .upsert_media_item(&hexgate_db::MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 297921,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "雪中悍刀行".into(),
                original_title: "雪中悍刀行".into(),
                year: 2026,
                status: "Returning Series".into(),
                release_date: "2026-04-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        store
            .put_user_preference(
                "__subscription_meta__",
                &format!("media:{media_id}:meta"),
                r#"{"tmdb_id":297921,"title":"雪中悍刀行","original_language":"zh","origin_countries":["CN"],"genre_ids":[16,10759,18]}"#,
            )
            .await
            .unwrap();

        // Engine with unconfigured TMDB client (simulating live TMDB failure / offline fallback)
        let engine = OrganizerEngine::new(store, EventBus::new(16), OrganizerConfig::default())
            .with_move_throttle(Duration::ZERO);

        let parsed = parse_media_filename("雪中悍刀行 S01E06.mp4");
        let hint = MediaHint {
            context: crate::LockedMediaContext {
                mode: crate::media_context::MediaIdentityMode::Locked,
                origin: crate::media_context::MediaOrigin::Subscription,
                media_type: "tv".into(),
                tmdb_id: 297921,
                canonical_title: "雪中悍刀行".into(),
                original_title: "雪中悍刀行".into(),
                year: Some(2026),
                ..Default::default()
            },
            ..Default::default()
        };

        let resolved = engine
            .resolve_media_match("tv", &parsed, Some(&hint))
            .await
            .unwrap()
            .expect("locked context must resolve");

        assert_eq!(resolved.tmdb_id, 297921);
        assert_eq!(resolved.genre_ids, vec![16, 10759, 18]);
        assert_eq!(resolved.origin_country, vec!["CN".to_owned()]);
        assert_eq!(resolved.original_language, "zh");

        // With hydrated metadata + canonical default TV policy, it MUST classify into `国漫`, never `未分类`!
        let tv_policy = hexgate_core::config::default_tv_policy();
        assert_eq!(
            crate::match_category(Some(&resolved), &tv_policy).as_deref(),
            Some("国漫")
        );
    }
}
