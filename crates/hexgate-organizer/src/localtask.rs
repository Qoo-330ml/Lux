//! Local filesystem media organizer (aligned with Go `localtask.go`).
//!
//! Supports `move`, `hardlink` (with same-FS & cross-device policy), `copy` (atomic tmp+rename),
//! sidecar subtitle/NFO following with synced rename, `LocalSkipIndex`, metadata scraping,
//! and optional empty source directory cleanup.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use hexgate_core::{
    CategoryPolicyConfig, EventBus, HexError, NamingPolicyConfig, OrganizerTaskConfig, Result,
};
use hexgate_db::{OrganizerRecordRow, Store, normalize_organizer_correction_title};
use serde::{Deserialize, Serialize};

use crate::confidence::{
    CONFIDENCE_CORRECTION, CONFIDENCE_DOUBAN_FALLBACK, CONFIDENCE_LOCKED,
    assess_match_confidence_with_tmdb_configured,
};
use crate::douban::DoubanClient;
use crate::engine::{ManualReorganizeRequest, ReorganizeResult};
use crate::episode_plan::{EpisodePlanIndex, mark_episode_plan_status};
use crate::media_context::{MEDIA_ERROR_IDENTITY, MEDIA_ERROR_SNAPSHOT_MISSING, MediaHint};
use crate::metadata::MetadataScraper;
use crate::naming::resolve_task_target_path_with_naming;
use crate::parser::{
    DEFAULT_SUBTITLE_EXTS, DEFAULT_VIDEO_EXTS, MediaKind, ParsedMedia, contains_cjk,
    has_explicit_season_marker, is_episode_name, is_extra_or_sample_video,
    is_generic_container_dir, is_hard_sample_or_trailer, is_parsed_episode,
    is_season_directory_name, is_sidecar_file_with_subtitle_exts, is_video_file,
    is_video_file_with_exts, normalize_extension_set, parse_media_filename,
    parse_media_with_context, should_archive_to_extras, should_ignore_local_entry_name,
    should_skip_episode,
};
use crate::tmdb::{TmdbClient, TmdbMatch, normalized_tmdb_title};
use crate::variety::normalize_episode_sequence_for_match;

static COPY_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalTransferMode {
    Move,
    Hardlink,
    Copy,
}

impl LocalTransferMode {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "move" => Ok(Self::Move),
            "hardlink" | "link" => Ok(Self::Hardlink),
            "copy" | "" => Ok(Self::Copy),
            other => Err(HexError::InvalidInput(format!(
                "不支持的本地整理方式: {other}（支持 move / hardlink / copy）"
            ))),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Move => "移动",
            Self::Hardlink => "硬链接",
            Self::Copy => "复制",
        }
    }
}

/// Strategy when `hardlink` encounters cross-filesystem (`EXDEV` / `CrossesDevices`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossDevicePolicy {
    /// Fail explicitly when source and destination are on different filesystems.
    Error,
    /// Gracefully fall back to atomic copy when hardlinking across filesystems.
    #[default]
    CopyFallback,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalOrganizerOptions {
    pub clean_empty_source_dirs: bool,
    pub follow_sidecars: bool,
    pub cross_device_policy: CrossDevicePolicy,
    pub overwrite_existing: bool,
    /// Optional cooperative cancellation token checked between directories and files.
    #[serde(skip)]
    pub cancel: Option<Arc<AtomicBool>>,
    /// When `Some`, strictly organize ONLY files matching these paths (or inside these selected directories).
    #[serde(default)]
    pub only_source_paths: Option<HashSet<String>>,
    /// When `Some`, strictly organize ONLY files matching these selected item IDs/paths.
    #[serde(default)]
    pub only_source_ids: Option<HashSet<String>>,
    /// Optional custom video extensions (e.g. `[".mkv", ".mp4", "ts"]`).
    /// When empty, falls back safely to built-in `DEFAULT_VIDEO_EXTS`.
    #[serde(default)]
    pub custom_video_exts: Vec<String>,
    /// Optional custom subtitle extensions (e.g. `[".srt", ".ass", "sup"]`).
    /// When empty, falls back safely to built-in `DEFAULT_SUBTITLE_EXTS` (and `DEFAULT_SIDECAR_EXTS`).
    #[serde(default)]
    pub custom_subtitle_exts: Vec<String>,
    /// Optional 3-coordinate `download_episode_plans.plan_key` for per-file selection & remap.
    #[serde(default)]
    pub plan_key: Option<String>,
    /// When true (default in embedded Lux mode), skip Hexgate's duplicate NFO/poster download
    /// because Lux natively scrapes metadata and artwork using the ingested TMDB/IMDb hints.
    #[serde(default)]
    pub skip_metadata_scrape: bool,
}

impl Default for LocalOrganizerOptions {
    fn default() -> Self {
        Self {
            clean_empty_source_dirs: false,
            follow_sidecars: true,
            cross_device_policy: CrossDevicePolicy::CopyFallback,
            overwrite_existing: false,
            cancel: None,
            only_source_paths: None,
            only_source_ids: None,
            custom_video_exts: Vec::new(),
            custom_subtitle_exts: Vec::new(),
            plan_key: None,
            skip_metadata_scrape: false,
        }
    }
}

impl LocalOrganizerOptions {
    pub fn with_custom_video_exts(
        mut self,
        exts: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.custom_video_exts = exts.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_custom_subtitle_exts(
        mut self,
        exts: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.custom_subtitle_exts = exts.into_iter().map(Into::into).collect();
        self
    }

    /// Return the normalized effective video extension set (custom list if non-empty,
    /// otherwise built-in `DEFAULT_VIDEO_EXTS`).
    pub fn effective_video_exts(&self) -> HashSet<String> {
        let custom = normalize_extension_set(&self.custom_video_exts);
        if custom.is_empty() {
            DEFAULT_VIDEO_EXTS.iter().map(|s| (*s).to_owned()).collect()
        } else {
            custom
        }
    }

    /// Return the normalized effective subtitle extension set (custom list if non-empty,
    /// otherwise built-in `DEFAULT_SUBTITLE_EXTS`).
    pub fn effective_subtitle_exts(&self) -> HashSet<String> {
        let custom = normalize_extension_set(&self.custom_subtitle_exts);
        if custom.is_empty() {
            DEFAULT_SUBTITLE_EXTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        } else {
            custom
        }
    }
}

fn is_local_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn normalize_local_filter_set(raw: Option<&HashSet<String>>) -> Option<HashSet<String>> {
    raw.map(|set| {
        set.iter()
            .map(|s| normalize_local_match_path(s))
            .filter(|s| !s.is_empty())
            .collect()
    })
}

fn normalize_local_match_path(raw: &str) -> String {
    let cleaned = raw.trim().replace('\\', "/");
    if cleaned == "/" {
        "/".to_owned()
    } else {
        cleaned.trim_end_matches('/').to_owned()
    }
}

fn matches_local_source_filter(
    video_path: &Path,
    only_paths: Option<&HashSet<String>>,
    only_ids: Option<&HashSet<String>>,
) -> bool {
    if only_paths.is_none() && only_ids.is_none() {
        return true;
    }
    let fp = normalize_local_match_path(&video_path.to_string_lossy());
    let canon = std::fs::canonicalize(video_path)
        .ok()
        .map(|p| normalize_local_match_path(&p.to_string_lossy()));

    let check_set = |set: &HashSet<String>| -> bool {
        for sel in set {
            if fp == *sel || fp.starts_with(&format!("{sel}/")) {
                return true;
            }
            if let Some(ref c) = canon
                && (c == sel || c.starts_with(&format!("{sel}/")))
            {
                return true;
            }
        }
        false
    };

    if let Some(paths) = only_paths
        && check_set(paths)
    {
        return true;
    }
    if let Some(ids) = only_ids {
        if check_set(ids) {
            return true;
        }
        if let Some(name) = video_path.file_name().and_then(|s| s.to_str())
            && ids.contains(name)
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalOrganizeItemResult {
    pub source_path: PathBuf,
    pub target_path: PathBuf,
    pub media_type: String,
    pub status: String,
    pub sidecars_followed: usize,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalOrganizeReport {
    pub task_name: String,
    pub mode: String,
    pub processed: usize,
    pub succeeded: usize,
    pub skipped: usize,
    pub needs_review: usize,
    pub failed: usize,
    pub sidecars_followed: usize,
    pub empty_dirs_removed: usize,
    pub movie_count: usize,
    pub tv_count: usize,
    pub strm_paths: Vec<String>,
    pub items: Vec<LocalOrganizeItemResult>,
    pub errors: Vec<String>,
    #[serde(default)]
    pub cancelled: bool,
}

/// Skip index preventing duplicate re-processing of already organized local files (Go `localSkipIndex`).
#[derive(Debug, Default)]
pub struct LocalSkipIndex {
    records: HashMap<String, String>,
    dir_entries: HashMap<PathBuf, HashSet<String>>,
}

impl LocalSkipIndex {
    pub async fn load(store: &Store, task_index: i64) -> Result<Self> {
        let rows = store
            .list_succeeded_organizer_records_by_task(task_index)
            .await?;
        let mut records = HashMap::with_capacity(rows.len());
        for row in rows {
            let orig = clean_local_path(&row.original_path);
            if !orig.is_empty() && !row.target_path.trim().is_empty() {
                records
                    .entry(orig)
                    .or_insert_with(|| row.target_path.clone());
            }
        }
        Ok(Self {
            records,
            dir_entries: HashMap::new(),
        })
    }

    pub fn should_skip(&mut self, source_path: &Path) -> bool {
        let key = clean_local_path(&source_path.to_string_lossy());
        let Some(target) = self.records.get(&key).cloned() else {
            return false;
        };
        let target_path = Path::new(target.trim());
        self.path_exists_cached(target_path)
    }

    fn path_exists_cached(&mut self, path: &Path) -> bool {
        let Some(dir) = path.parent() else {
            return path.exists();
        };
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return path.exists();
        };
        let entries = self
            .dir_entries
            .entry(dir.to_path_buf())
            .or_insert_with(|| {
                let mut set = HashSet::new();
                if let Ok(rd) = std::fs::read_dir(dir) {
                    for entry in rd.flatten() {
                        if let Some(n) = entry.file_name().to_str() {
                            set.insert(n.to_owned());
                        }
                    }
                }
                set
            });
        entries.contains(name)
    }
}

pub struct LocalOrganizer {
    store: Store,
    events: EventBus,
    tmdb: Arc<TmdbClient>,
    douban: Arc<DoubanClient>,
    scraper: MetadataScraper,
    naming_policy: NamingPolicyConfig,
}

impl LocalOrganizer {
    pub fn new(
        store: Store,
        events: EventBus,
        tmdb: Arc<TmdbClient>,
        douban: Arc<DoubanClient>,
    ) -> Self {
        let scraper = MetadataScraper::new(tmdb.clone());
        Self {
            store,
            events,
            tmdb,
            douban,
            scraper,
            naming_policy: NamingPolicyConfig::default(),
        }
    }

    pub fn with_naming_policy(mut self, naming_policy: NamingPolicyConfig) -> Self {
        self.naming_policy = naming_policy;
        self
    }

    /// Execute a local organizer task (`move` / `hardlink` / `copy`).
    pub async fn run_task(
        &self,
        task_index: usize,
        task: &OrganizerTaskConfig,
        movie_policy: &CategoryPolicyConfig,
        tv_policy: &CategoryPolicyConfig,
        hint: Option<&MediaHint>,
        opts: &LocalOrganizerOptions,
    ) -> Result<LocalOrganizeReport> {
        let mode = LocalTransferMode::parse(&task.local_mode)?;
        let src_root = PathBuf::from(task.source_path.trim());
        let src_root_check = src_root.clone();
        let src_is_dir = tokio::task::spawn_blocking(move || src_root_check.is_dir())
            .await
            .map_err(|e| HexError::Other(format!("local dir check join error: {e}")))?;
        if !src_is_dir {
            return Err(HexError::NotFound(format!(
                "来源路径不是有效目录: {}",
                task.source_path
            )));
        }
        if task.movie_dest_path.trim().is_empty() && task.tv_dest_path.trim().is_empty() {
            return Err(HexError::Config(format!(
                "任务 {} 至少需要配置一个目标目录",
                task.name
            )));
        }

        if let Some(h) = hint {
            h.effective_context().validate()?;
        }

        let mut report = LocalOrganizeReport {
            task_name: task.name.clone(),
            mode: mode.label().to_owned(),
            ..Default::default()
        };

        let cancel_ref = opts.cancel.as_ref();
        let norm_only_paths = normalize_local_filter_set(opts.only_source_paths.as_ref());
        let norm_only_ids = normalize_local_filter_set(opts.only_source_ids.as_ref());
        let selective_mode = norm_only_paths.is_some() || norm_only_ids.is_some();
        let custom_video_ext_set = normalize_extension_set(&opts.custom_video_exts);
        let custom_subtitle_ext_set = normalize_extension_set(&opts.custom_subtitle_exts);

        // Scope locked/pipelined local runs strictly to their snapshot boundary when `hint.snapshot_id > 0`
        // (aligned with Go `localtask.go` snapshot scoping), so unrelated files in `source_path` are
        // never stamped with the locked TMDB identity.
        let mut active_snapshot_id = 0i64;
        let mut snapshot_boundary_entries: Vec<String> = Vec::new();
        let norm_src_root = normalize_local_match_path(&src_root.to_string_lossy());
        let has_explicit_local_path_scope = norm_only_paths.as_ref().is_some_and(|paths| {
            !paths.is_empty() && paths.iter().all(|p| p != "/" && p != &norm_src_root)
        });
        let has_explicit_local_id_scope = norm_only_ids.as_ref().is_some_and(|ids| !ids.is_empty());
        let has_explicit_local_scope = has_explicit_local_path_scope || has_explicit_local_id_scope;

        let pipeline_job_id = hint.map(|h| h.pipeline_job_id).unwrap_or(0);
        let ep_plan_index = self
            .load_episode_plan_index(opts.plan_key.as_deref(), pipeline_job_id)
            .await;
        let has_episode_plan_scope = ep_plan_index.has_selected_entries();
        let is_locked_hint = hint.is_some_and(|h| h.effective_context().is_locked());
        let has_snapshot_id = hint.is_some_and(|h| h.snapshot_id > 0);
        let require_episode_plan_match = is_locked_hint
            && !has_snapshot_id
            && !has_explicit_local_scope
            && has_episode_plan_scope;
        let allow_ep_bare_basename = !require_episode_plan_match;

        if let Some(h) = hint {
            if h.snapshot_id > 0 {
                let snap = self
                    .store
                    .get_share_transfer_snapshot(h.snapshot_id)
                    .await?
                    .ok_or_else(|| {
                        HexError::InvalidInput(format!(
                            "{MEDIA_ERROR_IDENTITY}: {MEDIA_ERROR_SNAPSHOT_MISSING}: 加载本地流水线快照 #{} 失败: 快照不存在",
                            h.snapshot_id
                        ))
                    })?;
                if h.pipeline_job_id > 0 && snap.pipeline_job_id != h.pipeline_job_id {
                    return Err(HexError::InvalidInput(format!(
                        "{MEDIA_ERROR_IDENTITY}: 快照 {} 未绑定到媒体流水线任务 {}",
                        snap.id, h.pipeline_job_id
                    )));
                }
                snapshot_boundary_entries =
                    extract_snapshot_boundary_entries(&snap.top_level_json, &snap.files_json)?;
                if snapshot_boundary_entries.is_empty() {
                    return Err(HexError::InvalidInput(format!(
                        "{MEDIA_ERROR_IDENTITY}: {MEDIA_ERROR_SNAPSHOT_MISSING}: 本地流水线快照 #{} 缺少有效文件范围，已阻止全目录扫描",
                        snap.id
                    )));
                }
                active_snapshot_id = snap.id;
            } else if h.effective_context().is_locked()
                && !has_explicit_local_scope
                && !has_episode_plan_scope
            {
                return Err(HexError::InvalidInput(format!(
                    "{MEDIA_ERROR_IDENTITY}: {MEDIA_ERROR_SNAPSHOT_MISSING}: 锁定身份本地流水线缺少资源快照或明确目标范围，已阻止全目录扫描"
                )));
            }
        }

        if is_local_cancelled(cancel_ref) {
            report.cancelled = true;
            self.events.publish(
                "organize.local.cancelled",
                serde_json::json!({ "task_name": task.name, "mode": mode.label(), "succeeded": 0 }),
            );
            return Ok(report);
        }

        let effective_overwrite =
            opts.overwrite_existing || hint.is_some_and(|h| h.overwrite_existing);
        let mut skip_index = if effective_overwrite {
            None
        } else {
            LocalSkipIndex::load(&self.store, task_index as i64)
                .await
                .ok()
        };

        let mut claimed_targets: HashSet<String> = HashSet::new();
        let scan_root = src_root.clone();
        let min_video_size_mb = task.min_video_size_mb;
        let scan_video_exts = custom_video_ext_set.clone();
        let scan_cancel = opts.cancel.clone();
        let scan_snapshot_entries = snapshot_boundary_entries.clone();
        let scan_only_paths = norm_only_paths.clone();
        let scan_only_ids = norm_only_ids.clone();
        let (scan_cancelled, mut discovered_videos) = tokio::task::spawn_blocking(move || {
            let mut found: Vec<(PathBuf, i64)> = Vec::new();
            let cancelled = collect_local_videos(
                &scan_root,
                min_video_size_mb,
                &scan_video_exts,
                scan_cancel.as_ref(),
                &mut found,
            )?;
            if !cancelled {
                if !scan_snapshot_entries.is_empty() {
                    found.retain(|(path, _)| {
                        matches_local_snapshot_boundary(&scan_root, path, &scan_snapshot_entries)
                    });
                }
                if scan_only_paths.is_some() || scan_only_ids.is_some() {
                    found.retain(|(path, _)| {
                        matches_local_source_filter(
                            path,
                            scan_only_paths.as_ref(),
                            scan_only_ids.as_ref(),
                        )
                    });
                }
            }
            Result::Ok((cancelled, found))
        })
        .await
        .map_err(|e| HexError::Other(format!("local video scan join error: {e}")))??;
        if scan_cancelled || is_local_cancelled(cancel_ref) {
            report.cancelled = true;
            self.events.publish(
                "organize.local.cancelled",
                serde_json::json!({ "task_name": task.name, "mode": mode.label(), "succeeded": 0 }),
            );
            return Ok(report);
        }

        if require_episode_plan_match {
            discovered_videos.retain(|(path, _)| {
                let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                ep_plan_index
                    .match_file_with_options(
                        &path.to_string_lossy(),
                        file_name,
                        allow_ep_bare_basename,
                    )
                    .is_some_and(|row| row.selected)
            });
        }

        if let Some(h) = hint {
            let paths: Vec<String> = discovered_videos
                .iter()
                .map(|(p, _)| p.to_string_lossy().into_owned())
                .collect();
            h.effective_context().validate_files(&paths)?;
        }

        struct LocalStagedVideo {
            video_path: PathBuf,
            file_size: i64,
            parsed: ParsedMedia,
            episode_plan_id: i64,
            forced_lib_season: Option<i32>,
            forced_lib_episode: Option<i32>,
        }

        // Partition discovered videos into movies and TV groups
        let mut movie_files: Vec<LocalStagedVideo> = Vec::new();
        let mut tv_groups: HashMap<(String, i32), Vec<LocalStagedVideo>> = HashMap::new();

        for (video_path, file_size) in discovered_videos {
            if let Some(ref mut idx) = skip_index
                && idx.should_skip(&video_path)
            {
                report.skipped += 1;
                continue;
            }
            let file_name = video_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let matched_plan = ep_plan_index
                .match_file_with_options(
                    &video_path.to_string_lossy(),
                    file_name,
                    allow_ep_bare_basename,
                )
                .cloned();
            if let Some(ref ep_plan) = matched_plan
                && !ep_plan.selected
            {
                report.skipped += 1;
                if !task.dry_run {
                    mark_episode_plan_status(
                        &self.store,
                        &ep_plan_index,
                        ep_plan.id,
                        "skipped",
                        "",
                        "三坐标计划已取消选中",
                    )
                    .await;
                }
                continue;
            }
            if is_hard_sample_or_trailer(file_name) {
                report.skipped += 1;
                if !task.dry_run
                    && let Some(ref ep_plan) = matched_plan
                {
                    mark_episode_plan_status(
                        &self.store,
                        &ep_plan_index,
                        ep_plan.id,
                        "skipped",
                        "",
                        "样片/预告已跳过",
                    )
                    .await;
                }
                continue;
            }
            let mut parsed = parse_local_video_with_context(&video_path);
            if let Some(h) = hint {
                parsed = h
                    .effective_context()
                    .apply_season_fallback(&video_path.to_string_lossy(), parsed);
            }

            let mut episode_plan_id = 0i64;
            let mut forced_lib_season = None;
            let mut forced_lib_episode = None;
            if let Some(ref ep_plan) = matched_plan {
                episode_plan_id = ep_plan.id;
                if ep_plan.library_season > 0 {
                    parsed.season = Some(ep_plan.library_season as i32);
                    parsed.season_explicit = true;
                    forced_lib_season = Some(ep_plan.library_season as i32);
                }
                if ep_plan.library_episode > 0 {
                    parsed.episode = Some(ep_plan.library_episode as i32);
                    forced_lib_episode = Some(ep_plan.library_episode as i32);
                }
            }

            let is_tv = if let Some(h) = hint
                && h.effective_context().is_locked()
            {
                h.effective_context().media_type.eq_ignore_ascii_case("tv")
            } else {
                is_parsed_episode(&parsed, file_name)
                    || is_episode_name(file_name)
                    || parsed.season_explicit
                    || parsed.episode.is_some()
                    || matches!(parsed.kind, Some(MediaKind::Tv | MediaKind::Anime))
                    || video_path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|s| s.to_str())
                        .is_some_and(is_season_directory_name)
            };

            let staged = LocalStagedVideo {
                video_path,
                file_size,
                parsed,
                episode_plan_id,
                forced_lib_season,
                forced_lib_episode,
            };
            if is_tv {
                let show_key = (
                    normalized_tmdb_title(&staged.parsed.title),
                    staged.parsed.year.unwrap_or(0),
                );
                tv_groups.entry(show_key).or_default().push(staged);
            } else {
                movie_files.push(staged);
            }
        }

        // Process Movies
        for staged in movie_files {
            let LocalStagedVideo {
                video_path,
                file_size,
                parsed,
                episode_plan_id,
                ..
            } = staged;
            if is_local_cancelled(cancel_ref) {
                report.cancelled = true;
                break;
            }
            if task.movie_dest_path.trim().is_empty() {
                report.skipped += 1;
                continue;
            }
            report.processed += 1;
            let file_name = video_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_owned();
            let tmdb_match = match self.resolve_match("movie", &parsed, hint).await {
                Ok(m) => m,
                Err(e) => {
                    let msg = format!("TMDB API 查询失败，已中止归档: {e}");
                    report.failed += 1;
                    report.errors.push(msg.clone());
                    if !task.dry_run {
                        let _ = self
                            .record_local_result(
                                task_index as i64,
                                task,
                                "movie",
                                &file_name,
                                &video_path,
                                &video_path,
                                file_size,
                                &parsed,
                                None,
                                "",
                                "failed",
                                &msg,
                                pipeline_job_id,
                            )
                            .await;
                        mark_episode_plan_status(
                            &self.store,
                            &ep_plan_index,
                            episode_plan_id,
                            "failed",
                            "",
                            &msg,
                        )
                        .await;
                    }
                    report.items.push(LocalOrganizeItemResult {
                        source_path: video_path,
                        target_path: PathBuf::new(),
                        media_type: "movie".into(),
                        status: "failed".into(),
                        sidecars_followed: 0,
                        message: msg,
                    });
                    continue;
                }
            };

            let assessment = assess_match_confidence_with_tmdb_configured(
                tmdb_match.as_ref(),
                &parsed,
                "movie",
                file_size,
                self.tmdb.is_configured(),
            );
            if assessment.needs_review {
                report.needs_review += 1;
                if !task.dry_run {
                    let rec_id = self
                        .record_local_result(
                            task_index as i64,
                            task,
                            "movie",
                            &file_name,
                            &video_path,
                            &video_path,
                            file_size,
                            &parsed,
                            tmdb_match.as_ref(),
                            "",
                            "needs_review",
                            &assessment.review_reason,
                            pipeline_job_id,
                        )
                        .await;
                    let _ = self
                        .store
                        .upsert_organizer_record_meta(
                            rec_id,
                            &assessment.confidence,
                            &assessment.review_reason,
                            assessment.ambiguous_count,
                        )
                        .await;
                    mark_episode_plan_status(
                        &self.store,
                        &ep_plan_index,
                        episode_plan_id,
                        "needs_review",
                        "",
                        &assessment.review_reason,
                    )
                    .await;
                }
                report.items.push(LocalOrganizeItemResult {
                    source_path: video_path,
                    target_path: PathBuf::new(),
                    media_type: "movie".into(),
                    status: "needs_review".into(),
                    sidecars_followed: 0,
                    message: assessment.review_reason,
                });
                continue;
            }

            let plan = resolve_task_target_path_with_naming(
                task,
                &self.naming_policy,
                movie_policy,
                tv_policy,
                "movie",
                &parsed,
                tmdb_match.as_ref(),
                &file_name,
            )?;
            let new_name = plan.target_name;
            let dest_root = PathBuf::from(task.movie_dest_path.trim());
            let dest_path = PathBuf::from(&plan.target_path);
            verify_local_dest_within_root(&dest_root, &dest_path)?;
            let dest_claim_key = normalize_local_target_claim_key(&dest_path);

            if claimed_targets.contains(&dest_claim_key) {
                let msg = format!(
                    "同批次已有其他源文件映射到相同目标路径，已跳过避免互相覆盖: {}",
                    dest_path.display()
                );
                report.skipped += 1;
                if !task.dry_run {
                    let _ = self
                        .record_local_result(
                            task_index as i64,
                            task,
                            "movie",
                            &file_name,
                            &video_path,
                            &dest_path,
                            file_size,
                            &parsed,
                            tmdb_match.as_ref(),
                            &new_name,
                            "skipped",
                            &msg,
                            pipeline_job_id,
                        )
                        .await;
                    mark_episode_plan_status(
                        &self.store,
                        &ep_plan_index,
                        episode_plan_id,
                        "skipped",
                        &dest_path.to_string_lossy(),
                        &msg,
                    )
                    .await;
                }
                report.items.push(LocalOrganizeItemResult {
                    source_path: video_path,
                    target_path: dest_path,
                    media_type: "movie".into(),
                    status: "skipped".into(),
                    sidecars_followed: 0,
                    message: msg,
                });
                continue;
            }

            if !effective_overwrite
                && dest_path.exists()
                && !is_same_local_file(&video_path, &dest_path)
            {
                let msg = format!(
                    "目标文件已存在且未开启覆盖，已跳过: {}",
                    dest_path.display()
                );
                report.skipped += 1;
                if !task.dry_run {
                    let _ = self
                        .record_local_result(
                            task_index as i64,
                            task,
                            "movie",
                            &file_name,
                            &video_path,
                            &dest_path,
                            file_size,
                            &parsed,
                            tmdb_match.as_ref(),
                            &new_name,
                            "skipped",
                            &msg,
                            pipeline_job_id,
                        )
                        .await;
                    mark_episode_plan_status(
                        &self.store,
                        &ep_plan_index,
                        episode_plan_id,
                        "skipped",
                        &dest_path.to_string_lossy(),
                        &msg,
                    )
                    .await;
                }
                report.items.push(LocalOrganizeItemResult {
                    source_path: video_path,
                    target_path: dest_path,
                    media_type: "movie".into(),
                    status: "skipped".into(),
                    sidecars_followed: 0,
                    message: msg,
                });
                continue;
            }

            if task.dry_run {
                claimed_targets.insert(dest_claim_key);
                report.succeeded += 1;
                report.movie_count += 1;
                report.items.push(LocalOrganizeItemResult {
                    source_path: video_path,
                    target_path: dest_path,
                    media_type: "movie".into(),
                    status: "success".into(),
                    sidecars_followed: 0,
                    message: "dry-run".into(),
                });
                continue;
            }

            match transfer_local_file_and_sidecars_async(
                video_path.clone(),
                dest_path.clone(),
                dest_root.clone(),
                mode,
                opts.cross_device_policy,
                opts.follow_sidecars,
                custom_subtitle_ext_set.clone(),
                effective_overwrite,
            )
            .await
            {
                Ok(sidecars) => {
                    claimed_targets.insert(dest_claim_key);
                    report.succeeded += 1;
                    report.movie_count += 1;
                    report.sidecars_followed += sidecars;
                    report
                        .strm_paths
                        .push(dest_path.to_string_lossy().into_owned());

                    let rec_id = self
                        .record_local_result(
                            task_index as i64,
                            task,
                            "movie",
                            &file_name,
                            &video_path,
                            &dest_path,
                            file_size,
                            &parsed,
                            tmdb_match.as_ref(),
                            &new_name,
                            "success",
                            mode.label(),
                            hint.map(|h| h.pipeline_job_id).unwrap_or(0),
                        )
                        .await;
                    let _ = self
                        .store
                        .upsert_organizer_record_meta(
                            rec_id,
                            &assessment.confidence,
                            &assessment.review_reason,
                            assessment.ambiguous_count,
                        )
                        .await;
                    mark_episode_plan_status(
                        &self.store,
                        &ep_plan_index,
                        episode_plan_id,
                        "completed",
                        &dest_path.to_string_lossy(),
                        "",
                    )
                    .await;

                    if task.metadata.enabled
                        && !opts.skip_metadata_scrape
                        && let Some(ref m) = tmdb_match
                    {
                        let _ = self
                            .scraper
                            .scrape_for_video(&task.metadata, m, &dest_path, &parsed)
                            .await;
                    }

                    report.items.push(LocalOrganizeItemResult {
                        source_path: video_path,
                        target_path: dest_path,
                        media_type: "movie".into(),
                        status: "success".into(),
                        sidecars_followed: sidecars,
                        message: mode.label().to_owned(),
                    });
                }
                Err(e) => {
                    let msg = e.to_string();
                    report.failed += 1;
                    report.errors.push(msg.clone());
                    let _ = self
                        .record_local_result(
                            task_index as i64,
                            task,
                            "movie",
                            &file_name,
                            &video_path,
                            &video_path,
                            file_size,
                            &parsed,
                            tmdb_match.as_ref(),
                            &new_name,
                            "failed",
                            &msg,
                            pipeline_job_id,
                        )
                        .await;
                    mark_episode_plan_status(
                        &self.store,
                        &ep_plan_index,
                        episode_plan_id,
                        "failed",
                        "",
                        &msg,
                    )
                    .await;
                }
            }
        }

        // Process TV Groups (with batch variety alignment!)
        'tv_groups: for (_group_key, mut group_items) in tv_groups {
            if report.cancelled || is_local_cancelled(cancel_ref) {
                report.cancelled = true;
                break;
            }
            if task.tv_dest_path.trim().is_empty() {
                report.skipped += group_items.len();
                continue;
            }
            group_items.sort_by(|a, b| a.video_path.cmp(&b.video_path));
            let first_parsed = group_items[0].parsed.clone();
            let mut tmdb_match = match self.resolve_match("tv", &first_parsed, hint).await {
                Ok(m) => m,
                Err(e) => {
                    let msg = format!("TMDB API 查询失败，已中止归档: {e}");
                    report.errors.push(msg.clone());
                    for staged in group_items {
                        let LocalStagedVideo {
                            video_path,
                            file_size,
                            parsed,
                            episode_plan_id,
                            ..
                        } = staged;
                        let file_name = video_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_owned();
                        report.processed += 1;
                        report.failed += 1;
                        if !task.dry_run {
                            let _ = self
                                .record_local_result(
                                    task_index as i64,
                                    task,
                                    "tv",
                                    &file_name,
                                    &video_path,
                                    &video_path,
                                    file_size,
                                    &parsed,
                                    None,
                                    "",
                                    "failed",
                                    &msg,
                                    pipeline_job_id,
                                )
                                .await;
                            mark_episode_plan_status(
                                &self.store,
                                &ep_plan_index,
                                episode_plan_id,
                                "failed",
                                "",
                                &msg,
                            )
                            .await;
                        }
                        report.items.push(LocalOrganizeItemResult {
                            source_path: video_path,
                            target_path: PathBuf::new(),
                            media_type: "tv".into(),
                            status: "failed".into(),
                            sidecars_followed: 0,
                            message: msg.clone(),
                        });
                    }
                    continue 'tv_groups;
                }
            };

            let parsed_batch: Vec<ParsedMedia> =
                group_items.iter().map(|s| s.parsed.clone()).collect();
            if let Some(ref mut m) = tmdb_match {
                self.tmdb.enrich_variety_seasons(m, &parsed_batch).await;
            }
            let aligned_batch =
                normalize_episode_sequence_for_match(&parsed_batch, tmdb_match.as_ref());

            let mut any_tv_ok = false;
            for (staged, mut ep) in group_items.into_iter().zip(aligned_batch) {
                let LocalStagedVideo {
                    video_path,
                    file_size,
                    episode_plan_id,
                    forced_lib_season,
                    forced_lib_episode,
                    ..
                } = staged;
                if let Some(ls) = forced_lib_season {
                    ep.season = Some(ls);
                    ep.season_explicit = true;
                }
                if let Some(le) = forced_lib_episode {
                    ep.episode = Some(le);
                }
                if is_local_cancelled(cancel_ref) {
                    report.cancelled = true;
                    if any_tv_ok {
                        report.tv_count += 1;
                    }
                    break 'tv_groups;
                }
                let file_name = video_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_owned();
                let archive_extra = should_archive_to_extras(&ep, &file_name);
                if !archive_extra
                    && (should_skip_episode(&ep) || is_extra_or_sample_video(&file_name))
                {
                    report.skipped += 1;
                    if !task.dry_run {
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
                if !archive_extra
                    && !is_parsed_episode(&ep, &file_name)
                    && forced_lib_episode.is_none()
                {
                    report.skipped += 1;
                    continue;
                }

                report.processed += 1;
                let assessment = assess_match_confidence_with_tmdb_configured(
                    tmdb_match.as_ref(),
                    &ep,
                    "tv",
                    file_size,
                    self.tmdb.is_configured(),
                );
                if assessment.needs_review {
                    report.needs_review += 1;
                    if !task.dry_run {
                        let rec_id = self
                            .record_local_result(
                                task_index as i64,
                                task,
                                "tv",
                                &file_name,
                                &video_path,
                                &video_path,
                                file_size,
                                &ep,
                                tmdb_match.as_ref(),
                                "",
                                "needs_review",
                                &assessment.review_reason,
                                pipeline_job_id,
                            )
                            .await;
                        let _ = self
                            .store
                            .upsert_organizer_record_meta(
                                rec_id,
                                &assessment.confidence,
                                &assessment.review_reason,
                                assessment.ambiguous_count,
                            )
                            .await;
                        mark_episode_plan_status(
                            &self.store,
                            &ep_plan_index,
                            episode_plan_id,
                            "needs_review",
                            "",
                            &assessment.review_reason,
                        )
                        .await;
                    }
                    report.items.push(LocalOrganizeItemResult {
                        source_path: video_path,
                        target_path: PathBuf::new(),
                        media_type: "tv".into(),
                        status: "needs_review".into(),
                        sidecars_followed: 0,
                        message: assessment.review_reason,
                    });
                    continue;
                }

                let plan = resolve_task_target_path_with_naming(
                    task,
                    &self.naming_policy,
                    movie_policy,
                    tv_policy,
                    "tv",
                    &ep,
                    tmdb_match.as_ref(),
                    &file_name,
                )?;
                let new_name = plan.target_name;
                let dest_root = PathBuf::from(task.tv_dest_path.trim());
                let dest_path = PathBuf::from(&plan.target_path);
                verify_local_dest_within_root(&dest_root, &dest_path)?;
                let dest_claim_key = normalize_local_target_claim_key(&dest_path);

                if claimed_targets.contains(&dest_claim_key) {
                    let msg = format!(
                        "同批次已有其他源文件映射到相同目标路径，已跳过避免互相覆盖: {}",
                        dest_path.display()
                    );
                    report.skipped += 1;
                    if !task.dry_run {
                        let _ = self
                            .record_local_result(
                                task_index as i64,
                                task,
                                "tv",
                                &file_name,
                                &video_path,
                                &dest_path,
                                file_size,
                                &ep,
                                tmdb_match.as_ref(),
                                &new_name,
                                "skipped",
                                &msg,
                                pipeline_job_id,
                            )
                            .await;
                        mark_episode_plan_status(
                            &self.store,
                            &ep_plan_index,
                            episode_plan_id,
                            "skipped",
                            &dest_path.to_string_lossy(),
                            &msg,
                        )
                        .await;
                    }
                    report.items.push(LocalOrganizeItemResult {
                        source_path: video_path,
                        target_path: dest_path,
                        media_type: "tv".into(),
                        status: "skipped".into(),
                        sidecars_followed: 0,
                        message: msg,
                    });
                    continue;
                }

                if !effective_overwrite
                    && dest_path.exists()
                    && !is_same_local_file(&video_path, &dest_path)
                {
                    let msg = format!(
                        "目标文件已存在且未开启覆盖，已跳过: {}",
                        dest_path.display()
                    );
                    report.skipped += 1;
                    if !task.dry_run {
                        let _ = self
                            .record_local_result(
                                task_index as i64,
                                task,
                                "tv",
                                &file_name,
                                &video_path,
                                &dest_path,
                                file_size,
                                &ep,
                                tmdb_match.as_ref(),
                                &new_name,
                                "skipped",
                                &msg,
                                pipeline_job_id,
                            )
                            .await;
                        mark_episode_plan_status(
                            &self.store,
                            &ep_plan_index,
                            episode_plan_id,
                            "skipped",
                            &dest_path.to_string_lossy(),
                            &msg,
                        )
                        .await;
                    }
                    report.items.push(LocalOrganizeItemResult {
                        source_path: video_path,
                        target_path: dest_path,
                        media_type: "tv".into(),
                        status: "skipped".into(),
                        sidecars_followed: 0,
                        message: msg,
                    });
                    continue;
                }

                if task.dry_run {
                    claimed_targets.insert(dest_claim_key);
                    report.succeeded += 1;
                    any_tv_ok = true;
                    report.items.push(LocalOrganizeItemResult {
                        source_path: video_path,
                        target_path: dest_path,
                        media_type: "tv".into(),
                        status: "success".into(),
                        sidecars_followed: 0,
                        message: "dry-run".into(),
                    });
                    continue;
                }

                match transfer_local_file_and_sidecars_async(
                    video_path.clone(),
                    dest_path.clone(),
                    dest_root.clone(),
                    mode,
                    opts.cross_device_policy,
                    opts.follow_sidecars,
                    custom_subtitle_ext_set.clone(),
                    effective_overwrite,
                )
                .await
                {
                    Ok(sidecars) => {
                        claimed_targets.insert(dest_claim_key);
                        report.succeeded += 1;
                        any_tv_ok = true;
                        report.sidecars_followed += sidecars;
                        report
                            .strm_paths
                            .push(dest_path.to_string_lossy().into_owned());

                        let rec_id = self
                            .record_local_result(
                                task_index as i64,
                                task,
                                "tv",
                                &file_name,
                                &video_path,
                                &dest_path,
                                file_size,
                                &ep,
                                tmdb_match.as_ref(),
                                &new_name,
                                "success",
                                mode.label(),
                                hint.map(|h| h.pipeline_job_id).unwrap_or(0),
                            )
                            .await;
                        let _ = self
                            .store
                            .upsert_organizer_record_meta(
                                rec_id,
                                &assessment.confidence,
                                &assessment.review_reason,
                                assessment.ambiguous_count,
                            )
                            .await;
                        mark_episode_plan_status(
                            &self.store,
                            &ep_plan_index,
                            episode_plan_id,
                            "completed",
                            &dest_path.to_string_lossy(),
                            "",
                        )
                        .await;

                        if task.metadata.enabled
                            && !opts.skip_metadata_scrape
                            && let Some(ref m) = tmdb_match
                        {
                            let _ = self
                                .scraper
                                .scrape_for_video(&task.metadata, m, &dest_path, &ep)
                                .await;
                        }

                        report.items.push(LocalOrganizeItemResult {
                            source_path: video_path,
                            target_path: dest_path,
                            media_type: "tv".into(),
                            status: "success".into(),
                            sidecars_followed: sidecars,
                            message: mode.label().to_owned(),
                        });
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        report.failed += 1;
                        report.errors.push(msg.clone());
                        let _ = self
                            .record_local_result(
                                task_index as i64,
                                task,
                                "tv",
                                &file_name,
                                &video_path,
                                &video_path,
                                file_size,
                                &ep,
                                tmdb_match.as_ref(),
                                &new_name,
                                "failed",
                                &msg,
                                pipeline_job_id,
                            )
                            .await;
                        mark_episode_plan_status(
                            &self.store,
                            &ep_plan_index,
                            episode_plan_id,
                            "failed",
                            "",
                            &msg,
                        )
                        .await;
                    }
                }
            }
            if any_tv_ok {
                report.tv_count += 1;
            }
        }

        // Optional cleanup of empty source subdirectories (never removes `src_root` itself;
        // skipped when cancelled, and restricted to selected/snapshot dirs when boundary scoping is active)
        if !report.cancelled
            && !task.dry_run
            && opts.clean_empty_source_dirs
            && mode == LocalTransferMode::Move
        {
            let clean_src_root = src_root.clone();
            let clean_only_paths = norm_only_paths.clone();
            let clean_snapshot_entries = snapshot_boundary_entries.clone();
            let removed = tokio::task::spawn_blocking(move || {
                let mut count = 0usize;
                if selective_mode {
                    if let Some(ref paths) = clean_only_paths {
                        for p_str in paths {
                            let p = Path::new(p_str);
                            if p.is_dir() && p != clean_src_root {
                                count += cleanup_empty_subdirs(p);
                            }
                        }
                    }
                } else if !clean_snapshot_entries.is_empty() {
                    for entry in &clean_snapshot_entries {
                        let candidate = if Path::new(entry).is_absolute() {
                            PathBuf::from(entry)
                        } else {
                            clean_src_root.join(entry)
                        };
                        if candidate.is_dir() && candidate != clean_src_root {
                            count += cleanup_empty_subdirs(&candidate);
                            if std::fs::remove_dir(&candidate).is_ok() {
                                count += 1;
                            }
                        }
                    }
                } else {
                    count = cleanup_empty_subdirs(&clean_src_root);
                }
                count
            })
            .await
            .unwrap_or(0);
            report.empty_dirs_removed += removed;
        }

        if active_snapshot_id > 0 && !report.cancelled && !task.dry_run {
            if report.failed == 0 {
                let _ = self
                    .store
                    .complete_share_transfer_snapshot(
                        active_snapshot_id,
                        "",
                        report.skipped as i64,
                        report.succeeded as i64,
                    )
                    .await;
            } else {
                let _ = self
                    .store
                    .fail_share_transfer_snapshot(active_snapshot_id)
                    .await;
            }
        }

        let event_topic = if report.cancelled {
            "organize.local.cancelled"
        } else {
            "organize.local.completed"
        };
        self.events.publish(
            event_topic,
            serde_json::json!({
                "task_name": task.name,
                "mode": mode.label(),
                "succeeded": report.succeeded,
                "skipped": report.skipped,
                "needs_review": report.needs_review,
                "failed": report.failed,
                "cancelled": report.cancelled,
            }),
        );

        Ok(report)
    }

    /// Manually reorganize an existing local `organizer_records` entry:
    /// locates file (`current_path` -> `target_path` -> `original_path`), transfers/moves it
    /// (with EXDEV atomic copy+remove fallback), follows sidecar subtitles, refreshes NFO/artwork,
    /// updates DB record + locked meta + manual correction memory, and returns [`ReorganizeResult`]
    /// carrying both `old_path` and `new_path` so `hexgate-server` can prune old `.strm` and trigger incremental STRM.
    pub async fn reorganize_local_record(
        &self,
        record_id: i64,
        task: &OrganizerTaskConfig,
        movie_policy: &CategoryPolicyConfig,
        tv_policy: &CategoryPolicyConfig,
        req: &ManualReorganizeRequest,
    ) -> Result<ReorganizeResult> {
        let rec = self
            .store
            .get_organizer_record(record_id)
            .await?
            .ok_or_else(|| HexError::NotFound(format!("organizer record {record_id} not found")))?;

        let (src_path, was_original_only) = resolve_local_record_path(&rec)?;
        if src_path.is_dir() {
            return Err(HexError::InvalidInput(format!(
                "当前路径是目录: {}",
                src_path.display()
            )));
        }

        let old_path = clean_local_path(&src_path.to_string_lossy());
        let old_name = src_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(rec.original_name.as_str())
            .to_owned();

        let mut parsed = parse_media_filename(&old_name);
        if parsed.title.trim().is_empty() {
            parsed = parse_media_filename(&rec.original_name);
        }
        if let Some(s) = req.season {
            parsed.season = Some(s);
            parsed.season_explicit = true;
            parsed.kind = Some(MediaKind::Tv);
        }
        if let Some(e) = req.episode {
            parsed.episode = Some(e);
            parsed.kind = Some(MediaKind::Tv);
            if parsed.season.is_none() && !has_explicit_season_marker(&old_name) {
                parsed.season = Some(if rec.season > 0 { rec.season as i32 } else { 1 });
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
        if media_type == "tv" && parsed.episode.unwrap_or(0) <= 0 {
            if rec.episode > 0 {
                parsed.episode = Some(rec.episode as i32);
                if parsed.season.is_none() {
                    parsed.season = Some(if rec.season > 0 { rec.season as i32 } else { 1 });
                }
            } else {
                return Err(HexError::InvalidInput("剧集必须填写集数".into()));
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

        let title = if !tmdb_match.title.trim().is_empty() {
            tmdb_match.title.trim()
        } else if !req.corrected_title.trim().is_empty() {
            req.corrected_title.trim()
        } else {
            parsed.title.as_str()
        };
        let year = tmdb_match.year.or(parsed.year);
        let src_name_for_ext = src_path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&rec.original_name);

        if media_type == "movie" && task.movie_dest_path.trim().is_empty() {
            return Err(HexError::Config("整理任务未配置电影目标目录".into()));
        }
        if media_type != "movie" && task.tv_dest_path.trim().is_empty() {
            return Err(HexError::Config("整理任务未配置剧集目标目录".into()));
        }
        let plan = resolve_task_target_path_with_naming(
            task,
            &self.naming_policy,
            movie_policy,
            tv_policy,
            &media_type,
            &parsed,
            Some(&tmdb_match),
            src_name_for_ext,
        )?;
        let dest_root = PathBuf::from(if media_type == "movie" {
            task.movie_dest_path.trim()
        } else {
            task.tv_dest_path.trim()
        });
        let (dest_path, new_name) = (PathBuf::from(&plan.target_path), plan.target_name);
        verify_local_dest_within_root(&dest_root, &dest_path)?;

        // Already-organized files in the library are moved (with EXDEV copy+remove fallback) so
        // the old wrongly-named file isn't left behind; untouched original inbox files honor `local_mode`.
        let effective_mode = if was_original_only {
            LocalTransferMode::parse(&task.local_mode)?
        } else {
            LocalTransferMode::Move
        };

        // Never silently overwrite a different existing library file during manual reorganize.
        if dest_path.exists() && !is_same_local_file(&src_path, &dest_path) {
            return Err(HexError::InvalidInput(format!(
                "目标路径已存在不同文件，拒绝覆盖: {}",
                dest_path.display()
            )));
        }

        let transfer_res = transfer_local_file_and_sidecars_async(
            src_path.clone(),
            dest_path.clone(),
            dest_root.clone(),
            effective_mode,
            CrossDevicePolicy::CopyFallback,
            true,
            HashSet::new(),
            true,
        )
        .await;
        if let Err(e) = transfer_res {
            let msg = format!("手动{}失败: {e}", effective_mode.label());
            let _ = self
                .store
                .update_organizer_record_reorganized(
                    record_id,
                    &old_path,
                    &rec.target_name,
                    &rec.target_path,
                    rec.tmdb_id,
                    &rec.tmdb_title,
                    rec.season,
                    rec.episode,
                    "failed",
                    &msg,
                )
                .await;
            return Err(e);
        }

        // If relocating inside the media destination directory, prune empty old media folder cleanly
        if !was_original_only
            && effective_mode == LocalTransferMode::Move
            && let Some(old_parent) = src_path.parent()
            && old_parent != dest_path.parent().unwrap_or(old_parent)
        {
            let dest_roots: Vec<PathBuf> = [task.movie_dest_path.trim(), task.tv_dest_path.trim()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
            let old_parent_owned = old_parent.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                let mut cur = Some(old_parent_owned.as_path());
                while let Some(dir) = cur {
                    if dest_roots.iter().any(|r| r == dir) {
                        break;
                    }
                    if !dest_roots.iter().any(|r| dir.starts_with(r)) {
                        break;
                    }
                    if std::fs::remove_dir(dir).is_err() {
                        break;
                    }
                    cur = dir.parent();
                }
            })
            .await;
        }

        let new_path_str = clean_local_path(&dest_path.to_string_lossy());
        let season_i64 = parsed.season.unwrap_or(0) as i64;
        let episode_i64 = parsed.episode.unwrap_or(0) as i64;
        let final_title = title.to_owned();
        let final_year = year.map(|y| y as i64).unwrap_or(rec.tmdb_year);

        self.store
            .update_organizer_record_reorganized_full(
                record_id,
                &media_type,
                &new_path_str,
                &new_name,
                &new_path_str,
                req.tmdb_id,
                &final_title,
                final_year,
                season_i64,
                episode_i64,
                &rec.remote_file_id,
                &rec.pick_code,
                &rec.sha1,
                rec.file_size,
                "success",
                "手动重新整理完成",
            )
            .await?;

        let _ = self
            .store
            .upsert_organizer_record_meta(record_id, CONFIDENCE_LOCKED, "", 0)
            .await;

        let corr_title = if !parsed.title.trim().is_empty() {
            parsed.title.as_str()
        } else {
            rec.original_name.as_str()
        };
        let norm_corr = normalize_organizer_correction_title(corr_title);
        if !norm_corr.is_empty() && req.tmdb_id > 0 {
            let _ = self
                .store
                .upsert_organizer_correction(
                    &norm_corr,
                    parsed.year.unwrap_or(0) as i64,
                    &media_type,
                    rec.tmdb_id,
                    req.tmdb_id,
                    &final_title,
                )
                .await;
        }

        if task.metadata.enabled {
            let _ = self
                .scraper
                .scrape_for_video(&task.metadata, &tmdb_match, &dest_path, &parsed)
                .await;
        }

        self.events.publish(
            "organize.local.reorganized",
            serde_json::json!({
                "record_id": record_id,
                "old_path": old_path,
                "new_path": new_path_str,
                "tmdb_id": req.tmdb_id,
                "media_type": media_type,
            }),
        );

        Ok(ReorganizeResult {
            record_id,
            old_path,
            new_path: new_path_str,
            old_name,
            new_name,
            media_type,
            tmdb_id: req.tmdb_id,
            tmdb_title: final_title,
            tmdb_year: final_year,
            season: season_i64,
            episode: episode_i64,
            pick_code: String::new(),
            remote_file_id: String::new(),
            status: "success".to_owned(),
        })
    }

    async fn resolve_match(
        &self,
        media_type: &str,
        parsed: &ParsedMedia,
        hint: Option<&MediaHint>,
    ) -> Result<Option<TmdbMatch>> {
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
                            tracing::warn!(
                                tmdb_id = ctx.tmdb_id,
                                media_type = %ctx.media_type,
                                subscription_id = ctx.subscription_id,
                                error = %e,
                                "TMDB get_by_id failed for locked media context in localtask; falling back to persisted metadata"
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
                crate::engine::hydrate_tmdb_match_from_store(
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

        // Human correction table
        let norm_title = normalize_organizer_correction_title(&parsed.title);
        if !norm_title.is_empty()
            && let Ok(Some(corr)) = self
                .store
                .find_organizer_correction(&norm_title, parsed.year.unwrap_or(0) as i64, media_type)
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
                crate::engine::hydrate_tmdb_match_from_store(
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

        // Explicit `{tmdb-123}` tag in filename/path
        if let Some(tid) = parsed.tmdb_id_hint
            && self.tmdb.is_configured()
            && let Some(mut m) = self.tmdb.get_by_id(media_type, tid).await?
        {
            m.confidence = CONFIDENCE_LOCKED.to_owned();
            return Ok(Some(m));
        }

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

        // Douban fallback for CJK titles
        if contains_cjk(&parsed.title)
            && let Ok(Some(subj)) = self.douban.search_subject(&parsed.title, media_type).await
        {
            let y = parsed.year.or(subj.year);
            for cand in [subj.original_title.as_str(), subj.title.as_str()] {
                let c = cand.trim();
                if c.is_empty() || normalized_tmdb_title(c) == normalized_tmdb_title(&parsed.title)
                {
                    continue;
                }
                if let Some(mut m) = self.tmdb.search(media_type, c, y).await? {
                    m.confidence = CONFIDENCE_DOUBAN_FALLBACK.to_owned();
                    return Ok(Some(m));
                }
            }
        }

        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_local_result(
        &self,
        task_index: i64,
        task: &OrganizerTaskConfig,
        media_type: &str,
        original_name: &str,
        original_path: &Path,
        current_path: &Path,
        file_size: i64,
        parsed: &ParsedMedia,
        tmdb: Option<&TmdbMatch>,
        target_name: &str,
        status: &str,
        message: &str,
        pipeline_job_id: i64,
    ) -> i64 {
        let orig_str = clean_local_path(&original_path.to_string_lossy());
        let cur_str = clean_local_path(&current_path.to_string_lossy());
        // For skipped conflict records, the untouched file still resides at `original_path`
        // while `target_path` records the intended library destination.
        let stored_current = if status == "skipped" {
            orig_str.clone()
        } else {
            cur_str.clone()
        };
        self.store
            .insert_organizer_record(&OrganizerRecordRow {
                id: 0,
                pipeline_job_id,
                task_index,
                task_name: task.name.clone(),
                media_type: media_type.to_owned(),
                status: status.to_owned(),
                original_name: original_name.to_owned(),
                original_path: orig_str,
                current_path: stored_current,
                remote_file_id: String::new(),
                pick_code: String::new(),
                sha1: String::new(),
                file_size,
                target_name: target_name.to_owned(),
                target_path: cur_str,
                tmdb_id: tmdb.map(|m| m.tmdb_id).unwrap_or(0),
                tmdb_title: tmdb
                    .map(|m| m.title.clone())
                    .unwrap_or_else(|| parsed.title.clone()),
                tmdb_year: tmdb.and_then(|m| m.year).or(parsed.year).unwrap_or(0) as i64,
                season: parsed.season.unwrap_or(0) as i64,
                episode: parsed.episode.unwrap_or(0) as i64,
                quality: parsed.resolution.clone(),
                source: parsed.source.clone(),
                video_codec: parsed.video_codec.clone(),
                message: message.to_owned(),
                manual_override: false,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap_or(0)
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
}

// =============================================================================
// Filesystem Primitives (Move / Hardlink / Atomic Copy / Sidecars / Empty Dir Cleanup)
// =============================================================================

pub fn transfer_local_file(
    src: &Path,
    dst: &Path,
    mode: LocalTransferMode,
    cross_device: CrossDevicePolicy,
) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(HexError::Io)?;
    }
    if src == dst {
        return Ok(());
    }
    if is_same_inode(src, dst) {
        let nlink = file_nlink(src);
        let canon_src = std::fs::canonicalize(src).ok();
        let canon_dst = std::fs::canonicalize(dst).ok();
        let canon_differs = match (&canon_src, &canon_dst) {
            (Some(cs), Some(cd)) => cs != cd,
            _ => false,
        };
        if mode == LocalTransferMode::Move {
            // ONLY remove `src` when it is genuinely a separate hardlink (`nlink > 1`)
            // pointing to a different canonical directory entry than `dst`.
            if nlink > 1 && canon_differs {
                return std::fs::remove_file(src).map_err(HexError::Io);
            }
            // Same directory entry on a case-insensitive filesystem (e.g. macOS APFS
            // `inception.mkv` -> `Inception.mkv`): perform a safe two-step sibling rename
            // so the casing updates without EVER deleting the sole copy of the file.
            let same_parent = match (
                src.parent().and_then(|p| std::fs::canonicalize(p).ok()),
                dst.parent().and_then(|p| std::fs::canonicalize(p).ok()),
            ) {
                (Some(sp), Some(dp)) => sp == dp,
                _ => src.parent() == dst.parent(),
            };
            if same_parent
                && let (Some(sn), Some(dn)) = (
                    src.file_name().and_then(|s| s.to_str()),
                    dst.file_name().and_then(|s| s.to_str()),
                )
                && sn != dn
                && sn.to_lowercase() == dn.to_lowercase()
            {
                let parent = dst.parent().unwrap_or_else(|| Path::new("."));
                let seq = COPY_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let tmp_path = parent.join(format!(
                    ".hexgate-case-rename-{}-{seq}.tmp",
                    std::process::id()
                ));
                std::fs::rename(src, &tmp_path).map_err(HexError::Io)?;
                if let Err(e) = std::fs::rename(&tmp_path, dst) {
                    let _ = std::fs::rename(&tmp_path, src);
                    return Err(HexError::Io(e));
                }
            }
        }
        return Ok(());
    }
    match mode {
        LocalTransferMode::Move => match std::fs::rename(src, dst) {
            Ok(()) => Ok(()),
            Err(e) if is_cross_device_err(&e) => {
                atomic_copy_file(src, dst)?;
                std::fs::remove_file(src).map_err(HexError::Io)
            }
            Err(e) => Err(HexError::Io(e)),
        },
        LocalTransferMode::Hardlink => {
            if dst.is_dir() {
                return Err(HexError::InvalidInput(format!(
                    "目标路径已存在且是目录: {}",
                    dst.display()
                )));
            }
            if dst.exists() || dst.symlink_metadata().is_ok() {
                let parent = dst.parent().unwrap_or_else(|| Path::new("."));
                let seq = COPY_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let tmp_name = format!(".hexgate-hl-{}-{seq}.tmp", std::process::id());
                let tmp_path = parent.join(tmp_name);
                match std::fs::hard_link(src, &tmp_path) {
                    Ok(()) => std::fs::rename(&tmp_path, dst).map_err(|e| {
                        let _ = std::fs::remove_file(&tmp_path);
                        HexError::Io(e)
                    }),
                    Err(e) if is_cross_device_err(&e) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        match cross_device {
                            CrossDevicePolicy::CopyFallback => atomic_copy_file(src, dst),
                            CrossDevicePolicy::Error => Err(HexError::Io(e)),
                        }
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        Err(HexError::Io(e))
                    }
                }
            } else {
                match std::fs::hard_link(src, dst) {
                    Ok(()) => Ok(()),
                    Err(e) if is_cross_device_err(&e) => match cross_device {
                        CrossDevicePolicy::CopyFallback => atomic_copy_file(src, dst),
                        CrossDevicePolicy::Error => Err(HexError::Io(e)),
                    },
                    Err(e) => Err(HexError::Io(e)),
                }
            }
        }
        LocalTransferMode::Copy => atomic_copy_file(src, dst),
    }
}

pub fn atomic_copy_file(src: &Path, dst: &Path) -> Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(HexError::Io)?;
    let seq = COPY_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".hexgate-cp-{}-{seq}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);
    if let Err(e) = std::fs::copy(src, &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(HexError::Io(e));
    }
    std::fs::rename(&tmp_path, dst).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        HexError::Io(e)
    })
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_nearest_existing(path: &Path) -> Result<PathBuf> {
    let mut cur = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&cur) {
            Ok(mut canon) => {
                for part in tail.into_iter().rev() {
                    canon.push(part);
                }
                return Ok(canon);
            }
            Err(_) => {
                let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                    if path.is_relative()
                        && let Ok(cwd) = std::env::current_dir()
                    {
                        let mut canon = std::fs::canonicalize(&cwd).unwrap_or(cwd);
                        for part in tail.into_iter().rev() {
                            canon.push(part);
                        }
                        return Ok(canon);
                    }
                    return Err(HexError::InvalidInput(format!(
                        "无法解析目标路径父目录: {}",
                        path.display()
                    )));
                };
                tail.push(name);
                if !cur.pop() || cur.as_os_str().is_empty() {
                    if path.is_relative()
                        && let Ok(cwd) = std::env::current_dir()
                    {
                        let mut canon = std::fs::canonicalize(&cwd).unwrap_or(cwd);
                        for part in tail.into_iter().rev() {
                            canon.push(part);
                        }
                        return Ok(canon);
                    }
                    if let Ok(mut canon) = std::fs::canonicalize(Path::new("/")) {
                        for part in tail.into_iter().rev() {
                            canon.push(part);
                        }
                        return Ok(canon);
                    }
                    return Err(HexError::InvalidInput(format!(
                        "无法解析目标路径父目录: {}",
                        path.display()
                    )));
                }
            }
        }
    }
}

/// Verify that `dest_path` (both lexically and after canonicalizing its existing ancestor chain
/// and any symlink) stays strictly inside the configured `dest_root`.
pub fn verify_local_dest_within_root(dest_root: &Path, dest_path: &Path) -> Result<()> {
    if dest_root.as_os_str().is_empty() {
        return Err(HexError::Config("整理任务目标根目录不能为空".into()));
    }
    if dest_path.to_string_lossy().contains('\0')
        || dest_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(HexError::InvalidInput(format!(
            "目标路径包含非法越界片段: {}",
            dest_path.display()
        )));
    }
    let norm_root = normalize_lexical_path(dest_root);
    let norm_dest = normalize_lexical_path(dest_path);
    if norm_dest == norm_root || !norm_dest.starts_with(&norm_root) {
        return Err(HexError::InvalidInput(format!(
            "目标路径超出配置目标目录 {}: {}",
            dest_root.display(),
            dest_path.display()
        )));
    }
    let canon_root = canonicalize_nearest_existing(&norm_root)?;
    let canon_dest = canonicalize_nearest_existing(&norm_dest)?;
    if canon_dest == canon_root || !canon_dest.starts_with(&canon_root) {
        return Err(HexError::InvalidInput(format!(
            "目标路径解析后超出配置目标目录 {}: {}",
            dest_root.display(),
            dest_path.display()
        )));
    }
    if let Ok(sym) = std::fs::symlink_metadata(&norm_dest)
        && sym.file_type().is_symlink()
    {
        let canon_link = std::fs::canonicalize(&norm_dest).map_err(|_| {
            HexError::InvalidInput(format!(
                "目标路径为无法解析的符号链接，拒绝写入: {}",
                dest_path.display()
            ))
        })?;
        if canon_link == canon_root || !canon_link.starts_with(&canon_root) {
            return Err(HexError::InvalidInput(format!(
                "目标符号链接指向配置目录外，拒绝写入: {}",
                dest_path.display()
            )));
        }
    }
    Ok(())
}

fn normalize_local_target_claim_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase()
}

#[allow(clippy::too_many_arguments)]
async fn transfer_local_file_and_sidecars_async(
    src: PathBuf,
    dst: PathBuf,
    dest_root: PathBuf,
    mode: LocalTransferMode,
    cross_device: CrossDevicePolicy,
    follow_sidecars: bool,
    extra_exts: HashSet<String>,
    overwrite_existing: bool,
) -> Result<usize> {
    tokio::task::spawn_blocking(move || {
        verify_local_dest_within_root(&dest_root, &dst)?;
        transfer_local_file(&src, &dst, mode, cross_device)?;
        let sidecars = if follow_sidecars {
            follow_sidecar_files_with_exts(
                &src,
                &dst,
                mode,
                cross_device,
                &extra_exts,
                overwrite_existing,
            )
        } else {
            0
        };
        Ok(sidecars)
    })
    .await
    .map_err(|e| HexError::Other(format!("local transfer task join error: {e}")))?
}

/// Move/hardlink/copy matching sidecar files (subtitles `.zh.srt`/`.chs.ass`, `.nfo`, etc.)
/// alongside the renamed main video, preserving language/track suffixes.
pub fn follow_sidecar_files(
    src_video: &Path,
    dst_video: &Path,
    mode: LocalTransferMode,
    cross_device: CrossDevicePolicy,
) -> usize {
    follow_sidecar_files_with_exts(
        src_video,
        dst_video,
        mode,
        cross_device,
        &HashSet::new(),
        false,
    )
}

/// Move/hardlink/copy matching sidecar files alongside the renamed main video using
/// optional normalized custom subtitle extensions (empty set falls back to built-in sidecar list).
/// When `overwrite_existing` is `false`, any pre-existing destination sidecar is preserved.
pub fn follow_sidecar_files_with_exts(
    src_video: &Path,
    dst_video: &Path,
    mode: LocalTransferMode,
    cross_device: CrossDevicePolicy,
    custom_subtitle_exts: &HashSet<String>,
    overwrite_existing: bool,
) -> usize {
    let (Some(src_dir), Some(dst_dir)) = (src_video.parent(), dst_video.parent()) else {
        return 0;
    };
    let (Some(src_stem), Some(dst_stem)) = (
        src_video.file_stem().and_then(|s| s.to_str()),
        dst_video.file_stem().and_then(|s| s.to_str()),
    ) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(src_dir) else {
        return 0;
    };

    let mut followed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() || path == src_video {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_sidecar_file_with_subtitle_exts(name, custom_subtitle_exts) {
            continue;
        }
        let Some(suffix) = strip_prefix_case_insensitive(name, src_stem) else {
            continue;
        };
        if !suffix.starts_with('.') {
            continue;
        }
        let dst_sidecar = dst_dir.join(format!("{dst_stem}{suffix}"));
        if !overwrite_existing && (dst_sidecar.exists() || dst_sidecar.symlink_metadata().is_ok()) {
            continue;
        }
        if transfer_local_file(&path, &dst_sidecar, mode, cross_device).is_ok() {
            followed += 1;
        }
    }
    followed
}

/// Safely strip a case-insensitive prefix from `text` on exact Unicode char boundaries.
/// Handles multi-byte case expansions such as Turkish `'İ'` -> `"i\u{307}"` without panicking.
fn strip_prefix_case_insensitive<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut prefix_lc = prefix.chars().flat_map(char::to_lowercase);
    let mut pending_text_lc: VecDeque<char> = VecDeque::new();
    let mut text_indices = text.char_indices();
    let mut byte_pos = 0usize;

    for p_ch in &mut prefix_lc {
        while pending_text_lc.is_empty() {
            let (idx, t_ch) = text_indices.next()?;
            byte_pos = idx + t_ch.len_utf8();
            pending_text_lc.extend(t_ch.to_lowercase());
        }
        if pending_text_lc.pop_front()? != p_ch {
            return None;
        }
    }

    if !pending_text_lc.is_empty() {
        return None;
    }
    text.get(byte_pos..)
}

/// Recursively remove empty subdirectories underneath `root` (never removes `root` itself).
pub fn cleanup_empty_subdirs(root: &Path) -> usize {
    cleanup_empty_subdirs_inner(root, true)
}

fn cleanup_empty_subdirs_inner(dir: &Path, is_root: bool) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    let mut has_remaining = false;
    let mut ignored_files: Vec<PathBuf> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            has_remaining = true;
            continue;
        };
        // Never follow symlinks during recursive directory cleanup.
        if ft.is_symlink() {
            has_remaining = true;
            continue;
        }
        if ft.is_dir() {
            removed += cleanup_empty_subdirs_inner(&path, false);
            if path.exists() {
                has_remaining = true;
            }
        } else {
            let name = entry.file_name();
            if should_ignore_local_entry_name(&name.to_string_lossy()) {
                ignored_files.push(path);
            } else {
                has_remaining = true;
            }
        }
    }
    if !is_root && !has_remaining {
        // Remove ignored OS metadata files (e.g. `.DS_Store`, `Thumbs.db`) before rmdir.
        for f in ignored_files {
            let _ = std::fs::remove_file(f);
        }
        if std::fs::remove_dir(dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn resolve_local_record_path(record: &OrganizerRecordRow) -> Result<(PathBuf, bool)> {
    let orig_norm = normalize_local_match_path(&record.original_path);
    let mut last_candidate: Option<String> = None;
    for raw in [
        record.current_path.as_str(),
        record.target_path.as_str(),
        record.original_path.as_str(),
    ] {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        last_candidate = Some(trimmed.to_owned());
        let p = PathBuf::from(trimmed);
        if p.exists() {
            let norm = normalize_local_match_path(trimmed);
            let is_original_only = !orig_norm.is_empty() && norm == orig_norm;
            return Ok((p, is_original_only));
        }
    }
    match last_candidate {
        Some(p) => Err(HexError::NotFound(format!("file not found: {p}"))),
        None => Err(HexError::NotFound(
            "file not found: empty local record path".into(),
        )),
    }
}

fn extract_snapshot_boundary_entries(
    top_level_json: &str,
    files_json: &str,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let push_entry = |raw: &str, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        let replaced = raw.trim().replace('\\', "/");
        let cleaned = if replaced.starts_with('/') {
            normalize_local_match_path(&replaced)
        } else {
            replaced.trim_matches('/').to_owned()
        };
        if !cleaned.is_empty() && cleaned != "/" && seen.insert(cleaned.clone()) {
            out.push(cleaned);
        }
    };

    let trimmed_top = top_level_json.trim();
    if !trimmed_top.is_empty() {
        let items: Vec<String> = serde_json::from_str(trimmed_top).map_err(|e| {
            HexError::InvalidInput(format!("解析本地快照 top_level_json 失败: {e}"))
        })?;
        for item in items {
            push_entry(&item, &mut out, &mut seen);
        }
    }

    if out.is_empty() {
        let trimmed_files = files_json.trim();
        if !trimmed_files.is_empty()
            && let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(trimmed_files)
        {
            for val in values {
                if let Some(s) = val.as_str() {
                    push_entry(s, &mut out, &mut seen);
                } else if let Some(obj) = val.as_object() {
                    if let Some(p) = obj.get("path").and_then(|v| v.as_str()) {
                        push_entry(p, &mut out, &mut seen);
                    } else if let Some(n) = obj.get("name").and_then(|v| v.as_str()) {
                        push_entry(n, &mut out, &mut seen);
                    }
                }
            }
        }
    }

    Ok(out)
}

fn matches_local_snapshot_boundary(
    src_root: &Path,
    video_path: &Path,
    boundary_entries: &[String],
) -> bool {
    let norm_video = normalize_local_match_path(&video_path.to_string_lossy());
    let canon_video = std::fs::canonicalize(video_path)
        .ok()
        .map(|p| normalize_local_match_path(&p.to_string_lossy()));
    let rel_video = video_path
        .strip_prefix(src_root)
        .ok()
        .map(|p| normalize_local_match_path(&p.to_string_lossy()));

    for entry in boundary_entries {
        if entry.starts_with('/') {
            let norm_entry = normalize_local_match_path(entry);
            if norm_video == norm_entry || norm_video.starts_with(&format!("{norm_entry}/")) {
                return true;
            }
            if let Some(ref cv) = canon_video {
                let canon_entry = std::fs::canonicalize(entry)
                    .ok()
                    .map(|p| normalize_local_match_path(&p.to_string_lossy()))
                    .unwrap_or_else(|| norm_entry.clone());
                if cv == &canon_entry || cv.starts_with(&format!("{canon_entry}/")) {
                    return true;
                }
            }
            continue;
        }

        let clean_rel = entry.trim_matches('/');
        if let Some(ref rv) = rel_video
            && (rv == clean_rel || rv.starts_with(&format!("{clean_rel}/")))
        {
            return true;
        }
        let joined = normalize_local_match_path(&src_root.join(clean_rel).to_string_lossy());
        if norm_video == joined || norm_video.starts_with(&format!("{joined}/")) {
            return true;
        }
    }
    false
}

fn parse_local_video_with_context(video_path: &Path) -> ParsedMedia {
    let file_name = video_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if is_video_file(file_name) {
        return parse_media_with_context(&video_path.to_string_lossy());
    }
    // For custom video extensions outside the built-in KNOWN_MEDIA_EXTS table, parse with a
    // temporary `.mkv` extension so stems/bare-numeric episodes extract cleanly, then restore.
    let actual_ext = video_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    let virtual_path = video_path.with_extension("mkv");
    let mut parsed = parse_media_with_context(&virtual_path.to_string_lossy());
    parsed.ext = actual_ext;
    parsed.raw_name = file_name.to_owned();
    parsed
}

fn collect_local_videos(
    dir: &Path,
    min_video_size_mb: u64,
    custom_video_exts: &HashSet<String>,
    cancel: Option<&Arc<AtomicBool>>,
    out: &mut Vec<(PathBuf, i64)>,
) -> Result<bool> {
    if is_local_cancelled(cancel) {
        return Ok(true);
    }
    let min_bytes = (min_video_size_mb * 1024 * 1024) as i64;
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(HexError::Io)?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        if is_local_cancelled(cancel) {
            return Ok(true);
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if should_ignore_local_entry_name(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            let _ = is_generic_container_dir(&name); // descend into all dirs recursively
            if collect_local_videos(&path, min_video_size_mb, custom_video_exts, cancel, out)? {
                return Ok(true);
            }
        } else if ft.is_file() && is_video_file_with_exts(&name, custom_video_exts) {
            let size = entry.metadata().map(|m| m.len() as i64).unwrap_or(0);
            if min_bytes > 0 && size > 0 && size < min_bytes {
                continue;
            }
            out.push((path, size));
        }
    }
    Ok(false)
}

fn is_cross_device_err(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    matches!(err.raw_os_error(), Some(18)) // EXDEV on Unix/macOS
}

#[cfg(unix)]
fn is_same_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_same_inode(_a: &Path, _b: &Path) -> bool {
    false
}

#[cfg(unix)]
fn file_nlink(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|m| m.nlink()).unwrap_or(0)
}

#[cfg(not(unix))]
fn file_nlink(_path: &Path) -> u64 {
    0
}

fn is_same_local_file(a: &Path, b: &Path) -> bool {
    if a == b || is_same_inode(a, b) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn clean_local_path(raw: &str) -> String {
    raw.trim().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_core::CategoryPolicyConfig;
    use hexgate_db::Database;

    #[tokio::test]
    async fn organizes_local_hardlink_move_with_sidecars_skip_index_and_empty_dir_cleanup() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("inbox");
        let movie_src = src_dir.join("Inception.2010.2160p");
        let tv_src = src_dir.join("Severance (2022)").join("Season 1");
        let movie_dst = tmp_root.join("movies");
        let tv_dst = tmp_root.join("tv");
        std::fs::create_dir_all(&movie_src).unwrap();
        std::fs::create_dir_all(&tv_src).unwrap();

        std::fs::write(
            movie_src.join("Inception.2010.2160p.HEVC.mkv"),
            b"movie-data",
        )
        .unwrap();
        std::fs::write(
            movie_src.join("Inception.2010.2160p.HEVC.zh.srt"),
            b"sub-data",
        )
        .unwrap();
        std::fs::write(tv_src.join("01.1080p.mkv"), b"ep1-data").unwrap();
        std::fs::write(tv_src.join("01.1080p.chs.ass"), b"ass-data").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let org = LocalOrganizer::new(
            db.store().clone(),
            EventBus::new(16),
            Arc::new(TmdbClient::new("", "zh-CN")),
            Arc::new(DoubanClient::new()),
        );

        let task = OrganizerTaskConfig {
            name: "local-hardlink".into(),
            task_type: "local".into(),
            local_mode: "hardlink".into(),
            source_path: src_dir.to_string_lossy().into_owned(),
            movie_dest_path: movie_dst.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };

        let rep = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(rep.succeeded, 2);
        assert_eq!(rep.sidecars_followed, 2);
        assert!(
            movie_dst
                .join("Inception (2010)/Inception (2010).mkv")
                .exists()
        );
        assert!(
            movie_dst
                .join("Inception (2010)/Inception (2010).zh.srt")
                .exists()
        );
        assert!(
            tv_dst
                .join("Severance (2022)/Season 1/Severance - S01E01.mkv")
                .exists()
        );
        assert!(
            tv_dst
                .join("Severance (2022)/Season 1/Severance - S01E01.chs.ass")
                .exists()
        );

        // Second run must skip already-organized files via LocalSkipIndex!
        let rep2 = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(rep2.succeeded, 0);
        assert_eq!(rep2.skipped, 2);

        // Move mode with empty dir cleanup removes emptied source subdirs while keeping src_dir
        let move_task = OrganizerTaskConfig {
            local_mode: "move".into(),
            ..task
        };
        let move_opts = LocalOrganizerOptions {
            clean_empty_source_dirs: true,
            overwrite_existing: true,
            ..Default::default()
        };
        let rep3 = org
            .run_task(
                1,
                &move_task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &move_opts,
            )
            .await
            .unwrap();
        assert_eq!(rep3.succeeded, 2);
        assert!(rep3.empty_dirs_removed >= 2);
        assert!(src_dir.exists());

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn local_organize_supports_cancel_selective_source_paths_and_reorganize_local_record() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-sel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("inbox");
        let movie_dst = tmp_root.join("movies");
        let tv_dst = tmp_root.join("tv");
        std::fs::create_dir_all(src_dir.join("ShowA")).unwrap();

        let sel_movie = src_dir.join("Inception.2010.2160p.mkv");
        let sel_sub = src_dir.join("Inception.2010.2160p.zh.srt");
        let sibling_movie = src_dir.join("Interstellar.2014.2160p.mkv");
        std::fs::write(&sel_movie, b"inception-video").unwrap();
        std::fs::write(&sel_sub, b"inception-sub").unwrap();
        std::fs::write(&sibling_movie, b"interstellar-video").unwrap();
        std::fs::write(src_dir.join("ShowA/Severance.S01E01.mkv"), b"sev-ep1").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let org = LocalOrganizer::new(
            db.store().clone(),
            EventBus::new(16),
            Arc::new(TmdbClient::new("", "zh-CN")),
            Arc::new(DoubanClient::new()),
        );

        let task = OrganizerTaskConfig {
            name: "local-sel".into(),
            task_type: "local".into(),
            local_mode: "move".into(),
            source_path: src_dir.to_string_lossy().into_owned(),
            movie_dest_path: movie_dst.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };

        // 1. Pre-cancelled token exits immediately leaving all files untouched
        let cancel_flag = Arc::new(AtomicBool::new(true));
        let rep_cancel = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions {
                    cancel: Some(cancel_flag),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(rep_cancel.cancelled);
        assert_eq!(rep_cancel.succeeded, 0);
        assert!(sel_movie.exists());
        assert!(sibling_movie.exists());

        // 2. Selective `only_source_paths` organizes ONLY Inception + ShowA dir, leaving Interstellar untouched!
        let sel_opts = LocalOrganizerOptions {
            only_source_paths: Some(HashSet::from([
                sel_movie.to_string_lossy().into_owned(),
                src_dir.join("ShowA").to_string_lossy().into_owned(),
            ])),
            ..Default::default()
        };
        let rep_sel = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &sel_opts,
            )
            .await
            .unwrap();
        assert!(!rep_sel.cancelled);
        assert_eq!(rep_sel.succeeded, 2);
        assert!(
            movie_dst
                .join("Inception (2010)/Inception (2010).mkv")
                .exists()
        );
        assert!(
            movie_dst
                .join("Inception (2010)/Inception (2010).zh.srt")
                .exists()
        );
        assert!(
            tv_dst
                .join("Severance/Season 1/Severance - S01E01.mkv")
                .exists()
        );
        // Unselected sibling MUST stay untouched!
        assert!(sibling_movie.exists());
        assert!(!movie_dst.join("Interstellar (2014)").exists());

        // 3. `reorganize_local_record` relocates organized movie + sidecar subtitle & returns old/new paths!
        let records = db.store().list_organizer_records(10).await.unwrap();
        let movie_rec = records
            .iter()
            .find(|r| r.media_type == "movie")
            .expect("movie organizer record should exist");

        let reorg_req = ManualReorganizeRequest {
            media_type: "movie".into(),
            tmdb_id: 27205,
            corrected_title: "盗梦空间".into(),
            season: None,
            episode: None,
            task_config: None,
            movie_policy: None,
            tv_policy: None,
        };
        let reorg = org
            .reorganize_local_record(
                movie_rec.id,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                &reorg_req,
            )
            .await
            .unwrap();
        assert_eq!(reorg.status, "success");
        assert!(reorg.old_path.contains("Inception (2010)"));
        assert!(reorg.new_path.contains("盗梦空间 (2010)"));
        assert!(!Path::new(&reorg.old_path).exists());
        assert!(Path::new(&reorg.new_path).exists());
        assert!(
            movie_dst
                .join("盗梦空间 (2010)/盗梦空间 (2010).zh.srt")
                .exists()
        );

        let updated = db
            .store()
            .get_organizer_record(movie_rec.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.tmdb_id, 27205);
        assert_eq!(updated.tmdb_title, "盗梦空间");
        assert_eq!(updated.current_path, reorg.new_path);

        let corr = db
            .store()
            .find_organizer_correction("inception", 2010, "movie")
            .await
            .unwrap()
            .expect("manual correction memory must be recorded");
        assert_eq!(corr.corrected_tmdb_id, 27205);

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn local_organize_honors_snapshot_id_boundary_and_custom_extensions() {
        use crate::media_context::LockedMediaContext;
        use hexgate_db::ShareTransferSnapshotRow;

        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-snap-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("inbox");
        let movie_dst = tmp_root.join("movies");
        let tv_dst = tmp_root.join("tv");
        std::fs::create_dir_all(src_dir.join("ShowA")).unwrap();
        std::fs::create_dir_all(src_dir.join("ShowA_Other")).unwrap();

        let scoped_ep = src_dir.join("ShowA/Severance.S01E01.mkv");
        let prefix_trap_ep = src_dir.join("ShowA_Other/Unrelated.S01E01.mkv");
        let unrelated_movie = src_dir.join("OtherMovie.2024.mkv");
        std::fs::write(&scoped_ep, b"sev-ep1").unwrap();
        std::fs::write(&prefix_trap_ep, b"other-ep1").unwrap();
        std::fs::write(&unrelated_movie, b"other-movie").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let org = LocalOrganizer::new(
            store.clone(),
            EventBus::new(16),
            Arc::new(TmdbClient::new("", "zh-CN")),
            Arc::new(DoubanClient::new()),
        );

        let snap_id = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                pipeline_job_id: 42,
                share_code: "local-snap".into(),
                save_path: src_dir.to_string_lossy().into_owned(),
                task_index: 0,
                top_level_json: r#"["ShowA"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let task = OrganizerTaskConfig {
            name: "local-snap".into(),
            task_type: "local".into(),
            local_mode: "move".into(),
            source_path: src_dir.to_string_lossy().into_owned(),
            movie_dest_path: movie_dst.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };

        // Mismatched pipeline_job_id must be rejected cleanly with MEDIA_ERROR_IDENTITY
        let bad_hint = MediaHint {
            snapshot_id: snap_id,
            pipeline_job_id: 999,
            context: LockedMediaContext::locked("tv", 95396, "Severance").with_season(1),
            ..Default::default()
        };
        let err = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                Some(&bad_hint),
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(MEDIA_ERROR_IDENTITY));

        // Locked local run with snapshot_id == 0 and no explicit scope MUST be rejected safely
        let zero_snap_hint = MediaHint {
            snapshot_id: 0,
            pipeline_job_id: 42,
            context: LockedMediaContext::locked("tv", 95396, "Severance").with_season(1),
            ..Default::default()
        };
        let err_zero = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                Some(&zero_snap_hint),
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(err_zero.to_string().contains(MEDIA_ERROR_SNAPSHOT_MISSING));
        assert!(unrelated_movie.exists());

        // Snapshot with empty top_level_json MUST also be rejected safely
        let empty_snap_id = store
            .create_share_transfer_snapshot(&hexgate_db::ShareTransferSnapshotRow {
                pipeline_job_id: 43,
                share_code: "local-empty".into(),
                save_path: src_dir.to_string_lossy().into_owned(),
                task_index: 0,
                top_level_json: "[]".into(),
                files_json: "[]".into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let empty_snap_hint = MediaHint {
            snapshot_id: empty_snap_id,
            pipeline_job_id: 43,
            context: LockedMediaContext::locked("tv", 95396, "Severance").with_season(1),
            ..Default::default()
        };
        let err_empty = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                Some(&empty_snap_hint),
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(err_empty.to_string().contains(MEDIA_ERROR_SNAPSHOT_MISSING));
        assert!(unrelated_movie.exists());

        // Valid snapshot hint restricts scope strictly to `ShowA` (never touches `ShowA_Other` or `OtherMovie`)
        let ok_hint = MediaHint {
            snapshot_id: snap_id,
            pipeline_job_id: 42,
            context: LockedMediaContext::locked("tv", 95396, "Severance").with_season(1),
            ..Default::default()
        };
        let rep = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                Some(&ok_hint),
                &LocalOrganizerOptions {
                    clean_empty_source_dirs: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep.succeeded, 1);
        assert!(
            tv_dst
                .join("Severance/Season 1/Severance - S01E01.mkv")
                .exists()
        );
        assert!(!scoped_ep.exists());
        // Outside-snapshot files MUST remain completely untouched!
        assert!(prefix_trap_ep.exists());
        assert!(unrelated_movie.exists());
        let completed_snap = store
            .get_share_transfer_snapshot(snap_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed_snap.status, "completed");

        // Part 2: Custom video & subtitle extensions (safe defaults + custom overrides)
        let default_opts = LocalOrganizerOptions::default();
        assert!(default_opts.effective_video_exts().contains(".mkv"));
        assert!(default_opts.effective_subtitle_exts().contains(".srt"));

        let custom_src = tmp_root.join("custom_inbox");
        let custom_dst = tmp_root.join("custom_movies");
        std::fs::create_dir_all(&custom_src).unwrap();
        std::fs::write(custom_src.join("Inception.2010.myvid"), b"custom-video").unwrap();
        std::fs::write(custom_src.join("Inception.2010.zh.mysub"), b"custom-sub").unwrap();
        std::fs::write(custom_src.join("Inception.2010.zh.ass"), b"excluded-ass").unwrap();
        std::fs::write(custom_src.join("Ignored.2020.mp4"), b"excluded-mp4").unwrap();

        let custom_task = OrganizerTaskConfig {
            name: "local-custom-exts".into(),
            task_type: "local".into(),
            local_mode: "copy".into(),
            source_path: custom_src.to_string_lossy().into_owned(),
            movie_dest_path: custom_dst.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };
        let custom_opts = LocalOrganizerOptions::default()
            .with_custom_video_exts(["myvid"])
            .with_custom_subtitle_exts(["mysub"]);

        let custom_rep = org
            .run_task(
                1,
                &custom_task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &custom_opts,
            )
            .await
            .unwrap();
        assert_eq!(custom_rep.succeeded, 1);
        assert_eq!(custom_rep.sidecars_followed, 1);
        assert!(
            custom_dst
                .join("Inception (2010)/Inception (2010).myvid")
                .exists()
        );
        assert!(
            custom_dst
                .join("Inception (2010)/Inception (2010).zh.mysub")
                .exists()
        );
        assert!(
            !custom_dst
                .join("Inception (2010)/Inception (2010).zh.ass")
                .exists()
        );
        assert!(!custom_dst.join("Ignored (2020)").exists());

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn local_organize_respects_overwrite_existing_false_for_movie_and_tv() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!(
                "hexgate-localorg-no-overwrite-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("inbox");
        let movie_dst = tmp_root.join("movies");
        let tv_dst = tmp_root.join("tv");
        std::fs::create_dir_all(src_dir.join("ShowA")).unwrap();

        // Pre-populate existing media library files that must be protected when overwrite_existing = false.
        let existing_movie = movie_dst.join("Inception (2010)/Inception (2010).mkv");
        let existing_tv = tv_dst.join("Severance/Season 1/Severance - S01E01.mkv");
        std::fs::create_dir_all(existing_movie.parent().unwrap()).unwrap();
        std::fs::create_dir_all(existing_tv.parent().unwrap()).unwrap();
        std::fs::write(&existing_movie, b"existing-movie-original").unwrap();
        std::fs::write(&existing_tv, b"existing-tv-original").unwrap();

        let src_movie = src_dir.join("Inception.2010.2160p.mkv");
        let src_tv = src_dir.join("ShowA/Severance.S01E01.2160p.mkv");
        std::fs::write(&src_movie, b"new-movie-upload").unwrap();
        std::fs::write(&src_tv, b"new-tv-upload").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let org = LocalOrganizer::new(
            db.store().clone(),
            EventBus::new(16),
            Arc::new(TmdbClient::new("", "zh-CN")),
            Arc::new(DoubanClient::new()),
        );
        let task = OrganizerTaskConfig {
            name: "local-no-overwrite".into(),
            task_type: "local".into(),
            local_mode: "move".into(),
            source_path: src_dir.to_string_lossy().into_owned(),
            movie_dest_path: movie_dst.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };

        // 1. Default `overwrite_existing = false` MUST skip both and protect existing library originals.
        let rep = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(rep.succeeded, 0);
        assert_eq!(rep.skipped, 2);
        assert_eq!(rep.items.len(), 2);
        assert!(rep.items.iter().all(|it| it.status == "skipped"));
        assert_eq!(
            std::fs::read(&existing_movie).unwrap(),
            b"existing-movie-original"
        );
        assert_eq!(
            std::fs::read(&existing_tv).unwrap(),
            b"existing-tv-original"
        );
        assert!(src_movie.exists());
        assert!(src_tv.exists());

        let records = db.store().list_organizer_records(10).await.unwrap();
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|r| r.status == "skipped"));

        // 2. Explicit `overwrite_existing = true` (wash/upgrade) replaces existing destination files cleanly.
        let rep_overwrite = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions {
                    overwrite_existing: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep_overwrite.succeeded, 2);
        assert_eq!(rep_overwrite.skipped, 0);
        assert_eq!(std::fs::read(&existing_movie).unwrap(), b"new-movie-upload");
        assert_eq!(std::fs::read(&existing_tv).unwrap(), b"new-tv-upload");

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn strip_prefix_case_insensitive_and_non_ascii_sidecar_following_never_panic() {
        // Turkish capital dotted I ('İ', 2 UTF-8 bytes) lowercases to "i\u{307}" (3 UTF-8 bytes)
        assert_eq!(
            strip_prefix_case_insensitive("i\u{307}stanbul.zh.srt", "İstanbul"),
            Some(".zh.srt")
        );
        assert_eq!(
            strip_prefix_case_insensitive("İstanbul.zh.srt", "i\u{307}stanbul"),
            Some(".zh.srt")
        );
        // Previously panicked with UTF-8 char boundary slice error when prefix ended mid-codepoint!
        assert_eq!(
            strip_prefix_case_insensitive("i\u{307}中.srt", "İ"),
            Some("中.srt")
        );
        assert_eq!(strip_prefix_case_insensitive("İstanbul.zh.srt", "i"), None);
        // Chinese + mixed ASCII case
        assert_eq!(
            strip_prefix_case_insensitive("流浪地球.2019.remux.CHS.ASS", "流浪地球.2019.REMUX"),
            Some(".CHS.ASS")
        );

        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!(
                "hexgate-localorg-unicode-sub-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("src");
        let dst_dir = tmp_root.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let src_video = src_dir.join("İstanbul.2024.mkv");
        let dst_video = dst_dir.join("Istanbul (2024).mkv");
        std::fs::write(&src_video, b"vid").unwrap();
        std::fs::write(src_dir.join("i\u{307}stanbul.2024.zh.srt"), b"tr-sub").unwrap();
        std::fs::write(src_dir.join("İSTANBUL.2024.EN.ASS"), b"en-sub").unwrap();
        std::fs::write(src_dir.join("i\u{307}stanbul.2024中.srt"), b"non-dot").unwrap();

        let followed = follow_sidecar_files(
            &src_video,
            &dst_video,
            LocalTransferMode::Copy,
            CrossDevicePolicy::CopyFallback,
        );
        assert_eq!(followed, 2);
        assert!(dst_dir.join("Istanbul (2024).zh.srt").exists());
        assert!(dst_dir.join("Istanbul (2024).EN.ASS").exists());

        let cjk_src = src_dir.join("流浪地球.2019.Remux.mkv");
        let cjk_dst = dst_dir.join("流浪地球 (2019).mkv");
        std::fs::write(&cjk_src, b"vid2").unwrap();
        std::fs::write(src_dir.join("流浪地球.2019.REMUX.chs.srt"), b"cjk-sub").unwrap();
        let followed_cjk = follow_sidecar_files(
            &cjk_src,
            &cjk_dst,
            LocalTransferMode::Copy,
            CrossDevicePolicy::CopyFallback,
        );
        assert_eq!(followed_cjk, 1);
        assert!(dst_dir.join("流浪地球 (2019).chs.srt").exists());

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn transfer_local_file_same_inode_nlink_one_case_rename_and_symlink_never_delete_file() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!(
                "hexgate-localorg-same-inode-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let dir = tmp_root.join("movies");
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Case-only rename on a sole file (nlink == 1): MUST NEVER delete the file
        let lower_path = dir.join("inception.mkv");
        let upper_path = dir.join("Inception.mkv");
        std::fs::write(&lower_path, b"sole-movie-payload").unwrap();

        transfer_local_file(
            &lower_path,
            &upper_path,
            LocalTransferMode::Move,
            CrossDevicePolicy::CopyFallback,
        )
        .unwrap();

        assert!(
            upper_path.exists(),
            "target file must exist after case rename"
        );
        assert_eq!(std::fs::read(&upper_path).unwrap(), b"sole-movie-payload");
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert!(
            names.contains(&"Inception.mkv".to_owned()),
            "expected updated casing in directory listing, got {names:?}"
        );

        // 2. Symlinked parent pointing to the exact same inode (nlink == 1): MUST NOT delete
        #[cfg(unix)]
        {
            let link_dir = tmp_root.join("movies_link");
            std::os::unix::fs::symlink(&dir, &link_dir).unwrap();
            let via_link = link_dir.join("Inception.mkv");
            transfer_local_file(
                &via_link,
                &upper_path,
                LocalTransferMode::Move,
                CrossDevicePolicy::CopyFallback,
            )
            .unwrap();
            assert!(
                upper_path.exists(),
                "symlinked same-inode move must preserve file"
            );
            assert_eq!(std::fs::read(&upper_path).unwrap(), b"sole-movie-payload");

            // 3. Genuine distinct hardlink (nlink == 2, different canonical paths): Move removes src only
            let hardlink_dir = tmp_root.join("hardlink_src");
            std::fs::create_dir_all(&hardlink_dir).unwrap();
            let hl_src = hardlink_dir.join("Inception.hardlink.mkv");
            std::fs::hard_link(&upper_path, &hl_src).unwrap();
            transfer_local_file(
                &hl_src,
                &upper_path,
                LocalTransferMode::Move,
                CrossDevicePolicy::CopyFallback,
            )
            .unwrap();
            assert!(
                !hl_src.exists(),
                "distinct hardlink src should be removed on Move"
            );
            assert!(
                upper_path.exists(),
                "destination hardlink must remain intact"
            );
            assert_eq!(std::fs::read(&upper_path).unwrap(), b"sole-movie-payload");
        }

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn local_organize_honors_episode_plans_selection_remap_and_status_updates() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-epplan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("inbox");
        let show_src = src_dir.join("Severance");
        let tv_dst = tmp_root.join("tv");
        std::fs::create_dir_all(&show_src).unwrap();

        let ep1 = show_src.join("Severance.S01E01.1080p.mkv");
        let ep2 = show_src.join("Severance.S01E02.1080p.mkv");
        std::fs::write(&ep1, b"ep1-deselected").unwrap();
        std::fs::write(&ep2, b"ep2-remapped").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let plan_key = "local-plan-sev";

        store
            .upsert_episode_plan(&hexgate_db::DownloadEpisodePlanRow {
                plan_key: plan_key.into(),
                file_path: "Severance/Severance.S01E01.1080p.mkv".into(),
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
            .upsert_episode_plan(&hexgate_db::DownloadEpisodePlanRow {
                plan_key: plan_key.into(),
                file_path: "Severance/Severance.S01E02.1080p.mkv".into(),
                media_type: "tv".into(),
                media_title: "Severance".into(),
                source_season: 1,
                source_episode: 2,
                library_season: 2,
                library_episode: 5,
                selected: true,
                organize_status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let org = LocalOrganizer::new(
            store.clone(),
            EventBus::new(16),
            Arc::new(TmdbClient::new("", "zh-CN")),
            Arc::new(DoubanClient::new()),
        );
        let task = OrganizerTaskConfig {
            name: "local-ep-plan".into(),
            task_type: "local".into(),
            local_mode: "copy".into(),
            source_path: src_dir.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };
        let rep = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions {
                    plan_key: Some(plan_key.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(rep.succeeded, 1);
        assert_eq!(rep.skipped, 1);
        let remapped_target = tv_dst.join("Severance/Season 2/Severance - S02E05.mkv");
        assert!(
            remapped_target.exists(),
            "remapped S02E05 target must exist"
        );
        assert!(
            !tv_dst
                .join("Severance/Season 1/Severance - S01E01.mkv")
                .exists()
        );

        let plans = store
            .list_episode_plans_for_target(plan_key, 0)
            .await
            .unwrap();
        assert_eq!(plans.len(), 2);
        let p1 = plans.iter().find(|p| p.source_episode == 1).unwrap();
        let p2 = plans.iter().find(|p| p.source_episode == 2).unwrap();
        assert_eq!(p1.organize_status, "skipped");
        assert_eq!(p2.organize_status, "completed");
        assert_eq!(p2.target_path, remapped_target.to_string_lossy());

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn local_organize_dry_run_needs_review_skips_db_records_and_populates_tv_items() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
                    let body = if path.contains("/search/movie") {
                        serde_json::json!({
                            "results": [
                                {
                                    "id": 1001,
                                    "title": "MysteryMovie",
                                    "original_title": "MysteryMovie",
                                    "release_date": "2024-01-01",
                                    "popularity": 50.0,
                                    "vote_average": 7.0
                                },
                                {
                                    "id": 1002,
                                    "title": "MysteryMovie",
                                    "original_title": "MysteryMovie",
                                    "release_date": "2024-06-01",
                                    "popularity": 45.0,
                                    "vote_average": 7.0
                                }
                            ]
                        })
                        .to_string()
                    } else if path.contains("/movie/") {
                        serde_json::json!({
                            "id": 1001,
                            "title": "MysteryMovie",
                            "original_title": "MysteryMovie",
                            "release_date": "2024-01-01",
                            "runtime": 120
                        })
                        .to_string()
                    } else if path.contains("/search/tv") {
                        serde_json::json!({
                            "results": [
                                {
                                    "id": 2001,
                                    "name": "MysteryShow",
                                    "original_name": "MysteryShow",
                                    "first_air_date": "2024-01-01",
                                    "popularity": 50.0,
                                    "vote_average": 7.0
                                },
                                {
                                    "id": 2002,
                                    "name": "MysteryShow",
                                    "original_name": "MysteryShow",
                                    "first_air_date": "2024-07-01",
                                    "popularity": 45.0,
                                    "vote_average": 7.0
                                }
                            ]
                        })
                        .to_string()
                    } else {
                        serde_json::json!({
                            "id": 2001,
                            "name": "MysteryShow",
                            "original_name": "MysteryShow",
                            "first_air_date": "2024-01-01"
                        })
                        .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-dryreview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("inbox");
        let movie_dst = tmp_root.join("movies");
        let tv_dst = tmp_root.join("tv");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("MysteryMovie.2024.1080p.mkv"), b"small-movie").unwrap();
        std::fs::write(
            src_dir.join("MysteryShow.2024.S01E01.1080p.mkv"),
            b"small-tv",
        )
        .unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let tmdb = Arc::new(
            TmdbClient::new("test-key", "zh-CN").with_base_urls(vec![format!("http://{addr}/3")]),
        );
        let org = LocalOrganizer::new(
            db.store().clone(),
            EventBus::new(16),
            tmdb,
            Arc::new(DoubanClient::new()),
        );
        let task = OrganizerTaskConfig {
            name: "local-dry-review".into(),
            task_type: "local".into(),
            local_mode: "copy".into(),
            dry_run: true,
            source_path: src_dir.to_string_lossy().into_owned(),
            movie_dest_path: movie_dst.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };

        let rep = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap();

        srv.abort();
        assert_eq!(rep.needs_review, 2, "both movie and TV should need review");
        assert_eq!(
            rep.items.len(),
            2,
            "report.items must include both movie and TV needs_review"
        );
        assert!(
            rep.items
                .iter()
                .any(|it| it.media_type == "tv" && it.status == "needs_review"),
            "TV needs_review item must be pushed into report.items"
        );
        let records = db.store().list_organizer_records(20).await.unwrap();
        assert!(
            records.is_empty(),
            "dry_run = true must write 0 organizer_records rows, got {}",
            records.len()
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn local_organize_tmdb_api_error_and_unmatched_quarantine_for_movie_and_tv() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
                    let resp = if path.contains("RateLimit") {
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

        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-tmdbguard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("inbox");
        let movie_dst = tmp_root.join("movies");
        let tv_dst = tmp_root.join("tv");
        std::fs::create_dir_all(&src_dir).unwrap();
        let m_err = src_dir.join("RateLimitMovie.2024.1080p.mkv");
        let m_miss = src_dir.join("GhostMovie.2024.1080p.mkv");
        let t_err = src_dir.join("RateLimitShow.2024.S01E01.1080p.mkv");
        let t_miss = src_dir.join("GhostShow.2024.S01E01.1080p.mkv");
        std::fs::write(&m_err, b"m-err").unwrap();
        std::fs::write(&m_miss, b"m-miss").unwrap();
        std::fs::write(&t_err, b"t-err").unwrap();
        std::fs::write(&t_miss, b"t-miss").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let tmdb = Arc::new(
            TmdbClient::new("test-key", "zh-CN").with_base_urls(vec![format!("http://{addr}/3")]),
        );
        let org = LocalOrganizer::new(
            db.store().clone(),
            EventBus::new(16),
            tmdb,
            Arc::new(DoubanClient::new()),
        );
        let task = OrganizerTaskConfig {
            name: "local-tmdb-guard".into(),
            task_type: "local".into(),
            local_mode: "move".into(),
            dry_run: false,
            source_path: src_dir.to_string_lossy().into_owned(),
            movie_dest_path: movie_dst.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };

        let rep = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap();
        srv.abort();

        assert_eq!(
            rep.succeeded, 0,
            "no file may be moved on TMDB error or unmatched miss"
        );
        assert_eq!(rep.failed, 2, "movie + TV HTTP 429 must fail cleanly");
        assert_eq!(
            rep.needs_review, 2,
            "movie + TV TMDB unmatched must quarantine"
        );
        assert!(m_err.exists() && m_miss.exists() && t_err.exists() && t_miss.exists());
        assert!(!movie_dst.exists() && !tv_dst.exists());

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn local_organize_tv_groups_separates_same_title_remakes_by_year() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-tvyear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("inbox");
        let movie_dst = tmp_root.join("movies");
        let tv_dst = tmp_root.join("tv");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("Battlestar.Galactica.1978.S01E01.1080p.mkv"),
            b"ep-1978",
        )
        .unwrap();
        std::fs::write(
            src_dir.join("Battlestar.Galactica.2004.S01E01.1080p.mkv"),
            b"ep-2004",
        )
        .unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let org = LocalOrganizer::new(
            db.store().clone(),
            EventBus::new(16),
            Arc::new(TmdbClient::new("", "zh-CN")),
            Arc::new(DoubanClient::new()),
        );
        let task = OrganizerTaskConfig {
            name: "local-tv-remakes".into(),
            task_type: "local".into(),
            local_mode: "copy".into(),
            dry_run: false,
            source_path: src_dir.to_string_lossy().into_owned(),
            movie_dest_path: movie_dst.to_string_lossy().into_owned(),
            tv_dest_path: tv_dst.to_string_lossy().into_owned(),
            min_video_size_mb: 0,
            ..Default::default()
        };

        let rep = org
            .run_task(
                0,
                &task,
                &CategoryPolicyConfig::default(),
                &CategoryPolicyConfig::default(),
                None,
                &LocalOrganizerOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(rep.succeeded, 2);
        assert_eq!(
            rep.tv_count, 2,
            "same-title remakes from 1978 and 2004 must be grouped separately"
        );
        assert!(
            tv_dst
                .join("Battlestar Galactica (1978)")
                .join("Season 1")
                .exists(),
            "1978 remake folder must exist"
        );
        assert!(
            tv_dst
                .join("Battlestar Galactica (2004)")
                .join("Season 1")
                .exists(),
            "2004 remake folder must exist"
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn transfer_local_file_hardlink_overwrite_is_atomic_and_preserves_dst_on_failure() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!(
                "hexgate-localorg-atomic-hardlink-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("src");
        let dst_dir = tmp_root.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let dst = dst_dir.join("Movie (2024).mkv");
        std::fs::write(&dst, b"precious-original-video").unwrap();

        // 1. Failing hardlink overwrite (non-existent src) MUST NOT delete existing `dst`
        let missing_src = src_dir.join("does-not-exist.mkv");
        let err = transfer_local_file(
            &missing_src,
            &dst,
            LocalTransferMode::Hardlink,
            CrossDevicePolicy::Error,
        );
        assert!(err.is_err());
        assert!(dst.exists(), "existing dst must survive failed hardlink");
        assert_eq!(std::fs::read(&dst).unwrap(), b"precious-original-video");

        // Ensure no stray `.hexgate-hl-*.tmp` files were left behind
        let leftovers: Vec<String> = std::fs::read_dir(&dst_dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with(".hexgate-hl-") || n.starts_with(".hexgate-hardlink-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

        // 2. Successful hardlink overwrite atomically replaces `dst` with a hardlink to `new_src`
        let new_src = src_dir.join("Movie.2024.2160p.mkv");
        std::fs::write(&new_src, b"upgraded-4k-video").unwrap();
        transfer_local_file(
            &new_src,
            &dst,
            LocalTransferMode::Hardlink,
            CrossDevicePolicy::Error,
        )
        .unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"upgraded-4k-video");
        assert!(
            is_same_inode(&new_src, &dst),
            "dst must share inode with new_src"
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn follow_sidecar_files_respects_overwrite_existing_flag() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!(
                "hexgate-localorg-sidecar-overwrite-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let src_dir = tmp_root.join("src");
        let dst_dir = tmp_root.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let src_video = src_dir.join("Show.S01E01.mkv");
        let dst_video = dst_dir.join("Show S01E01.mkv");
        std::fs::write(&src_video, b"vid").unwrap();
        std::fs::write(&dst_video, b"vid").unwrap();
        std::fs::write(src_dir.join("Show.S01E01.zh.srt"), b"new-subtitle").unwrap();
        let existing_sub = dst_dir.join("Show S01E01.zh.srt");
        std::fs::write(&existing_sub, b"curated-existing-subtitle").unwrap();

        // 1. overwrite_existing = false MUST skip and preserve existing subtitle
        let followed_no = follow_sidecar_files_with_exts(
            &src_video,
            &dst_video,
            LocalTransferMode::Copy,
            CrossDevicePolicy::CopyFallback,
            &HashSet::new(),
            false,
        );
        assert_eq!(followed_no, 0);
        assert_eq!(
            std::fs::read(&existing_sub).unwrap(),
            b"curated-existing-subtitle"
        );

        // 2. overwrite_existing = true replaces existing subtitle
        let followed_yes = follow_sidecar_files_with_exts(
            &src_video,
            &dst_video,
            LocalTransferMode::Copy,
            CrossDevicePolicy::CopyFallback,
            &HashSet::new(),
            true,
        );
        assert_eq!(followed_yes, 1);
        assert_eq!(std::fs::read(&existing_sub).unwrap(), b"new-subtitle");

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn f29_verify_local_dest_within_root_blocks_traversal_and_symlink_escapes() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-f29-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let dest_root = tmp_root.join("movies");
        let outside = tmp_root.join("outside");
        std::fs::create_dir_all(&dest_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Valid nested destination inside root
        assert!(
            verify_local_dest_within_root(&dest_root, &dest_root.join("Dune (2024)/Dune.mkv"))
                .is_ok()
        );

        // ParentDir traversal rejected
        assert!(
            verify_local_dest_within_root(&dest_root, &dest_root.join("../outside/Dune.mkv"))
                .is_err()
        );

        // Sibling directory with shared prefix rejected
        assert!(
            verify_local_dest_within_root(&dest_root, &tmp_root.join("movies2/Dune.mkv")).is_err()
        );

        // Symlink parent escaping destination root rejected
        #[cfg(unix)]
        {
            let escape_dir = dest_root.join("escape_link");
            std::os::unix::fs::symlink(&outside, &escape_dir).unwrap();
            assert!(
                verify_local_dest_within_root(&dest_root, &escape_dir.join("Dune.mkv")).is_err()
            );
        }

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn m26_atomic_copy_and_hardlink_overwrite_handle_max_length_filenames() {
        let tmp_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(format!("hexgate-localorg-m26-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        std::fs::create_dir_all(&tmp_root).unwrap();

        let src = tmp_root.join("source.mkv");
        std::fs::write(&src, b"max-len-video-v1").unwrap();

        // 244-byte filename (close to NAME_MAX=255; embedding full name in `.tmp` would exceed 255)
        let long_name = format!("{}.mkv", "a".repeat(240));
        assert_eq!(long_name.len(), 244);
        let dst = tmp_root.join(&long_name);

        atomic_copy_file(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"max-len-video-v1");

        let src2 = tmp_root.join("source2.mkv");
        std::fs::write(&src2, b"max-len-video-v2").unwrap();
        transfer_local_file(
            &src2,
            &dst,
            LocalTransferMode::Hardlink,
            CrossDevicePolicy::CopyFallback,
        )
        .unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"max-len-video-v2");

        let _ = std::fs::remove_dir_all(&tmp_root);
    }
}
