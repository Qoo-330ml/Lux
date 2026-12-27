//! Unified cooperatively-cancelled Tokio background scheduler & full-lifecycle worker supervisor.
//!
//! Responsibilities:
//! 1. **Unified Cron Scheduler** (`hexgate_core::cron::CronSchedule`, minute-precise & deduped):
//!    - Scheduled STRM tasks (`StrmGenerator::run_task_with_options`, guarded by `TaskRuntimeRegistry`)
//!    - Scheduled Organizer tasks (cloud `OrganizerEngine` & local `LocalOrganizer`)
//!    - Daily `08:00` 115 Cookie auto sign-in (UID-deduped, logged & alerted on error)
//!    - Emby shadow library sync (startup delayed once + every 30m incremental + daily `04:20` full)
//!    - CookieCloud periodic PT cookie sync (optimistically persisted & hot-reloaded)
//!    - PT low-frequency keepalive & check-in (`PtKeepaliveEngine`, strict `manual_only` guardrail)
//!    - Daily 24h SQLite 14-table cleanup (`Store::run_cleanup`) + 115 guest watermark cleanup
//! 2. **P0-16 Closed-Loop `MediaPipelineJob` Consumer + Crash Recovery**:
//!    - Startup recovery (`mark_interrupted_transfers_needs_review` + `list_recoverable_media_pipelines`)
//!    - 4-stage pipeline execution: Organize (`LockedMediaContext` + 3-coord `EpisodePlan` + `CategoryPolicy`)
//!      -> Targeted STRM refresh (`apply_targeted_paths`, NEVER full-drive scan)
//!      -> Emby incremental notification (`notify_emby_grouped` with container path mapping) + Lux
//!      -> Arrival coalesced notification (`ArrivalCoalescer`) + SSE (`strm`/`emby`/`dashboard`) + system logs
//! 3. **115 Multi-Account Incremental Life-Events + Hot-Reloadable Local Watchers**:
//!    - Wave 5 minimal-request `IncrementalSyncer::poll_and_sync_multi_accounts`
//!    - Hot-reloadable `UploadWatcherController` & `EmbyStrmWatcher` driven by `"config"` SSE events
//! 4. **Subscription Engine + Post-Delivery Orchestrator + Standalone Downloader Auto-Organize**:
//!    - Real `OfflinePoller`, `PtDeliveryBackend`, `WashCleanupBackend`, `ShareListFetcher`, `ShareTransferBackend`
//!    - 4-step `PostDeliveryOrchestrator`, due subscription search + schedule obligations, `PinnedShareWatcher`
//!    - Non-subscription completed downloader monitor -> automatic organize / upload pipeline handoff
//! 5. **Domain Service Background Workers**:
//!    - `EmbyMonitorService::poll_sessions_once` (+ risk alerts & stale session GC)
//!    - `GraceWorker` (hourly grace pass + expired coupon refunds)
//!    - `PaymentReconciler` (query-before-expire, lost-callback recovery, failed grant backoff retries)
//!    - `MediaSegmentBackfillWorker` (startup stale recovery + periodic `drain_once`)
//!    - `HexPoolTunnelClient` (config-reactive `wss://` federated reverse tunnel)
//!    - Delayed `pending_deletions` executor respecting `auto_delete_batch_limit_files/gb` guardrails

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, Local, Timelike, Utc};
use dashmap::DashMap;
use hexgate_core::{
    normalize_cloud_path, CookiesConfig, CronSchedule, DownloaderPathMapping, HexError,
    HexgateConfig, OrganizerTaskConfig, PluginInstanceConfig, PtCookieSyncConfig, Result,
    StorageDriver, StrmConfig, StrmTaskConfig, SubscriptionConfig, UploadTaskConfig, VfsFile,
    VfsKind, DEFAULT_TRANSFER_INBOX_DIR,
};
use hexgate_db::{
    binding_scope_for_strm_task, parse_compat_timestamp, MediaItemRow, MediaPipelineJobRow,
    MediaSeasonRow, OrganizerRecordRow, PendingDeletionRow, RemoteFileCacheRow,
    ResourceCandidateRow, ShareTransferSnapshotRow, SubscriptionActivityRow, SubscriptionRow,
    SubscriptionWantedItemRow,
};
use hexgate_organizer::{
    normalized_media_type, plan_direct_targets, DirectTargetInput, LocalOrganizer,
    LocalOrganizerOptions, LockedMediaContext, MediaHint, MediaIdentityMode, MediaOrigin,
    OrganizeRunOptions, OrganizerEngine, TmdbClient, MEDIA_ERROR_CONTEXT_INVALID,
    MEDIA_ERROR_EPISODE_PARSE, MEDIA_ERROR_IDENTITY, MEDIA_ERROR_SNAPSHOT_MISSING,
    MEDIA_ERROR_TMDB_CONFLICT, MEDIA_ERROR_TYPE_CONFLICT,
};
use hexgate_p115::{
    Driver115, GuestCleanupAccountReport, GuestCleanupConfig, GuestCleanupReport,
    GuestCleanupService,
};
use hexgate_services::notification::build_coalesced_arrival_messages;
use hexgate_services::{
    cookiesync, normalize_storage_id, ArrivalCoalescer, ArrivalItem, BackfillRunOutcome,
    BrowseQuery, HexPoolGatewayClient, HexPoolScanReport, HexPoolStmCandidate,
    HexPoolTunnelClient, HexPoolTunnelEventHook, HexPoolTunnelStatusHook,
    MediaSegmentBackfillWorker, NotificationMessage, RichNotificationMessage,
};
use hexgate_sources::pt::PtRssFeedItem;
use hexgate_sources::{
    dian115_scheduled_actions, ptcatalog::DRIVER_CUSTOM_SCRIPT,
    AddTorrentOptions, DownloaderClient, PtSource, PtSourceConfig, ResourceSource,
    SearchQuery, SourceActionResponse, SourceItem,
};
use hexgate_strm::{
    resolve_effective_task_for_driver, resolve_strm_output_path,
    scoped_baseline_task_key_for_task, AccountSyncTarget, EmbyStrmWatcher, EmbyStrmWatcherConfig,
    StrmRunOptions, StrmRunReport,
};
use hexgate_subscription::orchestrator::{
    TrialTorrentSubmitResult, DEFAULT_STUCK_DELIVERY_MINS,
};
use hexgate_subscription::{
    effective_delivery_order, extract_115_share_code, format_part_list_label,
    has_active_part_followup_window, has_part_num, is_locked_dian115_reference, load_rule_set_by_id,
    load_wanted_selection_state, merge_unique_parts, normalize_title, parse_candidate,
    resolution_rank, rule_upgrade_cutoff_reached, save_wanted_selection_state,
    schedule_next_search_at, source_tier_rank, sync_schedule_obligations, target_met,
    CandidateIdentityInput, CandidateInput, LandingCheckResult, MediaIdentityMeta, OfflinePoller,
    OfflineTaskState, OfflineTaskStatus, PartFollowupOptions, PartFollowupPlan, PinnedShareWatcher,
    PipelineJobInspection, PostDeliveryOrchestrator, PtDeliveryBackend, PtStageUploadOutcome,
    PtStageUploadRequest, PtTorrentFile, PtTorrentStatus, QualityPreference, ShareCacheManager,
    ShareFileEntry, ShareListFetchStatus, ShareListFetcher, ShareTransferBackend,
    ShareTransferOutcome, ShareTransferRequest, SmartPolicy, WashCleanupBackend,
    WashDeletionRequest,
};
use hexgate_upload::{
    TaskKind, UploadRunOptions, UploadWatcherConfig, UploadWatcherController, WatchTriggerBatch,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::pluginhost::ExternalPluginSnapshot;
use crate::routes::organizer_sub::{
    execute_subscription_dispatch, execute_subscription_dispatch_with_options,
};
use crate::state::{AppState, ManualOfflineTrackEntry, SchedulerBridge};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const SCHEDULER_META_USER_KEY: &str = "__scheduler_meta__";
const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const CRON_DAILY_SIGNIN: &str = "0 8 * * *";
const CRON_EMBY_SHADOW_INC: &str = "*/30 * * * *";
const CRON_EMBY_SHADOW_FULL: &str = "20 4 * * *";
const CRON_DAILY_CLEANUP: &str = "30 3 * * *";
const CRON_GUEST_CLEANUP: &str = "@every 5m";
const CRON_DAILY_PT_KEEPALIVE: &str = "15 9 * * *";
const CRON_PT_KEEPALIVE_TICK: &str = "@every 30m";
const CRON_DELAYED_DELETIONS: &str = "@every 5m";
const CRON_SEGMENT_BACKFILL: &str = "@every 1m";
const CRON_SUBSCRIPTION_METADATA_REFRESH: &str = "0 * * * *";
const STATE_KEY_PLUGIN_SCHEDULER: &str = "plugin_scheduler_state";
const STATE_KEY_PT_KEEPALIVE: &str = "pt_keepalive_status";
const STATE_KEY_PT_RSS_AUTOFILL: &str = "pt_rss_autofill_state";
#[cfg(test)]
const STATE_KEY_PT_RSS_CONFIG: &str = "pt_rss_autofill_config";
const STATE_KEY_SOURCE_FEED_POLL: &str = "source_feed_poll_state";
const PT_RSS_AUTOFILL_INITIAL_DELAY: Duration = Duration::from_secs(5);
const PASSIVE_FEED_AIR_LEAD_DAYS: i64 = 1;
const MANUAL_OFFLINE_TIMEOUT_SECS: i64 = 6 * 3600;
const PURGE_BATCH_CHUNK: usize = 50;
const DOWNLOAD_COMPLETE_HEXGATE_TAG: &str = "Hexgate";
const DOWNLOAD_COMPLETE_RECENT_WINDOW_SECS: i64 = 15 * 60;
const DOWNLOAD_COMPLETE_STATE_TTL: Duration = Duration::from_secs(48 * 3600);
const SOURCE_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// RAII guard ensuring a temporary staging directory is always removed on failure/early-return/drop
/// unless explicitly disarmed.
struct TempDirCleanupGuard {
    path: PathBuf,
    active: bool,
}

impl TempDirCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempDirCleanupGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// RAII guard ensuring an organizer cancellation token is always cleared from `AppState`.
struct OrganizerCancelGuard {
    state: AppState,
    task_index: usize,
}

impl Drop for OrganizerCancelGuard {
    fn drop(&mut self) {
        self.state.finish_organizer_cancel_token(self.task_index);
    }
}

/// RAII guard running a cleanup closure when a background worker loop exits.
struct RunningFlagGuard<F: FnOnce()> {
    on_drop: Option<F>,
}

impl<F: FnOnce()> RunningFlagGuard<F> {
    fn new(on_drop: F) -> Self {
        Self {
            on_drop: Some(on_drop),
        }
    }
}

impl<F: FnOnce()> Drop for RunningFlagGuard<F> {
    fn drop(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f();
        }
    }
}

#[derive(Debug, Clone, Default)]
struct JobRuntimeState {
    running: bool,
    last_run: Option<String>,
}

/// Thread-safe live state registry tracking `running` & `last_run` across all scheduled jobs.
#[derive(Clone, Default)]
struct SchedulerJobRegistry {
    jobs: Arc<DashMap<String, JobRuntimeState>>,
}

impl SchedulerJobRegistry {
    fn new() -> Self {
        Self::default()
    }

    fn begin(&self, id: &str) -> SchedulerJobRunGuard {
        let key = id.to_owned();
        let mut entry = self.jobs.entry(key.clone()).or_default();
        entry.running = true;
        SchedulerJobRunGuard {
            registry: self.clone(),
            id: key,
        }
    }

    fn finish(&self, id: &str) {
        let mut entry = self.jobs.entry(id.to_owned()).or_default();
        entry.running = false;
        entry.last_run = Some(Utc::now().to_rfc3339());
    }

    fn snapshot(&self, id: &str) -> JobRuntimeState {
        self.jobs
            .get(id)
            .map(|e| e.value().clone())
            .unwrap_or_default()
    }
}

struct SchedulerJobRunGuard {
    registry: SchedulerJobRegistry,
    id: String,
}

impl Drop for SchedulerJobRunGuard {
    fn drop(&mut self) {
        self.registry.finish(&self.id);
    }
}

fn compute_next_run_iso(cron_expr: &str, enabled: bool) -> Option<String> {
    if !enabled {
        return None;
    }
    let trimmed = cron_expr.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("watch") {
        return None;
    }
    CronSchedule::parse(trimmed)
        .ok()
        .and_then(|sched| sched.next_after(Utc::now()))
        .map(|dt| dt.to_rfc3339())
}

fn any_guest_cleanup_enabled(cfg: &HexgateConfig) -> bool {
    cfg.cookies.guest_cleanup_enabled
        || cfg
            .cookies
            .guest_cookies
            .iter()
            .any(|g| g.enabled && g.guest_cleanup_enabled)
}

pub(crate) fn emby_monitor_should_run_with_state(state: &AppState, cfg: &HexgateConfig) -> bool {
    cfg.emby_monitor.enabled
        && (state.host_users().is_some()
            || (!cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty()))
}

/// Live `SchedulerBridge` registered into `AppState` so `/api/tasks/scheduler` and
/// `/api/tasks/scheduler/{id}/run` inspect and trigger real scheduled jobs (P0 #24).
struct ServerSchedulerBridge {
    state: AppState,
    registry: SchedulerJobRegistry,
    cancel_rx: watch::Receiver<bool>,
    arrival_coalescer: ArrivalCoalescer,
}

impl ServerSchedulerBridge {
    #[allow(clippy::too_many_arguments)]
    fn build_job_descriptor(
        &self,
        id: &str,
        name: impl Into<String>,
        category: &str,
        cron: &str,
        enabled: bool,
        extra_running: bool,
        description: impl Into<String>,
    ) -> Value {
        let rt = self.registry.snapshot(id);
        let running = rt.running || extra_running;
        let next_run = compute_next_run_iso(cron, enabled);
        json!({
            "id": id,
            "name": name.into(),
            "category": category,
            "cron": cron,
            "enabled": enabled,
            "running": running,
            "last_run": rt.last_run,
            "next_run": next_run,
            "next_at": next_run,
            "description": description.into(),
        })
    }
}

/// Load persisted `PtRssAutofillConfig` from synchronous contexts such as `SchedulerBridge::list_jobs`
/// without blocking Tokio core worker threads. Reads the hot in-memory `pt_rss_config_cache`
/// populated during `AppState::initialize` / config saves, falling back to config defaults.
fn load_pt_rss_config_sync(
    state: &AppState,
) -> crate::routes::hexpool_pt_mcp::PtRssAutofillConfig {
    if let Some(cached) = state.pt_rss_config_cache.read().clone() {
        return cached;
    }
    crate::routes::hexpool_pt_mcp::PtRssAutofillConfig {
        poll_interval_minutes: state
            .config
            .read()
            .subscription
            .effective_feed_poll_interval_minutes()
            .clamp(5, 1440),
        ..Default::default()
    }
}

impl SchedulerBridge for ServerSchedulerBridge {
    fn list_jobs(&self) -> Vec<Value> {
        let cfg = self.state.config_snapshot();
        let emby_configured =
            !cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty();
        let sub_cron = format!(
            "@every {}m",
            cfg.subscription
                .effective_active_search_interval_minutes()
                .max(5)
        );
        let feed_poll_cron = format!(
            "@every {}m",
            cfg.subscription.effective_feed_poll_interval_minutes().max(1)
        );
        let sub_enabled =
            cfg.subscription.enabled && cfg.subscription.effective_scheduler_enabled();
        let has_pt_site = cfg.plugins.instances.iter().any(|i| {
            i.enabled
                && matches!(
                    i.plugin_type.trim().to_ascii_lowercase().as_str(),
                    "pt" | "torznab"
                )
        });
        let pt_rss_cfg = load_pt_rss_config_sync(&self.state);
        let pt_rss_cron = format!(
            "@every {}m",
            pt_rss_cfg.poll_interval_minutes.clamp(5, 1440)
        );
        let pt_rss_enabled = has_pt_site && pt_rss_cfg.enabled;
        let cookiecloud_cfg = effective_cookiecloud_config(&cfg);
        let cookiecloud_cron = format!(
            "@every {}m",
            cookiecloud_cfg
                .as_ref()
                .map(|c| c.effective_cookiecloud_interval_min())
                .unwrap_or(60)
        );
        let delayed_enabled =
            cfg.emby.delayed_delete_enabled || cfg.emby.delete_remote_115_enabled;
        let hexpool_cron = format!(
            "@every {}m",
            cfg.hexpool.effective_auto_sync_interval_min()
        );
        let hexpool_enabled = cfg.hexpool.enabled
            && (cfg.hexpool.auto_sync
                || cfg.hexpool.publish_enabled
                || (!cfg.hexpool.pool_url.trim().is_empty()
                    && !cfg.hexpool.node_token.trim().is_empty()));

        let mut jobs = vec![
            self.build_job_descriptor(
                "db_cleanup",
                "每日数据库清理",
                "system",
                CRON_DAILY_CLEANUP,
                true,
                false,
                "清理过期日志、历史记录与分享缓存并优化 SQLite 索引",
            ),
            self.build_job_descriptor(
                "115_signin",
                "115 自动签到",
                "115",
                CRON_DAILY_SIGNIN,
                cfg.cookies.sign_in_enabled,
                false,
                "按 UID 去重对已启用的 115 Cookie 账号执行每日自动签到",
            ),
            self.build_job_descriptor(
                "guest_cleanup",
                "115 访客水位清理",
                "115",
                CRON_GUEST_CLEANUP,
                any_guest_cleanup_enabled(&cfg),
                false,
                "每 5 分钟基于本地台账优先按高低水位自动回收 115 访客空间并支持清空回收站",
            ),
        ];
        if !self.state.is_embedded_in_lux() {
            jobs.push(self.build_job_descriptor(
                "emby_shadow_sync",
                "Emby 影子库同步",
                "emby",
                CRON_EMBY_SHADOW_INC,
                emby_configured,
                false,
                "定时同步 Emby 在库电影与剧集影子索引供订阅去重与追剧校验",
            ));
        }
        jobs.extend([
            self.build_job_descriptor(
                "segment_backfill",
                "片头片尾补全",
                "emby",
                CRON_SEGMENT_BACKFILL,
                cfg.emby.media_segments.enabled,
                false,
                "消费片头片尾补全队列、反查父级剧集 ProviderIds 并按熔断冷却拉取 IntroDB/TODB",
            ),
            self.build_job_descriptor(
                "subscription_sweep",
                "追剧订阅巡检",
                "subscription",
                &sub_cron,
                sub_enabled,
                false,
                if self.state.is_embedded_in_lux() {
                    "直查 Lux 媒体库、恢复卡死投递、巡检固定分享并检索分发缺失剧集"
                } else {
                    "对账 Emby 影子库、恢复卡死投递、巡检固定分享并检索分发缺失剧集"
                },
            ),
            self.build_job_descriptor(
                "subscription_metadata_refresh",
                "订阅元数据每小时刷新",
                "subscription",
                CRON_SUBSCRIPTION_METADATA_REFRESH,
                sub_enabled,
                false,
                "每小时自动刷新到期订阅的 TMDB 元数据与新播出集数计划",
            ),
            self.build_job_descriptor(
                "source_feed_poll",
                "全源被动 Feed 轮询",
                "subscription",
                &feed_poll_cron,
                sub_enabled,
                false,
                "按活跃订阅需求拉取 TG/Anime/PanSou/颠影 等非 PT 源被动 Feed 并自动匹配分发",
            ),
            self.build_job_descriptor(
                "pt_keepalive",
                "PT 站点保活",
                "pt",
                CRON_PT_KEEPALIVE_TICK,
                has_pt_site,
                false,
                "按持久化计划对启用网页保活的 PT 站点低频保活，并仅在 auto_checkin 开启时签到",
            ),
            self.build_job_descriptor(
                "pt_rss_autofill",
                "PT RSS 自动发现与巡检",
                "pt",
                &pt_rss_cron,
                pt_rss_enabled,
                false,
                "自动发现 PT Passkey/RSS 链接、拉取解析种子 Feed 并可选匹配活跃订阅",
            ),
            self.build_job_descriptor(
                "cookie_sync",
                "CookieCloud 同步",
                "pt",
                &cookiecloud_cron,
                cookiecloud_cfg.is_some(),
                false,
                "定期从 CookieCloud 拉取最新 Cookie 并热更新到 PT 插件实例",
            ),
            self.build_job_descriptor(
                "delayed_deletions",
                "延迟删片回收清理",
                "filemanager",
                CRON_DELAYED_DELETIONS,
                delayed_enabled,
                false,
                "按安全熔断护栏清理到期云端回收队列并联动刷新缓存与 Emby",
            ),
            self.build_job_descriptor(
                "hexpool_sync",
                "HexPool 共享索引同步",
                "hexpool",
                &hexpool_cron,
                hexpool_enabled,
                false,
                "扫描已配置 STRM 路径并同步纯净 HexPool 共享索引至联邦网关",
            ),
        ]);

        for spec in collect_plugin_scheduled_jobs_for_state(&self.state, &cfg) {
            let targets = collect_plugin_scheduled_instances(&cfg, &spec);
            let label = format!("{} {}", spec.display_name, spec.name);
            jobs.push(self.build_job_descriptor(
                &spec.job_id,
                label,
                "plugin",
                &spec.cron,
                !targets.is_empty(),
                false,
                format!("{}（{} 个启用实例）", spec.description, targets.len()),
            ));
        }

        for (idx, task) in cfg.strm.tasks.iter().enumerate() {
            let id = format!("strm:{idx}");
            let label = if task.name.trim().is_empty() {
                format!("STRM #{}", idx + 1)
            } else {
                format!("STRM: {}", task.name.trim())
            };
            let enabled = task.enabled && task.schedule && !task.cron_expr.trim().is_empty();
            let running = self.state.runtime_tasks.is_running(&id);
            jobs.push(self.build_job_descriptor(
                &id,
                label,
                "strm",
                task.cron_expr.trim(),
                enabled,
                running,
                format!("定时 STRM 同步（{}）", task.path.trim()),
            ));
        }

        for (idx, task) in cfg.organizer.tasks.iter().enumerate() {
            let id = format!("organizer:{idx}");
            let rt_id = format!("organize:{idx}");
            let label = if task.name.trim().is_empty() {
                format!("识别整理 #{}", idx + 1)
            } else {
                format!("识别整理: {}", task.name.trim())
            };
            let enabled = task.enabled && task.schedule && !task.cron_expr.trim().is_empty();
            let running = self.state.runtime_tasks.is_running(&rt_id);
            jobs.push(self.build_job_descriptor(
                &id,
                label,
                "organizer",
                task.cron_expr.trim(),
                enabled,
                running,
                format!(
                    "定时{}整理（{}）",
                    if task.task_type.trim().eq_ignore_ascii_case("local") {
                        "本地"
                    } else {
                        "云盘"
                    },
                    task.source_path.trim()
                ),
            ));
        }

        for (idx, task) in cfg.upload.tasks.iter().enumerate() {
            let id = format!("upload:{idx}");
            let label = if task.name.trim().is_empty() {
                format!("上传任务 #{}", idx + 1)
            } else {
                format!("上传任务: {}", task.name.trim())
            };
            let cron_str = task
                .extra
                .get("cron_expr")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if task.watch { "watch" } else { "" });
            let enabled = task.enabled && (task.watch || !cron_str.is_empty());
            let running = self.state.runtime_tasks.is_running(&id);
            jobs.push(self.build_job_descriptor(
                &id,
                label,
                "upload",
                cron_str,
                enabled,
                running,
                format!(
                    "上传 {} -> {}",
                    task.local_dir.trim(),
                    task.remote_dir.trim()
                ),
            ));
        }

        jobs
    }

    fn trigger_job<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        let state = self.state.clone();
        let registry = self.registry.clone();
        let cancel_rx = self.cancel_rx.clone();
        let arrival_coalescer = self.arrival_coalescer.clone();
        let job_id = id.trim().to_owned();

        Box::pin(async move {
            match job_id.as_str() {
                "db_cleanup" => {
                    let _guard = registry.begin("db_cleanup");
                    let (total_deleted, share_lists, share_skips) =
                        run_db_and_share_cache_cleanup(&state).await?;
                    Ok(json!({
                        "ok": true,
                        "id": "db_cleanup",
                        "triggered": true,
                        "total_deleted": total_deleted,
                        "share_lists_pruned": share_lists,
                        "share_skips_pruned": share_skips,
                    }))
                }
                "115_signin" => {
                    let _guard = registry.begin("115_signin");
                    let (attempted, succeeded, failed) =
                        run_115_sign_in_inner(&state, true).await;
                    Ok(json!({
                        "ok": true,
                        "id": "115_signin",
                        "triggered": true,
                        "attempted": attempted,
                        "succeeded": succeeded,
                        "failed": failed,
                    }))
                }
                "guest_cleanup" => {
                    let _guard = registry.begin("guest_cleanup");
                    let rep = run_guest_watermark_cleanup(&state, true).await;
                    Ok(json!({
                        "ok": true,
                        "id": "guest_cleanup",
                        "triggered": true,
                        "report": rep,
                    }))
                }
                "emby_shadow_sync" | "emby_shadow_sync_full" => {
                    let full = job_id == "emby_shadow_sync_full";
                    let _guard = registry.begin("emby_shadow_sync");
                    let summary = run_emby_shadow_sync(&state, full, "manual").await;
                    Ok(json!({
                        "ok": true,
                        "id": job_id,
                        "triggered": true,
                        "full": full,
                        "summary": summary,
                    }))
                }
                "segment_backfill" => {
                    let _guard = registry.begin("segment_backfill");
                    let outcomes = run_segment_backfill_pass(&state, 10).await?;
                    let saved: usize = outcomes.iter().map(|o| o.saved_segments).sum();
                    Ok(json!({
                        "ok": true,
                        "id": "segment_backfill",
                        "triggered": true,
                        "processed": outcomes.len(),
                        "saved_segments": saved,
                        "outcomes": outcomes,
                    }))
                }
                "subscription_sweep" => {
                    let _guard = registry.begin("subscription_sweep");
                    run_post_delivery_cycle(&state).await;
                    let delivered = run_subscription_sweep(&state).await;
                    Ok(json!({
                        "ok": true,
                        "id": "subscription_sweep",
                        "triggered": true,
                        "delivered": delivered,
                    }))
                }
                "subscription_metadata_refresh" => {
                    let _guard = registry.begin("subscription_metadata_refresh");
                    let refreshed = run_refresh_due_metadata(&state, false).await?;
                    Ok(json!({
                        "ok": true,
                        "id": "subscription_metadata_refresh",
                        "triggered": true,
                        "refreshed": refreshed,
                    }))
                }
                "source_feed_poll" => {
                    let _guard = registry.begin("source_feed_poll");
                    let summary = run_poll_all_source_feeds(&state).await;
                    Ok(json!({
                        "ok": true,
                        "id": "source_feed_poll",
                        "triggered": true,
                        "summary": summary,
                    }))
                }
                "pt_keepalive" => {
                    let _guard = registry.begin("pt_keepalive");
                    let (keepalive_runs, checkin_runs) = run_pt_keepalive_sweep(&state).await;
                    Ok(json!({
                        "ok": true,
                        "id": "pt_keepalive",
                        "triggered": true,
                        "keepalive_runs": keepalive_runs,
                        "checkin_runs": checkin_runs,
                    }))
                }
                "pt_rss_autofill" => {
                    let _guard = registry.begin("pt_rss_autofill");
                    let summary = run_pt_rss_autofill_pass_inner(&state, true).await?;
                    Ok(json!({
                        "ok": true,
                        "id": "pt_rss_autofill",
                        "triggered": true,
                        "summary": summary,
                    }))
                }
                "plugin_scheduler" => {
                    let cfg = state.config_snapshot();
                    let specs = collect_plugin_scheduled_jobs_for_state(&state, &cfg);
                    let mut results = Vec::new();
                    for spec in specs {
                        let _guard = registry.begin(&spec.job_id);
                        results.push(
                            run_plugin_scheduled_job(&state, &spec, "manual", false).await,
                        );
                    }
                    Ok(json!({
                        "ok": true,
                        "id": "plugin_scheduler",
                        "triggered": true,
                        "results": results,
                    }))
                }
                "cookie_sync" => {
                    let _guard = registry.begin("cookie_sync");
                    let synced = run_cookiecloud_sync_once(&state).await;
                    Ok(json!({
                        "ok": true,
                        "id": "cookie_sync",
                        "triggered": true,
                        "synced": synced,
                    }))
                }
                "delayed_deletions" => {
                    let _guard = registry.begin("delayed_deletions");
                    let purged = run_delayed_pending_deletions_once(&state).await?;
                    Ok(json!({
                        "ok": true,
                        "id": "delayed_deletions",
                        "triggered": true,
                        "purged": purged,
                    }))
                }
                "hexpool_sync" => {
                    let _guard = registry.begin("hexpool_sync");
                    let summary = run_hexpool_sync_once(&state).await?;
                    Ok(json!({
                        "ok": true,
                        "id": "hexpool_sync",
                        "triggered": true,
                        "summary": summary,
                    }))
                }
                other => {
                    if other.starts_with("plugin:") {
                        let cfg = state.config_snapshot();
                        let specs = collect_plugin_scheduled_jobs_for_state(&state, &cfg);
                        let spec = specs
                            .into_iter()
                            .find(|s| s.job_id.eq_ignore_ascii_case(other))
                            .ok_or_else(|| {
                                HexError::NotFound(format!(
                                    "plugin scheduled job not found: {other}"
                                ))
                            })?;
                        let _guard = registry.begin(&spec.job_id);
                        let result =
                            run_plugin_scheduled_job(&state, &spec, "manual", false).await;
                        return Ok(json!({
                            "ok": true,
                            "id": spec.job_id,
                            "triggered": true,
                            "result": result,
                        }));
                    }
                    if let Some(rest) = other.strip_prefix("strm:") {
                        let idx: usize = rest.parse().map_err(|_| {
                            HexError::NotFound(format!("invalid STRM scheduler job id: {other}"))
                        })?;
                        let cfg = state.config_snapshot();
                        let task = cfg.strm.tasks.get(idx).cloned().ok_or_else(|| {
                            HexError::NotFound(format!("STRM task #{idx} not found"))
                        })?;
                        if task.path.trim().is_empty() {
                            return Err(HexError::InvalidInput(format!(
                                "STRM task #{idx} remote path is empty"
                            )));
                        }
                        let started = spawn_scheduled_strm_task_inner(
                            state.clone(),
                            idx,
                            task.clone(),
                            cfg.strm.clone(),
                            cfg.system.host.clone(),
                            cancel_rx.clone(),
                            Some(registry.clone()),
                            false,
                        );
                        return Ok(json!({
                            "ok": true,
                            "id": other,
                            "task_index": idx,
                            "task_name": task.name,
                            "triggered": started,
                            "already_running": !started,
                        }));
                    }
                    if let Some(rest) = other
                        .strip_prefix("organizer:")
                        .or_else(|| other.strip_prefix("organize:"))
                    {
                        let idx: usize = rest.parse().map_err(|_| {
                            HexError::NotFound(format!(
                                "invalid organizer scheduler job id: {other}"
                            ))
                        })?;
                        let cfg = state.config_snapshot();
                        let task = cfg.organizer.tasks.get(idx).cloned().ok_or_else(|| {
                            HexError::NotFound(format!("organizer task #{idx} not found"))
                        })?;
                        let started = spawn_scheduled_organizer_task_inner(
                            state.clone(),
                            idx,
                            task.clone(),
                            cfg,
                            arrival_coalescer.clone(),
                            Some(registry.clone()),
                        );
                        return Ok(json!({
                            "ok": true,
                            "id": format!("organizer:{idx}"),
                            "task_index": idx,
                            "task_name": task.name,
                            "triggered": started,
                            "already_running": !started,
                        }));
                    }
                    if let Some(rest) = other.strip_prefix("upload:") {
                        let idx: usize = rest.parse().map_err(|_| {
                            HexError::NotFound(format!("invalid upload scheduler job id: {other}"))
                        })?;
                        let cfg = state.config_snapshot();
                        let task = cfg.upload.tasks.get(idx).cloned().ok_or_else(|| {
                            HexError::NotFound(format!("upload task #{idx} not found"))
                        })?;
                        let started = spawn_scheduled_upload_task(
                            state.clone(),
                            idx,
                            task.clone(),
                            Some(registry.clone()),
                        );
                        return Ok(json!({
                            "ok": true,
                            "id": other,
                            "task_index": idx,
                            "task_name": task.name,
                            "triggered": started,
                            "already_running": !started,
                        }));
                    }
                    Err(HexError::NotFound(format!(
                        "unknown scheduler job id: {other}"
                    )))
                }
            }
        })
    }
}

// =============================================================================
// 1. Cooperative Scheduler Lifecycle Handle
// =============================================================================

/// Handle owning all cooperatively-cancelled background workers, watchers, and coalescers.
///
/// Both [`SchedulerHandle::abort`] (retained for compatibility with `lib.rs`) and [`Drop`]
/// signal cooperative shutdown via watch channels rather than hard-aborting Tokio tasks, so
/// active SQLite write transactions and file operations converge cleanly.
pub struct SchedulerHandle {
    cancel_tx: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    upload_watcher: Arc<Mutex<Option<UploadWatcherController>>>,
    emby_watcher: Arc<Mutex<Option<EmbyStrmWatcher>>>,
    arrival_coalescer: ArrivalCoalescer,
}

impl SchedulerHandle {
    /// Signal cooperative cancellation to all background workers without tearing active writes.
    pub fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }

    /// Backward-compatible alias called by `lib.rs::run_server_with_shutdown`.
    /// Performs cooperative cancellation (never hard `.abort()` on worker tasks).
    pub fn abort(&self) {
        self.cancel();
    }

    /// Number of top-level background worker tasks managed by this scheduler.
    pub fn task_count(&self) -> usize {
        self.tasks
            .lock()
            .map(|guard| guard.len())
            .unwrap_or_default()
    }

    /// Return `true` when every top-level worker task has exited.
    pub fn is_finished(&self) -> bool {
        self.tasks
            .lock()
            .map(|guard| guard.iter().all(JoinHandle::is_finished))
            .unwrap_or(true)
    }

    /// Cooperatively stop all workers & watchers and await clean convergence within 10 seconds.
    pub async fn shutdown(self) {
        let _ = self
            .shutdown_with_timeout(DEFAULT_SHUTDOWN_DRAIN_TIMEOUT)
            .await;
    }

    /// Cooperatively stop all workers & watchers and await clean convergence up to `timeout`.
    /// Returns `true` if every worker converged before the deadline.
    pub async fn shutdown_with_timeout(self, timeout: Duration) -> bool {
        self.cancel();
        self.arrival_coalescer.flush_now();

        let upload_w = self
            .upload_watcher
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        let emby_w = self
            .emby_watcher
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        let handles: Vec<JoinHandle<()>> = self
            .tasks
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();

        let drain = async {
            if let Some(w) = upload_w {
                w.stop().await;
            }
            if let Some(w) = emby_w {
                w.stop().await;
            }
            for handle in handles {
                let _ = handle.await;
            }
        };

        tokio::time::timeout(timeout, drain).await.is_ok()
    }
}

impl Drop for SchedulerHandle {
    fn drop(&mut self) {
        // Pure cooperative cancellation — never call JoinHandle::abort() in Drop.
        let _ = self.cancel_tx.send(true);
    }
}

/// Wait until a watch receiver transitions to `true` (or its sender drops).
async fn wait_cancel(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

/// Sleep for `dur` or return `true` immediately if `cancel_rx` fires.
async fn sleep_or_cancel(dur: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    if *cancel_rx.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        _ = wait_cancel(cancel_rx) => true,
        _ = tokio::time::sleep(dur) => false,
    }
}

/// Spawn the unified background scheduler with full Go-parity workers and cooperative shutdown.
pub fn spawn_scheduler(state: AppState) -> SchedulerHandle {
    let (local_cancel_tx, mut local_cancel_rx) = watch::channel(false);
    let (combined_cancel_tx, combined_cancel_rx) = watch::channel(false);
    let mut state_shutdown_rx = state.shutdown_rx();

    let job_registry = SchedulerJobRegistry::new();
    let arrival_coalescer = build_arrival_coalescer(state.clone());
    let upload_watcher_slot: Arc<Mutex<Option<UploadWatcherController>>> =
        Arc::new(Mutex::new(None));
    let emby_watcher_slot: Arc<Mutex<Option<EmbyStrmWatcher>>> = Arc::new(Mutex::new(None));

    // Mark live service loops active synchronously before spawning so status endpoints never race on boot;
    // Emby monitor reflects `emby_monitor.enabled && emby_configured` (P2-10), while each worker owns a
    // `RunningFlagGuard` that resets its flag to `false` on shutdown.
    let initial_monitor_running =
        emby_monitor_should_run_with_state(&state, &state.config.read());
    state.services.monitor.set_running(initial_monitor_running);
    state.grace_worker.set_running(true);
    state.payment_reconciler.set_running(true);

    // Register live SchedulerBridge so `/api/tasks/scheduler` and `/api/tasks/scheduler/{id}/run`
    // can inspect and trigger built-in and dynamic scheduled jobs (P0 #24).
    state.set_scheduler_bridge(Arc::new(ServerSchedulerBridge {
        state: state.clone(),
        registry: job_registry.clone(),
        cancel_rx: combined_cancel_rx.clone(),
        arrival_coalescer: arrival_coalescer.clone(),
    }));

    // Start hot-reloadable filesystem watchers immediately so local edits are observed.
    start_upload_watcher(&state, &upload_watcher_slot, &arrival_coalescer);
    start_emby_strm_watcher(&state, &emby_watcher_slot);

    let mut tasks: Vec<JoinHandle<()>> = Vec::new();

    // 0. Shutdown fan-in bridge: combines `state.shutdown_rx()` and `SchedulerHandle::cancel()`.
    {
        let runtime_tasks = state.runtime_tasks.clone();
        let tx = combined_cancel_tx.clone();
        tasks.push(tokio::spawn(async move {
            tokio::select! {
                _ = wait_cancel(&mut state_shutdown_rx) => {}
                _ = wait_cancel(&mut local_cancel_rx) => {}
            }
            let _ = tx.send(true);
            let _ = runtime_tasks.cancel_kind(TaskKind::Strm);
            let _ = runtime_tasks.cancel_kind(TaskKind::Organize);
            let _ = runtime_tasks.cancel_kind(TaskKind::Upload);
        }));
    }

    // 1. Config hot-reload watcher: refreshes UploadWatcherController & EmbyStrmWatcher on `"config"` SSE.
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        let uw = upload_watcher_slot.clone();
        let ew = emby_watcher_slot.clone();
        let coalescer = arrival_coalescer.clone();
        tasks.push(tokio::spawn(run_config_reload_loop_with_coalescer(
            st,
            rx,
            uw,
            ew,
            Some(coalescer),
        )));
    }

    // 2. Unified Cron scheduler (STRM, Organizer, 08:00 115 Sign-in, Emby Shadow, CookieCloud, PT Keepalive, 24h Cleanup).
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        let coalescer = arrival_coalescer.clone();
        let reg = job_registry.clone();
        tasks.push(tokio::spawn(run_cron_scheduler_loop(st, rx, coalescer, reg)));
    }

    // 3. Startup recovery + MediaPipelineJob P0-16 4-stage consumer loop.
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        let coalescer = arrival_coalescer.clone();
        tasks.push(tokio::spawn(run_media_pipeline_loop(st, rx, coalescer)));
    }

    // 4. 115 Multi-Account Incremental Life-Events loop (Wave 5 minimal-request guarded).
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        tasks.push(tokio::spawn(run_incremental_life_events_loop(st, rx)));
    }

    // 5. Subscription Engine + PostDeliveryOrchestrator + PinnedShareWatcher + Standalone Downloader loop.
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        let reg = job_registry.clone();
        tasks.push(tokio::spawn(run_subscription_and_delivery_loop(st, rx, reg)));
    }

    // 5b. Hourly TMDB metadata refresh worker for due subscriptions (26th worker, P1-19).
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        let reg = job_registry.clone();
        tasks.push(tokio::spawn(run_subscription_metadata_refresh_loop(st, rx, reg)));
    }

    // 6. Emby Monitor + MediaSegmentBackfillWorker + CoPlay/Sticky/Coupon/Delayed-Deletion Maintenance loop.
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        let reg = job_registry.clone();
        tasks.push(tokio::spawn(run_emby_and_maintenance_loop(st, rx, reg)));
    }

    // 7. Economy GraceWorker + PaymentReconciler loop.
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        tasks.push(tokio::spawn(run_economy_and_payment_loop(st, rx)));
    }

    // 8. HexPool federated `wss://` reverse tunnel supervisor (config-reactive).
    {
        let st = state.clone();
        let rx = combined_cancel_rx.clone();
        tasks.push(tokio::spawn(run_hexpool_tunnel_supervisor(st, rx)));
    }

    SchedulerHandle {
        cancel_tx: local_cancel_tx,
        tasks: Mutex::new(tasks),
        upload_watcher: upload_watcher_slot,
        emby_watcher: emby_watcher_slot,
        arrival_coalescer,
    }
}

/// Backward-compatible entrypoint re-exported by `hexgate_server::lib`.
pub fn spawn_background_scheduler(state: AppState) -> SchedulerHandle {
    spawn_scheduler(state)
}

// =============================================================================
// 2. Arrival Coalescer & Media Server Notification Helpers
// =============================================================================

fn build_arrival_coalescer(state: AppState) -> ArrivalCoalescer {
    ArrivalCoalescer::new(
        Duration::from_secs(5),
        Duration::from_secs(15),
        move |rich: RichNotificationMessage| {
            let st = state.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    deliver_rich_notification(&st, Some("media_arrival"), &rich).await;
                });
            }
        },
    )
}

async fn deliver_rich_notification(
    state: &AppState,
    event_name: Option<&str>,
    rich: &RichNotificationMessage,
) {
    let (go_cfg, rust_channels_enabled) = {
        let cfg = state.config.read();
        (
            cfg.notification.clone(),
            cfg.notifications.enabled && cfg.notifications.channels.iter().any(|c| c.enabled),
        )
    };
    if go_cfg.enabled
        && let Err(e) = state
            .services
            .notifications
            .send_go_config(&go_cfg, event_name, rich)
            .await
    {
        warn!(error = %e, "failed to send Go rich notification");
    }
    if rust_channels_enabled {
        let msg = NotificationMessage {
            title: rich.title.clone(),
            body: rich.content.clone(),
            throttle_key: None,
            throttle_secs: 0,
        };
        let _ = state.notify_configured_channels(&msg).await;
    }
}

fn effective_strm_output_dir(task: &StrmTaskConfig, global_cfg: &StrmConfig) -> String {
    global_cfg.effective_output_dir(task)
}

/// Collect exact local `.strm` output paths from a `StrmRunReport` and its task config.
fn collect_local_strm_paths_for_report(
    global_cfg: &StrmConfig,
    task: &StrmTaskConfig,
    report: &StrmRunReport,
) -> Vec<String> {
    let output_root = PathBuf::from(effective_strm_output_dir(task, global_cfg));
    let root_path = normalize_cloud_path(&task.path);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for obs in &report.observed_files {
        if let Ok(Some((_, local_path))) =
            resolve_strm_output_path(&output_root, &obs.path, &root_path, task.strip_prefix)
        {
            let s = local_path.to_string_lossy().into_owned();
            if seen.insert(s.clone()) {
                out.push(s);
            }
        }
    }
    out
}

/// Filter out STRM tasks that currently have a manual/scheduled run active in `runtime_tasks`
/// so life-events polling never races with an in-flight full scan on the same task/output dir.
pub(crate) fn filter_idle_strm_tasks(
    state: &AppState,
    tasks: &[StrmTaskConfig],
) -> Vec<StrmTaskConfig> {
    let running_indices: HashSet<usize> = state
        .runtime_tasks
        .list(Some(TaskKind::Strm))
        .into_iter()
        .filter(|snap| snap.status == hexgate_upload::TaskStatus::Running)
        .filter_map(|snap| snap.task_index)
        .collect();
    if running_indices.is_empty() {
        return tasks.to_vec();
    }
    tasks
        .iter()
        .enumerate()
        .filter(|(idx, _)| !running_indices.contains(idx))
        .map(|(_, t)| t.clone())
        .collect()
}

/// Trigger best-effort Lux / Emby library notifications whenever STRM files or sidecar metadata
/// were written or pruned.
pub(crate) async fn notify_media_servers_if_changed(state: &AppState, reports: &[StrmRunReport]) {
    let changed_reports: Vec<&StrmRunReport> = reports
        .iter()
        .filter(|r| r.strm_written > 0 || r.orphans_deleted > 0 || r.metadata_downloaded > 0)
        .collect();
    if changed_reports.is_empty() {
        return;
    }

    let strm_cfg = state.config.read().strm.clone();

    let mut created_hints: Vec<hexgate_core::StrmIngestHint> = Vec::new();
    let mut created_seen = HashSet::new();
    let mut deleted_local_paths = Vec::new();
    let mut deleted_seen = HashSet::new();
    let mut fallback_dirs = BTreeSet::new();
    for rep in &changed_reports {
        let mut had_specific_path = false;
        for entry in &rep.added_entries {
            let p = entry.strm_path.trim();
            if !p.is_empty() {
                had_specific_path = true;
                if created_seen.insert(p.to_owned()) {
                    let ext_source = if !entry.file_name.trim().is_empty() {
                        entry.file_name.as_str()
                    } else {
                        entry.remote_path.as_str()
                    };
                    let container_ext = std::path::Path::new(ext_source)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.trim().to_ascii_lowercase())
                        .filter(|e| !e.is_empty() && e != "strm");
                    let mut hint = hexgate_core::StrmIngestHint::from_path(p);
                    hint.remote_path = entry.remote_path.clone();
                    hint.driver_name = entry.driver_name.clone();
                    hint.pick_code = entry.pick_code.clone();
                    hint.file_id = entry.file_id.clone();
                    hint.sha1 = entry.sha1.clone();
                    hint.file_size = entry.file_size;
                    hint.container_ext = container_ext.unwrap_or_default();
                    created_hints.push(hint);
                }
            }
        }
        for removed in &rep.removed_paths {
            let p = removed.trim();
            if !p.is_empty() {
                had_specific_path = true;
                if deleted_seen.insert(p.to_owned()) {
                    deleted_local_paths.push(p.to_owned());
                }
            }
        }
        if !had_specific_path
            && let Some(task) = strm_cfg.tasks.iter().find(|t| t.name == rep.task_name)
        {
            let out_dir = effective_strm_output_dir(task, &strm_cfg);
            if !out_dir.trim().is_empty() {
                fallback_dirs.insert(out_dir);
            }
        }
    }
    for dir in fallback_dirs {
        if created_seen.insert(dir.clone()) {
            created_hints.push(hexgate_core::StrmIngestHint::from_path(dir));
        }
    }

    state
        .notify_media_servers_hints(&created_hints, &deleted_local_paths)
        .await;
}

// =============================================================================
// 3. Cron Deduplication Tracker & Unified Cron Scheduler Loop
// =============================================================================

/// Minute-bucket deduplication tracker preventing duplicate Cron triggers within the same minute.
#[derive(Debug, Default)]
pub(crate) struct CronFireTracker {
    last_fired_minute: HashMap<String, i64>,
}

impl CronFireTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Evaluate `schedule` at `now` (minute granularity) and return `true` at most once per minute bucket.
    pub(crate) fn should_fire<Tz: chrono::TimeZone>(
        &mut self,
        job_key: &str,
        schedule: &CronSchedule,
        now: &DateTime<Tz>,
    ) -> bool {
        if !schedule.matches_minute(now) {
            return false;
        }
        let minute_bucket = now.timestamp().div_euclid(60);
        if self.last_fired_minute.get(job_key) == Some(&minute_bucket) {
            return false;
        }
        self.last_fired_minute
            .insert(job_key.to_owned(), minute_bucket);
        if self.last_fired_minute.len() > 512 {
            let cutoff = minute_bucket - 120;
            self.last_fired_minute.retain(|_, &mut b| b >= cutoff);
        }
        true
    }
}

fn is_generic_115_driver_alias(raw: &str) -> bool {
    let s = raw.trim().to_ascii_lowercase();
    s.is_empty() || matches!(s.as_str(), "115" | "p115" | "dual115" | "115open" | "default")
}

fn resolve_plugin_storage_driver(
    state: &AppState,
    trimmed: &str,
) -> Option<Arc<dyn StorageDriver>> {
    let cfg = state.config.read();
    for inst in &cfg.plugins.instances {
        let ptype = inst.plugin_type.trim().to_ascii_lowercase();
        if ptype == "115" || ptype == "p115" {
            continue;
        }
        if inst.id.eq_ignore_ascii_case(trimmed) || inst.name.eq_ignore_ascii_case(trimmed) {
            if !inst.id.trim().is_empty()
                && let Some(d) = state.drivers.get(inst.id.trim())
            {
                return Some(d);
            }
            if !inst.name.trim().is_empty()
                && let Some(d) = state.drivers.get(inst.name.trim())
            {
                return Some(d);
            }
        }
    }
    None
}

fn resolve_storage_driver(
    state: &AppState,
    preferred_name: &str,
    storage_type: &str,
) -> Option<Arc<dyn StorageDriver>> {
    let pref = normalize_storage_id(preferred_name).trim();
    if !pref.is_empty() {
        if let Some(d) = state.drivers.get(pref) {
            return Some(d);
        }
        if let Some(d115) = state.resolve_115_driver_strict(pref) {
            return Some(d115 as Arc<dyn StorageDriver>);
        }
        if let Some(d) = resolve_plugin_storage_driver(state, pref) {
            return Some(d);
        }
        if !is_generic_115_driver_alias(pref) {
            let stype = normalize_storage_id(storage_type).trim();
            if !stype.is_empty() && !is_generic_115_driver_alias(stype) {
                if let Some(d) = state.drivers.get(stype) {
                    return Some(d);
                }
                if let Some(d) = resolve_plugin_storage_driver(state, stype) {
                    return Some(d);
                }
            }
            return None;
        }
    }
    let stype = normalize_storage_id(storage_type).trim();
    if !stype.is_empty() {
        if let Some(d) = state.drivers.get(stype) {
            return Some(d);
        }
        if let Some(d) = resolve_plugin_storage_driver(state, stype) {
            return Some(d);
        }
        if !is_generic_115_driver_alias(stype) {
            return None;
        }
    }
    state
        .drivers
        .default_115()
        .or_else(|| state.pool115.primary_driver().map(|d| d as Arc<dyn StorageDriver>))
}

fn upload_task_cron_expr(task: &UploadTaskConfig) -> Option<&str> {
    if !task.enabled {
        return None;
    }
    task.extra
        .get("cron_expr")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn collect_due_upload_task_indexes<Tz: chrono::TimeZone>(
    tasks: &[UploadTaskConfig],
    tracker: &mut CronFireTracker,
    now: &DateTime<Tz>,
) -> Vec<usize> {
    let mut due = Vec::new();
    for (idx, task) in tasks.iter().enumerate() {
        let Some(cron_expr) = upload_task_cron_expr(task) else {
            continue;
        };
        let Ok(sched) = CronSchedule::parse(cron_expr) else {
            warn!(task = %task.name, cron = %cron_expr, "invalid upload task cron expression");
            continue;
        };
        let key = format!("upload:{idx}:{}", task.name);
        if tracker.should_fire(&key, &sched, now) {
            due.push(idx);
        }
    }
    due
}

async fn run_cron_scheduler_loop(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
    arrival_coalescer: ArrivalCoalescer,
    registry: SchedulerJobRegistry,
) {
    let mut tracker = CronFireTracker::new();
    let signin_sched = CronSchedule::parse(CRON_DAILY_SIGNIN).ok();
    let shadow_inc_sched = CronSchedule::parse(CRON_EMBY_SHADOW_INC).ok();
    let shadow_full_sched = CronSchedule::parse(CRON_EMBY_SHADOW_FULL).ok();
    let cleanup_sched = CronSchedule::parse(CRON_DAILY_CLEANUP).ok();
    let pt_keepalive_sched = CronSchedule::parse(CRON_DAILY_PT_KEEPALIVE).ok();

    let mut last_cookiecloud_sync: Option<Instant> = None;
    let mut last_pt_keepalive_tick: Option<Instant> = None;
    let mut last_pt_rss_autofill: Option<Instant> = None;
    let mut startup_shadow_done = false;
    let mut startup_plugin_catchup_done = false;
    let mut startup_pt_rss_checked = false;
    let boot_at = Instant::now();
    let startup_pt_rss_sleep = tokio::time::sleep(PT_RSS_AUTOFILL_INITIAL_DELAY);
    tokio::pin!(startup_pt_rss_sleep);

    // Check every 15s so we never miss a 1-minute Cron window while deduping per minute bucket.
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel_rx) => {
                debug!("unified cron scheduler exited cleanly");
                break;
            }
            _ = &mut startup_pt_rss_sleep, if !startup_pt_rss_checked => {
                startup_pt_rss_checked = true;
                let cfg = state.config_snapshot();
                let has_enabled_pt = cfg.plugins.instances.iter().any(|i| {
                    i.enabled
                        && matches!(
                            i.plugin_type.trim().to_ascii_lowercase().as_str(),
                            "pt" | "torznab"
                        )
                });
                if has_enabled_pt && last_pt_rss_autofill.is_none() {
                    let rss_cfg = crate::routes::hexpool_pt_mcp::load_pt_rss_config(&state).await;
                    if rss_cfg.enabled {
                        last_pt_rss_autofill = Some(Instant::now());
                        let st = state.clone();
                        let reg = registry.clone();
                        tokio::spawn(async move {
                            let _guard = reg.begin("pt_rss_autofill");
                            if let Err(e) = run_pt_rss_autofill_pass(&st).await {
                                warn!(error = %e, "initial PT RSS autofill pass failed");
                            }
                        });
                    }
                }
            }
            _ = tick.tick() => {
                let now_local = Local::now();
                let now_utc = Utc::now();
                let now_shanghai = now_utc.with_timezone(&shanghai_offset());
                let cfg = state.config_snapshot();

                // 0a. Delayed startup plugin catch-up once (15s after boot) for daily plugin jobs (e.g. dian115 08:05)
                if !startup_plugin_catchup_done && boot_at.elapsed() >= Duration::from_secs(15) {
                    startup_plugin_catchup_done = true;
                    let st = state.clone();
                    let reg = registry.clone();
                    tokio::spawn(async move {
                        let _ = run_plugin_scheduled_startup_catchup(&st, Utc::now(), Some(&reg)).await;
                    });
                }

                // 0b. Delayed startup Emby shadow sync once (30s after boot; skipped when embedded in Lux)
                if !startup_shadow_done && boot_at.elapsed() >= Duration::from_secs(30) {
                    startup_shadow_done = true;
                    if !state.is_embedded_in_lux()
                        && !cfg.emby.url.trim().is_empty()
                        && !cfg.emby.api_key.trim().is_empty()
                    {
                        let st = state.clone();
                        let reg = registry.clone();
                        tokio::spawn(async move {
                            let _guard = reg.begin("emby_shadow_sync");
                            let _ = run_emby_shadow_sync(&st, false, "startup").await;
                        });
                    }
                }

                // 1. Scheduled STRM tasks (`cfg.strm.tasks`) — runs incremental mode when valid baseline exists (P0 #7.3)
                for (idx, task) in cfg.strm.tasks.iter().enumerate() {
                    if !task.enabled || !task.schedule || task.cron_expr.trim().is_empty() {
                        continue;
                    }
                    let Ok(sched) = CronSchedule::parse(&task.cron_expr) else {
                        warn!(task = %task.name, cron = %task.cron_expr, "invalid STRM task cron expression");
                        continue;
                    };
                    let key = format!("strm:{idx}:{}", task.name);
                    if tracker.should_fire(&key, &sched, &now_local) {
                        spawn_scheduled_strm_task_inner(
                            state.clone(),
                            idx,
                            task.clone(),
                            cfg.strm.clone(),
                            cfg.system.host.clone(),
                            cancel_rx.clone(),
                            Some(registry.clone()),
                            false,
                        );
                    }
                }

                // 2. Scheduled Organizer tasks (`cfg.organizer.tasks`, cloud & local)
                for (idx, task) in cfg.organizer.tasks.iter().enumerate() {
                    if !task.enabled || !task.schedule || task.cron_expr.trim().is_empty() {
                        continue;
                    }
                    let Ok(sched) = CronSchedule::parse(&task.cron_expr) else {
                        warn!(task = %task.name, cron = %task.cron_expr, "invalid organizer task cron expression");
                        continue;
                    };
                    let key = format!("organizer:{idx}:{}", task.name);
                    if tracker.should_fire(&key, &sched, &now_local) {
                        spawn_scheduled_organizer_task_inner(
                            state.clone(),
                            idx,
                            task.clone(),
                            cfg.clone(),
                            arrival_coalescer.clone(),
                            Some(registry.clone()),
                        );
                    }
                }

                // 2a. Scheduled Upload tasks (`cfg.upload.tasks` with `extra["cron_expr"]`)
                for idx in
                    collect_due_upload_task_indexes(&cfg.upload.tasks, &mut tracker, &now_local)
                {
                    if let Some(task) = cfg.upload.tasks.get(idx).cloned() {
                        spawn_scheduled_upload_task(
                            state.clone(),
                            idx,
                            task,
                            Some(registry.clone()),
                        );
                    }
                }

                // 2b. Plugin scheduled actions (e.g. dian115 daily_signin at "5 8 * * *", external UDS manifests, + custom extra["scheduled_actions"])
                for spec in collect_plugin_scheduled_jobs_for_state(&state, &cfg) {
                    if collect_plugin_scheduled_instances(&cfg, &spec).is_empty() {
                        continue;
                    }
                    let Ok(sched) = CronSchedule::parse(&spec.cron) else {
                        warn!(job_id = %spec.job_id, cron = %spec.cron, "invalid plugin scheduled action cron expression");
                        continue;
                    };
                    if tracker.should_fire(&spec.job_id, &sched, &now_shanghai) {
                        let st = state.clone();
                        let reg = registry.clone();
                        let spec_owned = spec.clone();
                        tokio::spawn(async move {
                            let _guard = reg.begin(&spec_owned.job_id);
                            let _ = run_plugin_scheduled_job(&st, &spec_owned, "cron", true).await;
                        });
                    }
                }

                // 3. Daily 08:00 115 Cookie auto sign-in
                if cfg.cookies.sign_in_enabled
                    && let Some(ref sched) = signin_sched
                    && tracker.should_fire("p115:daily_sign_in", sched, &now_local)
                {
                    let st = state.clone();
                    let reg = registry.clone();
                    tokio::spawn(async move {
                        let _guard = reg.begin("115_signin");
                        run_daily_115_sign_in(&st).await;
                    });
                }

                // 4. Emby shadow library sync (daily 04:20 full, every 30m incremental; skipped when embedded in Lux)
                if !state.is_embedded_in_lux()
                    && !cfg.emby.url.trim().is_empty()
                    && !cfg.emby.api_key.trim().is_empty()
                {
                    if let Some(ref sched) = shadow_full_sched
                        && tracker.should_fire("emby:shadow_full", sched, &now_local)
                    {
                        let st = state.clone();
                        let reg = registry.clone();
                        tokio::spawn(async move {
                            let _guard = reg.begin("emby_shadow_sync");
                            let _ = run_emby_shadow_sync(&st, true, "daily_0420").await;
                        });
                    } else if let Some(ref sched) = shadow_inc_sched
                        && tracker.should_fire("emby:shadow_inc", sched, &now_local)
                    {
                        let st = state.clone();
                        let reg = registry.clone();
                        tokio::spawn(async move {
                            let _guard = reg.begin("emby_shadow_sync");
                            let _ = run_emby_shadow_sync(&st, false, "periodic_30m").await;
                        });
                    }
                }

                // 5. CookieCloud periodic PT cookie sync
                if let Some(sync_cfg) = effective_cookiecloud_config(&cfg) {
                    let interval = Duration::from_secs(sync_cfg.effective_cookiecloud_interval_min() * 60);
                    let due = last_cookiecloud_sync
                        .map(|t| t.elapsed() >= interval)
                        .unwrap_or_else(|| boot_at.elapsed() >= Duration::from_secs(60));
                    if due {
                        last_cookiecloud_sync = Some(Instant::now());
                        let st = state.clone();
                        let reg = registry.clone();
                        tokio::spawn(async move {
                            let _guard = reg.begin("cookie_sync");
                            let _ = run_cookiecloud_sync_once(&st).await;
                        });
                    }
                }

                // 6. PT persistent low-frequency keepalive & check-in (every 30m due check + daily fallback)
                let has_enabled_pt = cfg.plugins.instances.iter().any(|i| {
                    i.enabled
                        && matches!(
                            i.plugin_type.trim().to_ascii_lowercase().as_str(),
                            "pt" | "torznab"
                        )
                });
                if has_enabled_pt {
                    let ka_tick_due = last_pt_keepalive_tick
                        .map(|t| t.elapsed() >= Duration::from_secs(30 * 60))
                        .unwrap_or_else(|| boot_at.elapsed() >= Duration::from_secs(90));
                    let daily_ka_due = pt_keepalive_sched
                        .as_ref()
                        .is_some_and(|s| tracker.should_fire("pt:daily_keepalive", s, &now_local));
                    if ka_tick_due || daily_ka_due {
                        last_pt_keepalive_tick = Some(Instant::now());
                        let st = state.clone();
                        let reg = registry.clone();
                        tokio::spawn(async move {
                            let _guard = reg.begin("pt_keepalive");
                            let _ = run_pt_keepalive_sweep_due(&st).await;
                        });
                    }

                    // 6b. PT RSS Autofill & Feed Pass (5s initial delay matching Go, then configured interval)
                    let rss_cfg = crate::routes::hexpool_pt_mcp::load_pt_rss_config(&state).await;
                    if rss_cfg.enabled {
                        let rss_interval = Duration::from_secs(
                            rss_cfg.poll_interval_minutes.clamp(5, 1440) * 60,
                        );
                        let rss_due = last_pt_rss_autofill
                            .map(|t| t.elapsed() >= rss_interval)
                            .unwrap_or_else(|| boot_at.elapsed() >= PT_RSS_AUTOFILL_INITIAL_DELAY);
                        if rss_due {
                            last_pt_rss_autofill = Some(Instant::now());
                            let st = state.clone();
                            let reg = registry.clone();
                            tokio::spawn(async move {
                                let _guard = reg.begin("pt_rss_autofill");
                                if let Err(e) = run_pt_rss_autofill_pass(&st).await {
                                    warn!(error = %e, "scheduled PT RSS autofill pass failed");
                                }
                            });
                        }
                    }
                }

                // 7. 24h SQLite 14-table cleanup + share cache prune (guest cleanup runs every 5m in maintenance loop)
                if let Some(ref sched) = cleanup_sched
                    && tracker.should_fire("system:daily_cleanup", sched, &now_local)
                {
                    let st = state.clone();
                    let reg = registry.clone();
                    tokio::spawn(async move {
                        let _guard_db = reg.begin("db_cleanup");
                        run_daily_maintenance_cleanup(&st).await;
                    });
                }
            }
        }
    }
}

/// Execute one scheduled STRM task run:
/// - When `!force_full` and a fresh, generation-matching incremental baseline exists on a 115 driver,
///   runs incremental STRM sync via `IncrementalSyncer::poll_and_sync_account` (0 full-tree scans).
/// - Otherwise falls back cleanly to `StrmGenerator::run_task_with_options`, always passing `system_host`.
///
/// Returns `(StrmRunReport, used_incremental)`.
pub(crate) async fn execute_scheduled_strm_task(
    state: &AppState,
    idx: usize,
    task: &StrmTaskConfig,
    strm_cfg: &StrmConfig,
    system_host: &str,
    force_full: bool,
    cancel_rx: watch::Receiver<bool>,
) -> Result<(StrmRunReport, bool)> {
    if task.path.trim().is_empty() {
        return Err(HexError::InvalidInput(format!(
            "STRM task #{idx} remote path is empty"
        )));
    }
    let driver = resolve_storage_driver(state, &task.storage_name, &task.storage_type).ok_or_else(
        || {
            HexError::NotFound(format!(
                "storage driver unavailable ({}/{})",
                task.storage_name, task.storage_type
            ))
        },
    )?;
    let effective_task = resolve_effective_task_for_driver(task, driver.as_ref());

    let scope = binding_scope_for_strm_task(idx);
    let scoped_gen = state.store.get_binding_generation(&scope).await.unwrap_or(0);
    let effective_gen = state.strm.resolve_binding_generation(scoped_gen).await;
    let eff_system_host = if !system_host.trim().is_empty() {
        system_host.trim().to_owned()
    } else {
        state.config.read().system.host.clone()
    };
    state.strm.set_system_host(eff_system_host.clone());

    let account_key = {
        let full_cfg = state.config.read();
        crate::state::resolve_strm_account_key(state, &full_cfg, &effective_task, driver.as_ref())
    };
    let effective_output_dir = effective_strm_output_dir(&effective_task, strm_cfg);
    let scoped_key = scoped_baseline_task_key_for_task(
        &account_key,
        &effective_task.name,
        &effective_task.path,
        &effective_output_dir,
    );

    let task_force_full = force_full
        || effective_task
            .extra
            .get("force_full")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

    // P0 #7.3 + D2-P1-2 + Wave 24 D2-P2-1: Prefer incremental STRM sync only when a fresh,
    // generation-matching, path-matching (`root_path` + `output_dir`) baseline exists, using the
    // unified 3-level fallback shared with `StrmGenerator` and `IncrementalSyncer`.
    if !task_force_full && matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
        let now_unix = Utc::now().timestamp();
        let key_scope = hexgate_strm::incremental::resolve_baseline_key_scope(
            &effective_task.name,
            &strm_cfg.tasks,
            true,
        );
        let baseline_opt = hexgate_strm::incremental::load_task_baseline_with_fallback(
            &state.store,
            &account_key,
            driver.account_name(),
            &effective_task.name,
            &effective_task.path,
            &effective_output_dir,
            key_scope,
            false,
        )
        .await
        .ok()
        .and_then(|(_, loaded)| loaded);

        if let Some(loaded) = baseline_opt {
            let gen_ok =
                loaded.binding_generation <= 0 || loaded.binding_generation == effective_gen;
            if gen_ok && loaded.snapshot.is_valid_for_incremental(now_unix) {
                let target_account_name = if !effective_task.storage_name.trim().is_empty() {
                    effective_task.storage_name.trim().to_owned()
                } else {
                    driver.account_name().to_owned()
                };
                let target = AccountSyncTarget {
                    account_key: account_key.clone(),
                    account_name: target_account_name,
                    aliases: Vec::new(),
                    driver: driver.clone(),
                    binding_generation: effective_gen,
                    is_default: true,
                };
                // Wave 20 D2-P1-1: Use isolated single-task incremental sync so a scheduled
                // single-task run never advances the shared account life-event cursor or skips
                // events belonging to sibling STRM tasks on the same 115 account.
                match state
                    .incremental
                    .poll_and_sync_single_task(&target, strm_cfg, &effective_task)
                    .await
                {
                    Ok(inc_report) => {
                        let mut combined = StrmRunReport {
                            task_name: effective_task.name.clone(),
                            ..Default::default()
                        };
                        for rep in inc_report.strm_reports {
                            combined.extend_from(rep);
                        }
                        return Ok((combined, !inc_report.triggered_full_fallback));
                    }
                    Err(e) => {
                        if e.is_rate_limited_or_risk() || e.is_auth() {
                            return Err(e);
                        }
                        warn!(
                            task = %effective_task.name,
                            error = %e,
                            "scheduled incremental STRM sync failed; falling back to full scan"
                        );
                    }
                }
            }
        }
    }

    let all_output_dirs: Vec<String> = strm_cfg
        .tasks
        .iter()
        .map(|t| effective_strm_output_dir(t, strm_cfg))
        .collect();

    let opts = StrmRunOptions {
        all_output_dirs,
        cancel: Some(cancel_rx),
        account_key: Some(account_key.clone()),
        baseline_task_key: Some(scoped_key),
        system_host: eff_system_host,
        redirect_port: 0,
        embedded_protocol: Some(state.is_embedded_in_lux()),
    };

    let report = state
        .strm
        .run_task_with_options(
            driver.clone(),
            strm_cfg,
            &effective_task,
            effective_gen,
            opts,
        )
        .await?;

    Ok((report, false))
}

#[allow(clippy::too_many_arguments)]
fn spawn_scheduled_strm_task_inner(
    state: AppState,
    idx: usize,
    task: StrmTaskConfig,
    strm_cfg: StrmConfig,
    system_host: String,
    mut shutdown_rx: watch::Receiver<bool>,
    registry: Option<SchedulerJobRegistry>,
    force_full: bool,
) -> bool {
    let task_id = format!("strm:{idx}");
    let display_name = if task.name.trim().is_empty() {
        format!("STRM #{idx}")
    } else {
        task.name.clone()
    };
    let handle = match state
        .runtime_tasks
        .start(&task_id, TaskKind::Strm, &display_name, Some(idx))
    {
        Ok(h) => h,
        Err(_) => {
            debug!(task_id = %task_id, "skipping scheduled STRM task: already running");
            return false;
        }
    };

    tokio::spawn(async move {
        let _reg_guard = registry.as_ref().map(|r| r.begin(&task_id));

        // Bridge global shutdown into per-task cancellation (cooperatively ended via `done_tx`)
        let (merged_tx, merged_rx) = watch::channel(handle.is_cancelled() || *shutdown_rx.borrow());
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let mut task_cancel = handle.cancel_token();
        let bridge_handle = tokio::spawn(async move {
            tokio::select! {
                _ = done_rx => {}
                _ = task_cancel.cancelled() => { let _ = merged_tx.send(true); }
                _ = wait_cancel(&mut shutdown_rx) => { let _ = merged_tx.send(true); }
            }
        });

        let res = execute_scheduled_strm_task(
            &state,
            idx,
            &task,
            &strm_cfg,
            &system_host,
            force_full,
            merged_rx,
        )
        .await;
        let _ = done_tx.send(());
        let _ = bridge_handle.await;

        match res {
            Ok((report, used_incremental)) => {
                let mode_label = if used_incremental { "增量" } else { "全量" };
                let summary = format!(
                    "定时 STRM 任务「{}」({mode_label})完成：写入 {}、未变 {}、清理孤儿 {}",
                    display_name,
                    report.strm_written,
                    report.strm_unchanged,
                    report.orphans_deleted
                );
                handle.complete(&summary);
                notify_media_servers_if_changed(&state, std::slice::from_ref(&report)).await;
                let _ = sync_hexpool_from_strm_reports(&state, std::slice::from_ref(&report)).await;
                state.emit_topic_event(
                    "strm",
                    json!({
                        "task_index": idx,
                        "task_name": display_name,
                        "strm_written": report.strm_written,
                        "orphans_deleted": report.orphans_deleted,
                        "incremental": used_incremental,
                        "scheduled": true,
                    }),
                );
                state.emit_system_log("info", "strm", summary, None);
            }
            Err(e) => {
                if handle.is_cancelled() {
                    handle.mark_cancelled("定时 STRM 任务已取消");
                } else {
                    let msg = format!("定时 STRM 任务「{}」失败: {}", display_name, e);
                    handle.fail(&msg);
                    state.emit_system_log("error", "strm", msg, None);
                }
            }
        }
    });
    true
}

fn spawn_scheduled_organizer_task_inner(
    state: AppState,
    idx: usize,
    task: OrganizerTaskConfig,
    cfg: HexgateConfig,
    arrival_coalescer: ArrivalCoalescer,
    registry: Option<SchedulerJobRegistry>,
) -> bool {
    let task_id = format!("organize:{idx}");
    let reg_id = format!("organizer:{idx}");
    let display_name = if task.name.trim().is_empty() {
        format!("Organizer #{idx}")
    } else {
        task.name.clone()
    };
    let handle = match state
        .runtime_tasks
        .start(&task_id, TaskKind::Organize, &display_name, Some(idx))
    {
        Ok(h) => h,
        Err(_) => {
            debug!(task_id = %task_id, "skipping scheduled organizer task: already running");
            return false;
        }
    };

    tokio::spawn(async move {
        let _reg_guard = registry.as_ref().map(|r| r.begin(&reg_id));
        let cancel_token = state.start_organizer_cancel_token(idx);
        let _cancel_guard = OrganizerCancelGuard {
            state: state.clone(),
            task_index: idx,
        };

        // Bridge `TaskRuntimeRegistry` cancellation into the organizer `AtomicBool` token.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let mut rt_cancel = handle.cancel_token();
        let cancel_for_bridge = cancel_token.clone();
        let bridge_handle = tokio::spawn(async move {
            tokio::select! {
                _ = done_rx => {}
                _ = rt_cancel.cancelled() => {
                    cancel_for_bridge.store(true, Ordering::SeqCst);
                }
            }
        });

        let tmdb_client = state
            .shared_tmdb_client()
            .unwrap_or_else(|| Arc::new(state.tmdb_client()));
        let douban_client = state.shared_douban_client();

        if task.task_type.trim().eq_ignore_ascii_case("local") {
            let local_org = LocalOrganizer::new(
                state.store.clone(),
                state.events.clone(),
                tmdb_client,
                douban_client,
            );
            let opts = LocalOrganizerOptions {
                cancel: Some(cancel_token.clone()),
                skip_metadata_scrape: state.should_skip_duplicate_metadata_scrape(),
                ..LocalOrganizerOptions::default()
            };
            let run_res = local_org
                .run_task(idx, &task, &cfg.movie, &cfg.tv, None, &opts)
                .await;
            let _ = done_tx.send(());
            let _ = bridge_handle.await;

            match run_res {
                Ok(rep) => {
                    if rep.cancelled || cancel_token.load(Ordering::Acquire) {
                        handle.mark_cancelled("定时本地整理任务已取消");
                        state.emit_system_log(
                            "warn",
                            "organizer",
                            format!("定时本地整理「{}」已取消", display_name),
                            None,
                        );
                        return;
                    }
                    let summary = format!(
                        "定时本地整理「{}」完成：成功 {}、跳过 {}、待人工复核 {}、失败 {}",
                        display_name, rep.succeeded, rep.skipped, rep.needs_review, rep.failed
                    );
                    handle.complete(&summary);
                    if rep.succeeded > 0 {
                        let arrivals: Vec<ArrivalItem> = rep
                            .items
                            .iter()
                            .filter(|i| i.status == "success" || i.status == "succeeded")
                            .map(|i| {
                                let name = i
                                    .target_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or(&display_name)
                                    .to_owned();
                                ArrivalItem {
                                    key: format!("local:{display_name}:{name}"),
                                    title: name,
                                    media_type: i.media_type.clone(),
                                    ..Default::default()
                                }
                            })
                            .collect();
                        arrival_coalescer.add(&arrivals);
                        if !task.dry_run && !rep.strm_paths.is_empty() {
                            let _ = crate::routes::organizer_sub::run_post_organize_hooks(
                                &state,
                                &cfg,
                                &task,
                                true,
                                "local",
                                &rep.strm_paths,
                            )
                            .await;
                        }
                        state.emit_topic_event(
                            "dashboard",
                            json!({
                                "organizer_task": display_name,
                                "succeeded": rep.succeeded,
                                "local": true,
                            }),
                        );
                    }
                    state.emit_system_log("info", "organizer", summary, None);
                }
                Err(e) => {
                    let msg = format!("定时本地整理「{}」失败: {}", display_name, e);
                    handle.fail(&msg);
                    state.emit_system_log("error", "organizer", msg, None);
                }
            }
            return;
        }

        // Cloud organizer task
        let Some(driver) = resolve_storage_driver(&state, &task.driver_name, "115") else {
            let _ = done_tx.send(());
            let _ = bridge_handle.await;
            let msg = format!("定时整理任务「{}」跳过：无可用云盘存储驱动", display_name);
            handle.fail(&msg);
            state.emit_system_log("warn", "organizer", msg, None);
            return;
        };
        let engine = OrganizerEngine::new(
            state.store.clone(),
            state.events.clone(),
            cfg.organizer.clone(),
        )
        .with_policies(cfg.movie.clone(), cfg.tv.clone())
        .with_tmdb_client(tmdb_client)
        .with_douban_client(douban_client)
        .with_shared_inbox_cache(state.organizer_inbox_cache.clone());

        let run_opts = OrganizeRunOptions {
            task_index: idx as i64,
            task_config: Some(task.clone()),
            movie_policy: Some(cfg.movie.clone()),
            tv_policy: Some(cfg.tv.clone()),
            hint: None,
            plan_key: None,
            overwrite_existing: false,
            enable_move_root: true,
            min_video_size_mb: task.min_video_size_mb,
            cancel: Some(cancel_token.clone()),
            ..Default::default()
        };

        let run_res = engine
            .organize_with_options(
                driver,
                &display_name,
                &task.source_path,
                task.dry_run,
                run_opts,
            )
            .await;
        let _ = done_tx.send(());
        let _ = bridge_handle.await;

        match run_res {
            Ok(rep) => {
                if rep.cancelled || cancel_token.load(Ordering::Acquire) {
                    handle.mark_cancelled("定时整理任务已取消");
                    state.emit_system_log(
                        "warn",
                        "organizer",
                        format!("定时整理任务「{}」已取消", display_name),
                        None,
                    );
                    return;
                }
                let summary = format!(
                    "定时整理任务「{}」完成：成功 {}、跳过 {}、待人工复核 {}、失败 {}",
                    display_name, rep.succeeded, rep.skipped, rep.needs_review, rep.failed
                );
                handle.complete(&summary);

                if !rep.dry_run && rep.succeeded > 0 {
                    let arrivals = build_arrivals_from_organize_report(&rep);
                    arrival_coalescer.add(&arrivals);
                    if task.auto_generate_strm && !rep.strm_paths.is_empty() {
                        let strm_indexes = [task.strm_task_index];
                        let (reports, local_strms) = run_targeted_strm_for_paths(
                            &state,
                            &strm_indexes,
                            &task.driver_name,
                            &rep.strm_paths,
                        )
                        .await;
                        notify_emby_and_lux_targeted(&state, &local_strms, &reports).await;
                    }
                    state.emit_topic_event(
                        "dashboard",
                        json!({
                            "organizer_task": display_name,
                            "succeeded": rep.succeeded,
                            "strm_paths": rep.strm_paths.len(),
                        }),
                    );
                }
                state.emit_system_log("info", "organizer", summary, None);
            }
            Err(e) => {
                let msg = format!("定时整理任务「{}」失败: {}", display_name, e);
                handle.fail(&msg);
                state.emit_system_log("error", "organizer", msg, None);
            }
        }
    });
    true
}

fn spawn_scheduled_upload_task(
    state: AppState,
    idx: usize,
    task: UploadTaskConfig,
    registry: Option<SchedulerJobRegistry>,
) -> bool {
    let task_id = format!("upload:{idx}");
    let display_name = if task.name.trim().is_empty() {
        format!("Upload #{idx}")
    } else {
        task.name.clone()
    };
    let handle = match state
        .runtime_tasks
        .start(&task_id, TaskKind::Upload, &display_name, Some(idx))
    {
        Ok(h) => h,
        Err(_) => {
            debug!(task_id = %task_id, "skipping upload task trigger: already running");
            return false;
        }
    };

    tokio::spawn(async move {
        let _reg_guard = registry.as_ref().map(|r| r.begin(&task_id));
        let drv_name = task.effective_driver_name();
        let Some(driver) = resolve_storage_driver(&state, drv_name, "115") else {
            let msg = format!("上传任务「{}」跳过：无可用存储驱动", display_name);
            handle.fail(&msg);
            state.emit_system_log("warn", "upload", msg, None);
            return;
        };
        let binding_gen = state
            .store
            .get_binding_generation_high_water()
            .await
            .unwrap_or(0);
        let opts = UploadRunOptions {
            task_index: Some(idx),
            task_handle: Some(handle.clone()),
            ..UploadRunOptions::default()
        };
        match state
            .upload
            .run_task_with_options(driver, &task, binding_gen, opts)
            .await
        {
            Ok(sum) => {
                let summary = format!(
                    "上传任务「{}」完成：秒传 {}、直传 {}、跳过 {}、失败 {}",
                    display_name,
                    sum.uploaded_rapid,
                    sum.uploaded_oss,
                    sum.skipped_existing,
                    sum.failed
                );
                if sum.cancelled || handle.is_cancelled() {
                    handle.mark_cancelled(&summary);
                } else {
                    handle.complete(&summary);
                }
                state.emit_system_log("info", "upload", summary, Some(json!(sum)));
                state.emit_topic_event(
                    "downloads",
                    json!({
                        "upload_task": display_name,
                        "uploaded": sum.uploaded_rapid + sum.uploaded_oss,
                    }),
                );
            }
            Err(e) => {
                if handle.is_cancelled() {
                    let msg = format!("上传任务「{}」已取消", display_name);
                    handle.mark_cancelled(&msg);
                    state.emit_system_log("warn", "upload", msg, None);
                } else {
                    let msg = format!("上传任务「{}」失败: {e}", display_name);
                    handle.fail(&msg);
                    state.emit_system_log("error", "upload", msg, None);
                }
            }
        }
    });
    true
}

/// Execute daily 08:00 115 automatic points sign-in across enabled Cookie accounts (deduped by UID).
pub(crate) async fn run_daily_115_sign_in(state: &AppState) {
    let _ = run_115_sign_in_inner(state, false).await;
}

fn collect_115_sign_in_targets(state: &AppState) -> Vec<(String, String, Arc<Driver115>)> {
    let cookies_cfg = state.config.read().cookies.clone();
    let mut seen_uid = HashSet::new();
    let mut targets: Vec<(String, String, Arc<Driver115>)> = Vec::new();

    let main_iter = cookies_cfg
        .main_cookies
        .iter()
        .enumerate()
        .map(|(idx, acct)| (false, idx, acct));
    let guest_iter = cookies_cfg
        .guest_cookies
        .iter()
        .enumerate()
        .map(|(idx, acct)| (true, idx, acct));

    for (is_guest, idx, acct) in main_iter.chain(guest_iter) {
        if !acct.enabled || acct.cookie.trim().is_empty() {
            continue;
        }
        let qk = acct.quota_key();
        if !seen_uid.insert(qk.clone()) {
            continue;
        }
        let synth_name = if is_guest {
            format!("客号 #{}", idx + 1)
        } else {
            format!("主账号 #{}", idx + 1)
        };
        let lookup_name = if acct.name.trim().is_empty() {
            synth_name.clone()
        } else {
            acct.name.trim().to_owned()
        };
        let drv = state
            .pool115
            .driver_by_name(&lookup_name)
            .or_else(|| {
                (!qk.trim().is_empty())
                    .then(|| state.pool115.driver_by_name(&qk))
                    .flatten()
            })
            .or_else(|| {
                (!is_guest && idx == 0)
                    .then(|| state.pool115.primary_driver())
                    .flatten()
                    .filter(|d| qk.trim().is_empty() || d.quota_key().eq_ignore_ascii_case(&qk))
            });
        if let Some(driver) = drv {
            let label = if acct.name.trim().is_empty() {
                if !driver.account_name().trim().is_empty() {
                    driver.account_name().to_owned()
                } else {
                    synth_name
                }
            } else {
                acct.name.trim().to_owned()
            };
            targets.push((label, qk, driver));
        }
    }
    targets
}

async fn run_115_sign_in_inner(state: &AppState, force: bool) -> (usize, usize, usize) {
    let sign_in_enabled = state.config.read().cookies.sign_in_enabled;
    if !force && !sign_in_enabled {
        return (0, 0, 0);
    }

    let targets = collect_115_sign_in_targets(state);

    let attempted = targets.len();
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for (label, qk, driver) in targets {
        match driver.points_sign_in().await {
            Ok(val) => {
                succeeded += 1;
                state.emit_system_log(
                    "info",
                    "115",
                    format!("115 账号「{label}」每日自动签到完成"),
                    Some(json!({
                        "action": "p115.daily_sign_in",
                        "account": label,
                        "quota_key": qk,
                        "result": val,
                    })),
                );
            }
            Err(e) => {
                failed += 1;
                let msg = format!("115 账号「{label}」每日自动签到失败: {e}");
                state.emit_system_log(
                    "error",
                    "115",
                    msg.clone(),
                    Some(json!({
                        "action": "p115.daily_sign_in",
                        "account": label,
                        "quota_key": qk,
                        "error": e.to_string(),
                    })),
                );
                let alert = NotificationMessage {
                    title: format!("115 自动签到异常：{label}"),
                    body: msg,
                    throttle_key: Some(format!("p115_signin_fail:{qk}")),
                    throttle_secs: 3600,
                };
                let _ = state.notify_configured_channels(&alert).await;
            }
        }
    }
    (attempted, succeeded, failed)
}

async fn run_emby_shadow_sync(state: &AppState, full: bool, trigger: &str) -> Value {
    if state.is_embedded_in_lux() {
        return json!({
            "skipped": true,
            "reason": "embedded_in_lux",
            "trigger": trigger,
        });
    }
    match crate::routes::emby_segments::sync_emby_shadow_episodes_parity(state, full).await {
        Ok(sum) => {
            let raw = json!(sum);
            let effective_full = raw.get("full").and_then(Value::as_bool).unwrap_or(full);
            let total = raw.get("total").and_then(Value::as_u64).unwrap_or(0);
            let saved = raw.get("saved").and_then(Value::as_u64).unwrap_or(0);
            let stale_deleted = raw
                .get("stale")
                .and_then(Value::as_u64)
                .or_else(|| raw.get("stale_deleted").and_then(Value::as_u64))
                .unwrap_or(0);
            let skipped_no_tmdb = raw
                .get("skipped_no_tmdb")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let series_count = raw.get("series_count").and_then(Value::as_u64).unwrap_or(0);
            let episodes_upserted = raw
                .get("episodes_upserted")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let movies_upserted = raw
                .get("movies_upserted")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let path_cache_updated = raw
                .get("path_cache_updated")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let synced_at = raw
                .get("synced_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            let summary = json!({
                "full": effective_full,
                "total": total,
                "saved": saved,
                "stale": stale_deleted,
                "stale_deleted": stale_deleted,
                "skipped_no_tmdb": skipped_no_tmdb,
                "series_count": series_count,
                "episodes_upserted": episodes_upserted,
                "movies_upserted": movies_upserted,
                "path_cache_updated": path_cache_updated,
                "synced_at": synced_at,
            });

            if episodes_upserted > 0
                || movies_upserted > 0
                || stale_deleted > 0
                || effective_full
            {
                state.emit_system_log(
                    "info",
                    "emby",
                    format!(
                        "Emby 影子库同步完成（{trigger}，full={effective_full}）：剧集 {series_count} 部、更新 {episodes_upserted} 条（电影 {movies_upserted} 部）、清理失效 {stale_deleted} 条"
                    ),
                    Some(summary.clone()),
                );
                state.emit_topic_event(
                    "emby",
                    json!({ "shadow_sync": summary, "shadow_synced": true }),
                );
            }
            summary
        }
        Err(e) => {
            let err_msg = e.to_string();
            let emby_unconfigured = {
                let emby = &state.config.read().emby;
                emby.url.trim().is_empty() || emby.api_key.trim().is_empty()
            };
            if emby_unconfigured {
                debug!(trigger, full, error = %err_msg, "Emby shadow library sync skipped (not configured)");
                json!({ "error": err_msg, "full": full, "skipped": true })
            } else {
                warn!(trigger, full, error = %err_msg, "Emby shadow library sync failed");
                json!({ "error": err_msg, "full": full })
            }
        }
    }
}

fn effective_cookiecloud_config(cfg: &HexgateConfig) -> Option<PtCookieSyncConfig> {
    if let Some(ref sub_sync) = cfg.subscription.pt_cookie_sync
        && sub_sync.cookiecloud_enabled
        && !sub_sync.cookiecloud_url.trim().is_empty()
        && !sub_sync.cookiecloud_uuid.trim().is_empty()
    {
        return Some(sub_sync.clone());
    }
    if cfg.pt_cookie_sync.cookiecloud_enabled
        && !cfg.pt_cookie_sync.cookiecloud_url.trim().is_empty()
        && !cfg.pt_cookie_sync.cookiecloud_uuid.trim().is_empty()
    {
        return Some(cfg.pt_cookie_sync.clone());
    }
    None
}

fn collect_changed_pt_cookie_instance_ids(
    before: &[PluginInstanceConfig],
    after: &[PluginInstanceConfig],
) -> Vec<String> {
    let effective_cookie = |i: &PluginInstanceConfig| -> String {
        let t = i.token.trim();
        if !t.is_empty() {
            t.to_owned()
        } else {
            plugin_extra_string(i, "cookie")
        }
    };
    let before_map: HashMap<&str, String> = before
        .iter()
        .filter(|i| i.plugin_type.trim().eq_ignore_ascii_case("pt"))
        .map(|i| (i.id.as_str(), effective_cookie(i)))
        .collect();
    after
        .iter()
        .filter(|i| i.plugin_type.trim().eq_ignore_ascii_case("pt"))
        .filter(|inst| {
            before_map
                .get(inst.id.as_str())
                .is_none_or(|prev| prev.as_str() != effective_cookie(inst))
        })
        .filter_map(|inst| {
            let id = inst.id.trim();
            (!id.is_empty()).then(|| id.to_owned())
        })
        .collect()
}

async fn run_cookiecloud_sync_once(state: &AppState) -> bool {
    let (sync_cfg, proxy) = {
        let cfg = state.config.read();
        let Some(sc) = effective_cookiecloud_config(&cfg) else {
            return false;
        };
        let p = if sc.cookiecloud_use_proxy {
            (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone())
        } else if crate::state::is_private_or_local_base_url(&sc.cookiecloud_url) {
            Some("direct".to_owned())
        } else {
            None
        };
        (sc, p)
    };

    let payload = match cookiesync::fetch_cookiecloud(
        &sync_cfg.cookiecloud_url,
        &sync_cfg.cookiecloud_uuid,
        &sync_cfg.cookiecloud_password,
        proxy.as_deref(),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            state.emit_system_log(
                "warn",
                "pt",
                format!("CookieCloud 定时拉取失败: {e}"),
                None,
            );
            return false;
        }
    };

    let ua = (!sync_cfg.cookiecloud_user_agent.trim().is_empty())
        .then_some(sync_cfg.cookiecloud_user_agent.as_str());

    // Optimistically locked persist with 1 retry on concurrent config edit.
    for attempt in 0..2 {
        let rev = state.config_revision();
        let mut next_cfg = state.config_snapshot();
        let before_instances = next_cfg.plugins.instances.clone();
        let report = cookiesync::sync_cookies_to_pt_instances(
            &mut next_cfg.plugins.instances,
            &payload,
            sync_cfg.cookiecloud_auto_create,
            ua,
            None,
        );
        if report.updated == 0 && report.created == 0 {
            debug!("CookieCloud periodic sync found no PT cookie updates");
            return true;
        }
        let after_instances = next_cfg.plugins.instances.clone();
        match state.persist_config(Some(&rev), next_cfg) {
            Ok(_) => {
                crate::routes::hexpool_pt_mcp::mark_pt_cookies_updated(
                    state,
                    &before_instances,
                    &after_instances,
                )
                .await;
                let changed_ids =
                    collect_changed_pt_cookie_instance_ids(&before_instances, &after_instances);
                let filled_rss = if !changed_ids.is_empty() {
                    crate::routes::hexpool_pt_mcp::autofill_pt_rss_for_instances(
                        state,
                        &changed_ids,
                        false,
                    )
                    .await
                } else {
                    HashMap::new()
                };
                state.emit_system_log(
                    "info",
                    "pt",
                    format!(
                        "CookieCloud 同步完成：更新 {} 个 PT 实例、自动创建 {} 个（站点：{}）",
                        report.updated,
                        report.created,
                        report.matched_sites.join(", ")
                    ),
                    Some(json!(report)),
                );
                state.emit_topic_event(
                    "subscriptions",
                    json!({
                        "cookiecloud_sync": report,
                        "rss_discovered_count": filled_rss.len(),
                    }),
                );
                return true;
            }
            Err(e) if attempt == 0 => {
                debug!(error = %e, "CookieCloud persist_config hit revision conflict; retrying once");
            }
            Err(e) => {
                state.emit_system_log(
                    "error",
                    "pt",
                    format!("CookieCloud 同步落盘失败: {e}"),
                    None,
                );
                return false;
            }
        }
    }
    false
}

fn plugin_extra_bool(inst: &PluginInstanceConfig, key: &str, default: bool) -> bool {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_bool()
                .or_else(|| v.as_i64().map(|n| n != 0))
                .or_else(|| match v.as_str()?.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "on" => Some(true),
                    "false" | "0" | "no" | "off" => Some(false),
                    _ => None,
                })
        })
        .unwrap_or(default)
}

/// Evaluate whether scheduled PT keepalive should run for `inst` (`keepalive_enabled` defaults true,
/// while `manual_only` sites are strictly excluded).
pub(crate) fn should_run_pt_keepalive(inst: &PluginInstanceConfig, mode: &str) -> bool {
    if mode.trim().eq_ignore_ascii_case("manual_only") {
        return false;
    }
    plugin_extra_bool(inst, "keepalive_enabled", true)
}

/// Evaluate whether scheduled PT auto check-in should run for `inst` (P0 #28):
/// `auto_checkin` defaults to `false`, and `manual_only` or unsupported sites are strictly excluded.
pub(crate) fn should_run_pt_auto_checkin(
    inst: &PluginInstanceConfig,
    checkin_supported: bool,
    mode: &str,
) -> bool {
    if !checkin_supported || mode.trim().eq_ignore_ascii_case("manual_only") {
        return false;
    }
    plugin_extra_bool(inst, "auto_checkin", false)
}

fn is_pt_plugin_type(raw: &str) -> bool {
    matches!(raw.trim().to_ascii_lowercase().as_str(), "pt" | "torznab")
}

fn plugin_extra_string(inst: &PluginInstanceConfig, key: &str) -> String {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn plugin_extra_i64(inst: &PluginInstanceConfig, key: &str, default: i64) -> i64 {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_u64().map(|n| n as i64))
                .or_else(|| v.as_str()?.trim().parse::<i64>().ok())
        })
        .unwrap_or(default)
}

fn resolve_pt_instance_proxy(inst: &PluginInstanceConfig, global_proxy: Option<&str>) -> String {
    crate::state::resolve_plugin_effective_proxy(inst, global_proxy).unwrap_or_default()
}

fn build_pt_source_from_instance(
    state: &AppState,
    inst: &PluginInstanceConfig,
    state_dir: &Path,
    global_proxy: Option<&str>,
) -> Option<PtSource> {
    if !inst.enabled || !is_pt_plugin_type(&inst.plugin_type) {
        return None;
    }
    let extra_str = |key: &str| -> String { plugin_extra_string(inst, key) };

    let id = if inst.id.trim().is_empty() {
        inst.name.trim()
    } else {
        inst.id.trim()
    };
    if id.is_empty() {
        return None;
    }
    let token = inst.token.trim().to_owned();
    let cookie = extra_str("cookie");
    let api_key = extra_str("api_key");
    let effective_proxy = resolve_pt_instance_proxy(inst, global_proxy);
    let rss_url = {
        let custom = extra_str("rss_url");
        if !custom.is_empty() {
            custom
        } else {
            extra_str("auto_rss_url")
        }
    };
    let driver = {
        let d = extra_str("driver");
        if !d.is_empty() {
            d
        } else if inst.plugin_type.trim().eq_ignore_ascii_case("torznab") {
            "torznab".to_owned()
        } else {
            String::new()
        }
    };
    let mut cfg = PtSourceConfig {
        id: id.to_owned(),
        site_id: {
            let s = extra_str("site_id");
            if !s.is_empty() { s } else { id.to_owned() }
        },
        driver,
        auth_type: extra_str("auth_type"),
        base_url: inst.base_url.clone(),
        api_url: extra_str("api_url"),
        token,
        cookie,
        api_key,
        passkey: extra_str("passkey"),
        rss_url,
        feed_mode: extra_str("feed_mode"),
        auto_confirm_announcement: plugin_extra_bool(inst, "auto_confirm_announcement", true),
        user_agent: extra_str("user_agent"),
        proxy_url: effective_proxy,
        insecure_tls: inst.insecure_tls,
        state_dir: Some(state_dir.to_path_buf()),
        site_config_yaml: extra_str("site_config_yaml"),
    };
    match state.resolve_custom_pt_adapter_for_instance(inst) {
        Ok(Some((resolved_id, pkg, settings))) => {
            cfg.driver = DRIVER_CUSTOM_SCRIPT.to_owned();
            if cfg.site_id.trim().is_empty() || cfg.site_id.eq_ignore_ascii_case(&cfg.id) {
                cfg.site_id = resolved_id;
            }
            PtSource::from_config_with_custom_adapter(
                cfg,
                Some(pkg),
                settings,
                extra_str("authorization"),
            )
            .ok()
        }
        Ok(None) => PtSource::from_config(cfg).ok(),
        Err(e) => {
            warn!(
                instance_id = %inst.id,
                error = %e,
                "custom PT adapter resolution failed for scheduler instance; skipping instead of fabricating stub"
            );
            None
        }
    }
}

// =============================================================================
// 3b. Plugin Scheduled Actions Engine & Startup Catch-Up (Audit 7.13 & 10.13)
// =============================================================================

fn shanghai_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("valid +08:00 offset")
}

fn plugin_job_mutex(job_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<DashMap<String, Arc<tokio::sync::Mutex<()>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(DashMap::new);
    map.entry(job_id.trim().to_ascii_lowercase())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .value()
        .clone()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PluginScheduledJobSpec {
    pub job_id: String,
    pub plugin_id: String,
    pub display_name: String,
    pub spec_id: String,
    pub action_id: String,
    pub name: String,
    pub description: String,
    pub cron: String,
    pub enable_extra_key: String,
    pub mode_extra_key: String,
    pub catchup_after_hour: Option<u8>,
    pub enabled_by_default: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PluginScheduledJobState {
    pub job_id: String,
    pub plugin_id: String,
    pub spec_id: String,
    pub action_id: String,
    #[serde(default)]
    pub last_run_at: String,
    #[serde(default)]
    pub last_run_date: String,
    #[serde(default)]
    pub last_trigger: String,
    #[serde(default)]
    pub last_ok: bool,
    #[serde(default)]
    pub last_message: String,
    #[serde(default)]
    pub instances_attempted: usize,
    #[serde(default)]
    pub instances_succeeded: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PluginSchedulerPersistedState {
    #[serde(default = "default_state_version")]
    pub version: u32,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub jobs: BTreeMap<String, PluginScheduledJobState>,
}

fn default_state_version() -> u32 {
    1
}

fn normalize_plugin_type_id(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn yaml_map_str(map: &serde_yaml_ng::Mapping, keys: &[&str]) -> String {
    for k in keys {
        if let Some(v) = map.get(serde_yaml_ng::Value::String((*k).to_owned()))
            && let Some(s) = v.as_str()
        {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_owned();
            }
        }
    }
    String::new()
}

fn yaml_map_bool(map: &serde_yaml_ng::Mapping, keys: &[&str], default: bool) -> bool {
    for k in keys {
        if let Some(v) = map.get(serde_yaml_ng::Value::String((*k).to_owned())) {
            if let Some(b) = v.as_bool() {
                return b;
            }
            if let Some(s) = v.as_str() {
                match s.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "on" => return true,
                    "false" | "0" | "no" | "off" => return false,
                    _ => {}
                }
            }
        }
    }
    default
}

fn yaml_map_u8(map: &serde_yaml_ng::Mapping, keys: &[&str]) -> Option<u8> {
    for k in keys {
        if let Some(v) = map.get(serde_yaml_ng::Value::String((*k).to_owned())) {
            if let Some(n) = v.as_u64() {
                return u8::try_from(n).ok();
            }
            if let Some(n) = v.as_i64() {
                return u8::try_from(n).ok();
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.trim().parse::<u8>()
            {
                return Some(n);
            }
        }
    }
    None
}

fn json_obj_str(map: &serde_json::Map<String, Value>, keys: &[&str]) -> String {
    for k in keys {
        if let Some(v) = map.get(*k)
            && let Some(s) = v.as_str()
        {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_owned();
            }
        }
    }
    String::new()
}

fn json_obj_u8(map: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u8> {
    for k in keys {
        if let Some(v) = map.get(*k) {
            if let Some(n) = v.as_u64() {
                return u8::try_from(n).ok();
            }
            if let Some(n) = v.as_i64() {
                return u8::try_from(n).ok();
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.trim().parse::<u8>()
            {
                return Some(n);
            }
        }
    }
    None
}

/// Collect declarative scheduled actions across enabled plugin instances and known external UDS plugins
/// (including crashed plugins so scheduled triggers self-heal them via `ensure_client`):
/// - Built-in defaults (e.g. `dian115` `daily_signin` at `"5 8 * * *"` via `dian115_scheduled_actions()`)
/// - Known external UDS plugins declaring `manifest["scheduled_actions"]`
/// - Any plugin instance `extra["scheduled_actions"]` custom specs.
#[cfg(test)]
pub(crate) fn collect_plugin_scheduled_jobs(cfg: &HexgateConfig) -> Vec<PluginScheduledJobSpec> {
    collect_plugin_scheduled_jobs_with_external(cfg, &[])
}

pub(crate) fn collect_plugin_scheduled_jobs_for_state(
    state: &AppState,
    cfg: &HexgateConfig,
) -> Vec<PluginScheduledJobSpec> {
    let known_ext = state.plugin_host.list_known_external_plugins();
    collect_plugin_scheduled_jobs_with_external(cfg, &known_ext)
}

pub(crate) fn collect_plugin_scheduled_jobs_with_external(
    cfg: &HexgateConfig,
    running_plugins: &[ExternalPluginSnapshot],
) -> Vec<PluginScheduledJobSpec> {
    let mut specs = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_plugin_actions: HashSet<(String, String)> = HashSet::new();

    let has_dian115 = cfg
        .plugins
        .instances
        .iter()
        .any(|i| i.enabled && normalize_plugin_type_id(&i.plugin_type) == "dian115");
    if has_dian115 {
        for sa in dian115_scheduled_actions() {
            let job_id = format!("plugin:dian115:{}", sa.id.trim().to_ascii_lowercase());
            let dedup_key = ("dian115".to_owned(), sa.action_id.trim().to_ascii_lowercase());
            if seen_ids.insert(job_id.clone()) && seen_plugin_actions.insert(dedup_key) {
                specs.push(PluginScheduledJobSpec {
                    job_id,
                    plugin_id: "dian115".into(),
                    display_name: "颠影".into(),
                    spec_id: sa.id,
                    action_id: sa.action_id,
                    name: sa.name,
                    description: sa.description,
                    cron: sa.cron,
                    enable_extra_key: sa.enable_extra_key,
                    mode_extra_key: sa.mode_extra_key,
                    catchup_after_hour: Some(sa.catchup_after_hour),
                    enabled_by_default: sa.enabled_by_default,
                });
            }
        }
    }

    // Wave 20 D4-P1-3: Scan running external UDS plugin manifests for `scheduled_actions`,
    // deduplicating by `(plugin_id, action_id)` so built-in specs are never duplicated.
    for ext in running_plugins {
        let pid = normalize_plugin_type_id(&ext.id);
        if pid.is_empty() {
            continue;
        }
        let Some(actions_arr) = ext
            .manifest
            .get("scheduled_actions")
            .and_then(Value::as_array)
        else {
            continue;
        };
        let display_name = ext
            .manifest
            .get("display_name")
            .or_else(|| ext.manifest.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| pid.clone());

        for item in actions_arr {
            let Some(map) = item.as_object() else {
                continue;
            };
            let action_id = json_obj_str(map, &["action_id", "action"]);
            let cron = json_obj_str(map, &["cron", "default_cron", "cron_expr"]);
            if action_id.is_empty() || cron.is_empty() {
                continue;
            }
            let spec_id = {
                let raw_id = json_obj_str(map, &["id", "spec_id"]);
                if raw_id.is_empty() {
                    action_id.clone()
                } else {
                    raw_id
                }
            };
            let job_id = format!("plugin:{pid}:{}", spec_id.to_ascii_lowercase());
            let dedup_key = (pid.clone(), action_id.to_ascii_lowercase());
            if !seen_plugin_actions.insert(dedup_key) || !seen_ids.insert(job_id.clone()) {
                continue;
            }
            let name = {
                let t = json_obj_str(map, &["name", "title"]);
                if t.is_empty() {
                    "定时任务".to_owned()
                } else {
                    t
                }
            };
            let description = json_obj_str(map, &["description"]);
            let enable_extra_key = json_obj_str(map, &["enable_extra_key"]);
            let mode_extra_key = json_obj_str(map, &["mode_extra_key"]);
            let catchup_after_hour = json_obj_u8(map, &["catchup_after_hour"]);
            let enabled_by_default = enable_extra_key.trim().is_empty();
            specs.push(PluginScheduledJobSpec {
                job_id,
                plugin_id: pid.clone(),
                display_name: display_name.clone(),
                spec_id,
                action_id,
                name,
                description,
                cron,
                enable_extra_key,
                mode_extra_key,
                catchup_after_hour,
                enabled_by_default,
            });
        }
    }

    for inst in cfg.plugins.instances.iter().filter(|i| i.enabled) {
        let pid = normalize_plugin_type_id(&inst.plugin_type);
        if pid.is_empty() {
            continue;
        }
        let Some(raw_actions) = inst.extra.get("scheduled_actions") else {
            continue;
        };
        let Some(seq) = raw_actions.as_sequence() else {
            continue;
        };
        let display_name = if !inst.name.trim().is_empty() {
            inst.name.trim().to_owned()
        } else {
            pid.clone()
        };
        for item in seq {
            let Some(map) = item.as_mapping() else {
                continue;
            };
            let action_id = yaml_map_str(map, &["action_id", "action"]);
            let cron = yaml_map_str(map, &["cron", "default_cron", "cron_expr"]);
            if action_id.is_empty() || cron.is_empty() {
                continue;
            }
            let spec_id = {
                let raw_id = yaml_map_str(map, &["id", "spec_id"]);
                if raw_id.is_empty() {
                    action_id.clone()
                } else {
                    raw_id
                }
            };
            let job_id = format!("plugin:{pid}:{}", spec_id.to_ascii_lowercase());
            let dedup_key = (pid.clone(), action_id.to_ascii_lowercase());
            if !seen_plugin_actions.insert(dedup_key) || !seen_ids.insert(job_id.clone()) {
                continue;
            }
            let name = {
                let t = yaml_map_str(map, &["name", "title"]);
                if t.is_empty() {
                    "定时任务".to_owned()
                } else {
                    t
                }
            };
            let description = yaml_map_str(map, &["description"]);
            let enable_extra_key = yaml_map_str(map, &["enable_extra_key"]);
            let mode_extra_key = yaml_map_str(map, &["mode_extra_key"]);
            let catchup_after_hour = yaml_map_u8(map, &["catchup_after_hour"]);
            let enabled_by_default = yaml_map_bool(
                map,
                &["enabled_by_default"],
                enable_extra_key.trim().is_empty(),
            );
            specs.push(PluginScheduledJobSpec {
                job_id,
                plugin_id: pid.clone(),
                display_name: display_name.clone(),
                spec_id,
                action_id,
                name,
                description,
                cron,
                enable_extra_key,
                mode_extra_key,
                catchup_after_hour,
                enabled_by_default,
            });
        }
    }

    specs
}

pub(crate) fn collect_plugin_scheduled_instances(
    cfg: &HexgateConfig,
    spec: &PluginScheduledJobSpec,
) -> Vec<PluginInstanceConfig> {
    cfg.plugins
        .instances
        .iter()
        .filter(|inst| {
            if !inst.enabled || normalize_plugin_type_id(&inst.plugin_type) != spec.plugin_id {
                return false;
            }
            if !spec.enable_extra_key.trim().is_empty() {
                // Wave 20 D4-P1-1: Any scheduled action declaring a non-empty `enable_extra_key`
                // defaults strictly to `false` (aligning with Go `isPluginScheduledActionEnabled`).
                return plugin_extra_bool(inst, &spec.enable_extra_key, false);
            }
            true
        })
        .cloned()
        .collect()
}

/// Determine whether a daily plugin scheduled action missed today's scheduled window while offline
/// and has not yet completed today (Asia/Shanghai calendar day, matching Go `plugin_scheduler.go`).
pub(crate) fn should_run_plugin_startup_catchup(
    spec: &PluginScheduledJobSpec,
    persisted: Option<&PluginScheduledJobState>,
    now_utc: DateTime<Utc>,
) -> bool {
    let Some(catchup_hr) = spec.catchup_after_hour else {
        return false;
    };
    if catchup_hr > 23 {
        return false;
    }
    let now_sh = now_utc.with_timezone(&shanghai_offset());
    let now_mins = now_sh.hour() * 60 + now_sh.minute();

    // If cron specifies an exact daily `<min> <hour> * * *` window (e.g. "5 8 * * *"),
    // treat the window as missed once local Shanghai time reaches or passes that minute.
    let fields: Vec<&str> = spec.cron.split_whitespace().collect();
    let window_passed = if fields.len() == 5
        && fields[2] == "*"
        && fields[3] == "*"
        && fields[4] == "*"
        && let (Ok(min), Ok(hr)) = (fields[0].parse::<u32>(), fields[1].parse::<u32>())
        && min <= 59
        && hr <= 23
    {
        now_mins >= hr * 60 + min
    } else {
        (now_sh.hour() as u8) >= catchup_hr
    };
    if !window_passed {
        return false;
    }

    let today = now_sh.format("%Y-%m-%d").to_string();
    !persisted.is_some_and(|st| st.last_run_date == today && st.last_ok)
}

async fn load_plugin_scheduler_state(state: &AppState) -> PluginSchedulerPersistedState {
    match state
        .store
        .get_internal_state_json(STATE_KEY_PLUGIN_SCHEDULER)
        .await
    {
        Ok(Some(raw)) if !raw.trim().is_empty() => {
            serde_json::from_str::<PluginSchedulerPersistedState>(&raw).unwrap_or_default()
        }
        _ => PluginSchedulerPersistedState::default(),
    }
}

async fn save_plugin_scheduler_state(
    state: &AppState,
    persisted: &PluginSchedulerPersistedState,
) {
    if let Ok(raw) = serde_json::to_string(persisted)
        && let Err(e) = state
            .store
            .set_internal_state_json(STATE_KEY_PLUGIN_SCHEDULER, &raw)
            .await
    {
        warn!(error = %e, "failed to persist plugin_scheduler_state");
    }
}

async fn execute_plugin_scheduled_action_live(
    state: &AppState,
    plugin_id: &str,
    inst: &PluginInstanceConfig,
    action_id: &str,
    params: &Value,
) -> Result<SourceActionResponse> {
    let norm_pid = normalize_plugin_type_id(plugin_id);

    // Wave 20 D4-P1-3: Prefer external UDS plugin if running/respawnable for `norm_pid`
    if let Ok((client, _)) = state.plugin_host.ensure_client(&norm_pid).await {
        let effective_id = if !inst.id.trim().is_empty() {
            inst.id.trim()
        } else {
            inst.name.trim()
        };
        let cfg_json =
            state.build_remote_plugin_instance_config_json(inst, effective_id, &norm_pid);
        client.upsert_instance(effective_id, &cfg_json).await?;
        let val = client
            .execute_instance_action_long(effective_id, action_id, params.clone())
            .await?;
        let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(true);
        let message = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let data = val.get("data").cloned().unwrap_or(val);
        return Ok(SourceActionResponse { ok, message, data });
    }

    let proxy = {
        let cfg = state.config.read();
        (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone())
    };
    let state_dir = state.data_dir().join("plugins").join("state");

    match norm_pid.as_str() {
        "dian115" => {
            // Wave 20 D4-P1-3: Reuse long-lived cached `Dian115Source` in `state.dian115_sources`
            // so `risk_until` cooldowns, `browser_session`, and points/entitlements state persist.
            let src = state.get_or_build_dian115_source(inst)?;
            src.execute_action(action_id, params).await
        }
        "pt" | "torznab" => {
            let pt = build_pt_source_from_instance(state, inst, &state_dir, proxy.as_deref())
                .ok_or_else(|| HexError::NotFound(format!("PT source unavailable: {}", inst.id)))?;
            pt.execute_action(action_id, params).await
        }
        other => Err(HexError::Unsupported(format!(
            "plugin scheduled action not supported for plugin type: {other}"
        ))),
    }
}

pub(crate) async fn run_plugin_scheduled_job(
    state: &AppState,
    spec: &PluginScheduledJobSpec,
    trigger: &str,
    skip_if_done_today: bool,
) -> Value {
    let st = state.clone();
    run_plugin_scheduled_job_with_executor(
        state,
        spec,
        trigger,
        skip_if_done_today,
        Utc::now(),
        move |plugin_id, inst, action_id, params| {
            let st_inner = st.clone();
            async move {
                execute_plugin_scheduled_action_live(&st_inner, &plugin_id, &inst, &action_id, &params)
                    .await
            }
        },
    )
    .await
}

pub(crate) async fn run_plugin_scheduled_job_with_executor<F, Fut>(
    state: &AppState,
    spec: &PluginScheduledJobSpec,
    trigger: &str,
    skip_if_done_today: bool,
    now_utc: DateTime<Utc>,
    exec_fn: F,
) -> Value
where
    F: Fn(String, PluginInstanceConfig, String, Value) -> Fut,
    Fut: Future<Output = Result<SourceActionResponse>>,
{
    let mu = plugin_job_mutex(&spec.job_id);
    let _guard = mu.lock().await;

    let today = now_utc
        .with_timezone(&shanghai_offset())
        .format("%Y-%m-%d")
        .to_string();
    let mut persisted = load_plugin_scheduler_state(state).await;
    if skip_if_done_today
        && persisted
            .jobs
            .get(&spec.job_id)
            .is_some_and(|st| st.last_run_date == today && st.last_ok)
    {
        return json!({
            "job_id": spec.job_id,
            "skipped": true,
            "reason": "already_done_today",
            "date": today,
        });
    }

    let cfg = state.config_snapshot();
    let targets = collect_plugin_scheduled_instances(&cfg, spec);
    if targets.is_empty() {
        return json!({
            "job_id": spec.job_id,
            "skipped": true,
            "reason": "no_enabled_instances",
            "attempted": 0,
            "succeeded": 0,
        });
    }

    let mut attempted = 0usize;
    let mut succeeded = 0usize;
    let mut instance_results = Vec::with_capacity(targets.len());
    let mut last_message = String::new();

    for inst in targets {
        attempted += 1;
        let inst_label = if !inst.name.trim().is_empty() {
            inst.name.trim().to_owned()
        } else if !inst.id.trim().is_empty() {
            inst.id.trim().to_owned()
        } else {
            spec.display_name.clone()
        };

        let mut params = json!({
            "skip_if_done_today": skip_if_done_today,
            "trigger": trigger,
        });
        if !spec.mode_extra_key.trim().is_empty() {
            let mode = {
                let raw = plugin_extra_string(&inst, &spec.mode_extra_key).to_ascii_lowercase();
                if raw.is_empty() {
                    "normal".to_owned()
                } else {
                    raw
                }
            };
            if let Some(obj) = params.as_object_mut() {
                obj.insert("mode".into(), json!(mode));
            }
        }

        match exec_fn(
            spec.plugin_id.clone(),
            inst.clone(),
            spec.action_id.clone(),
            params,
        )
        .await
        {
            Ok(resp) if resp.ok => {
                succeeded += 1;
                let msg = if resp.message.trim().is_empty() {
                    "执行成功".to_owned()
                } else {
                    resp.message.trim().to_owned()
                };
                last_message = msg.clone();
                state.emit_system_log(
                    "info",
                    "subscription",
                    format!(
                        "{}「{}」{}（{}）成功：{}",
                        spec.display_name, inst_label, spec.name, trigger, msg
                    ),
                    Some(json!({
                        "action": format!("{}.{}", spec.plugin_id, spec.spec_id),
                        "job_id": spec.job_id,
                        "instance": inst_label,
                        "trigger": trigger,
                        "data": resp.data,
                    })),
                );
                instance_results.push(json!({
                    "instance_id": inst.id,
                    "instance_name": inst_label,
                    "ok": true,
                    "message": msg,
                    "data": resp.data,
                }));
            }
            Ok(resp) => {
                let msg = if resp.message.trim().is_empty() {
                    "未成功".to_owned()
                } else {
                    resp.message.trim().to_owned()
                };
                last_message = msg.clone();
                state.emit_system_log(
                    "warn",
                    "subscription",
                    format!(
                        "{}「{}」{}（{}）未成功：{}",
                        spec.display_name, inst_label, spec.name, trigger, msg
                    ),
                    Some(json!({
                        "action": format!("{}.{}", spec.plugin_id, spec.spec_id),
                        "job_id": spec.job_id,
                        "instance": inst_label,
                        "trigger": trigger,
                        "data": resp.data,
                    })),
                );
                instance_results.push(json!({
                    "instance_id": inst.id,
                    "instance_name": inst_label,
                    "ok": false,
                    "message": msg,
                    "data": resp.data,
                }));
            }
            Err(e) => {
                let msg = e.to_string();
                last_message = msg.clone();
                state.emit_system_log(
                    "warn",
                    "subscription",
                    format!(
                        "{}「{}」{}（{}）失败：{}",
                        spec.display_name, inst_label, spec.name, trigger, msg
                    ),
                    Some(json!({
                        "action": format!("{}.{}", spec.plugin_id, spec.spec_id),
                        "job_id": spec.job_id,
                        "instance": inst_label,
                        "trigger": trigger,
                        "error": msg,
                    })),
                );
                instance_results.push(json!({
                    "instance_id": inst.id,
                    "instance_name": inst_label,
                    "ok": false,
                    "error": msg,
                }));
            }
        }
    }

    let all_ok = attempted > 0 && succeeded == attempted;
    let now_iso = now_utc.to_rfc3339();
    persisted.version = 1;
    persisted.updated_at = now_iso.clone();
    persisted.jobs.insert(
        spec.job_id.clone(),
        PluginScheduledJobState {
            job_id: spec.job_id.clone(),
            plugin_id: spec.plugin_id.clone(),
            spec_id: spec.spec_id.clone(),
            action_id: spec.action_id.clone(),
            last_run_at: now_iso.clone(),
            last_run_date: today.clone(),
            last_trigger: trigger.to_owned(),
            last_ok: all_ok,
            last_message: last_message.clone(),
            instances_attempted: attempted,
            instances_succeeded: succeeded,
        },
    );
    save_plugin_scheduler_state(state, &persisted).await;

    json!({
        "job_id": spec.job_id,
        "plugin_id": spec.plugin_id,
        "spec_id": spec.spec_id,
        "trigger": trigger,
        "date": today,
        "last_run_at": now_iso,
        "ok": all_ok,
        "attempted": attempted,
        "succeeded": succeeded,
        "message": last_message,
        "instances": instance_results,
    })
}

async fn run_plugin_scheduled_startup_catchup(
    state: &AppState,
    now_utc: DateTime<Utc>,
    registry: Option<&SchedulerJobRegistry>,
) -> usize {
    let st = state.clone();
    run_plugin_scheduled_startup_catchup_with_executor(
        state,
        now_utc,
        registry,
        move |plugin_id, inst, action_id, params| {
            let st_inner = st.clone();
            async move {
                execute_plugin_scheduled_action_live(
                    &st_inner,
                    &plugin_id,
                    &inst,
                    &action_id,
                    &params,
                )
                .await
            }
        },
    )
    .await
}

async fn run_plugin_scheduled_startup_catchup_with_executor<F, Fut>(
    state: &AppState,
    now_utc: DateTime<Utc>,
    registry: Option<&SchedulerJobRegistry>,
    exec_fn: F,
) -> usize
where
    F: Fn(String, PluginInstanceConfig, String, Value) -> Fut + Clone,
    Fut: Future<Output = Result<SourceActionResponse>>,
{
    let cfg = state.config_snapshot();
    let specs = collect_plugin_scheduled_jobs_for_state(state, &cfg);
    if specs.is_empty() {
        return 0;
    }
    let persisted = load_plugin_scheduler_state(state).await;
    let mut executed = 0usize;
    for spec in specs {
        if collect_plugin_scheduled_instances(&cfg, &spec).is_empty() {
            continue;
        }
        if !should_run_plugin_startup_catchup(&spec, persisted.jobs.get(&spec.job_id), now_utc) {
            continue;
        }
        let _reg_guard = registry.map(|r| r.begin(&spec.job_id));
        let res = run_plugin_scheduled_job_with_executor(
            state,
            &spec,
            "startup_catchup",
            true,
            now_utc,
            exec_fn.clone(),
        )
        .await;
        if !res.get("skipped").and_then(Value::as_bool).unwrap_or(false) {
            executed += 1;
        }
    }
    executed
}

// =============================================================================
// 3c. PT Persistent Keepalive & PT RSS Autofill (Audit 9.10)
// =============================================================================

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(t)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

pub(crate) async fn run_pt_keepalive_sweep(state: &AppState) -> (usize, usize) {
    run_pt_keepalive_sweep_inner(state, true).await
}

pub(crate) async fn run_pt_keepalive_sweep_due(state: &AppState) -> (usize, usize) {
    run_pt_keepalive_sweep_inner(state, false).await
}

/// Authoritative per-site persisted state for `"pt_keepalive_status"` shared between the
/// background scheduler and `/api/pt/keepalive/*` HTTP/MCP endpoints (Wave 22 D4-P1-1).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PtKeepaliveSitePersisted {
    #[serde(default)]
    pub instance_id: String,
    #[serde(default)]
    pub site_id: String,
    #[serde(default)]
    pub first_seen_at: String,
    #[serde(default)]
    pub last_keepalive_at: String,
    #[serde(default)]
    pub last_keepalive_status: String,
    #[serde(default)]
    pub last_keepalive_message: String,
    #[serde(default)]
    pub next_keepalive_at: String,
    #[serde(default)]
    pub last_checkin_at: String,
    #[serde(default)]
    pub last_checkin_date: String,
    #[serde(default)]
    pub last_checkin_status: String,
    #[serde(default)]
    pub last_checkin_message: String,
    #[serde(default)]
    pub checkin_streak: i64,
    #[serde(default)]
    pub last_points_delta: i64,
    #[serde(default)]
    pub next_checkin_at: String,
    #[serde(default)]
    pub last_manual_login_at: String,
    #[serde(default)]
    pub last_cookie_updated_at: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub total_keepalives: u64,
    #[serde(default)]
    pub total_checkins: u64,
}

/// Authoritative persisted state for `"pt_keepalive_status"` (Wave 22 D4-P1-1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PtKeepalivePersistedState {
    #[serde(default = "default_state_version")]
    pub version: u32,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub last_run_at: String,
    #[serde(default)]
    pub last_summary: Option<Value>,
    #[serde(default)]
    pub keepalive_runs: usize,
    #[serde(default)]
    pub checkin_runs: usize,
    #[serde(default)]
    pub sites: BTreeMap<String, PtKeepaliveSitePersisted>,
}

impl Default for PtKeepalivePersistedState {
    fn default() -> Self {
        Self {
            version: default_state_version(),
            updated_at: String::new(),
            last_run_at: String::new(),
            last_summary: None,
            keepalive_runs: 0,
            checkin_runs: 0,
            sites: BTreeMap::new(),
        }
    }
}

/// Deserialize `"pt_keepalive_status"` with backward-compatible migration from legacy top-level
/// `"items": [...]` / `"summary"` payloads into the authoritative `"sites"` map.
pub(crate) fn parse_pt_keepalive_persisted_state(raw: &str) -> PtKeepalivePersistedState {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return PtKeepalivePersistedState::default();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return PtKeepalivePersistedState::default();
    };
    let mut persisted =
        serde_json::from_value::<PtKeepalivePersistedState>(val.clone()).unwrap_or_default();

    // Backward-compatible migration: legacy scheduler payloads stored `"items": [...]` without `"sites"`.
    if persisted.sites.is_empty()
        && let Some(items) = val.get("items").and_then(Value::as_array)
    {
        for it in items {
            if let Ok(mut rec) = serde_json::from_value::<PtKeepaliveSitePersisted>(it.clone()) {
                let id = rec.instance_id.trim().to_owned();
                if id.is_empty() {
                    continue;
                }
                rec.instance_id = id.clone();
                if rec.status.is_empty() {
                    if !rec.last_keepalive_status.is_empty() {
                        rec.status = rec.last_keepalive_status.clone();
                    } else if let Some(health) = it.get("health").and_then(Value::as_str) {
                        rec.status = health.trim().to_owned();
                    }
                }
                persisted.sites.insert(id, rec);
            }
        }
    }
    if persisted.last_summary.is_none()
        && let Some(summary) = val.get("summary")
        && !summary.is_null()
    {
        persisted.last_summary = Some(summary.clone());
    }
    persisted
}

pub(crate) async fn load_pt_keepalive_persisted_state(
    state: &AppState,
) -> PtKeepalivePersistedState {
    match state
        .store
        .get_internal_state_json(STATE_KEY_PT_KEEPALIVE)
        .await
    {
        Ok(Some(raw)) if !raw.trim().is_empty() => parse_pt_keepalive_persisted_state(&raw),
        _ => {
            // Backward-compatible migration from Go's `/data/pt_keepalive_state.json`.
            let legacy_path = state.data_dir().join("pt_keepalive_state.json");
            if let Ok(raw) = tokio::fs::read_to_string(&legacy_path).await
                && !raw.trim().is_empty()
            {
                let mut migrated = parse_pt_keepalive_persisted_state(&raw);
                if !migrated.sites.is_empty() {
                    info!(
                        path = %legacy_path.display(),
                        sites = migrated.sites.len(),
                        "migrated legacy Go pt_keepalive_state.json into SQLite internal state"
                    );
                    save_pt_keepalive_persisted_state(state, &mut migrated).await;
                    return migrated;
                }
            }
            PtKeepalivePersistedState::default()
        }
    }
}

pub(crate) async fn save_pt_keepalive_persisted_state(
    state: &AppState,
    persisted: &mut PtKeepalivePersistedState,
) {
    persisted.version = default_state_version();
    persisted.updated_at = Utc::now().to_rfc3339();
    if let Ok(raw) = serde_json::to_string(persisted)
        && let Err(e) = state
            .store
            .set_internal_state_json(STATE_KEY_PT_KEEPALIVE, &raw)
            .await
    {
        warn!(error = %e, "failed to persist pt_keepalive_status");
    }
}

pub(crate) fn ensure_pt_keepalive_site_entry<'a>(
    persisted: &'a mut PtKeepalivePersistedState,
    instance_id: &str,
    site_id: &str,
    now_iso: &str,
) -> &'a mut PtKeepaliveSitePersisted {
    let entry = persisted
        .sites
        .entry(instance_id.to_owned())
        .or_insert_with(|| PtKeepaliveSitePersisted {
            instance_id: instance_id.to_owned(),
            site_id: site_id.to_owned(),
            first_seen_at: now_iso.to_owned(),
            ..Default::default()
        });
    if entry.instance_id.is_empty() {
        entry.instance_id = instance_id.to_owned();
    }
    if !site_id.trim().is_empty() {
        entry.site_id = site_id.to_owned();
    }
    if entry.first_seen_at.is_empty() {
        entry.first_seen_at = now_iso.to_owned();
    }
    entry
}

async fn run_pt_keepalive_sweep_inner(state: &AppState, force_all: bool) -> (usize, usize) {
    let _guard = state.pt_keepalive_lock.lock().await;

    let (instances, proxy) = {
        let cfg = state.config.read();
        let p = (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone());
        (cfg.plugins.instances.clone(), p)
    };
    let state_dir = state.data_dir().join("plugins").join("state");
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let today = now
        .with_timezone(&shanghai_offset())
        .format("%Y-%m-%d")
        .to_string();

    // Wave 22 D4-P1-1: Load unified authoritative `PtKeepalivePersistedState` (`sites` map)
    // shared with `/api/pt/keepalive/*`, automatically migrating legacy `"items"` payloads.
    let mut persisted = load_pt_keepalive_persisted_state(state).await;

    let mut keepalive_runs = 0usize;
    let mut checkin_runs = 0usize;

    let mut total_cnt = 0usize;
    let mut enabled_cnt = 0usize;
    let mut ok_cnt = 0usize;
    let mut need_attention = 0usize;
    let mut expired_or_challenge = 0usize;
    let mut manual_only = 0usize;
    let mut auto_checkin_enabled = 0usize;

    for inst in instances.iter().filter(|i| is_pt_plugin_type(&i.plugin_type)) {
        total_cnt += 1;

        let interval_days = plugin_extra_i64(inst, "keepalive_interval_days", 2).clamp(1, 30);

        let pt_src_opt = if inst.enabled {
            build_pt_source_from_instance(state, inst, &state_dir, proxy.as_deref())
        } else {
            None
        };

        let explicit_cookie = plugin_extra_string(inst, "cookie");
        let explicit_api_key = plugin_extra_string(inst, "api_key");
        let auth_type = plugin_extra_string(inst, "auth_type");

        let (
            site_id,
            _site_name,
            mut preset_mode,
            mut checkin_supported,
            _inactivity_days,
            effective_driver,
        ) = if let Some(ref pt_src) = pt_src_opt {
            (
                pt_src.preset().id.clone(),
                pt_src.preset().name.clone(),
                pt_src.preset().effective_keepalive_mode().to_owned(),
                pt_src.preset().supports_checkin(),
                pt_src.preset().effective_inactivity_days(),
                pt_src.preset().driver.clone(),
            )
        } else {
            let sid = {
                let s = plugin_extra_string(inst, "site_id");
                if !s.is_empty() { s } else { inst.id.clone() }
            };
            let sname = if !inst.name.trim().is_empty() {
                inst.name.trim().to_owned()
            } else {
                sid.clone()
            };
            let drv = {
                let d = plugin_extra_string(inst, "driver");
                if !d.is_empty() {
                    d.to_ascii_lowercase()
                } else if inst.plugin_type.trim().eq_ignore_ascii_case("torznab") {
                    "torznab".to_owned()
                } else {
                    hexgate_sources::ptcatalog::DRIVER_NEXUSPHP.to_owned()
                }
            };
            let mode =
                if drv == "mteam_api" || drv == "torznab" || sid.eq_ignore_ascii_case("mteam") {
                    "manual_only".to_owned()
                } else {
                    "web_visit".to_owned()
                };
            (sid, sname, mode, false, 60, drv)
        };

        // Wave 27 D4-P1-2: Non-preset API-key sites (`auth_type ∈ {"apikey","api_key","token"}`)
        // and Torznab indexers MUST always be treated as `manual_only` so `inst.token` is never
        // sent as a browser Cookie during keepalive/check-in sweeps.
        if hexgate_sources::is_api_key_pt_config(
            &effective_driver,
            &auth_type,
            !explicit_cookie.is_empty(),
            !explicit_api_key.is_empty(),
        ) {
            preset_mode = "manual_only".to_owned();
            checkin_supported = false;
        }

        let has_web_cookie = if preset_mode.eq_ignore_ascii_case("manual_only") {
            !explicit_cookie.is_empty()
        } else {
            !inst.token.trim().is_empty() || !explicit_cookie.is_empty()
        };
        let has_cookie = if preset_mode.eq_ignore_ascii_case("web_visit") {
            has_web_cookie
        } else {
            has_web_cookie || !explicit_api_key.is_empty() || !inst.token.trim().is_empty()
        };

        let want_keepalive = inst.enabled && should_run_pt_keepalive(inst, &preset_mode);
        let want_checkin =
            inst.enabled && should_run_pt_auto_checkin(inst, checkin_supported, &preset_mode);

        let prev_entry =
            ensure_pt_keepalive_site_entry(&mut persisted, &inst.id, &site_id, &now_iso).clone();
        let next_ka_at_prev = prev_entry.next_keepalive_at.trim().to_owned();
        let last_ck_date_prev = prev_entry.last_checkin_date.trim().to_owned();
        let next_ck_at_prev = prev_entry.next_checkin_at.trim().to_owned();

        if let Some(ref pt_src) = pt_src_opt
            && (want_keepalive || want_checkin)
        {
            let keepalive_due = want_keepalive
                && has_cookie
                && (force_all || parse_rfc3339_utc(&next_ka_at_prev).is_none_or(|dt| now >= dt));
            let checkin_due = want_checkin
                && has_cookie
                && (force_all
                    || (last_ck_date_prev != today
                        && parse_rfc3339_utc(&next_ck_at_prev).is_none_or(|dt| now >= dt)));

            let mut checkin_allowed = checkin_due;
            if keepalive_due {
                let ka_res = state.pt_keepalive.run_keepalive(pt_src).await;
                if !ka_res.skipped {
                    keepalive_runs += 1;
                    let rec = ensure_pt_keepalive_site_entry(
                        &mut persisted,
                        &inst.id,
                        &site_id,
                        &now_iso,
                    );
                    rec.last_keepalive_at = if !ka_res.checked_at.trim().is_empty() {
                        ka_res.checked_at.clone()
                    } else {
                        now_iso.clone()
                    };
                    rec.last_keepalive_status = ka_res.status.clone();
                    rec.last_keepalive_message = ka_res.message.clone();
                    rec.status = ka_res.status.clone();
                    if ka_res.ok {
                        rec.next_keepalive_at =
                            (now + ChronoDuration::days(interval_days)).to_rfc3339();
                        rec.total_keepalives = rec.total_keepalives.saturating_add(1);
                        rec.consecutive_failures = 0;
                        rec.last_error.clear();
                        state.emit_system_log(
                            "info",
                            "pt",
                            format!(
                                "PT 站点「{}」保活完成：{}",
                                ka_res.site_id, ka_res.message
                            ),
                            Some(json!(ka_res)),
                        );
                        checkin_allowed = checkin_due
                            && should_run_pt_auto_checkin(
                                inst,
                                ka_res.checkin_supported,
                                &ka_res.mode,
                            );
                    } else {
                        rec.next_keepalive_at = (now + ChronoDuration::hours(12)).to_rfc3339();
                        rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
                        rec.last_error = ka_res.message.clone();
                        checkin_allowed = false;
                        state.emit_system_log(
                            "warn",
                            "pt",
                            format!(
                                "PT 站点「{}」保活失败（{}）：{}",
                                ka_res.site_id, ka_res.status, ka_res.message
                            ),
                            Some(json!(ka_res)),
                        );
                    }
                } else {
                    checkin_allowed = false;
                }
            }

            // P0 #28: Execute attendance check-in ONLY when `auto_checkin == true`, supported, and NOT `manual_only`.
            if checkin_allowed {
                let ck_res = state.pt_keepalive.run_checkin(pt_src).await;
                checkin_runs += 1;
                let rec =
                    ensure_pt_keepalive_site_entry(&mut persisted, &inst.id, &site_id, &now_iso);
                rec.last_checkin_at = if !ck_res.checked_at.trim().is_empty() {
                    ck_res.checked_at.clone()
                } else {
                    now_iso.clone()
                };
                rec.last_checkin_status = ck_res.status.clone();
                rec.last_checkin_message = ck_res.message.clone();
                if ck_res.points_delta > 0 {
                    rec.last_points_delta = i64::from(ck_res.points_delta);
                }
                if ck_res.consecutive_signin > 0 {
                    rec.checkin_streak = i64::from(ck_res.consecutive_signin);
                }
                if ck_res.ok || ck_res.already_signed {
                    rec.last_checkin_date = today.clone();
                    rec.next_checkin_at = (now + ChronoDuration::hours(24)).to_rfc3339();
                    rec.total_checkins = rec.total_checkins.saturating_add(1);
                    rec.consecutive_failures = 0;
                    rec.last_error.clear();
                    if rec.status.is_empty() || matches!(rec.status.as_str(), "cookie_expired" | "challenge") {
                        rec.status = "ok".to_owned();
                    }
                } else {
                    rec.next_checkin_at = (now + ChronoDuration::hours(6)).to_rfc3339();
                    rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
                    rec.last_error = ck_res.message.clone();
                }
                let level = if ck_res.ok { "info" } else { "warn" };
                state.emit_system_log(
                    level,
                    "pt",
                    format!(
                        "PT 站点「{}」自动签到（{}）：{}",
                        ck_res.site_id, ck_res.status, ck_res.message
                    ),
                    Some(json!(ck_res)),
                );
            }
        }

        let (last_ka_status, last_ck_status) = persisted
            .sites
            .get(&inst.id)
            .map(|r| {
                (
                    r.last_keepalive_status.as_str(),
                    r.last_checkin_status.as_str(),
                )
            })
            .unwrap_or(("", ""));

        let health = if !inst.enabled {
            "disabled"
        } else if last_ka_status == "cookie_expired" || last_ck_status == "cookie_expired" {
            "cookie_expired"
        } else if last_ka_status == "challenge" || last_ck_status == "challenge" {
            "challenge"
        } else if preset_mode != "manual_only" && !has_cookie {
            "no_cookie"
        } else if matches!(
            last_ka_status,
            "error" | "announcement_pending" | "rate_limited"
        ) {
            "warning"
        } else {
            "ok"
        };

        if let Some(rec) = persisted.sites.get_mut(&inst.id)
            && rec.status.is_empty()
        {
            rec.status = health.to_owned();
        }

        if inst.enabled {
            enabled_cnt += 1;
        }
        if preset_mode == "manual_only" {
            manual_only += 1;
        }
        if want_checkin {
            auto_checkin_enabled += 1;
        }
        match health {
            "ok" => ok_cnt += 1,
            "cookie_expired" | "challenge" => {
                expired_or_challenge += 1;
                need_attention += 1;
            }
            "no_cookie" | "warning" | "overdue" | "manual_due" | "unrecorded" => {
                need_attention += 1;
            }
            _ => {}
        }
    }

    let summary = json!({
        "total": total_cnt,
        "enabled": enabled_cnt,
        "ok": ok_cnt,
        "need_attention": need_attention,
        "expired_or_challenge": expired_or_challenge,
        "manual_only": manual_only,
        "auto_checkin_enabled": auto_checkin_enabled,
    });
    persisted.last_summary = Some(summary);
    persisted.last_run_at = now_iso;
    persisted.keepalive_runs = keepalive_runs;
    persisted.checkin_runs = checkin_runs;
    save_pt_keepalive_persisted_state(state, &mut persisted).await;

    (keepalive_runs, checkin_runs)
}

/// Authoritative per-site persisted status for `"pt_rss_autofill_state"` shared between the
/// background scheduler and `/api/pt/rss/*` HTTP endpoints (Wave 22 D4-P1-2).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PtRssSiteStatus {
    #[serde(default)]
    pub instance_id: String,
    #[serde(default, alias = "site_name")]
    pub instance_name: String,
    #[serde(default)]
    pub site_id: String,
    #[serde(default)]
    pub driver: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub supported: bool,
    #[serde(default, alias = "passkey_discovered")]
    pub discovered: bool,
    #[serde(default)]
    pub has_passkey: bool,
    #[serde(default)]
    pub feed_channel: String,
    #[serde(default, alias = "effective_rss_url")]
    pub effective_rss_url_masked: String,
    #[serde(default)]
    pub auto_rss_url: String,
    #[serde(default)]
    pub last_discover_at: String,
    #[serde(default, alias = "last_fetched_at")]
    pub last_fetch_at: String,
    #[serde(default)]
    pub last_poll_at: String,
    #[serde(default, alias = "item_count")]
    pub last_item_count: usize,
    #[serde(default)]
    pub last_items_count: usize,
    #[serde(default, alias = "new_items")]
    pub last_new_count: usize,
    #[serde(default)]
    pub last_status: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub last_etag: String,
    #[serde(default)]
    pub last_modified: String,
    #[serde(default, alias = "seen_guids")]
    pub seen_keys: Vec<String>,
}

/// Authoritative persisted state for `"pt_rss_autofill_state"` (Wave 22 D4-P1-2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PtRssPersistedState {
    #[serde(default = "default_state_version")]
    pub version: u32,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub last_run_at: String,
    #[serde(default)]
    pub last_discover_at: String,
    #[serde(default, alias = "seen_guids")]
    pub seen_keys: Vec<String>,
    #[serde(default)]
    pub sites: BTreeMap<String, PtRssSiteStatus>,
    #[serde(default)]
    pub items: Vec<PtRssFeedItem>,
}

impl Default for PtRssPersistedState {
    fn default() -> Self {
        Self {
            version: default_state_version(),
            updated_at: String::new(),
            last_run_at: String::new(),
            last_discover_at: String::new(),
            seen_keys: Vec::new(),
            sites: BTreeMap::new(),
            items: Vec::new(),
        }
    }
}

pub(crate) type PtRssAutofillPersistedState = PtRssPersistedState;

pub(crate) fn mask_pt_rss_url_credentials(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = reqwest::Url::parse(trimmed) else {
        return trimmed.to_owned();
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            let masked_val = if matches!(
                lower.as_str(),
                "passkey"
                    | "sign"
                    | "token"
                    | "authkey"
                    | "apikey"
                    | "api_key"
                    | "key"
                    | "rsskey"
                    | "secret"
            ) {
                "***".to_owned()
            } else {
                v.into_owned()
            };
            (k.into_owned(), masked_val)
        })
        .collect();
    if !pairs.is_empty() {
        parsed.set_query(None);
        let mut qp = parsed.query_pairs_mut();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
    }
    parsed.to_string()
}

pub(crate) fn pt_rss_item_dedupe_key(item: &PtRssFeedItem) -> String {
    if !item.info_hash.trim().is_empty() {
        return format!("ih:{}", item.info_hash.trim().to_ascii_lowercase());
    }
    if !item.guid.trim().is_empty() {
        return format!("guid:{}:{}", item.site_id.trim(), item.guid.trim());
    }
    if !item.torrent_url.trim().is_empty() {
        return format!("url:{}", item.torrent_url.trim());
    }
    format!(
        "title:{}:{}",
        item.site_id.trim().to_ascii_lowercase(),
        item.title.trim().to_ascii_lowercase()
    )
}

pub(crate) fn pt_rss_item_is_seen(item: &PtRssFeedItem, seen_set: &HashSet<String>) -> bool {
    let key = pt_rss_item_dedupe_key(item);
    if seen_set.contains(&key) {
        return true;
    }
    // Backward compatibility with legacy scheduler `seen_guids` (bare guid / info_hash / title).
    let guid = item.guid.trim();
    if !guid.is_empty() && seen_set.contains(guid) {
        return true;
    }
    let ih = item.info_hash.trim().to_ascii_lowercase();
    if !ih.is_empty() && seen_set.contains(&ih) {
        return true;
    }
    let title = item.title.trim();
    !title.is_empty() && seen_set.contains(title)
}

pub(crate) fn parse_pt_rss_persisted_state(raw: &str) -> PtRssPersistedState {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return PtRssPersistedState::default();
    }
    let mut persisted =
        serde_json::from_str::<PtRssPersistedState>(trimmed).unwrap_or_default();
    let mut seen_set: HashSet<String> = persisted.seen_keys.iter().cloned().collect();
    for site in persisted.sites.values_mut() {
        if site.last_poll_at.is_empty() && !site.last_fetch_at.is_empty() {
            site.last_poll_at = site.last_fetch_at.clone();
        } else if site.last_fetch_at.is_empty() && !site.last_poll_at.is_empty() {
            site.last_fetch_at = site.last_poll_at.clone();
        }
        if site.last_item_count == 0 && site.last_items_count > 0 {
            site.last_item_count = site.last_items_count;
        } else if site.last_items_count == 0 && site.last_item_count > 0 {
            site.last_items_count = site.last_item_count;
        }
        for k in &site.seen_keys {
            let kt = k.trim();
            if !kt.is_empty() && seen_set.insert(kt.to_owned()) {
                persisted.seen_keys.push(kt.to_owned());
            }
        }
    }
    if persisted.seen_keys.len() > 4000 {
        let excess = persisted.seen_keys.len() - 4000;
        persisted.seen_keys.drain(0..excess);
    }
    persisted
}

pub(crate) async fn load_pt_rss_persisted_state(state: &AppState) -> PtRssPersistedState {
    match state
        .store
        .get_internal_state_json(STATE_KEY_PT_RSS_AUTOFILL)
        .await
    {
        Ok(Some(raw)) if !raw.trim().is_empty() => parse_pt_rss_persisted_state(&raw),
        _ => PtRssPersistedState::default(),
    }
}

pub(crate) async fn save_pt_rss_persisted_state(
    state: &AppState,
    persisted: &mut PtRssPersistedState,
) {
    persisted.version = default_state_version();
    persisted.updated_at = Utc::now().to_rfc3339();
    if let Ok(raw) = serde_json::to_string(persisted)
        && let Err(e) = state
            .store
            .set_internal_state_json(STATE_KEY_PT_RSS_AUTOFILL, &raw)
            .await
    {
        warn!(error = %e, "failed to persist pt_rss_autofill_state");
    }
}

/// PT RSS Autofill scheduled worker:
/// - Auto-discovers NexusPHP passkey + `auto_rss_url` for enabled PT instances missing an RSS URL
///   (persisting discovered fields without overriding custom `rss_url`).
/// - Fetches & parses RSS feeds via `hexgate_sources::fetch_pt_rss_feed`.
/// - Persists discovered/fetched state to `pt_rss_autofill_state` in SQLite internal state using
///   the unified `PtRssPersistedState` schema shared with `/api/pt/rss/*` (Wave 22 D4-P1-2).
/// - Optionally matches newly discovered feed items against active subscriptions with gaps.
pub(crate) async fn run_pt_rss_autofill_pass(state: &AppState) -> Result<Value> {
    run_pt_rss_autofill_pass_inner(state, false).await
}

async fn run_pt_rss_autofill_pass_inner(state: &AppState, manual: bool) -> Result<Value> {
    let _guard = state.pt_rss_lock.lock().await;

    let rss_cfg = crate::routes::hexpool_pt_mcp::load_pt_rss_config(state).await;
    if !manual && !rss_cfg.enabled {
        return Ok(json!({
            "ok": true,
            "skipped": true,
            "reason": "disabled",
            "sites_checked": 0,
            "discovered_count": 0,
            "fetched_items": 0,
            "new_items": 0,
            "matched_subscriptions": 0,
            "matched_dispatches": 0,
        }));
    }

    let (instances, global_proxy, sub_enabled) = {
        let cfg = state.config.read();
        let p = (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone());
        (cfg.plugins.instances.clone(), p, cfg.subscription.enabled)
    };
    let state_dir = state.data_dir().join("plugins").join("state");
    let now_iso = Utc::now().to_rfc3339();

    let max_cached_items = rss_cfg.max_cached_items.clamp(10, 1000);
    let redact_passkey = rss_cfg.redact_passkey;
    let auto_discover = rss_cfg.auto_discover;
    let max_items_per_site = rss_cfg.max_items_per_site;

    let mut persisted = load_pt_rss_persisted_state(state).await;
    let mut seen_set: HashSet<String> = persisted.seen_keys.iter().cloned().collect();
    for s in persisted.sites.values() {
        for k in &s.seen_keys {
            seen_set.insert(k.clone());
        }
    }

    let mut sites_checked = 0usize;
    let mut discovered_count = 0usize;
    let mut fetched_items_total = 0usize;
    let mut new_items_total = 0usize;
    let mut new_source_items: Vec<(String, String, SourceItem)> = Vec::new();
    let mut newly_cached_items: Vec<PtRssFeedItem> = Vec::new();
    let mut discovered_config_updates: Vec<(String, String, String)> = Vec::new();

    for inst in instances
        .iter()
        .filter(|i| i.enabled && is_pt_plugin_type(&i.plugin_type))
    {
        sites_checked += 1;
        let site_id = {
            let s = plugin_extra_string(inst, "site_id");
            if !s.is_empty() { s } else { inst.id.clone() }
        };
        let site_name = if !inst.name.trim().is_empty() {
            inst.name.trim().to_owned()
        } else {
            site_id.clone()
        };
        let driver = {
            let d = plugin_extra_string(inst, "driver");
            if !d.is_empty() {
                d
            } else if inst.plugin_type.eq_ignore_ascii_case("torznab") {
                "torznab".to_owned()
            } else {
                "nexusphp".to_owned()
            }
        };

        let mut site_state = persisted
            .sites
            .get(&inst.id)
            .cloned()
            .unwrap_or_else(|| PtRssSiteStatus {
                instance_id: inst.id.clone(),
                instance_name: site_name.clone(),
                site_id: site_id.clone(),
                driver: driver.clone(),
                enabled: inst.enabled,
                ..Default::default()
            });
        site_state.instance_id = inst.id.clone();
        site_state.instance_name = site_name.clone();
        site_state.site_id = site_id.clone();
        site_state.driver = driver;
        site_state.enabled = inst.enabled;

        let custom_rss = plugin_extra_string(inst, "rss_url");
        let existing_auto_rss = plugin_extra_string(inst, "auto_rss_url");
        let (mut effective_rss, mut feed_channel) = if !custom_rss.is_empty() {
            (custom_rss.clone(), "custom_rss".to_owned())
        } else if !existing_auto_rss.is_empty() {
            (existing_auto_rss.clone(), "auto_rss".to_owned())
        } else {
            (String::new(), "web".to_owned())
        };
        if !existing_auto_rss.is_empty() {
            site_state.auto_rss_url = mask_pt_rss_url_credentials(&existing_auto_rss);
        }

        let has_cred = !inst.token.trim().is_empty()
            || !plugin_extra_string(inst, "cookie").is_empty()
            || !plugin_extra_string(inst, "passkey").is_empty();
        if auto_discover && effective_rss.is_empty() && has_cred {
            let discover_proxy = crate::routes::hexpool_pt_mcp::effective_proxy_for_pt_rss(
                inst,
                &inst.base_url,
                global_proxy.as_deref().unwrap_or(""),
            );
            if let Some(pt_src) =
                build_pt_source_from_instance(state, inst, &state_dir, discover_proxy.as_deref())
            {
                let disc = pt_src.discover_rss(false).await;
                site_state.supported = disc.supported;
                site_state.last_discover_at = now_iso.clone();
                if disc.supported && (!disc.passkey.is_empty() || !disc.auto_rss_url.is_empty()) {
                    discovered_count += 1;
                    site_state.discovered = true;
                    site_state.has_passkey = !disc.passkey.is_empty()
                        || !plugin_extra_string(inst, "passkey").is_empty();
                    if !disc.feed_channel.trim().is_empty() {
                        feed_channel = disc.feed_channel.clone();
                    }
                    if !disc.auto_rss_url.is_empty() {
                        effective_rss = disc.auto_rss_url.clone();
                        site_state.auto_rss_url = mask_pt_rss_url_credentials(&disc.auto_rss_url);
                    }
                    discovered_config_updates.push((
                        inst.id.clone(),
                        disc.passkey.clone(),
                        disc.auto_rss_url.clone(),
                    ));
                }
            }
        }

        site_state.has_passkey =
            site_state.has_passkey || !plugin_extra_string(inst, "passkey").is_empty();
        site_state.feed_channel = feed_channel;

        if effective_rss.is_empty() {
            site_state.last_status = "no_rss_url".into();
            persisted.sites.insert(inst.id.clone(), site_state);
            continue;
        }
        site_state.supported = true;
        site_state.effective_rss_url_masked = mask_pt_rss_url_credentials(&effective_rss);

        let client =
            crate::routes::hexpool_pt_mcp::build_pt_rss_http_client(state, inst, &effective_rss);
        let rss_cookie = crate::routes::hexpool_pt_mcp::pt_rss_cookie_for_instance(inst);
        match hexgate_sources::pt::fetch_pt_rss_feed_with_auth(
            &client,
            &effective_rss,
            &site_id,
            &site_name,
            rss_cookie.as_deref(),
            Some(&inst.base_url),
            false,
        )
        .await
        {
            Ok(mut feed_items) => {
                if max_items_per_site > 0 && feed_items.len() > max_items_per_site {
                    feed_items.truncate(max_items_per_site);
                }
                let site_fetched = feed_items.len();
                fetched_items_total += site_fetched;
                let mut site_new = 0usize;
                for it in feed_items {
                    if pt_rss_item_is_seen(&it, &seen_set) {
                        continue;
                    }
                    let dedup_key = pt_rss_item_dedupe_key(&it);
                    if dedup_key.is_empty() || !seen_set.insert(dedup_key.clone()) {
                        continue;
                    }
                    persisted.seen_keys.push(dedup_key.clone());
                    site_state.seen_keys.push(dedup_key);
                    site_new += 1;
                    new_items_total += 1;

                    let mut cached = it.clone();
                    if redact_passkey {
                        cached.torrent_url = mask_pt_rss_url_credentials(&cached.torrent_url);
                        cached.detail_url = mask_pt_rss_url_credentials(&cached.detail_url);
                    }
                    newly_cached_items.push(cached);
                    new_source_items.push((inst.id.clone(), "pt".to_owned(), it.into_source_item()));
                }
                if site_state.seen_keys.len() > 200 {
                    let drop_n = site_state.seen_keys.len() - 200;
                    site_state.seen_keys.drain(0..drop_n);
                }
                site_state.last_item_count = site_fetched;
                site_state.last_items_count = site_fetched;
                site_state.last_new_count = site_new;
                site_state.last_fetch_at = now_iso.clone();
                site_state.last_poll_at = now_iso.clone();
                site_state.last_status = "ok".into();
                site_state.last_error.clear();
            }
            Err(e) => {
                site_state.last_fetch_at = now_iso.clone();
                site_state.last_poll_at = now_iso.clone();
                site_state.last_status = "error".into();
                site_state.last_error = e.to_string();
                warn!(
                    instance_id = %inst.id,
                    site = %site_name,
                    error = %e,
                    "PT RSS autofill fetch failed"
                );
            }
        }

        persisted.sites.insert(inst.id.clone(), site_state);
    }

    // Best-effort persist newly discovered passkey/auto_rss_url into config without touching custom rss_url.
    if !discovered_config_updates.is_empty() {
        let rev = state.config_revision();
        let mut next_cfg = state.config_snapshot();
        let mut changed = false;
        for (inst_id, passkey, auto_rss) in &discovered_config_updates {
            if let Some(inst) = next_cfg
                .plugins
                .instances
                .iter_mut()
                .find(|i| i.id == *inst_id)
            {
                if !passkey.is_empty() && plugin_extra_string(inst, "passkey").is_empty() {
                    inst.extra.insert(
                        "passkey".into(),
                        serde_yaml_ng::Value::String(passkey.clone()),
                    );
                    changed = true;
                }
                if !auto_rss.is_empty() && plugin_extra_string(inst, "auto_rss_url") != *auto_rss {
                    inst.extra.insert(
                        "auto_rss_url".into(),
                        serde_yaml_ng::Value::String(auto_rss.clone()),
                    );
                    changed = true;
                }
            }
        }
        if changed {
            let _ = state.persist_config(Some(&rev), next_cfg);
        }
    }

    let mut matched_subscriptions = 0usize;
    let mut matched_dispatches = 0usize;
    if !new_source_items.is_empty() {
        let now_utc = Utc::now();
        let pt_rows: Vec<ResourceCandidateRow> = new_source_items
            .iter()
            .filter_map(|(sid, sk, item)| source_item_to_candidate_row(sid, sk, item, now_utc))
            .collect();
        if !pt_rows.is_empty() {
            let _ = state
                .store
                .upsert_resource_candidates_batch(&pt_rows)
                .await;
        }
        if sub_enabled {
            let cfg_snap = state.config_snapshot();
            let (matched, dispatched) = match_and_dispatch_feed_items_to_subscriptions(
                state,
                &cfg_snap,
                &new_source_items,
                "pt",
            )
            .await;
            matched_subscriptions = matched;
            matched_dispatches = dispatched;
        }
    }

    if !newly_cached_items.is_empty() {
        let mut merged = newly_cached_items;
        merged.append(&mut persisted.items);
        merged.truncate(max_cached_items);
        persisted.items = merged;
    }
    if persisted.seen_keys.len() > 4000 {
        let excess = persisted.seen_keys.len() - 4000;
        persisted.seen_keys.drain(0..excess);
    }
    persisted.last_run_at = now_iso.clone();
    if discovered_count > 0 {
        persisted.last_discover_at = now_iso.clone();
    }
    save_pt_rss_persisted_state(state, &mut persisted).await;

    if discovered_count > 0 || new_items_total > 0 || matched_dispatches > 0 {
        state.emit_system_log(
            "info",
            "pt",
            format!(
                "PT RSS 巡检完成：检查 {} 个站点、自动发现 {} 个、拉取 {} 条（新增 {} 条、命中分发 {} 条）",
                sites_checked,
                discovered_count,
                fetched_items_total,
                new_items_total,
                matched_dispatches
            ),
            Some(json!({
                "sites_checked": sites_checked,
                "discovered_count": discovered_count,
                "fetched_items": fetched_items_total,
                "new_items": new_items_total,
                "matched_subscriptions": matched_subscriptions,
                "matched_dispatches": matched_dispatches,
            })),
        );
    }

    Ok(json!({
        "ok": true,
        "sites_checked": sites_checked,
        "discovered_count": discovered_count,
        "fetched_items": fetched_items_total,
        "new_items": new_items_total,
        "matched_subscriptions": matched_subscriptions,
        "matched_dispatches": matched_dispatches,
        "last_run_at": now_iso,
        "sites": persisted.sites,
    }))
}

async fn run_db_and_share_cache_cleanup(state: &AppState) -> Result<(u64, u64, u64)> {
    let report = state.store.run_cleanup().await?;
    state.emit_system_log(
        "info",
        "system",
        format!("每日数据库清理完成：共清理 {} 条历史记录", report.total_deleted),
        Some(json!(report)),
    );

    let share_cache = ShareCacheManager::new(state.store.clone());
    let (lists, skips) = share_cache.prune_expired().await.unwrap_or((0, 0));
    if lists > 0 || skips > 0 {
        debug!(lists, skips, "pruned expired subscription share caches");
    }
    Ok((report.total_deleted, lists, skips))
}

fn cookies_extra_bool(cookies_cfg: &CookiesConfig, keys: &[&str], default: bool) -> bool {
    for k in keys {
        if let Some(v) = cookies_cfg.extra.get(*k) {
            if let Some(b) = v.as_bool() {
                return b;
            }
            if let Some(s) = v.as_str() {
                match s.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "on" => return true,
                    "false" | "0" | "no" | "off" => return false,
                    _ => {}
                }
            }
        }
    }
    default
}

fn cookies_extra_str(cookies_cfg: &CookiesConfig, keys: &[&str]) -> String {
    for k in keys {
        if let Some(v) = cookies_cfg.extra.get(*k)
            && let Some(s) = v.as_str()
        {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_owned();
            }
        }
    }
    String::new()
}

pub(crate) fn build_guest_cleanup_config_for_account(
    cookies_cfg: &CookiesConfig,
    account_name: &str,
    force: bool,
) -> GuestCleanupConfig {
    let mut cfg = if let Some(acct) = cookies_cfg
        .guest_cookies
        .iter()
        .find(|g| !account_name.trim().is_empty() && g.name.trim().eq_ignore_ascii_case(account_name.trim()))
    {
        GuestCleanupConfig::from_cookie_account(cookies_cfg, acct)
    } else {
        let mut cleanup_dirs = Vec::new();
        if !cookies_cfg.instant_transfer_dir.trim().is_empty() {
            cleanup_dirs.push(normalize_cloud_path(&cookies_cfg.instant_transfer_dir));
        }
        if !cookies_cfg.coplay_copy_dir.trim().is_empty() {
            let coplay_dir = normalize_cloud_path(&cookies_cfg.coplay_copy_dir);
            if !cleanup_dirs.contains(&coplay_dir) {
                cleanup_dirs.push(coplay_dir);
            }
        }
        let empty_recycle_bin = cookies_extra_bool(
            cookies_cfg,
            &[
                "guest_cleanup_empty_recycle_bin",
                "empty_recycle_bin",
                "clean_recycle_bin",
            ],
            false,
        );
        let recycle_password = cookies_extra_str(
            cookies_cfg,
            &["guest_cleanup_recycle_password", "recycle_password"],
        );
        let mut base = GuestCleanupConfig {
            enabled: cookies_cfg.guest_cleanup_enabled,
            high_watermark_pct: cookies_cfg.guest_cleanup_high_pct.clamp(2, 100),
            low_watermark_pct: cookies_cfg.guest_cleanup_low_pct.clamp(1, 99),
            empty_recycle_bin,
            recycle_password,
            ..GuestCleanupConfig::default()
        };
        if !cleanup_dirs.is_empty() {
            base.cleanup_dirs = cleanup_dirs;
        }
        base
    };
    if force {
        cfg.enabled = true;
    }
    cfg
}

/// Run guest watermark cleanup for a single operator using `GuestCleanupService::cleanup_account_with_ledger`
/// against an optional local `GuestFileLedger` (0 folder-list API calls when ledger covers target bytes).
#[cfg(test)]
async fn run_guest_cleanup_for_operator<O: hexgate_p115::GuestCleanupOperator + ?Sized>(
    op: &O,
    cookies_cfg: &CookiesConfig,
    ledger: Option<&hexgate_p115::GuestFileLedger>,
    force: bool,
) -> Result<GuestCleanupAccountReport> {
    let cfg = build_guest_cleanup_config_for_account(cookies_cfg, op.account_name(), force);
    let svc = GuestCleanupService::new();
    svc.cleanup_account_with_ledger(op, &cfg, ledger, true).await
}

/// 5-minute cadence guest space cleanup backed by `state.pool115.guest_ledger()` and honoring
/// per-account/global `empty_recycle_bin` and stricter sibling watermarks (Audit 3.9).
async fn run_guest_watermark_cleanup(state: &AppState, force: bool) -> Value {
    let cookies_cfg = state.config.read().cookies.clone();
    if !force && !any_guest_cleanup_enabled(&state.config_snapshot()) {
        return json!({ "skipped": true, "accounts_checked": 0 });
    }

    let ledger = state.pool115.guest_ledger();
    let targets = state.pool115.collect_guest_cleanup_targets();
    let svc = GuestCleanupService::new();
    let mut summary = GuestCleanupReport::default();

    for target in targets {
        let mut acct_cfg =
            build_guest_cleanup_config_for_account(&cookies_cfg, &target.account_name, force);
        if target.cleanup_enabled {
            acct_cfg.enabled = true;
            if target.low_watermark_pct > 0
                && target.high_watermark_pct > target.low_watermark_pct
                && target.high_watermark_pct <= 100
            {
                acct_cfg.low_watermark_pct = target.low_watermark_pct;
                acct_cfg.high_watermark_pct = target.high_watermark_pct;
            }
        }
        if !acct_cfg.enabled {
            continue;
        }

        summary.accounts_checked += 1;
        match svc
            .cleanup_account_with_ledger(target.driver.as_ref(), &acct_cfg, ledger.as_ref(), true)
            .await
        {
            Ok(acct_report) => {
                if acct_report.triggered {
                    summary.accounts_triggered += 1;
                }
                summary.total_deleted_files += acct_report.deleted_files;
                summary.total_deleted_bytes += acct_report.deleted_bytes;
                if !acct_cfg.dry_run && acct_report.deleted_files > 0 {
                    for slot in &target.slot_names {
                        state.pool115.purge_caches_for_account(slot);
                    }
                }
                summary.accounts.push(acct_report);
            }
            Err(err) => {
                warn!(
                    account = %target.account_name,
                    account_key = %target.account_key,
                    error = %err,
                    "guest watermark cleanup failed"
                );
                summary.accounts.push(GuestCleanupAccountReport {
                    account_name: target.account_name,
                    account_key: target.account_key,
                    high_watermark_pct: acct_cfg.high_watermark_pct,
                    low_watermark_pct: acct_cfg.low_watermark_pct,
                    error: Some(err.to_string()),
                    ..Default::default()
                });
            }
        }
    }

    if summary.accounts_triggered > 0 || summary.accounts.iter().any(|a| a.error.is_some()) {
        let level = if summary.accounts.iter().any(|a| a.error.is_some()) {
            "warn"
        } else {
            "info"
        };
        state.emit_system_log(
            level,
            "115",
            format!(
                "115 访客水位清理完成：检查 {} 个账号、触发 {} 个、清理 {} 个文件（{} 字节）",
                summary.accounts_checked,
                summary.accounts_triggered,
                summary.total_deleted_files,
                summary.total_deleted_bytes
            ),
            Some(json!(summary)),
        );
    }
    json!(summary)
}

fn is_cloud_path_under_root(path: &str, root: &str) -> bool {
    let p = normalize_cloud_path(path);
    let r = normalize_cloud_path(root);
    if p.is_empty() || r.is_empty() {
        return false;
    }
    if r == "/" {
        return true;
    }
    p.eq_ignore_ascii_case(&r)
        || (p.len() > r.len()
            && p.is_char_boundary(r.len())
            && p[..r.len()].eq_ignore_ascii_case(&r)
            && p.as_bytes()[r.len()] == b'/')
}

fn is_path_excluded_by_strm_tasks(
    excluded_tasks: &[&StrmTaskConfig],
    driver_name: &str,
    remote_path: &str,
) -> bool {
    let drv_clean = normalize_storage_id(driver_name).trim();
    for task in excluded_tasks {
        let task_root = task.path.trim();
        if task_root.is_empty() || !is_cloud_path_under_root(remote_path, task_root) {
            continue;
        }
        let task_drv = normalize_storage_id(&task.storage_name).trim();
        if !drv_clean.is_empty()
            && !task_drv.is_empty()
            && !is_generic_115_driver_alias(drv_clean)
            && !is_generic_115_driver_alias(task_drv)
            && !drv_clean.eq_ignore_ascii_case(task_drv)
        {
            continue;
        }
        return true;
    }
    false
}

/// Post-STRM HexPool incremental ingest hook (Audit 7.3 & 10.8, D5-P1-1):
/// whenever scheduled full, incremental life-event, or targeted STRM produces non-empty
/// `added_entries` or `removed_paths`, convert into `HexPoolStmCandidate`s and call
/// `state.services.hexpool.ingest_strm_changes(&candidates, &removed_paths)` whenever
/// `cfg.hexpool.enabled` is true (matching Go `internal/hexpool/manager.go` & `strm_ingest.go`).
pub(crate) async fn sync_hexpool_from_strm_reports(
    state: &AppState,
    reports: &[StrmRunReport],
) -> Option<HexPoolScanReport> {
    let (hp_cfg, strm_tasks) = {
        let cfg = state.config.read();
        (cfg.hexpool.clone(), cfg.strm.tasks.clone())
    };
    if !hp_cfg.enabled {
        return None;
    }

    let excluded_tasks: Vec<&StrmTaskConfig> =
        strm_tasks.iter().filter(|t| t.hexpool_exclude).collect();
    let excluded_task_names: HashSet<String> = excluded_tasks
        .iter()
        .map(|t| t.name.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut candidates: Vec<HexPoolStmCandidate> = Vec::new();
    let mut removed_paths: Vec<String> = Vec::new();
    let mut seen_removed: HashSet<String> = HashSet::new();

    for rep in reports {
        if !rep.task_name.trim().is_empty()
            && excluded_task_names.contains(&rep.task_name.trim().to_ascii_lowercase())
        {
            continue;
        }
        for entry in &rep.added_entries {
            if entry.remote_path.trim().is_empty() {
                continue;
            }
            if is_path_excluded_by_strm_tasks(
                &excluded_tasks,
                &entry.driver_name,
                &entry.remote_path,
            ) {
                continue;
            }
            candidates.push(HexPoolStmCandidate {
                driver_name: entry.driver_name.clone(),
                file_path: entry.remote_path.clone(),
                file_name: entry.file_name.clone(),
                file_size: entry.file_size,
                pick_code: entry.pick_code.clone(),
                sha1: entry.sha1.clone(),
                media_type: entry.media_type.clone(),
                publish_origin: "strm".into(),
                ..Default::default()
            });
        }
        for p in &rep.removed_paths {
            let norm = normalize_cloud_path(p);
            if norm.is_empty()
                || norm == "/"
                || is_path_excluded_by_strm_tasks(&excluded_tasks, "", &norm)
            {
                continue;
            }
            if seen_removed.insert(norm.clone()) {
                removed_paths.push(norm);
            }
        }
    }

    if candidates.is_empty() && removed_paths.is_empty() {
        return None;
    }

    state.services.hexpool.update_config(hp_cfg).await;
    match state
        .services
        .hexpool
        .ingest_strm_changes(&candidates, &removed_paths)
        .await
    {
        Ok(report) => {
            if report.upserted > 0 || report.stale_pruned > 0 {
                state.emit_system_log(
                    "info",
                    "hexpool",
                    format!(
                        "STRM 联动 HexPool 增量同步完成：新增/更新 {}、移除 {}（网关上报 {}、撤销 {}）",
                        report.upserted,
                        report.stale_pruned,
                        report.gateway_upserted,
                        report.gateway_revoked
                    ),
                    Some(json!(report)),
                );
                state.emit_topic_event("hexpool", json!({ "strm_ingest": report }));
            }
            Some(report)
        }
        Err(e) => {
            warn!(error = %e, "post-STRM HexPool incremental ingest failed");
            None
        }
    }
}

/// Periodic / on-demand HexPool full & incremental scan-and-sync job (Audit 7.3 & 10.8):
/// scans configured 115 STRM task roots (or configured `publish_dirs`) via
/// `HexPoolService::scan_and_sync_driver`, publishes deltas to the gateway, and updates
/// `state.hexpool_sync_telemetry` (P2-13).
pub(crate) async fn run_hexpool_sync_once(state: &AppState) -> Result<Value> {
    state.set_hexpool_sync_running(true);
    let state_for_drop = state.clone();
    let _running_guard = RunningFlagGuard::new(move || {
        state_for_drop.set_hexpool_sync_running(false);
    });

    match run_hexpool_sync_once_inner(state).await {
        Ok(val) => {
            state.record_hexpool_sync_result(None, Some(val.clone()));
            Ok(val)
        }
        Err(e) => {
            state.record_hexpool_sync_result(Some(&e.to_string()), None);
            Err(e)
        }
    }
}

async fn run_hexpool_sync_once_inner(state: &AppState) -> Result<Value> {
    let cfg = state.config_snapshot();
    let hp_cfg = cfg.hexpool.clone();
    state.services.hexpool.update_config(hp_cfg.clone()).await;

    // Group target scan roots per 115 driver name (aligned with Go: locked to configured 115 STRM paths,
    // including paused STRM tasks whose paths remain valid shared 115 roots — P1-38,
    // while strictly skipping tasks marked `hexpool_exclude: true`).
    let mut roots_by_driver: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for task in cfg
        .strm
        .tasks
        .iter()
        .filter(|t| !t.path.trim().is_empty() && !t.hexpool_exclude)
    {
        let stype = task.storage_type.trim();
        let sname = task.storage_name.trim();
        let is_115 = stype.is_empty()
            || stype.eq_ignore_ascii_case("115")
            || stype.eq_ignore_ascii_case("p115")
            || stype.eq_ignore_ascii_case("dual115")
            || is_115_driver_name(state, sname);
        if !is_115 {
            continue;
        }
        let drv_key = if !sname.is_empty() {
            sname.to_owned()
        } else {
            "115".to_owned()
        };
        let norm = normalize_cloud_path(&task.path);
        let entry = roots_by_driver.entry(drv_key).or_default();
        if !entry.contains(&norm) {
            entry.push(norm);
        }
    }

    if roots_by_driver.is_empty() && !hp_cfg.publish_dirs.is_empty() {
        let drv_key = if !hp_cfg.publish_driver.trim().is_empty() {
            hp_cfg.publish_driver.trim().to_owned()
        } else {
            "115".to_owned()
        };
        let dirs: Vec<String> = hp_cfg
            .publish_dirs
            .iter()
            .map(|p| normalize_cloud_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        if !dirs.is_empty() {
            roots_by_driver.insert(drv_key, dirs);
        }
    }

    let mut scan_reports: Vec<HexPoolScanReport> = Vec::new();
    let mut scanned_drivers: HashSet<String> = HashSet::new();
    let mut total_scanned = 0usize;
    let mut total_upserted = 0usize;
    let mut total_pruned = 0usize;
    let mut total_gw_upserted = 0usize;
    let mut total_gw_revoked = 0usize;

    for (drv_name, roots) in &roots_by_driver {
        let Some(driver) = resolve_storage_driver(state, drv_name, "115") else {
            warn!(driver = %drv_name, "HexPool scan_and_sync_driver skipped: driver unavailable");
            continue;
        };
        scanned_drivers.insert(drv_name.trim().to_ascii_lowercase());
        match state
            .services
            .hexpool
            .scan_and_sync_driver(drv_name, driver, roots, true)
            .await
        {
            Ok(rep) => {
                total_scanned += rep.scanned;
                total_upserted += rep.upserted;
                total_pruned += rep.stale_pruned;
                total_gw_upserted += rep.gateway_upserted;
                total_gw_revoked += rep.gateway_revoked;
                scan_reports.push(rep);
            }
            Err(e) => {
                warn!(driver = %drv_name, error = %e, "HexPool scan_and_sync_driver failed");
            }
        }
    }

    let gateway_configured =
        !hp_cfg.pool_url.trim().is_empty() && !hp_cfg.node_token.trim().is_empty();

    // P1-38 + P1-39: Inspect distinct drivers first so steady-state runs avoid loading the entire
    // `hexpool_published_files` table into memory. Only fetch key rows for orphan drivers removed
    // from configured roots, then prune local rows and revoke them from the gateway.
    let existing_drivers = state.store.list_hexpool_published_drivers().await?;
    let orphan_drivers: Vec<String> = existing_drivers
        .into_iter()
        .filter(|drv_name| {
            let drv_key = drv_name.trim().to_ascii_lowercase();
            let active_target = roots_by_driver
                .keys()
                .any(|k| k.trim().eq_ignore_ascii_case(&drv_key));
            !active_target && !scanned_drivers.contains(&drv_key)
        })
        .collect();
    if !orphan_drivers.is_empty() {
        let mut revoke_candidates: Vec<(i64, String)> = Vec::new();
        for drv_name in orphan_drivers {
            let rows = state
                .store
                .list_hexpool_published_keys(&drv_name, false)
                .await?;
            for r in &rows {
                let sha = r.sha1.trim().to_ascii_uppercase();
                if !sha.is_empty() {
                    revoke_candidates.push((r.id, sha));
                }
            }
            if let Ok(pruned) = state
                .store
                .delete_hexpool_published_files_not_in_keys(&drv_name, &[])
                .await
            {
                total_pruned += pruned as usize;
            }
        }
        if gateway_configured && !revoke_candidates.is_empty() {
            let ids: Vec<i64> = revoke_candidates.iter().map(|(id, _)| *id).collect();
            let shas: Vec<String> = revoke_candidates.iter().map(|(_, s)| s.clone()).collect();
            let still_held = state
                .store
                .find_other_enabled_hexpool_sha1s(&shas, &ids)
                .await
                .unwrap_or_default();
            let mut seen_revoke = HashSet::new();
            let revoke_sha1s: Vec<String> = shas
                .into_iter()
                .filter(|s| !still_held.contains(s) && seen_revoke.insert(s.clone()))
                .collect();
            if !revoke_sha1s.is_empty() {
                let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
                for chunk in revoke_sha1s.chunks(hexgate_services::hexpool::MAX_BATCH_SIZE) {
                    match gateway.unpublish_batch(chunk).await {
                        Ok(resp) => total_gw_revoked += resp.deleted,
                        Err(e) => warn!(error = %e, "HexPool empty-scope gateway revoke failed"),
                    }
                }
            }
        }
    }

    let enabled_count = state
        .store
        .count_hexpool_published_files("", true)
        .await? as usize;
    let fallback_skipped = 0usize;
    if gateway_configured {
        let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
        // Best-effort refresh of live pool-wide resource counts for telemetry endpoints.
        let total_opt = gateway
            .browse_remote(&BrowseQuery {
                page: 1,
                page_size: 1,
                ..Default::default()
            })
            .await
            .ok()
            .map(|r| r.total);
        let online_opt = gateway
            .browse_remote(&BrowseQuery {
                online_only: true,
                page: 1,
                page_size: 1,
                ..Default::default()
            })
            .await
            .ok()
            .map(|r| r.total);
        if total_opt.is_some() || online_opt.is_some() {
            state.set_hexpool_pool_counts(total_opt, online_opt);
        }
    }

    if total_scanned > 0 || total_gw_upserted > 0 || total_pruned > 0 {
        state.emit_system_log(
            "info",
            "hexpool",
            format!(
                "HexPool 共享索引同步完成：扫描 {}、入库 {}、清理失效 {}、本地有效 {} 条、远端更新 {}",
                total_scanned,
                total_upserted,
                total_pruned,
                enabled_count,
                total_gw_upserted
            ),
            Some(json!({
                "scanned": total_scanned,
                "upserted": total_upserted,
                "stale_pruned": total_pruned,
                "published": enabled_count,
                "gateway_upserted": total_gw_upserted,
                "gateway_revoked": total_gw_revoked,
            })),
        );
    }

    Ok(json!({
        "scanned": total_scanned,
        "upserted": total_upserted,
        "stale_pruned": total_pruned,
        "published": enabled_count,
        "remote_synced": gateway_configured,
        "gateway_upserted": total_gw_upserted,
        "gateway_revoked": total_gw_revoked,
        "skipped": fallback_skipped,
        "scan_reports": scan_reports,
    }))
}

async fn run_daily_maintenance_cleanup(state: &AppState) {
    if let Err(e) = run_db_and_share_cache_cleanup(state).await {
        state.emit_system_log("error", "system", format!("每日数据库清理失败: {e}"), None);
    }
}

// =============================================================================
// 4. P0-16 Closed-Loop `MediaPipelineJob` Consumer & Startup Recovery
// =============================================================================

/// Recover interrupted `media_pipeline_jobs` on startup:
/// - In-flight `transfer` jobs are escalated to `needs_review` (`TRANSFER_INTERRUPTED`)
/// - Interrupted `organize` / `strm` jobs stuck in `running` are re-queued to `pending`
pub(crate) async fn recover_media_pipelines_on_startup(state: &AppState) -> (u64, usize) {
    let interrupted_transfers = match state.store.mark_interrupted_transfers_needs_review().await {
        Ok(n) => {
            if n > 0 {
                state.emit_system_log(
                    "warn",
                    "organizer",
                    format!("启动恢复：发现 {n} 个重启前中断的转存任务，已置为 needs_review 待人工确认"),
                    None,
                );
            }
            n
        }
        Err(e) => {
            warn!(error = %e, "startup mark_interrupted_transfers_needs_review failed");
            0
        }
    };

    match state.store.reset_interrupted_uploading_records().await {
        Ok(n) if n > 0 => {
            state.emit_system_log(
                "warn",
                "upload",
                format!("启动恢复：发现 {n} 条重启前中断的上传记录，已重置为 failed 可重试"),
                None,
            );
        }
        Ok(_) => {}
        Err(e) => {
            warn!(error = %e, "startup reset_interrupted_uploading_records failed");
        }
    }

    let mut requeued = 0usize;
    match state.store.list_recoverable_media_pipelines().await {
        Ok(jobs) => {
            for job in jobs {
                if job.status.eq_ignore_ascii_case("running") {
                    if job.stage.eq_ignore_ascii_case("organize") && job.snapshot_id > 0 {
                        let _ = state
                            .store
                            .reset_share_transfer_snapshot_for_retry(job.snapshot_id)
                            .await;
                    }
                    if state
                        .store
                        .update_media_pipeline_job_state(
                            job.id,
                            &job.stage,
                            "pending",
                            "服务重启后自动恢复继续执行",
                            false,
                        )
                        .await
                        .is_ok()
                    {
                        requeued += 1;
                    }
                }
            }
            if requeued > 0 {
                state.emit_system_log(
                    "info",
                    "organizer",
                    format!("启动恢复：已重新入队 {requeued} 个中断的媒体流水线任务"),
                    None,
                );
            }
        }
        Err(e) => {
            warn!(error = %e, "startup list_recoverable_media_pipelines failed");
        }
    }
    if let Ok(reset_uploading) = state.store.reset_interrupted_uploading_attempts().await
        && reset_uploading > 0
    {
        state.emit_system_log(
            "warn",
            "subscription",
            format!(
                "启动恢复：发现 {reset_uploading} 个重启前中断的 PT 上传任务（uploading），已重置为 active 重新接管"
            ),
            None,
        );
    }

    (interrupted_transfers, requeued)
}

async fn run_media_pipeline_loop(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
    arrival_coalescer: ArrivalCoalescer,
) {
    let _ = recover_media_pipelines_on_startup(&state).await;

    let mut tick = tokio::time::interval(Duration::from_secs(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel_rx) => {
                debug!("media pipeline consumer exited cleanly");
                break;
            }
            _ = tick.tick() => {
                let processed =
                    process_queued_media_pipelines_with_coalescer(&state, Some(&arrival_coalescer))
                        .await;
                if processed > 0 {
                    debug!(processed, "media pipeline consumer processed jobs");
                }
            }
        }
    }
}

fn build_locked_context_from_pipeline_job(job: &MediaPipelineJobRow) -> LockedMediaContext {
    let origin = match job.origin.trim().to_ascii_lowercase().as_str() {
        "subscription" => MediaOrigin::Subscription,
        "media_request" => MediaOrigin::MediaRequest,
        "external_api" | "share_transfer" | "downloader" => MediaOrigin::ExternalApi,
        _ => MediaOrigin::Manual,
    };
    let mt = normalized_media_type(&job.media_type);
    let is_locked = (job.identity_mode.trim().eq_ignore_ascii_case("locked")
        || job.identity_mode.trim().eq_ignore_ascii_case("tmdb"))
        && job.tmdb_id > 0
        && !mt.is_empty();

    LockedMediaContext {
        version: 1,
        mode: if is_locked {
            MediaIdentityMode::Locked
        } else {
            MediaIdentityMode::Infer
        },
        origin,
        correlation_id: job.correlation_id.clone(),
        subscription_id: job.subscription_id,
        media_request_id: job.media_request_id,
        media_type: mt.to_owned(),
        tmdb_id: job.tmdb_id,
        canonical_title: job.canonical_title.clone(),
        original_title: job.original_title.clone(),
        year: (job.media_year > 0).then_some(job.media_year as i32),
        season_number: job.season_number.map(|s| s as i32),
        start_episode_number: job.start_episode_number as i32,
        total_episode_count: job.total_episode_count as i32,
    }
}

fn is_locked_review_error(err_msg: &str) -> bool {
    err_msg.contains(MEDIA_ERROR_CONTEXT_INVALID)
        || err_msg.contains(MEDIA_ERROR_TYPE_CONFLICT)
        || err_msg.contains(MEDIA_ERROR_TMDB_CONFLICT)
        || err_msg.contains(MEDIA_ERROR_EPISODE_PARSE)
        || err_msg.contains(MEDIA_ERROR_IDENTITY)
}

fn build_arrivals_from_organize_report(
    rep: &hexgate_organizer::OrganizeRunReport,
) -> Vec<ArrivalItem> {
    let mut items = Vec::new();
    for it in &rep.items {
        if it.needs_review {
            continue;
        }
        let title = it
            .tmdb
            .as_ref()
            .map(|m| m.title.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if !it.parsed.title.trim().is_empty() {
                    it.parsed.title.clone()
                } else {
                    it.target_name.clone()
                }
            });
        let episode = match (it.parsed.season, it.parsed.episode) {
            (Some(s), Some(e)) => format!("S{s:02}E{e:02}"),
            _ => String::new(),
        };
        let media_type = if it.parsed.episode.is_some() {
            "tv".to_owned()
        } else {
            "movie".to_owned()
        };
        let key = it
            .tmdb
            .as_ref()
            .map(|m| format!("{}:{}", media_type, m.tmdb_id))
            .unwrap_or_else(|| format!("{media_type}:{title}"));
        items.push(ArrivalItem {
            key,
            title,
            media_type,
            episode,
            image: String::new(),
            link: String::new(),
        });
    }
    items
}

fn is_115_driver_name(state: &AppState, name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("115")
        || trimmed.eq_ignore_ascii_case("p115")
        || trimmed.eq_ignore_ascii_case("dual115")
        || state.pool115.driver_by_name(trimmed).is_some()
}

fn strm_task_matches_driver(state: &AppState, task: &StrmTaskConfig, driver_hint: &str) -> bool {
    crate::state::strm_task_matches_organizer_driver(state, task, driver_hint)
}

fn path_under_cloud_root(path: &str, root: &str) -> bool {
    let norm_path = normalize_cloud_path(path);
    let norm_root = normalize_cloud_path(root);
    if norm_root == "/" {
        return true;
    }
    norm_path == norm_root || norm_path.starts_with(&format!("{norm_root}/"))
}

/// Resolve matching STRM task indices for targeted post-organize / post-upload refresh.
/// - Non-negative indices (`>= 0`) explicitly select those enabled STRM tasks.
/// - Empty or negative (`-1`) indices auto-match by driver name + remote path prefix,
///   falling back to all enabled STRM tasks on the matching driver when none exact-match.
pub(crate) fn resolve_matching_strm_task_indexes(
    state: &AppState,
    strm_cfg: &StrmConfig,
    requested_indexes: &[i64],
    driver_hint: &str,
    remote_paths: &[String],
) -> Vec<usize> {
    let mut target_indexes: Vec<usize> = requested_indexes
        .iter()
        .filter_map(|&i| usize::try_from(i).ok())
        .filter(|&i| strm_cfg.tasks.get(i).is_some_and(|t| t.enabled && !t.path.trim().is_empty()))
        .collect();

    let wants_auto = requested_indexes.is_empty() || requested_indexes.iter().any(|&i| i < 0);
    if wants_auto && target_indexes.is_empty() {
        // 1. Prefer exact driver + remote path prefix matches
        let mut driver_matched_all: Vec<usize> = Vec::new();
        for (idx, t) in strm_cfg.tasks.iter().enumerate() {
            if !t.enabled || t.path.trim().is_empty() {
                continue;
            }
            if !strm_task_matches_driver(state, t, driver_hint) {
                continue;
            }
            driver_matched_all.push(idx);
            let matches_any = remote_paths
                .iter()
                .any(|p| path_under_cloud_root(p, &t.path));
            if matches_any {
                target_indexes.push(idx);
            }
        }
        // 2. Fall back to all enabled STRM tasks on the matching driver if no prefix exact-matched
        if target_indexes.is_empty() {
            target_indexes.extend(driver_matched_all);
        }
        // 3. Last resort when driver_hint is empty and non-115 tasks match path prefix
        if target_indexes.is_empty() && driver_hint.trim().is_empty() {
            for (idx, t) in strm_cfg.tasks.iter().enumerate() {
                if !t.enabled || t.path.trim().is_empty() {
                    continue;
                }
                if remote_paths.iter().any(|p| path_under_cloud_root(p, &t.path)) {
                    target_indexes.push(idx);
                }
            }
        }
    }

    target_indexes.sort_unstable();
    target_indexes.dedup();
    target_indexes
}

/// Run targeted per-path STRM generation ONLY (NEVER triggers full cloud tree rescan!).
async fn run_targeted_strm_for_paths(
    state: &AppState,
    requested_indexes: &[i64],
    driver_hint: &str,
    organized_paths: &[String],
) -> (Vec<StrmRunReport>, Vec<String>) {
    if organized_paths.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let (strm_cfg, system_host) = {
        let cfg = state.config.read();
        (cfg.strm.clone(), cfg.system.host.clone())
    };
    let target_indexes = resolve_matching_strm_task_indexes(
        state,
        &strm_cfg,
        requested_indexes,
        driver_hint,
        organized_paths,
    );

    let mut reports = Vec::new();
    let mut created_local_strms = Vec::new();
    let mut seen_local = HashSet::new();

    for idx in target_indexes {
        let Some(task) = strm_cfg.tasks.get(idx) else {
            continue;
        };
        let preferred_drv = if !task.storage_name.trim().is_empty() {
            task.storage_name.as_str()
        } else {
            driver_hint
        };
        let Some(driver) = resolve_storage_driver(state, preferred_drv, &task.storage_type) else {
            warn!(task = %task.name, "targeted STRM skipped: storage driver unavailable");
            continue;
        };
        let effective_task = resolve_effective_task_for_driver(task, driver.as_ref());
        let scope = binding_scope_for_strm_task(idx);
        let scoped_gen = state.store.get_binding_generation(&scope).await.unwrap_or(0);
        let binding_gen = state.strm.resolve_binding_generation(scoped_gen).await;
        let acct_key = {
            let full_cfg = state.config.read();
            crate::state::resolve_strm_account_key(
                state,
                &full_cfg,
                &effective_task,
                driver.as_ref(),
            )
        };
        let effective_out = effective_strm_output_dir(&effective_task, &strm_cfg);
        let opts = StrmRunOptions {
            account_key: Some(acct_key.clone()),
            baseline_task_key: Some(scoped_baseline_task_key_for_task(
                &acct_key,
                &effective_task.name,
                &effective_task.path,
                &effective_out,
            )),
            system_host: system_host.clone(),
            redirect_port: 0,
            ..Default::default()
        };
        match state
            .strm
            .apply_targeted_paths_with_options(
                driver,
                &strm_cfg,
                &effective_task,
                organized_paths,
                binding_gen,
                opts,
            )
            .await
        {
            Ok(rep) => {
                for local in collect_local_strm_paths_for_report(&strm_cfg, &effective_task, &rep) {
                    if seen_local.insert(local.clone()) {
                        created_local_strms.push(local);
                    }
                }
                reports.push(rep);
            }
            Err(e) => {
                warn!(task = %effective_task.name, error = %e, "targeted STRM generation failed");
            }
        }
    }

    if !reports.is_empty() {
        let _ = sync_hexpool_from_strm_reports(state, &reports).await;
    }

    (reports, created_local_strms)
}

async fn notify_emby_and_lux_targeted(
    state: &AppState,
    created_local_strms: &[String],
    reports: &[StrmRunReport],
) {
    if !created_local_strms.is_empty() {
        state
            .notify_media_servers_paths(created_local_strms, &[])
            .await;
    } else {
        notify_media_servers_if_changed(state, reports).await;
    }
}

/// Consume `pending` / `queued` `media_pipeline_jobs` through the complete P0-16 4-stage pipeline:
/// 1. Organize (`OrganizerEngine::organize_with_options` or `LocalOrganizer::run_task`)
/// 2. Targeted STRM generation (`StrmGenerator::apply_targeted_paths`, never full-drive scan)
/// 3. Emby incremental notification (`MediaServerNotifier::notify_emby_grouped`) + Lux
/// 4. Coalesced arrival notification + SSE (`strm` / `emby` / `dashboard`) + system logs
pub async fn process_queued_media_pipelines(state: &AppState) -> usize {
    process_queued_media_pipelines_with_coalescer(state, None).await
}

async fn process_queued_media_pipelines_with_coalescer(
    state: &AppState,
    coalescer: Option<&ArrivalCoalescer>,
) -> usize {
    let mut pending_jobs = match state
        .store
        .query_media_pipeline_jobs(Some("pending"), None, 50, 0)
        .await
    {
        Ok((rows, _)) => rows,
        Err(e) => {
            warn!(error = %e, "media pipeline consumer failed to list pending/queued jobs");
            return 0;
        }
    };
    // FIFO by ID ascending; skip `transfer` stage jobs (they are owned by transfer handlers)
    pending_jobs.retain(|j| !j.stage.trim().eq_ignore_ascii_case("transfer"));
    pending_jobs.sort_by_key(|j| j.id);
    pending_jobs.truncate(5);

    let mut processed = 0usize;
    for mut job in pending_jobs {
        match state.store.claim_media_pipeline_job(job.id, "").await {
            Ok(true) => {
                job.status = "running".into();
                execute_single_media_pipeline_job(state, &job, coalescer).await;
                processed += 1;
            }
            Ok(false) => {
                // Already claimed by another worker.
            }
            Err(e) => {
                warn!(job_id = job.id, error = %e, "failed to atomically claim media pipeline job");
            }
        }
    }
    processed
}

async fn execute_single_media_pipeline_job(
    state: &AppState,
    job: &MediaPipelineJobRow,
    coalescer: Option<&ArrivalCoalescer>,
) {
    let cfg = state.config_snapshot();
    let mut organized_paths: Vec<String> = Vec::new();
    let mut arrival_items: Vec<ArrivalItem> = Vec::new();

    let snapshot = if job.snapshot_id > 0 {
        state
            .store
            .get_share_transfer_snapshot(job.snapshot_id)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let is_local_snapshot = snapshot
        .as_ref()
        .is_some_and(|s| s.share_code.trim().starts_with("standalone_dl:"));
    let is_usable_cloud_task = |idx: i64| -> bool {
        idx >= 0
            && cfg.organizer.tasks.get(idx as usize).is_some_and(|t| {
                t.enabled
                    && !t.dry_run
                    && !t.task_type.trim().eq_ignore_ascii_case("local")
            })
    };
    let resolved_task_idx: i64 = if !is_local_snapshot
        && let Some(ref snap) = snapshot
        && snap.task_index >= 0
        && is_usable_cloud_task(snap.task_index)
        && (job.organizer_task_index < 0 || !is_usable_cloud_task(job.organizer_task_index))
    {
        snap.task_index
    } else if job.organizer_task_index >= 0
        && cfg
            .organizer
            .tasks
            .get(job.organizer_task_index as usize)
            .is_some()
    {
        job.organizer_task_index
    } else if let Some(ref snap) = snapshot
        && snap.task_index >= 0
        && cfg.organizer.tasks.get(snap.task_index as usize).is_some()
    {
        snap.task_index
    } else {
        job.organizer_task_index
    };
    let task_opt: Option<&OrganizerTaskConfig> = (resolved_task_idx >= 0)
        .then(|| cfg.organizer.tasks.get(resolved_task_idx as usize))
        .flatten();

    // -------------------------------------------------------------------------
    // Stage 1: Real Organize Stage (fixes P0-16; skips redundant cloud organize
    // for PT Scheme B pre-organized direct uploads `pt_direct:*`!)
    // -------------------------------------------------------------------------
    let is_pt_direct_snapshot = snapshot
        .as_ref()
        .is_some_and(|s| s.share_code.trim().starts_with("pt_direct:"));
    let need_organize =
        job.auto_organize && !job.stage.trim().eq_ignore_ascii_case("strm") && !is_pt_direct_snapshot;
    if is_pt_direct_snapshot {
        if let Err(e) = state
            .store
            .update_media_pipeline_job_state(job.id, "strm", "running", "", true)
            .await
        {
            warn!(job_id = job.id, error = %e, "failed to claim Scheme B PT direct pipeline job");
            return;
        }
        let existing_paths: HashSet<String> = state
            .store
            .list_succeeded_organizer_paths_by_pipeline(job.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|p| normalize_cloud_path(&p))
            .collect();
        let task_name = task_opt
            .map(|t| t.name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("pipeline-{}", job.id));
        if let Some(ref snap) = snapshot {
            let direct_recs: Vec<PtDirectUploadedRecord> =
                serde_json::from_str(&snap.files_json).unwrap_or_default();
            let cache_driver_name = task_opt
                .map(|t| normalize_storage_id(&t.driver_name).trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "115".to_owned());
            let cache_now_ts = Utc::now().timestamp();
            let mut remote_cache_rows: Vec<RemoteFileCacheRow> = Vec::new();
            for rec in direct_recs {
                let target_norm = normalize_cloud_path(&rec.remote_target_path);
                if target_norm.is_empty() || target_norm == "/" {
                    continue;
                }
                if !rec.remote_file_id.trim().is_empty() {
                    let parent_path = normalize_cloud_path(
                        if !rec.remote_dir.trim().is_empty() {
                            &rec.remote_dir
                        } else {
                            Path::new(&target_norm)
                                .parent()
                                .and_then(|p| p.to_str())
                                .unwrap_or("/")
                        },
                    );
                    remote_cache_rows.push(RemoteFileCacheRow {
                        id: 0,
                        driver_name: cache_driver_name.clone(),
                        parent_path,
                        path: target_norm.clone(),
                        file_id: rec.remote_file_id.trim().to_owned(),
                        parent_id: String::new(),
                        name: rec.remote_file_name.clone(),
                        is_dir: false,
                        size: rec.file_size,
                        modified_at: cache_now_ts,
                        pick_code: rec.pick_code.clone(),
                        sha1: rec.sha1.clone(),
                        updated_at: String::new(),
                    });
                }
                if !existing_paths.contains(&target_norm) {
                    let orig_name = Path::new(&rec.source_path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&rec.remote_file_name)
                        .to_owned();
                    let row = OrganizerRecordRow {
                        id: 0,
                        pipeline_job_id: job.id,
                        task_index: resolved_task_idx.max(0),
                        task_name: task_name.clone(),
                        media_type: rec.media_type.clone(),
                        status: "success".into(),
                        original_name: orig_name,
                        original_path: rec.source_path.clone(),
                        current_path: target_norm.clone(),
                        remote_file_id: rec.remote_file_id.clone(),
                        pick_code: rec.pick_code.clone(),
                        sha1: rec.sha1.clone(),
                        file_size: rec.file_size,
                        target_name: rec.remote_file_name.clone(),
                        target_path: target_norm.clone(),
                        tmdb_id: rec.tmdb_id,
                        tmdb_title: rec.tmdb_title.clone(),
                        tmdb_year: rec.tmdb_year,
                        season: rec.season,
                        episode: rec.episode,
                        quality: rec.quality.clone(),
                        source: rec.source.clone(),
                        video_codec: rec.video_codec.clone(),
                        message: "PT 硬链直传已规范命名".into(),
                        manual_override: false,
                        created_at: String::new(),
                        updated_at: String::new(),
                    };
                    if let Err(e) = state.store.insert_organizer_record(&row).await {
                        warn!(
                            job_id = job.id,
                            target = %target_norm,
                            error = %e,
                            "failed to persist Scheme B organizer record"
                        );
                    }
                }
                organized_paths.push(target_norm);
                let title = if !rec.tmdb_title.trim().is_empty() {
                    rec.tmdb_title
                } else if !job.canonical_title.trim().is_empty() {
                    job.canonical_title.clone()
                } else {
                    rec.remote_file_name
                };
                let ep_label = if rec.season > 0 && rec.episode > 0 {
                    format!("S{:02}E{:02}", rec.season, rec.episode)
                } else {
                    String::new()
                };
                arrival_items.push(ArrivalItem {
                    key: format!("{}:{}", rec.media_type, rec.tmdb_id),
                    title,
                    media_type: rec.media_type,
                    episode: ep_label,
                    ..Default::default()
                });
            }
            if !remote_cache_rows.is_empty()
                && let Err(e) = state.store.upsert_remote_files_batch(&remote_cache_rows).await
            {
                warn!(
                    job_id = job.id,
                    count = remote_cache_rows.len(),
                    error = %e,
                    "failed to upsert Scheme B remote_file_cache entries"
                );
            }
            let _ = state
                .store
                .complete_share_transfer_snapshot(snap.id, "", 0, 0)
                .await;
        }
    } else if need_organize && (task_opt.is_some() || snapshot.is_some()) {
        if resolved_task_idx >= 0
            && state
                .runtime_tasks
                .is_running(&format!("organize:{resolved_task_idx}"))
        {
            debug!(
                job_id = job.id,
                task_index = resolved_task_idx,
                "deferring media pipeline organize because manual/scheduled organizer task is already running"
            );
            return;
        }
        if let Err(e) = state
            .store
            .update_media_pipeline_job_state(job.id, "organize", "running", "", true)
            .await
        {
            warn!(job_id = job.id, error = %e, "failed to claim pipeline job for organize");
            return;
        }

        let locked_ctx = build_locked_context_from_pipeline_job(job);
        let source_dir = snapshot
            .as_ref()
            .map(|s| s.save_path.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                task_opt
                    .map(|t| t.source_path.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| {
                let st = cfg.organizer.share_transfer.save_path.trim();
                if st.is_empty() {
                    DEFAULT_TRANSFER_INBOX_DIR.to_owned()
                } else {
                    st.to_owned()
                }
            });

        let hint = MediaHint {
            context: locked_ctx,
            snapshot_id: job.snapshot_id,
            pipeline_job_id: job.id,
            plan_key: String::new(),
            overwrite_existing: job.overwrite_existing,
            source_path_override: source_dir.clone(),
        };

        // Keep pipeline cancellation isolated from manual/scheduled organizer cancel tokens
        // so starting/finishing a pipeline job never clobbers another run's cancel state.
        let cancel_token = Arc::new(AtomicBool::new(false));
        let tmdb_client = state
            .shared_tmdb_client()
            .unwrap_or_else(|| Arc::new(state.tmdb_client()));
        let douban_client = state.shared_douban_client();

        let is_local_task = task_opt.is_some_and(|t| t.task_type.trim().eq_ignore_ascii_case("local"));
        if is_local_task {
            let task = task_opt.expect("checked is_some");
            let local_org = LocalOrganizer::new(
                state.store.clone(),
                state.events.clone(),
                tmdb_client,
                douban_client,
            );
            let opts = LocalOrganizerOptions {
                overwrite_existing: job.overwrite_existing,
                cancel: Some(cancel_token.clone()),
                skip_metadata_scrape: state.should_skip_duplicate_metadata_scrape(),
                ..LocalOrganizerOptions::default()
            };
            match local_org
                .run_task(
                    resolved_task_idx.max(0) as usize,
                    task,
                    &cfg.movie,
                    &cfg.tv,
                    Some(&hint),
                    &opts,
                )
                .await
            {
                Ok(rep) => {
                    if rep.cancelled || cancel_token.load(Ordering::Acquire) {
                        let _ = state
                            .store
                            .update_media_pipeline_job_state(
                                job.id,
                                "organize",
                                "cancelled",
                                "整理任务已取消",
                                false,
                            )
                            .await;
                        return;
                    }
                    if rep.needs_review > 0 {
                        let msg = if rep.failed > 0 {
                            format!(
                                "本地整理完成 {} 项，另有 {} 项待人工复核、{} 项失败，已挂起流水线 #{}",
                                rep.succeeded, rep.needs_review, rep.failed, job.id
                            )
                        } else {
                            format!(
                                "本地整理产生 {} 项待人工复核（已成功 {} 项），已挂起流水线 #{}",
                                rep.needs_review, rep.succeeded, job.id
                            )
                        };
                        let _ = state
                            .store
                            .update_media_pipeline_job_state(
                                job.id,
                                "organize",
                                "needs_review",
                                &msg,
                                false,
                            )
                            .await;
                        state.emit_system_log("warn", "organizer", msg, None);
                        return;
                    }
                    if rep.failed > 0 {
                        let err = if rep.errors.is_empty() {
                            format!(
                                "本地整理失败 {} 项（成功 {} 项）",
                                rep.failed, rep.succeeded
                            )
                        } else {
                            rep.errors.join("; ")
                        };
                        if job.snapshot_id > 0 {
                            let _ = state
                                .store
                                .fail_share_transfer_snapshot(job.snapshot_id)
                                .await;
                        }
                        let _ = state
                            .store
                            .update_media_pipeline_job_state(
                                job.id,
                                "organize",
                                "failed",
                                &err,
                                false,
                            )
                            .await;
                        state.emit_system_log(
                            "error",
                            "organizer",
                            format!("媒体流水线 #{} 本地整理失败: {err}", job.id),
                            None,
                        );
                        return;
                    }
                    organized_paths.extend(rep.strm_paths);
                    for it in rep
                        .items
                        .iter()
                        .filter(|i| i.status == "success" || i.status == "succeeded")
                    {
                        let title = if !job.canonical_title.trim().is_empty() {
                            job.canonical_title.clone()
                        } else {
                            it.target_path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("media")
                                .to_owned()
                        };
                        arrival_items.push(ArrivalItem {
                            key: format!("{}:{}", job.media_type, job.tmdb_id),
                            title,
                            media_type: it.media_type.clone(),
                            ..Default::default()
                        });
                    }
                }
                Err(e) => {
                    let err_msg = e.to_string();
                    let next_status = if is_locked_review_error(&err_msg) {
                        "needs_review"
                    } else {
                        "failed"
                    };
                    let _ = state
                        .store
                        .update_media_pipeline_job_state(
                            job.id,
                            "organize",
                            next_status,
                            &err_msg,
                            false,
                        )
                        .await;
                    state.emit_system_log(
                        "error",
                        "organizer",
                        format!("媒体流水线 #{} 本地整理异常 ({next_status}): {err_msg}", job.id),
                        None,
                    );
                    return;
                }
            }
        } else {
            let driver_name = task_opt.map(|t| t.driver_name.as_str()).unwrap_or("");
            let Some(driver) = resolve_storage_driver(state, driver_name, "115") else {
                let err = "organizer storage driver not available".to_owned();
                if job.snapshot_id > 0 {
                    let _ = state
                        .store
                        .fail_share_transfer_snapshot(job.snapshot_id)
                        .await;
                }
                let _ = state
                    .store
                    .update_media_pipeline_job_state(job.id, "organize", "failed", &err, false)
                    .await;
                state.emit_system_log(
                    "error",
                    "organizer",
                    format!("媒体流水线 #{} 整理失败: {err}", job.id),
                    None,
                );
                return;
            };

            let task_name = task_opt
                .map(|t| t.name.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("pipeline-{}", job.id));
            let task_dry_run = task_opt.is_some_and(|t| t.dry_run);
            let min_mb = task_opt.map(|t| t.min_video_size_mb).unwrap_or(0);

            let engine = OrganizerEngine::new(
                state.store.clone(),
                state.events.clone(),
                cfg.organizer.clone(),
            )
            .with_policies(cfg.movie.clone(), cfg.tv.clone())
            .with_tmdb_client(tmdb_client)
            .with_douban_client(douban_client)
            .with_shared_inbox_cache(state.organizer_inbox_cache.clone());

            let run_opts = OrganizeRunOptions {
                task_index: resolved_task_idx,
                task_config: task_opt.cloned(),
                movie_policy: Some(cfg.movie.clone()),
                tv_policy: Some(cfg.tv.clone()),
                hint: Some(hint),
                plan_key: None,
                overwrite_existing: job.overwrite_existing,
                enable_move_root: true,
                min_video_size_mb: min_mb,
                cancel: Some(cancel_token.clone()),
                ..Default::default()
            };

            match engine
                .organize_with_options(driver, &task_name, &source_dir, task_dry_run, run_opts)
                .await
            {
                Ok(rep) => {
                    if rep.cancelled || cancel_token.load(Ordering::Acquire) {
                        let _ = state
                            .store
                            .update_media_pipeline_job_state(
                                job.id,
                                "organize",
                                "cancelled",
                                "整理任务已取消",
                                false,
                            )
                            .await;
                        return;
                    }
                    if rep.needs_review > 0 {
                        let msg = if rep.failed > 0 {
                            format!(
                                "整理阶段完成 {} 项，另有 {} 项待人工复核、{} 项失败，流水线 #{} 暂停等待确认",
                                rep.succeeded, rep.needs_review, rep.failed, job.id
                            )
                        } else {
                            format!(
                                "整理阶段产生 {} 项待人工复核（已成功 {} 项），流水线 #{} 暂停等待确认",
                                rep.needs_review, rep.succeeded, job.id
                            )
                        };
                        let _ = state
                            .store
                            .update_media_pipeline_job_state(
                                job.id,
                                "organize",
                                "needs_review",
                                &msg,
                                false,
                            )
                            .await;
                        state.emit_system_log("warn", "organizer", msg, None);
                        state.emit_topic_event(
                            "dashboard",
                            json!({ "pipeline_job_id": job.id, "status": "needs_review" }),
                        );
                        return;
                    }
                    if rep.failed > 0 {
                        let err = if rep.errors.is_empty() {
                            format!("整理阶段失败 {} 项（成功 {} 项）", rep.failed, rep.succeeded)
                        } else {
                            rep.errors.join("; ")
                        };
                        if job.snapshot_id > 0 {
                            let _ = state
                                .store
                                .fail_share_transfer_snapshot(job.snapshot_id)
                                .await;
                        }
                        let _ = state
                            .store
                            .update_media_pipeline_job_state(
                                job.id,
                                "organize",
                                "failed",
                                &err,
                                false,
                            )
                            .await;
                        state.emit_system_log(
                            "error",
                            "organizer",
                            format!("媒体流水线 #{} 整理失败: {err}", job.id),
                            None,
                        );
                        return;
                    }
                    if job.snapshot_id > 0 {
                        let _ = state
                            .store
                            .complete_share_transfer_snapshot(
                                job.snapshot_id,
                                "",
                                rep.skipped as i64,
                                0,
                            )
                            .await;
                    }
                    organized_paths.extend(rep.strm_paths.clone());
                    arrival_items.extend(build_arrivals_from_organize_report(&rep));
                }
                Err(e) => {
                    let err_msg = e.to_string();
                    let next_status = if is_locked_review_error(&err_msg) {
                        "needs_review"
                    } else {
                        "failed"
                    };
                    if job.snapshot_id > 0 && next_status == "failed" {
                        let _ = state
                            .store
                            .fail_share_transfer_snapshot(job.snapshot_id)
                            .await;
                    }
                    let _ = state
                        .store
                        .update_media_pipeline_job_state(
                            job.id,
                            "organize",
                            next_status,
                            &err_msg,
                            false,
                        )
                        .await;
                    state.emit_system_log(
                        "error",
                        "organizer",
                        format!("媒体流水线 #{} 整理异常 ({next_status}): {err_msg}", job.id),
                        None,
                    );
                    state.emit_topic_event(
                        "dashboard",
                        json!({ "pipeline_job_id": job.id, "status": next_status }),
                    );
                    return;
                }
            }
        }
    } else if let Err(e) = state
        .store
        .update_media_pipeline_job_state(job.id, "strm", "running", "", true)
        .await
    {
        warn!(job_id = job.id, error = %e, "failed to claim pipeline job");
        return;
    }

    // -------------------------------------------------------------------------
    // Stage 2: Targeted STRM Refresh (strictly NO full-drive scan!)
    // -------------------------------------------------------------------------
    let db_organized_paths = state
        .store
        .list_succeeded_organizer_paths_by_pipeline(job.id)
        .await
        .unwrap_or_default();
    let mut seen_paths = HashSet::new();
    let mut merged_paths = Vec::new();
    for p in organized_paths.into_iter().chain(db_organized_paths) {
        let norm = normalize_cloud_path(&p);
        if !norm.is_empty() && norm != "/" && seen_paths.insert(norm.clone()) {
            merged_paths.push(norm);
        }
    }

    let mut strm_reports = Vec::new();
    let mut created_local_strms = Vec::new();
    if job.auto_generate_strm {
        let _ = state
            .store
            .update_media_pipeline_job_state(job.id, "strm", "running", "", false)
            .await;

        let mut indexes: Vec<i64> =
            serde_json::from_str(&job.strm_task_indexes_json).unwrap_or_default();
        if indexes.is_empty()
            && let Some(t) = task_opt
            && t.auto_generate_strm
        {
            indexes.push(t.strm_task_index);
        }

        if !merged_paths.is_empty() {
            let driver_hint = task_opt.map(|t| t.driver_name.as_str()).unwrap_or("");
            let (reps, local_strms) =
                run_targeted_strm_for_paths(state, &indexes, driver_hint, &merged_paths).await;
            strm_reports = reps;
            created_local_strms = local_strms;
        }
    }

    // -------------------------------------------------------------------------
    // Stage 3: Emby Incremental Notification (container path mapping) + Lux
    // -------------------------------------------------------------------------
    notify_emby_and_lux_targeted(state, &created_local_strms, &strm_reports).await;

    // -------------------------------------------------------------------------
    // Stage 4: Coalesced Arrival Notification + SSE + System Logs + Succeeded
    // -------------------------------------------------------------------------
    let total_strm_written: usize = strm_reports.iter().map(|r| r.strm_written).sum();
    if arrival_items.is_empty() && (!merged_paths.is_empty() || total_strm_written > 0) {
        let title = if !job.canonical_title.trim().is_empty() {
            job.canonical_title.clone()
        } else {
            format!("流水线 #{}", job.id)
        };
        arrival_items.push(ArrivalItem {
            key: format!("{}:{}", job.media_type, job.tmdb_id),
            title,
            media_type: job.media_type.clone(),
            ..Default::default()
        });
    }

    if !arrival_items.is_empty() {
        if let Some(c) = coalescer {
            c.add(&arrival_items);
        } else {
            for rich in build_coalesced_arrival_messages(&arrival_items) {
                deliver_rich_notification(state, Some("media_arrival"), &rich).await;
            }
        }
    }

    // P0 #7.10: Use Go-compatible terminal status `"succeeded"` (legacy `"done"` still recognized in recovery/status checks).
    let _ = state
        .store
        .update_media_pipeline_job_state(job.id, "completed", "succeeded", "", false)
        .await;

    // When a subscription-linked pipeline job finishes, reconcile the subscription with Emby shadow & organizer records.
    if job.subscription_id > 0
        && let Err(e) = state
            .subscription
            .reconcile_subscription_with_shadow(job.subscription_id)
            .await
    {
        warn!(
            subscription_id = job.subscription_id,
            pipeline_job_id = job.id,
            error = %e,
            "post-pipeline reconcile_subscription_with_shadow failed"
        );
    }

    state.emit_topic_event(
        "strm",
        json!({
            "pipeline_job_id": job.id,
            "strm_written": total_strm_written,
            "local_paths": created_local_strms,
        }),
    );
    state.emit_topic_event(
        "emby",
        json!({
            "pipeline_job_id": job.id,
            "notified_paths": created_local_strms.len(),
        }),
    );
    state.emit_topic_event(
        "dashboard",
        json!({
            "pipeline_job_id": job.id,
            "status": "succeeded",
            "title": job.canonical_title,
            "organized_count": merged_paths.len(),
            "strm_written": total_strm_written,
        }),
    );
    state.emit_system_log(
        "info",
        "organizer",
        format!(
            "媒体流水线 #{} ({}) 执行完成：整理 {} 个文件、定向生成 {} 个 STRM",
            job.id,
            job.canonical_title,
            merged_paths.len(),
            total_strm_written
        ),
        Some(json!({
            "pipeline_job_id": job.id,
            "organized_paths": merged_paths,
            "strm_written": total_strm_written,
        })),
    );
}

// =============================================================================
// 5. 115 Multi-Account Incremental Life-Events & Hot-Reloadable Watchers
// =============================================================================

/// D2-P1-2 helper: Collect all enabled 115 `main_cookies` slot names sharing the same
/// `quota_key() == account_key`, together with their terminal-suffix-normalized logical names
/// (`hexgate_strm::incremental::normalize_115_account_ref`), deduplicated and non-empty.
pub(crate) fn collect_same_uid_115_aliases(
    cfg: &HexgateConfig,
    account_key: &str,
) -> Vec<String> {
    let target_key = account_key.trim();
    if target_key.is_empty() {
        return Vec::new();
    }
    let mut aliases = Vec::new();
    let mut seen = HashSet::new();
    let mut push_alias = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            aliases.push(trimmed.to_owned());
        }
    };

    for acct in &cfg.cookies.main_cookies {
        if !acct.enabled || acct.cookie.trim().is_empty() {
            continue;
        }
        if !acct.quota_key().eq_ignore_ascii_case(target_key) {
            continue;
        }
        let raw_name = acct.name.trim();
        if raw_name.is_empty() {
            continue;
        }
        push_alias(raw_name);
        let logical = hexgate_strm::incremental::normalize_115_account_ref(raw_name);
        push_alias(&logical);
    }

    aliases
}

fn collect_multi_account_sync_targets(state: &AppState) -> Vec<AccountSyncTarget> {
    let cfg_snapshot = state.config.read().clone();
    let cookies_cfg = &cfg_snapshot.cookies;
    let mut targets = Vec::new();
    let mut seen_keys = HashSet::new();

    for (idx, acct) in cookies_cfg.main_cookies.iter().enumerate() {
        if !acct.enabled || acct.cookie.trim().is_empty() {
            continue;
        }
        let account_key = acct.quota_key();
        if !seen_keys.insert(account_key.clone()) {
            continue;
        }
        let lookup_name = if acct.name.trim().is_empty() {
            format!("主账号 #{}", idx + 1)
        } else {
            acct.name.trim().to_owned()
        };
        let drv = state
            .pool115
            .driver_by_name(&lookup_name)
            .or_else(|| {
                (!account_key.trim().is_empty())
                    .then(|| state.pool115.driver_by_name(&account_key))
                    .flatten()
            })
            .or_else(|| {
                (idx == 0)
                    .then(|| state.pool115.primary_driver())
                    .flatten()
                    .filter(|d| {
                        account_key.trim().is_empty()
                            || d.quota_key().eq_ignore_ascii_case(&account_key)
                    })
            });
        if let Some(driver) = drv {
            let account_name = if acct.name.trim().is_empty() {
                driver.account_name().to_owned()
            } else {
                acct.name.trim().to_owned()
            };
            let aliases = collect_same_uid_115_aliases(&cfg_snapshot, &account_key);
            targets.push(AccountSyncTarget {
                account_key,
                account_name,
                aliases,
                driver: driver as Arc<dyn StorageDriver>,
                binding_generation: 0,
                is_default: targets.is_empty(),
            });
        }
    }

    if targets.is_empty()
        && let Some(primary) = state.pool115.primary_driver()
    {
        let account_key = primary.quota_key().to_owned();
        let aliases = collect_same_uid_115_aliases(&cfg_snapshot, &account_key);
        targets.push(AccountSyncTarget {
            account_key,
            account_name: primary.account_name().to_owned(),
            aliases,
            driver: primary as Arc<dyn StorageDriver>,
            binding_generation: 0,
            is_default: true,
        });
    }
    targets
}

async fn run_incremental_life_events_loop(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let mut last_poll = Instant::now();
    let mut backoff_by_account: HashMap<String, Instant> = HashMap::new();

    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel_rx) => {
                debug!("115 incremental life-events loop exited cleanly");
                break;
            }
            _ = tick.tick() => {
                let (life_enabled, poll_secs, err_backoff_secs, strm_cfg, tasks) = {
                    let cfg = state.config.read();
                    (
                        cfg.strm.life_events.enabled,
                        cfg.strm.life_events.effective_poll_interval_secs(),
                        cfg.strm.life_events.effective_error_backoff_secs(),
                        cfg.strm.clone(),
                        cfg.strm.tasks.clone(),
                    )
                };
                // Wave 5 minimal-request principle: 0 calls when disabled or no enabled tasks.
                if !life_enabled || !tasks.iter().any(|t| t.enabled) {
                    continue;
                }
                if last_poll.elapsed() < Duration::from_secs(poll_secs) {
                    continue;
                }
                let targets = collect_multi_account_sync_targets(&state);
                if targets.is_empty() {
                    continue;
                }
                last_poll = Instant::now();

                let mut all_strm_reports = Vec::new();
                let mut total_new_events = 0usize;
                for target in &targets {
                    if backoff_by_account
                        .get(&target.account_key)
                        .is_some_and(|until| Instant::now() < *until)
                    {
                        continue;
                    }
                    let acct_lock = state
                        .life_events_locks
                        .entry(target.account_key.clone())
                        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                        .clone();
                    let _acct_guard = acct_lock.lock().await;
                    let idle_tasks = filter_idle_strm_tasks(&state, &tasks);
                    if !idle_tasks.iter().any(|t| t.enabled) {
                        continue;
                    }
                    match state
                        .incremental
                        .poll_and_sync_account(target, &strm_cfg, &idle_tasks)
                        .await
                    {
                        Ok(rep) => {
                            backoff_by_account.remove(&target.account_key);
                            total_new_events += rep.new_events;
                            all_strm_reports.extend(rep.strm_reports);
                        }
                        Err(e) => {
                            warn!(
                                account = %target.account_key,
                                error = %e,
                                backoff_secs = err_backoff_secs,
                                "115 incremental sync failed for account; backing off this account only"
                            );
                            backoff_by_account.insert(
                                target.account_key.clone(),
                                Instant::now() + Duration::from_secs(err_backoff_secs),
                            );
                        }
                    }
                }
                if total_new_events > 0 {
                    debug!(total_new_events, "115 multi-account incremental sync processed events");
                    state.emit_topic_event(
                        "strm",
                        json!({ "incremental_events": total_new_events }),
                    );
                }
                if !all_strm_reports.is_empty() {
                    notify_media_servers_if_changed(&state, &all_strm_reports).await;
                    let _ = sync_hexpool_from_strm_reports(&state, &all_strm_reports).await;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchedUploadOutcome {
    Uploaded,
    Busy,
    SkippedOrFailed,
}

fn is_upload_task_busy_error(err: &HexError) -> bool {
    matches!(err, HexError::InvalidInput(msg) if msg.contains("正在运行中"))
}

fn merge_deferred_upload_batch(
    deferred: &mut BTreeMap<usize, WatchTriggerBatch>,
    mut batch: WatchTriggerBatch,
) {
    if let Some(existing) = deferred.get_mut(&batch.task_index) {
        let mut merged: BTreeSet<PathBuf> = existing.paths.iter().cloned().collect();
        merged.extend(batch.paths.drain(..));
        existing.paths = merged.into_iter().collect();
        existing.task_name = batch.task_name;
        existing.generate_strm = batch.generate_strm;
        existing.strm_task_index = batch.strm_task_index;
    } else {
        deferred.insert(batch.task_index, batch);
    }
}

async fn handle_watched_upload_batch_inner(
    state: &AppState,
    batch: &WatchTriggerBatch,
    coalescer: Option<&ArrivalCoalescer>,
) -> WatchedUploadOutcome {
    let task_opt: Option<(usize, UploadTaskConfig)> = {
        let cfg = state.config.read();
        if let Some(t) = cfg.upload.tasks.get(batch.task_index)
            && (batch.task_name.is_empty() || t.name == batch.task_name)
        {
            Some((batch.task_index, t.clone()))
        } else {
            cfg.upload
                .tasks
                .iter()
                .enumerate()
                .find(|(_, t)| !batch.task_name.is_empty() && t.name == batch.task_name)
                .map(|(i, t)| (i, t.clone()))
                .or_else(|| {
                    cfg.upload
                        .tasks
                        .get(batch.task_index)
                        .map(|t| (batch.task_index, t.clone()))
                })
        }
    };
    let Some((resolved_task_index, task)) = task_opt else {
        return WatchedUploadOutcome::SkippedOrFailed;
    };
    if !task.enabled {
        return WatchedUploadOutcome::SkippedOrFailed;
    }
    if state.upload.is_task_running(resolved_task_index) {
        return WatchedUploadOutcome::Busy;
    }
    let driver_name = task.effective_driver_name();
    let Some(driver) = resolve_storage_driver(state, driver_name, "115") else {
        warn!(
            task = %task.name,
            driver = %driver_name,
            "upload watcher triggered but no storage driver active"
        );
        return WatchedUploadOutcome::SkippedOrFailed;
    };

    let run_opts = UploadRunOptions::default().with_task_index(resolved_task_index);
    match state
        .upload
        .run_task_for_paths_with_options(driver, &task, &batch.paths, 0, run_opts)
        .await
    {
        Ok(sum) => {
            let uploaded = sum.uploaded_rapid + sum.uploaded_oss;
            if uploaded > 0 {
                state.emit_system_log(
                    "info",
                    "upload",
                    format!(
                        "监控上传任务「{}」完成：秒传 {}、直传 {}、跳过 {}",
                        task.name, sum.uploaded_rapid, sum.uploaded_oss, sum.skipped_existing
                    ),
                    Some(json!(sum)),
                );
                state.emit_topic_event(
                    "downloads",
                    json!({
                        "task_index": resolved_task_index,
                        "upload_task": task.name,
                        "uploaded": uploaded,
                    }),
                );
                let arrivals: Vec<ArrivalItem> = batch
                    .paths
                    .iter()
                    .filter_map(|p| {
                        let name = p.file_name()?.to_str()?.trim().to_owned();
                        (!name.is_empty()).then(|| ArrivalItem {
                            key: format!("upload:{}:{name}", task.name),
                            title: name,
                            media_type: "upload".into(),
                            ..Default::default()
                        })
                    })
                    .collect();
                if !arrivals.is_empty()
                    && let Some(c) = coalescer
                {
                    c.add(&arrivals);
                }
                WatchedUploadOutcome::Uploaded
            } else {
                WatchedUploadOutcome::SkippedOrFailed
            }
        }
        Err(e) if is_upload_task_busy_error(&e) => {
            info!(
                task_index = resolved_task_index,
                task = %task.name,
                paths = batch.paths.len(),
                "upload task became busy concurrently; requeuing watched batch"
            );
            WatchedUploadOutcome::Busy
        }
        Err(e) => {
            warn!(task = %task.name, error = %e, "watched upload batch failed");
            WatchedUploadOutcome::SkippedOrFailed
        }
    }
}

/// Execute a stabilized watched upload batch (P1-14):
/// - Passes the real resolved `task_index` via `UploadRunOptions::with_task_index`
///   (never `UploadRunOptions::default()` which overwrites task `#0`'s progress!).
/// - Resolves the storage driver using `task.effective_driver_name()` so legacy `cookie_name`
///   and named 115 accounts are honored.
/// - Relies on `ServerPostUploadHook` (attached to `state.upload`) for targeted STRM + Emby/Lux
///   refresh so notifications and STRM writes never fire twice.
#[cfg(test)]
pub(crate) async fn handle_watched_upload_batch(
    state: &AppState,
    batch: &WatchTriggerBatch,
    coalescer: Option<&ArrivalCoalescer>,
) -> bool {
    matches!(
        handle_watched_upload_batch_inner(state, batch, coalescer).await,
        WatchedUploadOutcome::Uploaded
    )
}

fn resolve_current_upload_task_index(
    state: &AppState,
    batch: &WatchTriggerBatch,
) -> Option<usize> {
    let cfg = state.config.read();
    if let Some(t) = cfg.upload.tasks.get(batch.task_index)
        && (batch.task_name.is_empty() || t.name == batch.task_name)
    {
        return Some(batch.task_index);
    }
    if !batch.task_name.is_empty()
        && let Some((idx, _)) = cfg
            .upload
            .tasks
            .iter()
            .enumerate()
            .find(|(_, t)| t.name == batch.task_name)
    {
        return Some(idx);
    }
    (batch.task_index < cfg.upload.tasks.len()).then_some(batch.task_index)
}

fn start_upload_watcher(
    state: &AppState,
    slot: &Arc<Mutex<Option<UploadWatcherController>>>,
    arrival_coalescer: &ArrivalCoalescer,
) {
    let tasks = state.config.read().upload.tasks.clone();
    let st = state.clone();
    let coalescer = arrival_coalescer.clone();
    match UploadWatcherController::start(tasks, UploadWatcherConfig::default()) {
        Ok((controller, mut rx)) => {
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(controller);
            }
            tokio::spawn(async move {
                let mut deferred: BTreeMap<usize, WatchTriggerBatch> = BTreeMap::new();
                let mut in_flight: HashSet<usize> = HashSet::new();
                let (done_tx, mut done_rx) = mpsc::unbounded_channel::<usize>();
                let (requeue_tx, mut requeue_rx) = mpsc::unbounded_channel::<WatchTriggerBatch>();
                let mut retry_tick = tokio::time::interval(Duration::from_millis(150));
                retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                let dispatch_batch = |mut batch: WatchTriggerBatch,
                                      deferred: &mut BTreeMap<usize, WatchTriggerBatch>,
                                      in_flight: &mut HashSet<usize>| {
                    let Some(task_index) = resolve_current_upload_task_index(&st, &batch) else {
                        info!(
                            stale_task_index = batch.task_index,
                            task = %batch.task_name,
                            "upload task no longer exists after config reload; dropping watched batch"
                        );
                        return;
                    };
                    batch.task_index = task_index;
                    if in_flight.contains(&task_index) || st.upload.is_task_running(task_index) {
                        info!(
                            task_index,
                            task = %batch.task_name,
                            paths = batch.paths.len(),
                            "upload task is busy; requeuing watched batch until running task completes"
                        );
                        merge_deferred_upload_batch(deferred, batch);
                        return;
                    }
                    in_flight.insert(task_index);
                    let st_c = st.clone();
                    let coalescer_c = coalescer.clone();
                    let done_tx_c = done_tx.clone();
                    let requeue_tx_c = requeue_tx.clone();
                    tokio::spawn(async move {
                        match handle_watched_upload_batch_inner(&st_c, &batch, Some(&coalescer_c))
                            .await
                        {
                            WatchedUploadOutcome::Busy => {
                                let _ = requeue_tx_c.send(batch);
                            }
                            WatchedUploadOutcome::Uploaded
                            | WatchedUploadOutcome::SkippedOrFailed => {
                                let _ = done_tx_c.send(task_index);
                            }
                        }
                    });
                };

                loop {
                    tokio::select! {
                        biased;
                        Some(mut requeued) = requeue_rx.recv() => {
                            in_flight.remove(&requeued.task_index);
                            if let Some(resolved_idx) =
                                resolve_current_upload_task_index(&st, &requeued)
                            {
                                requeued.task_index = resolved_idx;
                                merge_deferred_upload_batch(&mut deferred, requeued);
                            }
                        }
                        Some(finished_idx) = done_rx.recv() => {
                            in_flight.remove(&finished_idx);
                            if let Some(next_batch) = deferred.remove(&finished_idx) {
                                dispatch_batch(next_batch, &mut deferred, &mut in_flight);
                            }
                        }
                        maybe_batch = rx.recv() => {
                            let Some(mut batch) = maybe_batch else {
                                break;
                            };
                            let Some(idx) = resolve_current_upload_task_index(&st, &batch) else {
                                continue;
                            };
                            batch.task_index = idx;
                            if deferred.contains_key(&idx) {
                                merge_deferred_upload_batch(&mut deferred, batch);
                                if !in_flight.contains(&idx)
                                    && !st.upload.is_task_running(idx)
                                    && let Some(ready) = deferred.remove(&idx)
                                {
                                    dispatch_batch(ready, &mut deferred, &mut in_flight);
                                }
                            } else {
                                dispatch_batch(batch, &mut deferred, &mut in_flight);
                            }
                        }
                        _ = retry_tick.tick() => {
                            let ready_indices: Vec<usize> = deferred
                                .keys()
                                .copied()
                                .filter(|&idx| {
                                    !in_flight.contains(&idx) && !st.upload.is_task_running(idx)
                                })
                                .collect();
                            for idx in ready_indices {
                                if let Some(ready) = deferred.remove(&idx) {
                                    dispatch_batch(ready, &mut deferred, &mut in_flight);
                                }
                            }
                        }
                    }
                }
            });
        }
        Err(e) => {
            warn!(error = %e, "failed to start UploadWatcherController");
        }
    }
}

fn collect_strm_watch_dirs(cfg: &HexgateConfig) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::new();
    let mut push_if_dir = |raw: &str| {
        let t = raw.trim();
        if !t.is_empty() {
            let p = PathBuf::from(t);
            if p.is_dir() {
                dirs.insert(p);
            }
        }
    };
    push_if_dir(&cfg.emby.hexgate_strm_path);
    push_if_dir(&cfg.strm.output_dir);
    for t in cfg.strm.tasks.iter().filter(|t| t.enabled) {
        push_if_dir(&t.output_dir);
    }
    dirs.into_iter().collect()
}

fn start_emby_strm_watcher(
    state: &AppState,
    slot: &Arc<Mutex<Option<EmbyStrmWatcher>>>,
) {
    if state.is_embedded_in_lux() {
        return;
    }
    let dirs = {
        let cfg = state.config.read();
        collect_strm_watch_dirs(&cfg)
    };
    let cfg_lock = state.config.clone();
    match EmbyStrmWatcher::start_with_notifier(
        &dirs,
        state.notifier.clone(),
        move || cfg_lock.read().emby.clone(),
        EmbyStrmWatcherConfig::default(),
    ) {
        Ok(watcher) => {
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(watcher);
            }
        }
        Err(e) => {
            warn!(error = %e, "failed to start EmbyStrmWatcher");
        }
    }
}

fn apply_config_reload_side_effects(
    state: &AppState,
    upload_watcher: &Arc<Mutex<Option<UploadWatcherController>>>,
    emby_watcher: &Arc<Mutex<Option<EmbyStrmWatcher>>>,
    arrival_coalescer: Option<&ArrivalCoalescer>,
) {
    let cfg = state.config_snapshot();
    state
        .services
        .monitor
        .set_running(emby_monitor_should_run_with_state(state, &cfg));
    let mut need_start_upload_watcher = false;
    if let Ok(guard) = upload_watcher.lock() {
        if let Some(ref ctrl) = *guard {
            if let Err(e) = ctrl.reload_tasks(cfg.upload.tasks.clone()) {
                warn!(error = %e, "failed to hot-reload UploadWatcherController tasks");
            }
        } else if cfg
            .upload
            .tasks
            .iter()
            .any(|t| t.enabled && t.watch && !t.local_dir.trim().is_empty())
        {
            need_start_upload_watcher = true;
        }
    }
    if need_start_upload_watcher {
        let fallback_coalescer;
        let coalescer = match arrival_coalescer {
            Some(c) => c,
            None => {
                fallback_coalescer = build_arrival_coalescer(state.clone());
                &fallback_coalescer
            }
        };
        start_upload_watcher(state, upload_watcher, coalescer);
    }

    let mut need_start_emby_watcher = false;
    if let Ok(guard) = emby_watcher.lock() {
        if let Some(ref w) = *guard {
            if let Err(e) = w.update_dirs(&collect_strm_watch_dirs(&cfg)) {
                warn!(error = %e, "failed to hot-reload EmbyStrmWatcher dirs");
            }
        } else if !collect_strm_watch_dirs(&cfg).is_empty() {
            need_start_emby_watcher = true;
        }
    }
    if need_start_emby_watcher {
        start_emby_strm_watcher(state, emby_watcher);
    }
}

#[cfg(test)]
async fn run_config_reload_loop(
    state: AppState,
    cancel_rx: watch::Receiver<bool>,
    upload_watcher: Arc<Mutex<Option<UploadWatcherController>>>,
    emby_watcher: Arc<Mutex<Option<EmbyStrmWatcher>>>,
) {
    run_config_reload_loop_with_coalescer(state, cancel_rx, upload_watcher, emby_watcher, None)
        .await;
}

async fn run_config_reload_loop_with_coalescer(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
    upload_watcher: Arc<Mutex<Option<UploadWatcherController>>>,
    emby_watcher: Arc<Mutex<Option<EmbyStrmWatcher>>>,
    arrival_coalescer: Option<ArrivalCoalescer>,
) {
    let mut rx = state.events.subscribe();
    loop {
        tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel_rx) => {
                debug!("config hot-reload watcher exited cleanly");
                break;
            }
            ev = rx.recv() => {
                match ev {
                    Ok(server_ev) if server_ev.topic.eq_ignore_ascii_case("config") => {
                        apply_config_reload_side_effects(
                            &state,
                            &upload_watcher,
                            &emby_watcher,
                            arrival_coalescer.as_ref(),
                        );
                    }
                    Ok(server_ev)
                        if server_ev.topic.eq_ignore_ascii_case("strm.completed")
                            || server_ev.topic.eq_ignore_ascii_case("strm") =>
                    {
                        let cfg = state.config_snapshot();
                        let dirs = collect_strm_watch_dirs(&cfg);
                        if !dirs.is_empty() {
                            let mut need_start = false;
                            if let Ok(guard) = emby_watcher.lock() {
                                if let Some(ref w) = *guard {
                                    if let Err(e) = w.update_dirs(&dirs) {
                                        warn!(
                                            error = %e,
                                            "failed to refresh EmbyStrmWatcher dirs after STRM output"
                                        );
                                    }
                                } else {
                                    need_start = true;
                                }
                            }
                            if need_start {
                                start_emby_strm_watcher(&state, &emby_watcher);
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            "config hot-reload listener lagged behind broadcast channel; re-applying latest config snapshot"
                        );
                        apply_config_reload_side_effects(
                            &state,
                            &upload_watcher,
                            &emby_watcher,
                            arrival_coalescer.as_ref(),
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        }
    }
}

// =============================================================================
// 6. Subscription Engine, Post-Delivery Orchestrator Adapters & Downloader Monitor
// =============================================================================

/// Collapse redundant slashes and trim trailing slashes (preserving `"/"`) on a POSIX-style path.
fn clean_mapping_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    if s.len() > 1 {
        s = s.trim_end_matches('/').to_owned();
    }
    s
}

/// Merge global `subscription.downloader_path_mappings` with every enabled downloader plugin
/// instance's `extra.default_save_path -> extra.local_save_path` (matching Go
/// `effectiveDownloaderPathMappings`).
pub(crate) fn effective_downloader_path_mappings(cfg: &HexgateConfig) -> Vec<DownloaderPathMapping> {
    let mut mappings = cfg.subscription.downloader_path_mappings.clone();
    for inst in &cfg.plugins.instances {
        if !inst.enabled {
            continue;
        }
        let remote_pref = inst
            .extra
            .get("default_save_path")
            .and_then(serde_yaml_ng::Value::as_str)
            .map(clean_mapping_path)
            .unwrap_or_default();
        let local_pref = inst
            .extra
            .get("local_save_path")
            .and_then(serde_yaml_ng::Value::as_str)
            .map(clean_mapping_path)
            .unwrap_or_default();
        if !remote_pref.is_empty() && !local_pref.is_empty() {
            mappings.push(DownloaderPathMapping {
                downloader_id: inst.id.trim().to_owned(),
                remote_prefix: remote_pref,
                local_prefix: local_pref,
                extra: BTreeMap::new(),
            });
        }
    }
    mappings
}

/// Map a downloader's container path to a local filesystem path using longest-prefix matching.
///
/// Matches Go `MapRemoteToLocalPath`:
/// - Normalizes slashes before comparing lengths.
/// - Prefers longer normalized `remote_prefix`, breaking ties in favor of exact `downloader_id`
///   over wildcard (`downloader_id == ""`).
/// - If at least one mapping is configured for `downloader_id` (or wildcard) and none match
///   `remote_path`, returns `""` instead of silently falling back to the raw container path.
pub(crate) fn map_downloader_remote_path(
    downloader_id: &str,
    remote_path: &str,
    mappings: &[DownloaderPathMapping],
) -> String {
    let cleaned = clean_mapping_path(remote_path);
    if cleaned.is_empty() {
        return String::new();
    }
    let dl = downloader_id.trim();
    let mut candidates: Vec<(String, String, bool)> = mappings
        .iter()
        .filter_map(|m| {
            let r_trim = clean_mapping_path(&m.remote_prefix);
            let l_trim = clean_mapping_path(&m.local_prefix);
            if r_trim.is_empty() || l_trim.is_empty() {
                return None;
            }
            let m_dl = m.downloader_id.trim();
            let exact = !dl.is_empty() && m_dl.eq_ignore_ascii_case(dl);
            if !m_dl.is_empty() && !exact {
                return None;
            }
            Some((r_trim, l_trim, exact))
        })
        .collect();
    if candidates.is_empty() {
        return cleaned;
    }
    candidates.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| b.2.cmp(&a.2)));

    for (r_trim, l_trim, _) in &candidates {
        if r_trim == "/" {
            if cleaned == "/" {
                return l_trim.clone();
            }
            if let Some(rest) = cleaned.strip_prefix('/') {
                return if l_trim == "/" {
                    format!("/{rest}")
                } else {
                    format!("{l_trim}/{rest}")
                };
            }
            continue;
        }
        if cleaned == *r_trim {
            return l_trim.clone();
        }
        if let Some(rest) = cleaned.strip_prefix(&format!("{r_trim}/")) {
            return if l_trim == "/" {
                format!("/{rest}")
            } else {
                format!("{l_trim}/{rest}")
            };
        }
    }
    // Explicit mappings exist for this downloader, but none matched `remote_path`:
    // refuse silent fallback to raw container path to avoid colliding with host paths.
    String::new()
}

/// Resolve an active downloader client.
///
/// - When `downloader_id` is non-empty, resolves STRICTLY that downloader (exact ID, then
///   case-insensitive ID or configured plugin instance Name) and returns `None` if it is
///   disabled or missing — NEVER silently rerouting to another downloader.
/// - When `downloader_id` is empty, resolves `default_downloader_id` (if active), then falls
///   back to any active downloader.
pub(crate) fn resolve_downloader(
    state: &AppState,
    downloader_id: &str,
) -> Option<Arc<dyn DownloaderClient>> {
    let lookup_strict = |target: &str| -> Option<Arc<dyn DownloaderClient>> {
        let needle = target.trim();
        if needle.is_empty() {
            return None;
        }
        if let Some(dl) = state.downloaders.get(needle) {
            return Some(dl.value().clone());
        }
        for entry in state.downloaders.iter() {
            if entry.key().eq_ignore_ascii_case(needle) {
                return Some(entry.value().clone());
            }
        }
        let cfg = state.config.read();
        for inst in &cfg.plugins.instances {
            if inst.enabled
                && (inst.id.trim().eq_ignore_ascii_case(needle)
                    || inst.name.trim().eq_ignore_ascii_case(needle))
                && let Some(dl) = state.downloaders.get(inst.id.trim())
            {
                return Some(dl.value().clone());
            }
        }
        None
    };

    let id = downloader_id.trim();
    if !id.is_empty() {
        return lookup_strict(id);
    }
    let def_id = state.config.read().subscription.default_downloader_id.clone();
    if let Some(dl) = lookup_strict(&def_id) {
        return Some(dl);
    }
    state.downloaders.iter().next().map(|e| e.value().clone())
}

fn is_hex_hash_str(raw: &str) -> bool {
    let s = raw.trim();
    matches!(s.len(), 32 | 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_ed2k_hash(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("ed2k://") {
        return String::new();
    }
    let parts: Vec<&str> = trimmed.split('|').collect();
    if parts.len() >= 5 && is_hex_hash_str(parts[4]) {
        return parts[4].trim().to_ascii_lowercase();
    }
    String::new()
}

fn extract_magnet_btih(raw_url: &str) -> String {
    let lower = raw_url.trim().to_ascii_lowercase();
    let Some(pos) = lower.find("xt=urn:btih:") else {
        return String::new();
    };
    let rest = &lower[pos + "xt=urn:btih:".len()..];
    rest.split(['&', '#', ' ', '\t', '\r', '\n'])
        .next()
        .unwrap_or("")
        .trim()
        .to_owned()
}

fn normalize_offline_task_hash(raw: &str) -> String {
    let trimmed = raw.trim();
    if is_hex_hash_str(trimmed) {
        return trimmed.to_ascii_lowercase();
    }
    let magnet = extract_magnet_btih(trimmed);
    if !magnet.is_empty() {
        return magnet;
    }
    extract_ed2k_hash(trimmed)
}

/// Go-parity offline task matcher (`internal/server/subscription_runtime.go:offlineTaskMatches`).
pub(crate) fn offline_task_matches(
    task_id: &str,
    raw_url: &str,
    task_info_hash: &str,
    task_url: &str,
) -> bool {
    let mut target_hash = normalize_offline_task_hash(task_id);
    if target_hash.is_empty() {
        target_hash = normalize_offline_task_hash(raw_url);
    }
    if !target_hash.is_empty() {
        let mut got_hash = normalize_offline_task_hash(task_info_hash);
        if got_hash.is_empty() {
            got_hash = normalize_offline_task_hash(task_url);
        }
        if !got_hash.is_empty() {
            return got_hash == target_hash;
        }
    }
    let tid = task_id.trim();
    if !tid.is_empty()
        && ((!task_info_hash.trim().is_empty()
            && task_info_hash.trim().eq_ignore_ascii_case(tid))
            || (!task_url.trim().is_empty() && task_url.trim().eq_ignore_ascii_case(tid)))
    {
        return true;
    }
    let needle = raw_url.trim();
    !needle.is_empty() && task_url.trim().eq_ignore_ascii_case(needle)
}

/// Real `OfflinePoller` bridging `Pool115` / `Store`.
struct ServerOfflinePoller {
    state: AppState,
}

impl OfflinePoller for ServerOfflinePoller {
    fn check_cloud_offline<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        storage_id: &'life1 str,
        task_id: &'life2 str,
        remote_path: &'life3 str,
    ) -> BoxFuture<'async_trait, Result<OfflineTaskStatus>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let storage_id = storage_id.trim().to_owned();
        let task_id = task_id.trim().to_owned();
        let raw_url_hint = remote_path.trim().to_owned();

        Box::pin(async move {
            let driver115 = state.resolve_115_driver_strict(&storage_id);

            if let Some(drv) = driver115 {
                // Poll up to 5 pages of 115 offline tasks (matching Go `check115CloudOfflineWithCache`).
                for page in 1..=5u64 {
                    let list = drv.offline_list(page).await?;
                    if let Some(found) = list
                        .tasks
                        .iter()
                        .find(|t| offline_task_matches(&task_id, &raw_url_hint, &t.info_hash, &t.url))
                    {
                        let st = if found.status == 2 || found.percent_done >= 100.0 {
                            OfflineTaskState::Completed
                        } else if found.status < 0 {
                            OfflineTaskState::Failed
                        } else {
                            OfflineTaskState::Running
                        };
                        return Ok(OfflineTaskStatus {
                            state: st,
                            item_name: found.name.clone(),
                            message: if found.status < 0 {
                                format!("115 offline task failed (status={})", found.status)
                            } else {
                                String::new()
                            },
                        });
                    }
                    if page as i64 >= list.page_count.max(1) || list.tasks.len() < 20 {
                        break;
                    }
                }
            }

            // P1-25: NEVER fall back to listing `/HexGate收件箱` (`remote_path`) and falsely
            // declaring completion just because unrelated old files exist in the inbox!
            // Return `Running` (matching Go `{State: "pending"}`) so missing tasks age out cleanly
            // through the orchestrator's timeout window instead of corrupting unrelated media.
            Ok(OfflineTaskStatus {
                state: OfflineTaskState::Running,
                item_name: String::new(),
                message: String::new(),
            })
        })
    }

    fn prepare_offline_snapshot<'life0, 'life1, 'life2, 'life3, 'life4, 'async_trait>(
        &'life0 self,
        storage_id: &'life1 str,
        task_id: &'life2 str,
        item_name: &'life3 str,
        _locked_ctx: &'life4 LockedMediaContext,
    ) -> BoxFuture<'async_trait, Result<i64>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let storage_id = storage_id.trim().to_owned();
        let task_id = task_id.to_owned();
        let item_name = item_name.trim().to_owned();

        Box::pin(async move {
            // P1-24: Never persist an empty-scope snapshot for offline downloads; returning `0`
            // causes the post-poll finalizer to transition the job to `needs_review(SNAPSHOT_MISSING)`.
            if item_name.is_empty() {
                return Ok(0);
            }
            let cfg = state.config_snapshot();
            let sp = cfg.organizer.share_transfer.save_path.trim();
            let save_path = if sp.is_empty() {
                DEFAULT_TRANSFER_INBOX_DIR.to_owned()
            } else {
                normalize_cloud_path(sp)
            };
            let org_idx = resolve_cloud_organizer_task_index(&cfg, None, &save_path, &storage_id)
                .ok_or_else(|| {
                    HexError::Config("未找到可用的云端整理任务，无法创建离线快照".into())
                })?;
            let top_level_json =
                serde_json::to_string(&[item_name]).unwrap_or_else(|_| "[]".to_owned());
            let snap = ShareTransferSnapshotRow {
                share_code: format!("offline:{task_id}"),
                save_path,
                task_index: org_idx as i64,
                top_level_json,
                files_json: "[]".into(),
                status: "pending".into(),
                ..Default::default()
            };
            state.store.create_share_transfer_snapshot(&snap).await
        })
    }
}

/// Bind `share_transfer_snapshots.pipeline_job_id` for every newly created media pipeline job
/// that references a non-zero snapshot (P0-4).
pub(crate) async fn bind_snapshots_for_pipeline_jobs(state: &AppState, job_ids: &[i64]) {
    for &job_id in job_ids {
        if job_id <= 0 {
            continue;
        }
        if let Ok(Some(job)) = state.store.get_media_pipeline_job(job_id).await
            && job.snapshot_id > 0
        {
            let _ = state
                .store
                .bind_share_transfer_snapshot_pipeline(job.snapshot_id, job_id)
                .await;
        }
    }
}

/// Bind valid snapshots and immediately quarantine offline pipeline jobs that lack a non-empty
/// snapshot into `needs_review` with `MEDIA_ERROR_SNAPSHOT_MISSING` (P0-4 + P1-24).
async fn finalize_offline_pipeline_jobs(state: &AppState, job_ids: &[i64]) {
    for &job_id in job_ids {
        if job_id <= 0 {
            continue;
        }
        let Ok(Some(job)) = state.store.get_media_pipeline_job(job_id).await else {
            continue;
        };
        let has_valid_snapshot = if job.snapshot_id > 0 {
            match state
                .store
                .get_share_transfer_snapshot(job.snapshot_id)
                .await
            {
                Ok(Some(snap)) => {
                    let top_entries: Vec<String> =
                        serde_json::from_str(snap.top_level_json.trim()).unwrap_or_default();
                    let has_top = top_entries.iter().any(|s| !s.trim().is_empty());
                    if has_top {
                        let _ = state
                            .store
                            .bind_share_transfer_snapshot_pipeline(job.snapshot_id, job_id)
                            .await;
                    }
                    has_top
                }
                _ => false,
            }
        } else {
            false
        };

        if !has_valid_snapshot {
            let now = Utc::now().to_rfc3339();
            let _ = sqlx::query(
                "UPDATE media_pipeline_jobs SET stage = 'organize', status = 'needs_review', error_code = ?, error_message = ?, updated_at = ? WHERE id = ?",
            )
            .bind(MEDIA_ERROR_SNAPSHOT_MISSING)
            .bind("离线完成但未能记录资源快照，已阻止自动整理")
            .bind(&now)
            .bind(job_id)
            .execute(state.store.pool())
            .await;
        }
    }
}

/// Dynamically resolve an eligible cloud (non-local) organizer task index instead of hardcoding `0`
/// (P1-22). Returns `None` when no cloud organizer task is configured.
fn resolve_cloud_organizer_task_index(
    cfg: &HexgateConfig,
    preferred_idx: Option<i64>,
    save_path: &str,
    storage_id: &str,
) -> Option<usize> {
    let is_cloud = |t: &OrganizerTaskConfig| {
        t.enabled && !t.task_type.trim().eq_ignore_ascii_case("local")
    };
    if let Some(idx) = preferred_idx.and_then(|i| usize::try_from(i).ok())
        && let Some(t) = cfg.organizer.tasks.get(idx)
        && is_cloud(t)
    {
        return Some(idx);
    }
    let norm_save = normalize_cloud_path(save_path);
    let sid = storage_id.trim();
    let driver_matches = |t: &OrganizerTaskConfig| {
        sid.is_empty()
            || t.driver_name.trim().is_empty()
            || t.driver_name.trim().eq_ignore_ascii_case(sid)
    };
    if !norm_save.is_empty()
        && norm_save != "/"
        && let Some((idx, _)) = cfg.organizer.tasks.iter().enumerate().find(|(_, t)| {
            is_cloud(t)
                && driver_matches(t)
                && !t.source_path.trim().is_empty()
                && path_under_cloud_root(&norm_save, &t.source_path)
        })
    {
        return Some(idx);
    }
    if let Some((idx, _)) = cfg
        .organizer
        .tasks
        .iter()
        .enumerate()
        .find(|(_, t)| is_cloud(t) && driver_matches(t))
    {
        return Some(idx);
    }
    cfg.organizer
        .tasks
        .iter()
        .enumerate()
        .find(|(_, t)| is_cloud(t))
        .map(|(idx, _)| idx)
}

/// Ensure every segment of a cloud directory path exists on `driver` and return its directory ID.
async fn ensure_cloud_dir_chain(driver: &dyn StorageDriver, target_path: &str) -> Result<String> {
    let clean = target_path.trim().trim_matches('/');
    if clean.is_empty() {
        return Ok(driver.get_dir_by_path("/").await?.id);
    }
    let full = format!("/{clean}");
    if let Ok(existing) = driver.get_dir_by_path(&full).await {
        return Ok(existing.id);
    }
    let mut cur_path = String::new();
    let mut cur_id = driver.get_dir_by_path("/").await?.id;
    for seg in clean.split('/').filter(|s| !s.is_empty()) {
        cur_path.push('/');
        cur_path.push_str(seg);
        match driver.get_dir_by_path(&cur_path).await {
            Ok(d) => cur_id = d.id,
            Err(_) => {
                cur_id = driver.mkdir(&cur_id, seg).await?;
            }
        }
    }
    Ok(cur_id)
}

/// Persisted file metadata written into `ShareTransferSnapshotRow::files_json` for PT Scheme B
/// direct-to-library uploads (`share_code = "pt_direct:<attempt_id>"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PtDirectUploadedRecord {
    source_path: String,
    remote_dir: String,
    remote_file_name: String,
    remote_target_path: String,
    #[serde(default)]
    remote_file_id: String,
    #[serde(default)]
    pick_code: String,
    #[serde(default)]
    sha1: String,
    file_size: i64,
    media_type: String,
    tmdb_id: i64,
    tmdb_title: String,
    tmdb_year: i64,
    season: i64,
    episode: i64,
    quality: String,
    source: String,
    video_codec: String,
}

fn resolve_cloud_organizer_task_for_pt_upload<'a>(
    cfg: &'a HexgateConfig,
    sub_task_idx: Option<i64>,
    inbox_dir: &str,
    storage_id: &str,
) -> Option<(usize, &'a OrganizerTaskConfig)> {
    let is_eligible = |t: &OrganizerTaskConfig| {
        t.enabled && !t.dry_run && !t.task_type.trim().eq_ignore_ascii_case("local")
    };
    if let Some(idx) = sub_task_idx.and_then(|i| usize::try_from(i).ok())
        && let Some(t) = cfg.organizer.tasks.get(idx)
        && is_eligible(t)
    {
        return Some((idx, t));
    }
    let norm_inbox = normalize_cloud_path(inbox_dir);
    let sid = storage_id.trim();
    let driver_matches = |t: &OrganizerTaskConfig| {
        sid.is_empty()
            || t.driver_name.trim().is_empty()
            || t.driver_name.trim().eq_ignore_ascii_case(sid)
    };
    if !norm_inbox.is_empty()
        && norm_inbox != "/"
        && let Some((idx, t)) = cfg.organizer.tasks.iter().enumerate().find(|(_, t)| {
            is_eligible(t)
                && driver_matches(t)
                && !t.source_path.trim().is_empty()
                && path_under_cloud_root(&norm_inbox, &t.source_path)
        })
    {
        return Some((idx, t));
    }
    cfg.organizer.tasks.iter().enumerate().find(|(_, t)| {
        is_eligible(t)
            && driver_matches(t)
            && (!t.movie_dest_path.trim().is_empty() || !t.tv_dest_path.trim().is_empty())
    })
}

async fn try_plan_pt_scheme_b(
    state: &AppState,
    cfg: &HexgateConfig,
    req: &PtStageUploadRequest,
    inbox_dir: &str,
    local_sources: &[PathBuf],
) -> Option<(usize, OrganizerTaskConfig, hexgate_organizer::DirectTargetPlan)> {
    if !cfg.organizer.share_transfer.auto_organize || local_sources.is_empty() {
        return None;
    }
    // Wave 27 D3-P1-1: Wash replacement (`overwrite_existing == true`) MUST fall back to Scheme A
    // so the cloud organizer performs safe overwrite replacement instead of Scheme B `ConflictMode::Skip`
    // silently skipping a same-named target file or destructively deleting before upload.
    if req.overwrite_existing {
        debug!(
            attempt_id = req.attempt_id,
            tmdb_id = req.locked_context.tmdb_id,
            "PT Scheme B skipped for overwrite_existing wash replacement; falling back to Scheme A"
        );
        return None;
    }
    let media_type = normalized_media_type(&req.locked_context.media_type);
    if !req.locked_context.is_locked()
        || req.locked_context.tmdb_id <= 0
        || (media_type != "movie" && media_type != "tv")
    {
        return None;
    }

    let (sub_task_idx, pre_resolved_match) = if req.locked_context.subscription_id > 0 {
        let task_idx = state
            .store
            .get_subscription(req.locked_context.subscription_id)
            .await
            .ok()
            .flatten()
            .and_then(|s| s.organizer_task_index);
        let cached_match = state
            .subscription
            .load_subscription_identity_meta(req.locked_context.subscription_id)
            .await
            .ok()
            .filter(|m| {
                m.tmdb_id > 0
                    && (!m.origin_countries.is_empty()
                        || !m.genre_ids.is_empty()
                        || !m.original_language.trim().is_empty())
            })
            .map(|m| hexgate_organizer::TmdbMatch {
                tmdb_id: req.locked_context.tmdb_id,
                title: if !req.locked_context.canonical_title.trim().is_empty() {
                    req.locked_context.canonical_title.clone()
                } else {
                    m.title
                },
                original_title: if !req.locked_context.original_title.trim().is_empty() {
                    req.locked_context.original_title.clone()
                } else {
                    m.original_title
                },
                year: req
                    .locked_context
                    .year
                    .or_else(|| (m.year > 0).then_some(m.year)),
                media_type: media_type.to_owned(),
                confidence: hexgate_organizer::CONFIDENCE_LOCKED.to_owned(),
                genre_ids: m.genre_ids,
                original_language: m.original_language,
                origin_country: m.origin_countries,
                imdb_id: m.imdb_id,
                ..Default::default()
            });
        (task_idx, cached_match)
    } else {
        (None, None)
    };

    let (org_idx, org_task) =
        resolve_cloud_organizer_task_for_pt_upload(cfg, sub_task_idx, inbox_dir, &req.storage_id)?;
    let org_task = org_task.clone();

    let proxy_url = (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone());
    let input = DirectTargetInput {
        task: org_task.clone(),
        movie_policy: cfg.movie.clone(),
        tv_policy: cfg.tv.clone(),
        tmdb_api_key: cfg.organizer.tmdb_api_key.clone(),
        language: cfg.organizer.tmdb_language.clone(),
        region: cfg.organizer.region.clone(),
        proxy_url,
        media_type: media_type.to_owned(),
        tmdb_id: req.locked_context.tmdb_id,
        title: req.locked_context.canonical_title.clone(),
        year: req.locked_context.year,
        season_hint: req.locked_context.season_number,
        files: local_sources
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        pre_resolved_match,
    };

    let shared_tmdb = state.shared_tmdb_client();
    match plan_direct_targets(&input, shared_tmdb.as_deref()).await {
        Ok(plan) if plan.files.iter().any(|f| !f.skip) => Some((org_idx, org_task, plan)),
        Ok(_) => None,
        Err(e) => {
            info!(
                attempt_id = req.attempt_id,
                tmdb_id = req.locked_context.tmdb_id,
                error = %e,
                "PT Scheme B direct target planning unavailable; falling back to inbox upload + cloud organize"
            );
            state.emit_system_log(
                "info",
                "subscription",
                format!(
                    "PT 硬链直传规划未能命中，已自动回退至收件箱云端整理流程（TMDB #{}）：{}",
                    req.locked_context.tmdb_id, e
                ),
                None,
            );
            None
        }
    }
}

/// Real `PtDeliveryBackend` bridging `state.downloaders`, `state.upload`, `state.drivers`, and `state.store`.
/// Shared by both the background scheduler and manual `POST /api/subscriptions/poll-pt` (P1-20).
pub(crate) struct ServerPtDeliveryBackend {
    pub(crate) state: AppState,
}

impl PtDeliveryBackend for ServerPtDeliveryBackend {
    fn get_torrent<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        downloader_id: &'life1 str,
        info_hash: &'life2 str,
        include_files: bool,
    ) -> BoxFuture<'async_trait, Result<Option<PtTorrentStatus>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let downloader_id = downloader_id.to_owned();
        let info_hash = info_hash.to_owned();

        Box::pin(async move {
            let Some(dl) = resolve_downloader(&state, &downloader_id) else {
                return Ok(None);
            };
            let Some(task) = dl
                .get_task_detail(&info_hash, include_files, false, false)
                .await?
            else {
                return Ok(None);
            };
            let hash = if !task.info_hash.trim().is_empty() {
                task.info_hash.clone()
            } else {
                task.hash.clone()
            };
            let root_name = if !task.root_name.trim().is_empty() {
                task.root_name.clone()
            } else {
                task.name.clone()
            };
            let downloaded_bytes = if task.downloaded_bytes > 0 {
                task.downloaded_bytes
            } else {
                task.downloaded
            };
            let download_speed = if task.download_speed > 0 {
                task.download_speed
            } else {
                task.dlspeed
            };
            let files: Vec<PtTorrentFile> = task
                .files
                .into_iter()
                .map(|f| PtTorrentFile {
                    index: f.index as i64,
                    name: f.name,
                    size: f.size,
                    selected: f.selected,
                    progress: f.progress,
                })
                .collect();
            Ok(Some(PtTorrentStatus {
                info_hash: hash,
                state: task.state,
                progress: task.progress,
                downloaded_bytes,
                download_speed,
                seeding_time_sec: task.seeding_time_sec,
                ratio: task.ratio,
                save_path: task.save_path,
                root_name,
                files,
            }))
        })
    }

    fn add_trial_torrent<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        downloader_id: &'life1 str,
        candidate: &'life2 ResourceCandidateRow,
        selected_files: &'life3 [i64],
        total_files: usize,
    ) -> BoxFuture<'async_trait, Result<TrialTorrentSubmitResult>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let downloader_id = downloader_id.to_owned();
        let source_instance_id = candidate.source_instance_id.trim().to_owned();
        let external_id = candidate.external_id.trim().to_owned();
        let download_url = candidate.download_url.trim().to_owned();
        let fallback_hash = candidate.info_hash.trim().to_owned();
        let candidate_title = candidate.title.trim().to_owned();
        let selected: Vec<usize> = selected_files
            .iter()
            .filter_map(|&i| usize::try_from(i).ok())
            .collect();
        let paused_for_selection =
            !selected.is_empty() && (total_files == 0 || selected.len() < total_files);

        Box::pin(async move {
            fn find_trial_hash_in_tasks(
                tasks: &[hexgate_sources::DownloaderTask],
                expected_name: &str,
                candidate_title: &str,
                submitted_at: i64,
                pre_existing_hashes: &HashSet<String>,
                already_exists: bool,
            ) -> Option<String> {
                let norm_expected = expected_name.trim().to_ascii_lowercase();
                let norm_title = candidate_title.trim().to_ascii_lowercase();
                let mut best: Option<(u8, i64, String)> = None;
                for task in tasks {
                    let eff_hash = if !task.info_hash.trim().is_empty() {
                        task.info_hash.trim()
                    } else {
                        task.hash.trim()
                    };
                    if eff_hash.is_empty() {
                        continue;
                    }
                    let eff_hash_lc = eff_hash.to_ascii_lowercase();
                    let is_pre_existing = pre_existing_hashes.contains(&eff_hash_lc);
                    // D3-P1-2: When our submit created a new torrent (`!already_exists`), strictly
                    // exclude every hash that was already present in the downloader beforehand so
                    // we can never hijack an unrelated trial/subscription torrent.
                    if !already_exists && is_pre_existing {
                        continue;
                    }
                    if task.added_at > 0 && task.added_at < submitted_at - 60 {
                        continue;
                    }
                    let has_trial_tag = task
                        .tags
                        .iter()
                        .any(|t| t.trim().eq_ignore_ascii_case("trial"));
                    let has_hexgate_tag = task
                        .tags
                        .iter()
                        .any(|t| t.trim().eq_ignore_ascii_case("hexgate"))
                        || task.category.trim().eq_ignore_ascii_case("hexgate");
                    let task_name_lc = task.name.trim().to_ascii_lowercase();
                    let name_matches = (!norm_expected.is_empty()
                        && !task_name_lc.is_empty()
                        && (task_name_lc == norm_expected
                            || task_name_lc.contains(&norm_expected)
                            || norm_expected.contains(&task_name_lc)))
                        || (!norm_title.is_empty()
                            && !task_name_lc.is_empty()
                            && (task_name_lc == norm_title
                                || task_name_lc.contains(&norm_title)
                                || norm_title.contains(&task_name_lc)));
                    let recent = task.added_at >= submitted_at - 10;

                    if already_exists {
                        // Existing torrent must match by name; never guess solely by tags.
                        if !name_matches {
                            continue;
                        }
                    } else if !(name_matches || (has_trial_tag && recent)) {
                        continue;
                    }
                    let mut score = 0u8;
                    if name_matches {
                        score += 6;
                    }
                    if !is_pre_existing {
                        score += 3;
                    }
                    if has_trial_tag {
                        score += 2;
                    }
                    if has_hexgate_tag {
                        score += 1;
                    }
                    if recent {
                        score += 1;
                    }
                    let replace = match &best {
                        None => true,
                        Some((best_score, best_added, _)) => {
                            score > *best_score
                                || (score == *best_score && task.added_at > *best_added)
                        }
                    };
                    if replace {
                        best = Some((score, task.added_at, eff_hash.to_owned()));
                    }
                }
                best.map(|(_, _, h)| h)
            }

            fn selection_matches_target(
                files: &[hexgate_sources::DownloaderFile],
                selected_set: &HashSet<usize>,
            ) -> bool {
                if files.is_empty() || selected_set.is_empty() {
                    return false;
                }
                let mut matched_selected = 0usize;
                for f in files {
                    let want = selected_set.contains(&f.index);
                    if f.selected != want {
                        return false;
                    }
                    if want {
                        matched_selected += 1;
                    }
                }
                matched_selected > 0
            }

            let dl = resolve_downloader(&state, &downloader_id).ok_or_else(|| {
                HexError::NotFound(format!("downloader not found: {downloader_id}"))
            })?;
            let save_dir = state.config.read().subscription.default_save_dir.clone();
            let opts = AddTorrentOptions {
                save_path: (!save_dir.trim().is_empty()).then_some(save_dir),
                category: Some("hexgate".into()),
                tags: vec!["Hexgate".into(), "subscription".into(), "trial".into()],
                paused: paused_for_selection,
                ..Default::default()
            };
            let pre_existing_hashes: HashSet<String> = dl
                .list_tasks()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|t| {
                    let h = if !t.info_hash.trim().is_empty() {
                        t.info_hash.trim()
                    } else {
                        t.hash.trim()
                    };
                    (!h.is_empty()).then(|| h.to_ascii_lowercase())
                })
                .collect();
            let submitted_at = Utc::now().timestamp();

            let (sub_res, payload_hash) = if download_url
                .to_ascii_lowercase()
                .starts_with("magnet:?")
            {
                let mag_hash =
                    hexgate_sources::extract_magnet_info_hash(&download_url).unwrap_or_default();
                let res = dl.add_url_with_options(&download_url, &opts).await?;
                (res, mag_hash)
            } else if download_url.is_empty() && !fallback_hash.is_empty() {
                let synthetic_magnet = format!("magnet:?xt=urn:btih:{fallback_hash}");
                let mag_hash = hexgate_sources::extract_magnet_info_hash(&synthetic_magnet)
                    .unwrap_or_else(|| fallback_hash.clone());
                let res = dl.add_url_with_options(&synthetic_magnet, &opts).await?;
                (res, mag_hash)
            } else {
                match crate::routes::organizer_sub::fetch_torrent_payload_bytes(
                    &state,
                    &source_instance_id,
                    &external_id,
                    &download_url,
                )
                .await?
                {
                    crate::routes::organizer_sub::FetchedTorrentPayload::Torrent {
                        bytes,
                        meta,
                    } => {
                        let res = dl.add_torrent_bytes(&bytes, &opts).await?;
                        (res, meta.info_hash)
                    }
                    crate::routes::organizer_sub::FetchedTorrentPayload::Magnet {
                        url: mag,
                        info_hash,
                    } => {
                        let mag_hash = if !info_hash.trim().is_empty() {
                            info_hash
                        } else {
                            hexgate_sources::extract_magnet_info_hash(&mag).unwrap_or_default()
                        };
                        let res = dl.add_url_with_options(&mag, &opts).await?;
                        (res, mag_hash)
                    }
                }
            };

            let already_exists = sub_res.already_exists;
            let mut hash = if !sub_res.info_hash.trim().is_empty() {
                sub_res.info_hash.trim().to_owned()
            } else if !payload_hash.trim().is_empty() {
                payload_hash.trim().to_owned()
            } else {
                fallback_hash
            };

            if hash.trim().is_empty() {
                for attempt in 0..4usize {
                    if let Ok(tasks) = dl.list_tasks().await
                        && let Some(found) = find_trial_hash_in_tasks(
                            &tasks,
                            &sub_res.name,
                            &candidate_title,
                            submitted_at,
                            &pre_existing_hashes,
                            already_exists,
                        )
                    {
                        hash = found;
                        break;
                    }
                    if attempt < 3 {
                        tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
                    }
                }
            }

            let needs_file_selection =
                paused_for_selection || (already_exists && !selected.is_empty());

            if hash.trim().is_empty() && needs_file_selection {
                warn!(
                    downloader = %downloader_id,
                    title = %candidate_title,
                    already_exists,
                    "trial torrent requires file selection but info_hash could not be resolved"
                );
                return Err(HexError::Other(format!(
                    "trial torrent submitted on {downloader_id} requires file selection but info_hash could not be resolved"
                )));
            }

            if needs_file_selection {
                // Short-poll task detail until the torrent file list is populated (or unsupported in mocks).
                let mut detail_files: Option<Vec<hexgate_sources::DownloaderFile>> = None;
                for attempt in 0..4usize {
                    match dl.get_task_detail(&hash, true, false, false).await {
                        Ok(Some(detail)) if !detail.files.is_empty() => {
                            detail_files = Some(detail.files);
                            break;
                        }
                        Err(HexError::Unsupported(_)) => break,
                        Ok(_) | Err(_) => {
                            if attempt < 3 {
                                tokio::time::sleep(Duration::from_millis(
                                    25 * (attempt as u64 + 1),
                                ))
                                .await;
                            }
                        }
                    }
                }

                // D3-P1-1 / Wave 27 D3-P1-2: For pre-existing torrents (`already_exists == true`),
                // NEVER destructively deselect existing files, NEVER resume, and NEVER delete.
                // Compute an additive union of currently selected files and wanted indices (even
                // when `selected.len() == total_files`), skipping when already covered or when
                // the existing file list cannot be inspected.
                let target_selection: Option<Vec<usize>> = if already_exists {
                    if let Some(files) = detail_files.as_deref() {
                        let currently_selected: BTreeSet<usize> = files
                            .iter()
                            .filter(|f| f.selected)
                            .map(|f| f.index)
                            .collect();
                        if selected.iter().all(|idx| currently_selected.contains(idx)) {
                            None
                        } else {
                            let mut union_set = currently_selected;
                            union_set.extend(selected.iter().copied());
                            Some(union_set.into_iter().collect())
                        }
                    } else {
                        warn!(
                            downloader = %downloader_id,
                            info_hash = %hash,
                            "pre-existing trial torrent file list unavailable; skipping destructive file selection"
                        );
                        None
                    }
                } else {
                    Some(selected.clone())
                };

                if let Some(target_selection) = target_selection {
                    let selected_set: HashSet<usize> = target_selection.iter().copied().collect();
                    let mut selection_applied = false;
                    let mut last_sel_err: Option<String> = None;
                    for attempt in 0..5usize {
                        match dl.set_file_selection(&hash, &target_selection).await {
                            Ok(true) => {
                                selection_applied = true;
                                break;
                            }
                            Ok(false) => {
                                if let Ok(Some(detail)) =
                                    dl.get_task_detail(&hash, true, false, false).await
                                    && selection_matches_target(&detail.files, &selected_set)
                                {
                                    selection_applied = true;
                                    break;
                                }
                                last_sel_err = Some("set_file_selection returned false".into());
                                if attempt < 4 {
                                    tokio::time::sleep(Duration::from_millis(
                                        50 * (attempt as u64 + 1),
                                    ))
                                    .await;
                                }
                            }
                            Err(e) => {
                                debug!(
                                    downloader = %downloader_id,
                                    info_hash = %hash,
                                    attempt = attempt + 1,
                                    error = %e,
                                    "trial torrent set_file_selection transient failure; retrying"
                                );
                                last_sel_err = Some(e.to_string());
                                if attempt < 4 {
                                    tokio::time::sleep(Duration::from_millis(
                                        50 * (attempt as u64 + 1),
                                    ))
                                    .await;
                                }
                            }
                        }
                    }

                    if selection_applied {
                        if !already_exists && paused_for_selection {
                            dl.resume(std::slice::from_ref(&hash)).await?;
                        }
                    } else {
                        let reason = last_sel_err.unwrap_or_else(|| {
                            "set_file_selection did not confirm selected files".into()
                        });
                        warn!(
                            downloader = %downloader_id,
                            info_hash = %hash,
                            already_exists,
                            selected_count = target_selection.len(),
                            error = %reason,
                            "trial torrent file selection failed; refusing to resume torrent"
                        );
                        if !already_exists
                            && paused_for_selection
                            && let Err(del_err) = dl.delete(std::slice::from_ref(&hash), true).await
                        {
                            warn!(
                                downloader = %downloader_id,
                                info_hash = %hash,
                                error = %del_err,
                                "failed to clean up owned paused trial torrent after selection failure"
                            );
                        }
                        return Err(HexError::Other(format!(
                            "trial torrent file selection failed for {hash} on {downloader_id}: {reason}"
                        )));
                    }
                }
            }

            Ok(TrialTorrentSubmitResult {
                info_hash: hash,
                already_exists,
            })
        })
    }

    fn inspect_trial_torrent_files<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        downloader_id: &'life1 str,
        candidate: &'life2 ResourceCandidateRow,
    ) -> BoxFuture<'async_trait, Result<Vec<PtTorrentFile>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let downloader_id = downloader_id.to_owned();
        let info_hash = candidate.info_hash.trim().to_owned();
        let source_instance_id = candidate.source_instance_id.trim().to_owned();
        let external_id = candidate.external_id.trim().to_owned();
        let download_url = candidate.download_url.trim().to_owned();

        Box::pin(async move {
            if !info_hash.is_empty()
                && let Some(dl) = resolve_downloader(&state, &downloader_id)
                && let Ok(Some(task)) = dl.get_task_detail(&info_hash, true, false, false).await
                && !task.files.is_empty()
            {
                return Ok(task
                    .files
                    .into_iter()
                    .map(|f| PtTorrentFile {
                        index: f.index as i64,
                        name: f.name,
                        size: f.size,
                        selected: f.selected,
                        progress: f.progress,
                    })
                    .collect());
            }

            if !download_url.is_empty()
                && let Ok(crate::routes::organizer_sub::FetchedTorrentPayload::Torrent {
                    meta, ..
                }) = crate::routes::organizer_sub::fetch_torrent_payload_bytes(
                    &state,
                    &source_instance_id,
                    &external_id,
                    &download_url,
                )
                .await
                && !meta.files.is_empty()
            {
                return Ok(meta
                    .files
                    .into_iter()
                    .map(|f| PtTorrentFile {
                        index: f.index as i64,
                        name: f.path,
                        size: f.size,
                        selected: true,
                        progress: 0.0,
                    })
                    .collect());
            }

            Ok(Vec::new())
        })
    }

    fn apply_trial_file_selection<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        downloader_id: &'life1 str,
        info_hash: &'life2 str,
        selected_files: &'life3 [i64],
    ) -> BoxFuture<'async_trait, Result<()>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let downloader_id = downloader_id.to_owned();
        let info_hash = info_hash.trim().to_owned();
        let selected: Vec<usize> = selected_files
            .iter()
            .filter_map(|&i| usize::try_from(i).ok())
            .collect();

        Box::pin(async move {
            if info_hash.is_empty() || selected.is_empty() {
                return Ok(());
            }
            let dl = resolve_downloader(&state, &downloader_id).ok_or_else(|| {
                HexError::NotFound(format!("downloader not found: {downloader_id}"))
            })?;
            let selected_set: HashSet<usize> = selected.iter().copied().collect();
            let mut last_err: Option<String> = None;
            for attempt in 0..5usize {
                match dl.set_file_selection(&info_hash, &selected).await {
                    Ok(true) => return Ok(()),
                    Ok(false) => {
                        if let Ok(Some(detail)) =
                            dl.get_task_detail(&info_hash, true, false, false).await
                            && !detail.files.is_empty()
                            && detail
                                .files
                                .iter()
                                .all(|f| f.selected == selected_set.contains(&f.index))
                        {
                            return Ok(());
                        }
                        last_err = Some("set_file_selection returned false".into());
                    }
                    Err(e) => {
                        last_err = Some(e.to_string());
                    }
                }
                if attempt < 4 {
                    tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
                }
            }
            Err(HexError::Other(format!(
                "trial torrent file selection failed for {info_hash} on {downloader_id}: {}",
                last_err.unwrap_or_else(|| "selection unconfirmed".into())
            )))
        })
    }

    fn delete_tasks<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        downloader_id: &'life1 str,
        hashes: &'life2 [String],
        delete_files: bool,
    ) -> BoxFuture<'async_trait, Result<()>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let downloader_id = downloader_id.to_owned();
        let hashes = hashes.to_vec();

        Box::pin(async move {
            let dl = resolve_downloader(&state, &downloader_id).ok_or_else(|| {
                HexError::NotFound(format!("downloader not found: {downloader_id}"))
            })?;
            dl.delete(&hashes, delete_files).await
        })
    }

    fn check_local_landing_dir<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        downloader_id: &'life1 str,
        save_path: &'life2 str,
    ) -> BoxFuture<'async_trait, Result<LandingCheckResult>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let downloader_id = downloader_id.to_owned();
        let save_path = save_path.to_owned();

        Box::pin(async move {
            let cfg = state.config_snapshot();
            let mappings = effective_downloader_path_mappings(&cfg);
            let mapped = map_downloader_remote_path(&downloader_id, &save_path, &mappings);
            let p = Path::new(&mapped);
            if mapped.is_empty() || !p.is_dir() {
                return Ok(LandingCheckResult {
                    readable: false,
                    local_dir: mapped,
                    reason: format!("下载目录不存在或未挂载映射: {save_path}"),
                });
            }
            match std::fs::read_dir(p) {
                Ok(_) => Ok(LandingCheckResult {
                    readable: true,
                    local_dir: mapped,
                    reason: String::new(),
                }),
                Err(e) => Ok(LandingCheckResult {
                    readable: false,
                    local_dir: mapped,
                    reason: format!("下载目录不可读: {e}"),
                }),
            }
        })
    }

    fn stage_and_upload<'life0, 'life1, 'async_trait>(
        &'life0 self,
        req: &'life1 PtStageUploadRequest,
    ) -> BoxFuture<'async_trait, Result<PtStageUploadOutcome>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let req = req.clone();

        Box::pin(async move {
            let cfg = state.config_snapshot();
            let mappings = effective_downloader_path_mappings(&cfg);
            let sp = cfg.organizer.share_transfer.save_path.trim();
            let inbox_dir = if sp.is_empty() {
                DEFAULT_TRANSFER_INBOX_DIR.to_owned()
            } else {
                normalize_cloud_path(sp)
            };

            let local_save_root = PathBuf::from(map_downloader_remote_path(
                &req.downloader_id,
                &req.save_path,
                &mappings,
            ));
            if !local_save_root.is_dir() {
                return Err(HexError::NotFound(format!(
                    "local landing dir not found: {}",
                    local_save_root.display()
                )));
            }

            let stage_base = if !req.stage_dir.trim().is_empty() {
                PathBuf::from(req.stage_dir.trim())
            } else {
                local_save_root.join(".hexgate-staging")
            };

            let any_file_reports_progress = req.files.iter().any(|f| f.progress > 0.0);
            let selected_set: HashSet<i64> = req.selected_file_indexes.iter().copied().collect();
            let target_files: Vec<&PtTorrentFile> = if selected_set.is_empty() {
                req.files.iter().filter(|f| f.selected).collect()
            } else {
                req.files
                    .iter()
                    .filter(|f| selected_set.contains(&f.index))
                    .collect()
            };

            let mut resolved_sources: Vec<(String, PathBuf)> = Vec::new();
            for f in target_files {
                if !hexgate_organizer::parser::is_video_file(&f.name) {
                    continue;
                }
                if any_file_reports_progress && f.size > 0 && f.progress < 0.99 {
                    continue;
                }
                let rel = f.name.trim().trim_start_matches(['/', '\\']);
                if rel.is_empty() || rel.contains("..") {
                    continue;
                }
                let src = local_save_root.join(rel);
                if src.is_file() {
                    resolved_sources.push((rel.to_owned(), src));
                }
            }
            // Fallback for non-selective attempts whose downloader omitted per-file listings:
            // locate the torrent's own root_name / content_path and walk regular video files only.
            if resolved_sources.is_empty()
                && req.files.is_empty()
                && selected_set.is_empty()
                && let Ok(Some(att)) = state.store.get_subscription_attempt(req.attempt_id).await
                && !att.info_hash.trim().is_empty()
                && let Some(dl) = resolve_downloader(&state, &req.downloader_id)
                && let Ok(Some(detail)) = dl
                    .get_task_detail(&att.info_hash, false, false, false)
                    .await
            {
                let mapped_content =
                    map_downloader_remote_path(&req.downloader_id, &detail.content_path, &mappings);
                let mut walk_target: Option<PathBuf> = None;
                if !mapped_content.is_empty() {
                    let cp = PathBuf::from(&mapped_content);
                    if cp != local_save_root && cp.exists() {
                        walk_target = Some(cp);
                    }
                }
                if walk_target.is_none() {
                    let root_name = detail.root_name.trim().trim_matches(['/', '\\']);
                    if !root_name.is_empty() && !root_name.contains("..") {
                        let cand = local_save_root.join(root_name);
                        if cand.exists() {
                            walk_target = Some(cand);
                        }
                    }
                }
                if let Some(target) = walk_target {
                    if target.is_file() {
                        let name = target
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        if hexgate_organizer::parser::is_video_file(&name) {
                            let rel = target
                                .strip_prefix(&local_save_root)
                                .map(|p| p.to_string_lossy().replace('\\', "/"))
                                .unwrap_or(name);
                            resolved_sources.push((rel, target));
                        }
                    } else if target.is_dir() {
                        let mut stack = vec![target];
                        while let Some(dir) = stack.pop() {
                            let Ok(entries) = std::fs::read_dir(&dir) else {
                                continue;
                            };
                            for ent in entries.flatten() {
                                let Ok(ft) = ent.file_type() else {
                                    continue;
                                };
                                if ft.is_symlink() {
                                    continue;
                                }
                                let p = ent.path();
                                let name = ent.file_name().to_string_lossy().into_owned();
                                if ft.is_dir() {
                                    if name != ".hexgate-staging" && !name.starts_with('.') {
                                        stack.push(p);
                                    }
                                } else if ft.is_file()
                                    && hexgate_organizer::parser::is_video_file(&name)
                                {
                                    let rel = p
                                        .strip_prefix(&local_save_root)
                                        .map(|r| r.to_string_lossy().replace('\\', "/"))
                                        .unwrap_or(name);
                                    resolved_sources.push((rel, p));
                                }
                            }
                        }
                    }
                }
            }
            if resolved_sources.is_empty() {
                return Err(HexError::NotFound(format!(
                    "no staged media files found under {}",
                    local_save_root.display()
                )));
            }

            let driver = resolve_storage_driver(&state, &req.storage_id, "115").ok_or_else(
                || HexError::NotFound(format!("storage not found: {}", req.storage_id)),
            )?;

            // P1-26 Scheme B: pre-organize locally via `plan_direct_targets` + hardlink rename,
            // upload straight to the final cloud media directory, and skip redundant cloud organize!
            let local_paths_only: Vec<PathBuf> =
                resolved_sources.iter().map(|(_, p)| p.clone()).collect();
            if let Some((org_idx, _org_task, direct_plan)) =
                try_plan_pt_scheme_b(&state, &cfg, &req, &inbox_dir, &local_paths_only).await
            {
                let stage_folder_name = format!("pt_direct_{}", req.attempt_id);
                let stage_root = stage_base.join(&stage_folder_name);
                tokio::fs::create_dir_all(&stage_root).await?;
                let mut scheme_b_stage_guard = TempDirCleanupGuard::new(stage_root.clone());

                let mut used_hardlink = false;
                struct PtDirectGroup {
                    local_root: PathBuf,
                    paths: Vec<PathBuf>,
                    records: Vec<PtDirectUploadedRecord>,
                }
                let mut grouped_uploads: BTreeMap<String, PtDirectGroup> = BTreeMap::new();
                let mut total_staged = 0usize;

                for pf in direct_plan.files.into_iter().filter(|f| !f.skip) {
                    let src = PathBuf::from(&pf.source_path);
                    let Ok(meta) = tokio::fs::metadata(&src).await else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let remote_dir = normalize_cloud_path(&pf.remote_dir);
                    if remote_dir.is_empty() || remote_dir == "/" {
                        continue;
                    }
                    let rel_stage = pf
                        .stage_rel_path
                        .trim()
                        .replace('\\', "/")
                        .trim_start_matches('/')
                        .to_owned();
                    let dst = if !rel_stage.is_empty() && !rel_stage.contains("..") {
                        stage_root.join(&rel_stage)
                    } else {
                        stage_root.join(&pf.remote_file_name)
                    };
                    let Some(group_local_root) = dst.parent().map(Path::to_path_buf) else {
                        continue;
                    };
                    tokio::fs::create_dir_all(&group_local_root).await?;
                    if dst.exists() {
                        let _ = tokio::fs::remove_file(&dst).await;
                    }
                    match std::fs::hard_link(&src, &dst) {
                        Ok(()) => used_hardlink = true,
                        Err(_) => {
                            tokio::fs::copy(&src, &dst).await?;
                        }
                    }

                    let rec = PtDirectUploadedRecord {
                        source_path: pf.source_path,
                        remote_dir: remote_dir.clone(),
                        remote_file_name: pf.remote_file_name,
                        remote_target_path: normalize_cloud_path(&pf.remote_target_path),
                        remote_file_id: String::new(),
                        pick_code: String::new(),
                        sha1: String::new(),
                        file_size: meta.len() as i64,
                        media_type: pf.media_type,
                        tmdb_id: pf.tmdb_id,
                        tmdb_title: pf.tmdb_title,
                        tmdb_year: i64::from(pf.tmdb_year.unwrap_or(0)),
                        season: i64::from(pf.season),
                        episode: i64::from(pf.episode),
                        quality: pf.quality,
                        source: pf.source,
                        video_codec: pf.video_codec,
                    };
                    let entry = grouped_uploads
                        .entry(remote_dir)
                        .or_insert_with(|| PtDirectGroup {
                            local_root: group_local_root.clone(),
                            paths: Vec::new(),
                            records: Vec::new(),
                        });
                    entry.paths.push(dst);
                    entry.records.push(rec);
                    total_staged += 1;
                }

                if total_staged > 0 {
                    let mut first_remote_dir = String::new();
                    let mut all_records = Vec::with_capacity(total_staged);
                    let mut upload_err: Option<HexError> = None;

                    for (remote_dir, mut group) in grouped_uploads {
                        let upload_task = UploadTaskConfig {
                            name: format!("pt_direct_{}", req.attempt_id),
                            local_dir: group.local_root.to_string_lossy().into_owned(),
                            remote_dir: remote_dir.clone(),
                            account_name: req.storage_id.clone(),
                            enabled: true,
                            rapid_upload: true,
                            rapid_cooldown_mode: "immediate".into(),
                            generate_strm: false,
                            ..Default::default()
                        };
                        match state
                            .upload
                            .run_ephemeral_task_for_paths(driver.clone(), &upload_task, &group.paths, 0)
                            .await
                        {
                            Ok(summary) => {
                                // P1-15: ANY failed file in a multi-file Scheme B upload MUST fail
                                // so the attempt enters retry instead of marking missing episodes fulfilled!
                                if summary.failed > 0 {
                                    upload_err = Some(HexError::Other(format!(
                                        "PT Scheme B direct upload failed ({remote_dir}, failed={}/{}): {}",
                                        summary.failed,
                                        group.paths.len(),
                                        summary.errors.join("; ")
                                    )));
                                    break;
                                }
                                // P1-14: Best-effort backfill `remote_file_id` / `pick_code` / `sha1`
                                // from the cloud directory listing + upload summary so re-organize
                                // always identifies Scheme B records as cloud files.
                                let sha1_by_target: HashMap<String, String> = summary
                                    .uploaded_files
                                    .iter()
                                    .filter(|u| !u.sha1.trim().is_empty())
                                    .map(|u| {
                                        (
                                            normalize_cloud_path(&u.remote_path).to_ascii_lowercase(),
                                            u.sha1.trim().to_owned(),
                                        )
                                    })
                                    .collect();
                                let mut remote_meta_by_name: HashMap<String, (String, String, String)> =
                                    HashMap::new();
                                let mut parent_dir_id = String::new();
                                if let Ok(dir_vfs) = driver.get_dir_by_path(&remote_dir).await {
                                    parent_dir_id = dir_vfs.id.clone();
                                    if let Ok(entries) = driver.list_dir(&dir_vfs.id).await {
                                        for e in entries {
                                            if !e.is_dir {
                                                remote_meta_by_name.insert(
                                                    e.name.trim().to_ascii_lowercase(),
                                                    (e.id, e.pick_code, e.sha1),
                                                );
                                            }
                                        }
                                    }
                                }
                                // Wave 27 D3-P1-1: If Scheme B skipped any existing same-named
                                // cloud file, require an explicit local-vs-remote SHA-1 match for
                                // every skipped target before backfilling metadata; reject any
                                // mismatch or missing remote SHA-1 so we never report fake success
                                // pointing at a different existing cloud file.
                                if summary.skipped_existing > 0 {
                                    let freshly_uploaded_targets: HashSet<String> = summary
                                        .uploaded_files
                                        .iter()
                                        .filter(|u| !u.skipped_existing)
                                        .map(|u| {
                                            normalize_cloud_path(&u.remote_path)
                                                .to_ascii_lowercase()
                                        })
                                        .collect();
                                    let mut verified_skipped = 0usize;
                                    for (local_path, rec) in
                                        group.paths.iter().zip(group.records.iter())
                                    {
                                        if freshly_uploaded_targets
                                            .contains(&rec.remote_target_path.to_ascii_lowercase())
                                        {
                                            continue;
                                        }
                                        verified_skipped += 1;
                                        let name_key =
                                            rec.remote_file_name.trim().to_ascii_lowercase();
                                        let remote_sha1 = remote_meta_by_name
                                            .get(&name_key)
                                            .map(|(_, _, sha)| sha.trim())
                                            .unwrap_or("");
                                        if remote_sha1.is_empty() {
                                            upload_err = Some(HexError::Other(format!(
                                                "PT Scheme B skipped existing file without verifiable remote SHA-1 ({}): refusing to backfill existing cloud metadata",
                                                rec.remote_target_path
                                            )));
                                            break;
                                        }
                                        let local_sha1 =
                                            match compute_local_file_sha1_hex(local_path).await {
                                                Ok(s) => s,
                                                Err(e) => {
                                                    upload_err = Some(HexError::Other(format!(
                                                        "PT Scheme B failed to compute local SHA-1 for skipped file {}: {e}",
                                                        rec.remote_target_path
                                                    )));
                                                    break;
                                                }
                                            };
                                        if !remote_sha1.eq_ignore_ascii_case(&local_sha1) {
                                            upload_err = Some(HexError::Other(format!(
                                                "PT Scheme B skipped existing file SHA-1 mismatch ({}): local={local_sha1}, remote={remote_sha1}",
                                                rec.remote_target_path
                                            )));
                                            break;
                                        }
                                    }
                                    if upload_err.is_some() {
                                        break;
                                    }
                                    if verified_skipped == 0 {
                                        upload_err = Some(HexError::Other(format!(
                                            "PT Scheme B reported skipped_existing={} in {remote_dir} without matching local target records",
                                            summary.skipped_existing
                                        )));
                                        break;
                                    }
                                }
                                let cache_driver_name = {
                                    let s = normalize_storage_id(&req.storage_id).trim();
                                    if !s.is_empty() {
                                        s.to_owned()
                                    } else if !driver.account_name().trim().is_empty() {
                                        driver.account_name().to_owned()
                                    } else {
                                        "115".to_owned()
                                    }
                                };
                                let cache_ts = Utc::now().timestamp();
                                let mut cache_rows: Vec<RemoteFileCacheRow> = Vec::new();
                                for rec in &mut group.records {
                                    let name_key = rec.remote_file_name.trim().to_ascii_lowercase();
                                    if let Some((fid, pc, sha)) = remote_meta_by_name.get(&name_key) {
                                        if !fid.trim().is_empty() {
                                            rec.remote_file_id = fid.trim().to_owned();
                                        }
                                        if !pc.trim().is_empty() {
                                            rec.pick_code = pc.trim().to_owned();
                                        }
                                        if !sha.trim().is_empty() {
                                            rec.sha1 = sha.trim().to_owned();
                                        }
                                    }
                                    if rec.sha1.is_empty()
                                        && let Some(sha) = sha1_by_target
                                            .get(&rec.remote_target_path.to_ascii_lowercase())
                                    {
                                        rec.sha1 = sha.clone();
                                    }
                                    if !rec.remote_file_id.trim().is_empty() {
                                        cache_rows.push(RemoteFileCacheRow {
                                            id: 0,
                                            driver_name: cache_driver_name.clone(),
                                            parent_path: remote_dir.clone(),
                                            path: normalize_cloud_path(&rec.remote_target_path),
                                            file_id: rec.remote_file_id.trim().to_owned(),
                                            parent_id: parent_dir_id.clone(),
                                            name: rec.remote_file_name.clone(),
                                            is_dir: false,
                                            size: rec.file_size,
                                            modified_at: cache_ts,
                                            pick_code: rec.pick_code.clone(),
                                            sha1: rec.sha1.clone(),
                                            updated_at: String::new(),
                                        });
                                    }
                                }
                                if !cache_rows.is_empty()
                                    && let Err(e) =
                                        state.store.upsert_remote_files_batch(&cache_rows).await
                                {
                                    warn!(
                                        attempt_id = req.attempt_id,
                                        count = cache_rows.len(),
                                        error = %e,
                                        "failed to upsert PT Scheme B remote_file_cache entries"
                                    );
                                }
                                if first_remote_dir.is_empty() {
                                    first_remote_dir = remote_dir;
                                }
                                all_records.extend(group.records);
                            }
                            Err(e) => {
                                upload_err = Some(e);
                                break;
                            }
                        }
                    }

                    if let Some(e) = upload_err {
                        return Err(e);
                    }

                    let snap = ShareTransferSnapshotRow {
                        share_code: format!("pt_direct:{}", req.attempt_id),
                        save_path: first_remote_dir.clone(),
                        task_index: org_idx as i64,
                        top_level_json: "[]".into(),
                        files_json: serde_json::to_string(&all_records)
                            .unwrap_or_else(|_| "[]".into()),
                        status: "pending".into(),
                        ..Default::default()
                    };
                    let snapshot_id = state.store.create_share_transfer_snapshot(&snap).await?;

                    state.emit_system_log(
                        "info",
                        "subscription",
                        format!(
                            "PT 硬链直传（Scheme B）已按规范命名将 {} 个文件直接落库至 {}（免去云端二次整理）",
                            all_records.len(),
                            first_remote_dir
                        ),
                        Some(json!({
                            "attempt_id": req.attempt_id,
                            "remote_dir": first_remote_dir,
                            "uploaded_files": all_records.len(),
                            "used_hardlink": used_hardlink,
                        })),
                    );

                    if !req.cleanup_staging {
                        scheme_b_stage_guard.disarm();
                    }

                    return Ok(PtStageUploadOutcome {
                        remote_path: first_remote_dir,
                        snapshot_id,
                        staged_file_count: all_records.len(),
                        used_hardlink,
                    });
                }
            }

            // Scheme A fallback: stage into inbox subfolder + trigger normal cloud organizer pass.
            let sub_task_idx = if req.locked_context.subscription_id > 0 {
                state
                    .store
                    .get_subscription(req.locked_context.subscription_id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|s| s.organizer_task_index)
            } else {
                None
            };
            let org_idx =
                resolve_cloud_organizer_task_index(&cfg, sub_task_idx, &inbox_dir, &req.storage_id)
                    .ok_or_else(|| {
                        HexError::Config("未找到可用的云端整理任务，无法执行 PT 暂存上传".into())
                    })?;

            let stage_folder_name = format!("pt_attempt_{}", req.attempt_id);
            let stage_root = stage_base.join(&stage_folder_name);
            tokio::fs::create_dir_all(&stage_root).await?;
            // P2: RAII guard always cleans up `stage_root` on any error or early return.
            let mut stage_guard = TempDirCleanupGuard::new(stage_root.clone());

            let mut staged_paths = Vec::new();
            let mut used_hardlink = false;
            for (rel, src) in resolved_sources {
                let dst = stage_root.join(&rel);
                if let Some(parent) = dst.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                if dst.exists() {
                    let _ = tokio::fs::remove_file(&dst).await;
                }
                match std::fs::hard_link(&src, &dst) {
                    Ok(()) => used_hardlink = true,
                    Err(_) => {
                        tokio::fs::copy(&src, &dst).await?;
                    }
                }
                staged_paths.push(dst);
            }

            let remote_dir = if inbox_dir == "/" {
                format!("/{stage_folder_name}")
            } else {
                format!("{inbox_dir}/{stage_folder_name}")
            };

            let upload_task = UploadTaskConfig {
                name: format!("pt_stage_{}", req.attempt_id),
                local_dir: stage_root.to_string_lossy().into_owned(),
                remote_dir: remote_dir.clone(),
                account_name: req.storage_id.clone(),
                enabled: true,
                rapid_upload: true,
                rapid_cooldown_mode: "immediate".into(),
                generate_strm: false,
                ..Default::default()
            };

            let summary = state
                .upload
                .run_ephemeral_task_for_paths(driver, &upload_task, &staged_paths, 0)
                .await?;
            if summary.failed > 0 {
                return Err(HexError::Other(format!(
                    "PT stage upload failed (failed={}/{}): {}",
                    summary.failed,
                    staged_paths.len(),
                    summary.errors.join("; ")
                )));
            }

            let snap = ShareTransferSnapshotRow {
                share_code: format!("pt_stage:{}", req.attempt_id),
                save_path: inbox_dir.clone(),
                task_index: org_idx as i64,
                top_level_json: serde_json::to_string(&[stage_folder_name])
                    .unwrap_or_else(|_| "[]".into()),
                files_json: "[]".into(),
                status: "pending".into(),
                ..Default::default()
            };
            let snapshot_id = state.store.create_share_transfer_snapshot(&snap).await?;

            if !req.cleanup_staging {
                stage_guard.disarm();
            }

            Ok(PtStageUploadOutcome {
                remote_path: remote_dir,
                snapshot_id,
                staged_file_count: staged_paths.len(),
                used_hardlink,
            })
        })
    }
}

async fn compute_local_file_sha1_hex(path: &Path) -> Result<String> {
    use sha1::{Digest as _, Sha1};
    use tokio::io::AsyncReadExt as _;

    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Real `WashCleanupBackend` bridging `organizer_records` & `pending_deletions`.
pub(crate) struct ServerWashCleanupBackend {
    pub(crate) state: AppState,
}

/// Detect and extract the 115 pickcode from a synthetic `"pickcode:<pc>"` remote reference
/// (case-insensitive, non-ASCII safe).
/// - Returns `None` when `raw` does not begin with `"pickcode:"`.
/// - Returns `Some(Err(HexError::InvalidInput(..)))` when `"pickcode:"` prefix is present
///   but the pickcode body is empty (preventing accidental root-directory path fallthrough).
/// - Returns `Some(Ok(pc))` when a non-empty pickcode is extracted.
fn parse_pickcode_remote_ref(raw: &str) -> Option<Result<&str>> {
    let trimmed = raw.trim();
    const PREFIX: &str = "pickcode:";
    if trimmed.len() >= PREFIX.len()
        && trimmed.is_char_boundary(PREFIX.len())
        && trimmed[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
    {
        let pc = trimmed[PREFIX.len()..].trim();
        if pc.is_empty() {
            return Some(Err(HexError::InvalidInput(
                "invalid empty pickcode in remote_path".into(),
            )));
        }
        return Some(Ok(pc));
    }
    None
}

fn strip_115_driver_ref_prefixes(raw: &str) -> &str {
    let mut s = normalize_storage_id(raw).trim();
    loop {
        let mut stripped = false;
        for prefix in ["115:", "p115:", "cookie:"] {
            if s.len() >= prefix.len()
                && s.is_char_boundary(prefix.len())
                && s[..prefix.len()].eq_ignore_ascii_case(prefix)
            {
                s = s[prefix.len()..].trim();
                stripped = true;
                break;
            }
        }
        if !stripped {
            return s;
        }
    }
}

async fn resolve_remote_file_by_real_path(
    driver: &dyn StorageDriver,
    remote_path: &str,
) -> Result<VfsFile> {
    let norm = normalize_cloud_path(remote_path);
    let Some((parent, name)) = norm.rsplit_once('/') else {
        return Err(HexError::InvalidInput(format!(
            "invalid remote_path without filename: {}",
            remote_path.trim()
        )));
    };
    if name.is_empty() {
        return Err(HexError::InvalidInput(format!(
            "invalid remote_path without filename: {}",
            remote_path.trim()
        )));
    }
    let parent_dir = if parent.is_empty() { "/" } else { parent };
    let dir = driver.get_dir_by_path(parent_dir).await?;
    match driver.search_file_in_dir(&dir.id, name).await? {
        Some(f) if !f.id.trim().is_empty() => Ok(f),
        _ => Err(HexError::NotFound(format!(
            "failed to resolve remote file from path: {norm}"
        ))),
    }
}

/// Resolve a cloud file's live metadata (`VfsFile`, including `id` and `size`).
/// - When `remote_path` starts with `pickcode:<pc>` (case-insensitive; Wave 22/23 D1-P1-3):
///   - Rejects empty `"pickcode:"` with `HexError::InvalidInput` (NEVER falls through to `"/"`);
///   - Resolution order:
///     1) `remote_file_cache` -> `files` (and backfills `real_path` from `path_pickcode` if known);
///     2) Zero-request offline decode via `hexgate_core::pick_code_to_id_string(pc)` when
///        `matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open)`;
///     3) Only when offline decode fails and `matches!(driver.kind(), VfsKind::P115)`, query
///        Cookie driver `get_file_info_by_pick_code(pc)` (short-circuiting ONLY on rate-limit/risk/auth);
///     4) If `path_pickcode` yielded a `real_path`, fall back to `get_dir_by_path` + `search_file_in_dir`.
/// - Otherwise resolves via `driver.get_dir_by_path(parent)` + `driver.search_file_in_dir(&dir.id, filename)`.
async fn resolve_remote_file_by_path(
    state: &AppState,
    driver_name: &str,
    driver: &dyn StorageDriver,
    remote_path: &str,
) -> Result<VfsFile> {
    if let Some(pc_res) = parse_pickcode_remote_ref(remote_path) {
        let pc = pc_res?;
        let mut real_path = String::new();
        if let Ok(Some(row)) = state.store.get_remote_file_by_pick_code(pc).await {
            if !row.path.trim().is_empty() {
                real_path = normalize_cloud_path(&row.path);
            }
            if !row.file_id.trim().is_empty() {
                return Ok(VfsFile {
                    id: row.file_id.trim().to_owned(),
                    parent_id: row.parent_id,
                    name: row.name,
                    path: real_path,
                    size: row.size,
                    is_dir: row.is_dir,
                    pick_code: pc.to_owned(),
                    sha1: row.sha1,
                    ..Default::default()
                });
            }
        }
        if let Ok(Some(file_row)) = state.store.get_file_by_pick_code(pc).await {
            if real_path.is_empty() && !file_row.path.trim().is_empty() {
                real_path = normalize_cloud_path(&file_row.path);
            }
            if !file_row.fid.trim().is_empty() {
                return Ok(VfsFile {
                    id: file_row.fid.trim().to_owned(),
                    parent_id: file_row.cid,
                    name: file_row.name,
                    path: real_path,
                    size: file_row.size,
                    is_dir: file_row.is_dir != 0,
                    pick_code: pc.to_owned(),
                    sha1: file_row.sha1,
                    thumb_url: file_row.thumb_url,
                    ..Default::default()
                });
            }
        }
        if real_path.is_empty()
            && let Ok(Some((mapped_path,))) = sqlx::query_as::<_, (String,)>(
                "SELECT path FROM path_pickcode WHERE pick_code = ? ORDER BY updated_at DESC LIMIT 1",
            )
            .bind(pc)
            .fetch_optional(state.store.pool())
            .await
            && !mapped_path.trim().is_empty()
        {
            real_path = normalize_cloud_path(&mapped_path);
        }

        // 2. Zero-request offline pickcode -> file_id decoding for 115 / 115Open / Dual115 drivers.
        if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open)
            && let Some(decoded_fid) = hexgate_core::pick_code_to_id_string(pc)
        {
            let name = real_path
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_owned();
            return Ok(VfsFile {
                id: decoded_fid,
                name,
                path: real_path,
                pick_code: pc.to_owned(),
                ..Default::default()
            });
        }

        // 3. Fallback to 115 Cookie driver lookup only when offline decode failed and driver is P115.
        if matches!(driver.kind(), VfsKind::P115) {
            let clean_drv = strip_115_driver_ref_prefixes(driver_name);
            let is_generic_115 = clean_drv.is_empty()
                || clean_drv.eq_ignore_ascii_case("115")
                || clean_drv.eq_ignore_ascii_case("p115")
                || clean_drv.eq_ignore_ascii_case("pan115")
                || clean_drv.eq_ignore_ascii_case("dual115")
                || clean_drv.eq_ignore_ascii_case("115open")
                || clean_drv.eq_ignore_ascii_case("default");
            let p115_driver = if is_generic_115 {
                state.pool115.primary_driver()
            } else {
                state.resolve_115_driver_strict(clean_drv)
            };
            if let Some(d115) = p115_driver {
                match d115.get_file_info_by_pick_code(pc).await {
                    Ok(mut f) if !f.id.trim().is_empty() => {
                        if f.pick_code.trim().is_empty() {
                            f.pick_code = pc.to_owned();
                        }
                        if f.path.trim().is_empty() && !real_path.is_empty() {
                            f.path = real_path;
                        } else if !f.path.trim().is_empty() {
                            f.path = normalize_cloud_path(&f.path);
                        }
                        return Ok(f);
                    }
                    Ok(_) => {}
                    Err(e) if e.is_rate_limited_or_risk() || e.is_auth() => {
                        return Err(e);
                    }
                    Err(e) => {
                        debug!(
                            driver = %driver_name,
                            pick_code = %pc,
                            error = %e,
                            "115 get_file_info_by_pick_code failed; continuing fallback resolution"
                        );
                    }
                }
            }
        }

        // 4. Fallback to live cloud path lookup when `path_pickcode` provided a real cloud path.
        if !real_path.is_empty()
            && real_path != "/"
            && parse_pickcode_remote_ref(&real_path).is_none()
        {
            let mut f = resolve_remote_file_by_real_path(driver, &real_path).await?;
            if f.pick_code.trim().is_empty() {
                f.pick_code = pc.to_owned();
            }
            if f.path.trim().is_empty() {
                f.path = real_path;
            }
            return Ok(f);
        }

        return Err(HexError::NotFound(format!(
            "failed to resolve remote file from pickcode: {pc}"
        )));
    }

    resolve_remote_file_by_real_path(driver, remote_path).await
}

impl WashCleanupBackend for ServerWashCleanupBackend {
    fn inspect_pipeline_job<'life0, 'async_trait>(
        &'life0 self,
        pipeline_job_id: i64,
    ) -> BoxFuture<'async_trait, Result<PipelineJobInspection>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        Box::pin(async move {
            let Some(job) = state.store.get_media_pipeline_job(pipeline_job_id).await? else {
                return Ok(PipelineJobInspection {
                    status: "failed".into(),
                    used_organizer: false,
                    organized_files: Vec::new(),
                    error_message: format!("pipeline job #{pipeline_job_id} not found"),
                });
            };
            let records = state
                .store
                .list_succeeded_organizer_records_by_pipeline(pipeline_job_id)
                .await
                .unwrap_or_default();
            let organized_files: Vec<(i64, i64, String)> = records
                .into_iter()
                .filter(|r| !r.current_path.trim().is_empty())
                .map(|r| (r.season, r.episode, r.current_path))
                .collect();
            Ok(PipelineJobInspection {
                status: job.status,
                used_organizer: job.auto_organize,
                organized_files,
                error_message: job.error_message,
            })
        })
    }

    fn enqueue_wash_deletion<'life0, 'life1, 'async_trait>(
        &'life0 self,
        req: &'life1 WashDeletionRequest,
    ) -> BoxFuture<'async_trait, Result<i64>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let req = req.clone();
        Box::pin(async move {
            let delay_hours = state.config.read().emby.effective_delayed_delete_hours() as i64;
            let purge_after = (Utc::now() + ChronoDuration::hours(delay_hours.max(1))).to_rfc3339();

            let storage = if req.storage_id.trim().is_empty() {
                "115".to_owned()
            } else {
                req.storage_id.trim().to_owned()
            };
            let norm_path = normalize_cloud_path(&req.old_remote_path);
            let cached = state
                .store
                .get_remote_file_by_path(&storage, &norm_path)
                .await
                .ok()
                .flatten();
            let (cached_file_id, mut size_bytes) = cached
                .map(|c| (c.file_id, c.size))
                .unwrap_or_else(|| (String::new(), 0));
            let mut remote_file_id = if !req.old_remote_file_id.trim().is_empty() {
                req.old_remote_file_id.trim().to_owned()
            } else {
                cached_file_id.trim().to_owned()
            };

            let driver_opt = resolve_storage_driver(&state, &storage, "115");

            // D3-P2-2: If `remote_file_id` is still empty after checking `remote_file_cache`,
            // resolve the live file via the storage driver instead of enqueueing an invalid row
            // with an empty `remote_file_id` and `size_bytes == 0`.
            if remote_file_id.is_empty() {
                if req.old_remote_path.trim().is_empty() || norm_path == "/" {
                    return Err(HexError::InvalidInput(
                        "旧云端文件路径为空，无法定位待回收文件".into(),
                    ));
                }
                let Some(driver) = driver_opt.as_ref() else {
                    return Err(HexError::NotFound(format!(
                        "解析洗版回收存储驱动失败: {storage}"
                    )));
                };
                let entry = resolve_remote_file_by_path(&state, &storage, driver.as_ref(), &norm_path)
                    .await
                    .map_err(|e| {
                        HexError::NotFound(format!(
                            "定位待回收旧云端文件 {norm_path} 失败: {e}"
                        ))
                    })?;
                remote_file_id = entry.id.trim().to_owned();
                if entry.size > 0 {
                    size_bytes = entry.size;
                }
            } else if size_bytes <= 0
                && !req.old_remote_path.trim().is_empty()
                && norm_path != "/"
                && let Some(driver) = driver_opt.as_ref()
                && let Ok(entry) =
                    resolve_remote_file_by_path(&state, &storage, driver.as_ref(), &norm_path).await
                && entry.size > 0
            {
                size_bytes = entry.size;
            }

            if remote_file_id.trim().is_empty() {
                return Err(HexError::InvalidInput(format!(
                    "无法解析待回收旧云端文件 file_id: {norm_path}"
                )));
            }

            // D3-P2-2: Guard against recycling the exact same physical cloud object (`old_file_id == new_file_id`)
            // when old and new paths only differ by formatting/alias or in-place rename.
            if !req.new_remote_path.trim().is_empty() {
                let new_norm_path = normalize_cloud_path(&req.new_remote_path);
                if !norm_path.is_empty() && norm_path != "/" && new_norm_path == norm_path {
                    let msg = format!(
                        "新旧文件为同一物理对象(id={remote_file_id})，跳过回收以保护唯一正本"
                    );
                    warn!(
                        storage = %storage,
                        old_path = %norm_path,
                        new_path = %new_norm_path,
                        file_id = %remote_file_id,
                        "{msg}"
                    );
                    state.emit_system_log("warn", "subscription", msg.clone(), None);
                    return Err(HexError::InvalidInput(msg));
                }

                let mut new_file_id: Option<String> = None;
                if let Some(driver) = driver_opt.as_ref()
                    && let Ok(new_entry) =
                        resolve_remote_file_by_path(&state, &storage, driver.as_ref(), &new_norm_path)
                            .await
                {
                    let nid = new_entry.id.trim().to_owned();
                    if !nid.is_empty() {
                        new_file_id = Some(nid);
                    }
                }
                if new_file_id.is_none()
                    && let Ok(Some(new_cached)) = state
                        .store
                        .get_remote_file_by_path(&storage, &new_norm_path)
                        .await
                {
                    let nid = new_cached.file_id.trim().to_owned();
                    if !nid.is_empty() {
                        new_file_id = Some(nid);
                    }
                }
                if new_file_id
                    .as_deref()
                    .is_some_and(|nid| nid == remote_file_id.as_str())
                {
                    let msg = format!(
                        "新旧文件为同一物理对象(id={remote_file_id})，跳过回收以保护唯一正本"
                    );
                    warn!(
                        storage = %storage,
                        old_path = %norm_path,
                        new_path = %new_norm_path,
                        file_id = %remote_file_id,
                        "{msg}"
                    );
                    state.emit_system_log("warn", "subscription", msg.clone(), None);
                    return Err(HexError::InvalidInput(msg));
                }
            }

            let row = PendingDeletionRow {
                id: 0,
                source: "subscription_upgrade".into(),
                driver_name: storage,
                remote_file_id,
                remote_path: norm_path,
                local_path: String::new(),
                size_bytes,
                reason: req.reason,
                status: "pending".into(),
                purge_after,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            };
            state.store.enqueue_pending_deletion(&row).await
        })
    }
}

/// Real `ShareListFetcher` for `PinnedShareWatcher`.
struct ServerShareListFetcher {
    state: AppState,
}

impl ShareListFetcher for ServerShareListFetcher {
    fn list_share_files<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        storage_id: &'life1 str,
        share_url: &'life2 str,
        receive_code: &'life3 str,
    ) -> BoxFuture<'async_trait, Result<ShareListFetchStatus>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let storage_id = storage_id.to_owned();
        let share_url = share_url.to_owned();
        let receive_code = receive_code.to_owned();

        Box::pin(async move {
            let Some(share_code) = extract_115_share_code(&share_url) else {
                return Ok(ShareListFetchStatus::TransientError(format!(
                    "unsupported share url: {share_url}"
                )));
            };
            let drv115 = (!storage_id.trim().is_empty())
                .then(|| state.pool115.driver_by_name(storage_id.trim()))
                .flatten()
                .or_else(|| state.pool115.primary_driver());
            let files_res = if let Some(d115) = drv115 {
                d115.list_share_files_recursive(&share_code, &receive_code, 4)
                    .await
            } else if let Some(drv) = resolve_storage_driver(&state, &storage_id, "115") {
                drv.list_share_files(&share_code, &receive_code, "0").await
            } else {
                return Ok(ShareListFetchStatus::TransientError(
                    "no storage driver available for pinned share".into(),
                ));
            };

            match files_res {
                Ok(files) => {
                    let entries = files
                        .into_iter()
                        .map(|f| ShareFileEntry {
                            id: f.id,
                            name: f.name,
                            path: f.path,
                            size: f.size,
                            is_dir: f.is_dir,
                        })
                        .collect();
                    Ok(ShareListFetchStatus::Ok {
                        title: share_code,
                        entries,
                    })
                }
                Err(HexError::NotFound(_)) => Ok(ShareListFetchStatus::Expired),
                Err(HexError::RiskBlocked(_)) => Ok(ShareListFetchStatus::Banned),
                Err(e) => {
                    let lower = e.to_string().to_ascii_lowercase();
                    if lower.contains("expired") || lower.contains("失效") || lower.contains("取消") {
                        Ok(ShareListFetchStatus::Expired)
                    } else if lower.contains("violat") || lower.contains("违规") || lower.contains("封禁")
                    {
                        Ok(ShareListFetchStatus::Banned)
                    } else {
                        Ok(ShareListFetchStatus::TransientError(e.to_string()))
                    }
                }
            }
        })
    }
}

/// Real `ShareTransferBackend` for `PinnedShareWatcher`.
struct ServerShareTransferBackend {
    state: AppState,
}

impl ShareTransferBackend for ServerShareTransferBackend {
    fn transfer_share<'life0, 'life1, 'async_trait>(
        &'life0 self,
        req: &'life1 ShareTransferRequest,
    ) -> BoxFuture<'async_trait, Result<ShareTransferOutcome>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let state = self.state.clone();
        let req = req.clone();
        Box::pin(async move {
            let share_code = extract_115_share_code(&req.share_url).ok_or_else(|| {
                HexError::InvalidInput(format!("invalid 115 share url: {}", req.share_url))
            })?;
            let driver = resolve_storage_driver(&state, &req.storage_id, "115")
                .ok_or_else(|| HexError::NotFound("no storage driver available".into()))?;
            let cfg = state.config_snapshot();
            let sp = cfg.organizer.share_transfer.save_path.trim();
            let save_path = if sp.is_empty() {
                DEFAULT_TRANSFER_INBOX_DIR.to_owned()
            } else {
                normalize_cloud_path(sp)
            };
            let sub = state.store.get_subscription(req.subscription_id).await?;
            let org_idx = resolve_cloud_organizer_task_index(
                &cfg,
                sub.as_ref().and_then(|s| s.organizer_task_index),
                &save_path,
                &req.storage_id,
            )
            .ok_or_else(|| {
                HexError::Config("未找到可用的云端整理任务，无法执行分享转存流水线".into())
            })? as i64;
            let strm_json = sub
                .as_ref()
                .map(|s| s.strm_task_indexes_json.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "[]".into());

            // P1-24: Ensure inbox directory chain exists before transferring share!
            let target_dir_id = ensure_cloud_dir_chain(driver.as_ref(), &save_path).await?;
            let before_names: HashSet<String> = driver
                .list_dir(&target_dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .collect();
            let file_ids_opt = (!req.file_ids.is_empty()).then_some(req.file_ids.as_slice());
            driver
                .receive_share_selective(
                    &share_code,
                    &req.receive_code,
                    &target_dir_id,
                    file_ids_opt,
                )
                .await?;
            let after_names: Vec<String> = driver
                .list_dir(&target_dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .filter(|n| !before_names.contains(n))
                .collect();
            let top_level: Vec<String> = if !after_names.is_empty() {
                after_names
            } else {
                req.file_names
                    .iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            };

            let snapshot_id = if top_level.is_empty() {
                0
            } else {
                let snap = ShareTransferSnapshotRow {
                    share_code: share_code.clone(),
                    receive_code: req.receive_code.clone(),
                    save_path: save_path.clone(),
                    task_index: org_idx,
                    top_level_json: serde_json::to_string(&top_level)
                        .unwrap_or_else(|_| "[]".into()),
                    files_json: "[]".into(),
                    status: "pending".into(),
                    ..Default::default()
                };
                state.store.create_share_transfer_snapshot(&snap).await?
            };

            let (status, error_code, error_message) = if snapshot_id == 0 {
                (
                    "needs_review",
                    MEDIA_ERROR_SNAPSHOT_MISSING,
                    "转存完成但未能记录资源快照，已阻止自动整理",
                )
            } else {
                ("pending", "", "")
            };

            let job_id = state
                .store
                .create_media_pipeline_job(&MediaPipelineJobRow {
                    id: 0,
                    correlation_id: format!(
                        "pinned-{}-{}-{}",
                        req.subscription_id,
                        share_code,
                        uuid::Uuid::new_v4().simple()
                    ),
                    identity_mode: if req.tmdb_id > 0 { "locked" } else { "infer" }.into(),
                    origin: "subscription".into(),
                    subscription_id: req.subscription_id,
                    media_request_id: 0,
                    media_type: req.media_type.clone(),
                    tmdb_id: req.tmdb_id,
                    canonical_title: req.canonical_title.clone(),
                    original_title: req.canonical_title.clone(),
                    media_year: 0,
                    season_number: None,
                    start_episode_number: 0,
                    total_episode_count: req.file_ids.len().max(1) as i64,
                    organizer_task_index: org_idx,
                    strm_task_indexes_json: strm_json,
                    auto_organize: true,
                    auto_generate_strm: true,
                    overwrite_existing: false,
                    snapshot_id,
                    stage: "organize".into(),
                    status: status.into(),
                    error_code: error_code.into(),
                    error_message: error_message.into(),
                    attempts: 0,
                    last_attempt_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await?;
            if snapshot_id > 0 {
                let _ = state
                    .store
                    .bind_share_transfer_snapshot_pipeline(snapshot_id, job_id)
                    .await;
            }

            Ok(ShareTransferOutcome {
                remote_path: save_path,
                pipeline_job_id: Some(job_id),
                transferred_files: req.file_ids.len(),
            })
        })
    }
}

/// Poll registered resource sources for due active subscriptions with missing gaps and dispatch winners.
///
/// Closed-loop flow (P0 #30):
/// 1. Recover genuinely stuck deliveries (`PostDeliveryOrchestrator::recover_stuck_deliveries`,
///    protecting active attempts and non-terminal pipeline jobs).
/// 2. Sweep pinned cloud shares across active subscriptions (`PinnedShareWatcher::watch_all_active_subscriptions`).
/// 3. Reconcile each due subscription against Emby shadow library (`reconcile_subscription_with_shadow`,
///    covering both movies and TV via `StoreEmbyShadowLookup`) BEFORE evaluating gaps/candidates.
/// 4. Scan multi-part follow-up windows and dispatch source candidates via `execute_subscription_dispatch`.
fn parse_subscription_source_ids_ordered(raw_json: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw_json.trim())
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn is_pt_source_kind(kind: &str) -> bool {
    matches!(kind.trim().to_ascii_lowercase().as_str(), "pt" | "torznab")
}

fn plugin_instance_name_map(cfg: &HexgateConfig) -> (HashSet<String>, HashMap<String, String>) {
    let mut disabled_ids = HashSet::new();
    let mut name_by_id = HashMap::new();
    for inst in &cfg.plugins.instances {
        let id = inst.id.trim().to_ascii_lowercase();
        if id.is_empty() {
            continue;
        }
        if !inst.enabled {
            disabled_ids.insert(id.clone());
        }
        if !inst.name.trim().is_empty() {
            name_by_id.insert(id, inst.name.trim().to_ascii_lowercase());
        }
    }
    (disabled_ids, name_by_id)
}

fn source_matches_token(
    src_id: &str,
    src_kind: &str,
    name_by_id: &HashMap<String, String>,
    token: &str,
) -> bool {
    let tok = token.trim();
    if tok.is_empty() {
        return false;
    }
    if src_id.eq_ignore_ascii_case(tok) || src_kind.eq_ignore_ascii_case(tok) {
        return true;
    }
    let id_lower = src_id.trim().to_ascii_lowercase();
    name_by_id
        .get(&id_lower)
        .is_some_and(|name| name.eq_ignore_ascii_case(tok))
}

fn source_allowed_by_bound(
    src_id: &str,
    src_kind: &str,
    name_by_id: &HashMap<String, String>,
    bound: &[String],
) -> bool {
    if bound.is_empty() {
        return true;
    }
    bound
        .iter()
        .any(|tok| source_matches_token(src_id, src_kind, name_by_id, tok))
}

/// Select enabled `ResourceSource`s for a subscription respecting `sub.source_ids_json`
/// (filtering + explicit order) or global `cfg.subscription.source_order` (order without blocking).
fn select_ordered_sources_for_subscription(
    state: &AppState,
    cfg: &HexgateConfig,
    sub: &SubscriptionRow,
) -> Vec<Arc<dyn ResourceSource>> {
    let (disabled_ids, name_by_id) = plugin_instance_name_map(cfg);
    let mut all: Vec<Arc<dyn ResourceSource>> = state
        .sources
        .iter()
        .filter(|e| !disabled_ids.contains(&e.value().id().trim().to_ascii_lowercase()))
        .map(|e| e.value().clone())
        .collect();
    all.sort_by(|a, b| a.id().cmp(b.id()));

    let bound = parse_subscription_source_ids_ordered(&sub.source_ids_json);
    if !bound.is_empty() {
        let mut ranked: Vec<(usize, usize, Arc<dyn ResourceSource>)> = Vec::new();
        for (orig_idx, src) in all.into_iter().enumerate() {
            if let Some(pos) = bound
                .iter()
                .position(|tok| source_matches_token(src.id(), src.kind(), &name_by_id, tok))
            {
                ranked.push((pos, orig_idx, src));
            }
        }
        ranked.sort_by_key(|(rank, orig, _)| (*rank, *orig));
        return ranked.into_iter().map(|(_, _, s)| s).collect();
    }

    if cfg.subscription.source_order.is_empty() || all.len() <= 1 {
        return all;
    }
    let fallback_rank = cfg.subscription.source_order.len() + 1;
    let mut ranked: Vec<(usize, usize, Arc<dyn ResourceSource>)> = all
        .into_iter()
        .enumerate()
        .map(|(orig_idx, src)| {
            let pos = cfg
                .subscription
                .source_order
                .iter()
                .position(|tok| source_matches_token(src.id(), src.kind(), &name_by_id, tok))
                .unwrap_or(fallback_rank);
            (pos, orig_idx, src)
        })
        .collect();
    ranked.sort_by_key(|(rank, orig, _)| (*rank, *orig));
    ranked.into_iter().map(|(_, _, s)| s).collect()
}

/// Go-parity `shouldQueryPTSources` guard (`internal/subscription/pipeline.go:4697-4737`):
/// prevents unwanted PT active search requests that can trigger site rate-limits/bans.
pub(crate) fn should_query_pt_sources(
    sub_cfg: &SubscriptionConfig,
    force: bool,
    pending: &[SubscriptionWantedItemRow],
    next_search_map: &HashMap<i64, Option<DateTime<Utc>>>,
    now: DateTime<Utc>,
) -> bool {
    if force {
        return true;
    }
    match sub_cfg.effective_pt_search_mode() {
        "always_active" => true,
        "rss_only" => false,
        _ => {
            // "initial_then_rss" (default): search PT once for due units with search_attempts == 0;
            // thereafter rely on passive RSS unless pt_fallback_24h_enabled is explicitly enabled
            // and a wanted unit's 24h fallback deadline has elapsed.
            for w in pending {
                if let Some(Some(next_at)) = next_search_map.get(&w.id)
                    && *next_at > now
                {
                    continue;
                }
                if w.search_attempts == 0 {
                    return true;
                }
            }
            if sub_cfg.pt_fallback_24h_enabled {
                for w in pending {
                    if w.status != "wanted" {
                        continue;
                    }
                    if w.search_attempts > 0
                        && let Some(Some(next_at)) = next_search_map.get(&w.id)
                        && *next_at <= now
                    {
                        return true;
                    }
                }
            }
            false
        }
    }
}

pub(crate) fn hexpool_allowed_for_subscription(cfg: &HexgateConfig, sub: &SubscriptionRow) -> bool {
    if !cfg.hexpool.enabled
        || cfg.hexpool.pool_url.trim().is_empty()
        || cfg.hexpool.node_token.trim().is_empty()
    {
        return false;
    }
    let delivery_order = effective_delivery_order(&[], &cfg.subscription.delivery_order);
    if !delivery_order
        .iter()
        .any(|step| step.eq_ignore_ascii_case("hexpool_rapid"))
    {
        return false;
    }
    let bound = parse_subscription_source_ids_ordered(&sub.source_ids_json);
    if bound.is_empty() {
        return true;
    }
    bound
        .iter()
        .any(|s| s.eq_ignore_ascii_case("hexpool") || s.eq_ignore_ascii_case("hexpool_rapid"))
}

fn hexpool_source_order_position(cfg: &HexgateConfig, sub: &SubscriptionRow) -> Option<usize> {
    let bound = parse_subscription_source_ids_ordered(&sub.source_ids_json);
    let list = if !bound.is_empty() {
        &bound
    } else {
        &cfg.subscription.source_order
    };
    list.iter()
        .position(|s| s.eq_ignore_ascii_case("hexpool") || s.eq_ignore_ascii_case("hexpool_rapid"))
}

pub(crate) async fn search_hexpool_candidates_for_media(
    cfg: &HexgateConfig,
    media: &MediaItemRow,
) -> Vec<(String, CandidateInput, ResourceCandidateRow)> {
    let gateway = HexPoolGatewayClient::from_config(&cfg.hexpool);
    let q = BrowseQuery {
        q: if media.tmdb_id <= 0 {
            media.title.clone()
        } else {
            String::new()
        },
        tmdb_id: media.tmdb_id,
        media_type: media.kind.clone(),
        online_only: true,
        page: 1,
        page_size: 100,
    };
    let resp = match gateway.browse_remote(&q).await {
        Ok(r) => r,
        Err(e) => {
            warn!(tmdb_id = media.tmdb_id, error = %e, "HexPool browse_remote failed during sweep");
            return Vec::new();
        }
    };
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let exp_iso = (now + ChronoDuration::days(14)).to_rfc3339();
    let mut out = Vec::new();
    for item in resp.items {
        let sha1 = item.sha1.trim().to_ascii_uppercase();
        if sha1.is_empty() {
            continue;
        }
        let fp = format!("hexpool:{sha1}");
        let title = if !item.file_name.trim().is_empty() {
            item.file_name.trim().to_owned()
        } else if item.season > 0 && item.episode > 0 {
            format!(
                "{} S{:02}E{:02} {}",
                item.tmdb_title, item.season, item.episode, item.quality
            )
            .trim()
            .to_owned()
        } else {
            format!("{} {}", item.tmdb_title, item.quality)
                .trim()
                .to_owned()
        };
        let cand_in = CandidateInput {
            fingerprint: fp.clone(),
            source_instance_id: "hexpool".into(),
            source_kind: "hexpool_rapid".into(),
            provider: "115".into(),
            category: item.media_type.clone(),
            external_id: sha1.clone(),
            title: title.clone(),
            subtitle: String::new(),
            tmdb_id: if item.tmdb_id > 0 {
                item.tmdb_id
            } else {
                media.tmdb_id
            },
            imdb_id: String::new(),
            douban_id: String::new(),
            download_url: fp.clone(),
            receive_code: String::new(),
            ed2k: String::new(),
            info_hash: String::new(),
            files_hint: Vec::new(),
            published_at: now_iso.clone(),
            size_bytes: item.file_size,
            seeders: None,
            hit_and_run: None,
            download_factor: None,
            ..Default::default()
        };
        let parsed = parse_candidate(&CandidateIdentityInput {
            source_kind: "hexpool_rapid".into(),
            provider: "115".into(),
            title: title.clone(),
            tmdb_id: if item.tmdb_id > 0 {
                item.tmdb_id
            } else {
                media.tmdb_id
            },
            season_hint: item.season as i32,
            episode_hint: item.episode as i32,
            size_bytes: item.file_size,
            ..Default::default()
        });
        let row = ResourceCandidateRow {
            id: 0,
            fingerprint: fp.clone(),
            source_instance_id: "hexpool".into(),
            source_kind: "hexpool_rapid".into(),
            provider: "115".into(),
            category: item.media_type,
            external_id: sha1.clone(),
            title,
            subtitle: String::new(),
            compact_search_text: String::new(),
            detail_url: String::new(),
            download_url: fp,
            receive_code: String::new(),
            sha1,
            ed2k: String::new(),
            info_hash: String::new(),
            imdb_id: String::new(),
            douban_id: String::new(),
            tmdb_id: if item.tmdb_id > 0 {
                item.tmdb_id
            } else {
                media.tmdb_id
            },
            size_bytes: item.file_size,
            seeders: None,
            leechers: None,
            download_factor: None,
            hit_and_run: None,
            requires_unlock: false,
            unlock_cost: 0,
            published_at: None,
            observed_at: now_iso.clone(),
            parsed_json: serde_json::to_string(&parsed).unwrap_or_else(|_| "{}".into()),
            parse_version: 1,
            last_seen_at: now_iso.clone(),
            expires_at: Some(exp_iso.clone()),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
        };
        out.push(("hexpool".to_owned(), cand_in, row));
    }
    out
}

fn infer_provider_from_download_url(raw_url: &str, fallback_provider: &str) -> String {
    let prov = fallback_provider.trim().to_ascii_lowercase();
    if !prov.is_empty() {
        return prov;
    }
    let lower = raw_url.trim().to_ascii_lowercase();
    if lower.contains("115.com/s/") || lower.contains("115cdn.com/s/") || lower.contains("anxia.com/s/") {
        "115".into()
    } else if lower.contains("pan.quark.cn/s/") {
        "quark".into()
    } else if lower.contains("123pan.com/s/") || lower.contains("123684.com/s/") || lower.contains("123865.com/s/") {
        "123".into()
    } else if lower.contains("alipan.com/s/") || lower.contains("aliyundrive.com/s/") {
        "aliyun".into()
    } else if lower.contains("pan.baidu.com/s/") {
        "baidu".into()
    } else {
        String::new()
    }
}

fn source_item_to_candidate_row(
    source_id: &str,
    fallback_kind: &str,
    item: &SourceItem,
    now: DateTime<Utc>,
) -> Option<ResourceCandidateRow> {
    let title = if !item.title.trim().is_empty() {
        item.title.trim().to_owned()
    } else if !item.download_url.trim().is_empty() {
        item.download_url.trim().to_owned()
    } else {
        return None;
    };
    let dl_url = item.download_url.trim().to_owned();
    let dl_lower = dl_url.to_ascii_lowercase();
    let kind = if !item.source_kind.trim().is_empty() {
        item.source_kind.trim().to_ascii_lowercase()
    } else if dl_lower.starts_with("magnet:?") || dl_lower.starts_with("ed2k://") {
        "magnet".to_owned()
    } else if !fallback_kind.trim().is_empty() {
        fallback_kind.trim().to_ascii_lowercase()
    } else {
        "cloud_share".to_owned()
    };
    let provider = infer_provider_from_download_url(&dl_url, &item.provider);
    let info_hash = if !item.info_hash.trim().is_empty() {
        item.info_hash.trim().to_ascii_lowercase()
    } else {
        extract_magnet_btih(&dl_url)
    };
    let ed2k = if !item.ed2k.trim().is_empty() {
        item.ed2k.trim().to_owned()
    } else if dl_lower.starts_with("ed2k://") {
        dl_url.clone()
    } else {
        String::new()
    };
    let fingerprint = hexgate_sources::canonical_source_item_fingerprint(item, &kind);
    let parsed = parse_candidate(&CandidateIdentityInput {
        fingerprint: fingerprint.clone(),
        source_kind: kind.clone(),
        provider: provider.clone(),
        category: item.category.clone(),
        title: title.clone(),
        subtitle: item.subtitle.clone(),
        download_url: dl_url.clone(),
        ed2k: ed2k.clone(),
        imdb_id: item.imdb_id.clone(),
        douban_id: item.douban_id.clone(),
        tmdb_id: item.tmdb_id,
        season_hint: item.season,
        episode_hint: item.episode,
        size_bytes: item.size_bytes,
        seeders: item.seeders,
        download_factor: item.download_factor,
        hit_and_run: item.hit_and_run,
        files_hint: Vec::new(),
        ..Default::default()
    });
    let now_iso = now.to_rfc3339();
    let exp_iso = (now + ChronoDuration::days(14)).to_rfc3339();
    let published_at = (item.published_at > 0)
        .then(|| DateTime::from_timestamp(item.published_at, 0).map(|dt| dt.to_rfc3339()))
        .flatten();
    let requires_unlock = (item.requires_unlock
        && (dl_url.is_empty() || is_locked_dian115_reference(&dl_url)))
        || (!item.unlocked
            && (is_locked_dian115_reference(&dl_url)
                || is_locked_dian115_reference(&item.external_id)));
    let unlock_cost = if requires_unlock && !item.unlocked {
        item.unlock_cost
    } else {
        0
    };
    Some(ResourceCandidateRow {
        id: 0,
        fingerprint,
        source_instance_id: source_id.trim().to_owned(),
        source_kind: kind,
        provider,
        category: item.category.trim().to_owned(),
        external_id: item.external_id.trim().to_owned(),
        title,
        subtitle: item.subtitle.trim().to_owned(),
        compact_search_text: String::new(),
        detail_url: item.detail_url.trim().to_owned(),
        download_url: dl_url,
        receive_code: item.receive_code.trim().to_owned(),
        sha1: String::new(),
        ed2k,
        info_hash,
        imdb_id: item.imdb_id.trim().to_ascii_lowercase(),
        douban_id: item.douban_id.trim().to_owned(),
        tmdb_id: item.tmdb_id,
        size_bytes: item.size_bytes,
        seeders: item.seeders.map(i64::from),
        leechers: item.leechers.map(i64::from),
        download_factor: item.download_factor,
        hit_and_run: item.hit_and_run,
        requires_unlock,
        unlock_cost: i64::from(unlock_cost),
        published_at,
        observed_at: now_iso.clone(),
        parsed_json: serde_json::to_string(&parsed).unwrap_or_else(|_| "{}".into()),
        parse_version: 1,
        last_seen_at: now_iso.clone(),
        expires_at: Some(exp_iso),
        created_at: now_iso.clone(),
        updated_at: now_iso,
    })
}

fn candidate_input_to_persisted_row(
    source_id: &str,
    source_kind_fallback: &str,
    _media: &MediaItemRow,
    cand: &CandidateInput,
    now: DateTime<Utc>,
) -> ResourceCandidateRow {
    let dl_url = cand.download_url.trim().to_owned();
    let kind = if !cand.source_kind.trim().is_empty() {
        cand.source_kind.trim().to_ascii_lowercase()
    } else {
        source_kind_fallback.trim().to_ascii_lowercase()
    };
    let provider = if !cand.provider.trim().is_empty() {
        cand.provider.trim().to_owned()
    } else {
        infer_provider_from_download_url(&dl_url, source_kind_fallback)
    };
    let info_hash = if !cand.info_hash.trim().is_empty() {
        cand.info_hash.trim().to_ascii_lowercase()
    } else {
        extract_magnet_btih(&dl_url)
    };
    let ed2k = if !cand.ed2k.trim().is_empty() {
        cand.ed2k.trim().to_owned()
    } else if dl_url.to_ascii_lowercase().starts_with("ed2k://") {
        dl_url.clone()
    } else {
        String::new()
    };
    let fp = if !cand.fingerprint.trim().is_empty() {
        cand.fingerprint.trim().to_owned()
    } else {
        let mut hasher = Sha256::new();
        hasher.update(format!("{source_id}:{}:{dl_url}", cand.title.trim()).as_bytes());
        hex::encode(hasher.finalize())
    };
    // P1-21 + D3-P0-3: NEVER stamp unverified live search results with the current subscription's
    // `tmdb_id`/`imdb_id`/`douban_id`/`category`, while strictly preserving upstream candidate metadata!
    let parsed = parse_candidate(&CandidateIdentityInput {
        fingerprint: fp.clone(),
        source_kind: kind.clone(),
        provider: provider.clone(),
        category: cand.category.trim().to_owned(),
        title: cand.title.clone(),
        subtitle: cand.subtitle.trim().to_owned(),
        tmdb_id: cand.tmdb_id,
        imdb_id: cand.imdb_id.trim().to_owned(),
        douban_id: cand.douban_id.trim().to_owned(),
        size_bytes: cand.size_bytes,
        seeders: cand.seeders,
        download_factor: cand.download_factor,
        hit_and_run: cand.hit_and_run,
        files_hint: cand.files_hint.clone(),
        ..Default::default()
    });
    let now_iso = now.to_rfc3339();
    let exp_iso = (now + ChronoDuration::days(14)).to_rfc3339();
    let eff_source_id = if !cand.source_instance_id.trim().is_empty() {
        cand.source_instance_id.trim().to_owned()
    } else {
        source_id.trim().to_owned()
    };
    let requires_unlock = cand.requires_unlock
        || is_locked_dian115_reference(&dl_url)
        || is_locked_dian115_reference(&cand.external_id);
    let unlock_cost = i64::from(cand.unlock_cost);
    ResourceCandidateRow {
        id: 0,
        fingerprint: fp,
        source_instance_id: eff_source_id,
        source_kind: kind,
        provider,
        category: cand.category.trim().to_owned(),
        external_id: cand.external_id.trim().to_owned(),
        title: cand.title.trim().to_owned(),
        subtitle: cand.subtitle.trim().to_owned(),
        compact_search_text: String::new(),
        detail_url: String::new(),
        download_url: dl_url,
        receive_code: cand.receive_code.trim().to_owned(),
        sha1: String::new(),
        ed2k,
        info_hash,
        imdb_id: cand.imdb_id.trim().to_owned(),
        douban_id: cand.douban_id.trim().to_owned(),
        tmdb_id: cand.tmdb_id,
        size_bytes: cand.size_bytes,
        seeders: cand.seeders.map(i64::from),
        leechers: None,
        download_factor: cand.download_factor,
        hit_and_run: cand.hit_and_run,
        requires_unlock,
        unlock_cost,
        published_at: (!cand.published_at.trim().is_empty())
            .then(|| cand.published_at.trim().to_owned()),
        observed_at: now_iso.clone(),
        parsed_json: serde_json::to_string(&parsed).unwrap_or_else(|_| "{}".into()),
        parse_version: 1,
        last_seen_at: now_iso.clone(),
        expires_at: Some(exp_iso),
        created_at: now_iso.clone(),
        updated_at: now_iso,
    }
}

async fn load_wanted_next_search_map(
    state: &AppState,
    sub_id: i64,
) -> HashMap<i64, Option<DateTime<Utc>>> {
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id, next_search_at FROM subscription_wanted_items WHERE subscription_id = ?",
    )
    .bind(sub_id)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|(id, raw)| {
            let parsed = raw
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .and_then(parse_compat_timestamp);
            (id, parsed)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn advance_wanted_search_backoff(
    state: &AppState,
    sub_cfg: &SubscriptionConfig,
    media: &MediaItemRow,
    still_pending: &[SubscriptionWantedItemRow],
    next_search_map: &HashMap<i64, Option<DateTime<Utc>>>,
    did_active_search: bool,
    pt_rss_controlled: bool,
    earliest_wait_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) {
    let now_iso = now.to_rfc3339();
    let global_wait = earliest_wait_until.filter(|&wu| wu > now);
    for w in still_pending {
        let existing_next = next_search_map.get(&w.id).copied().flatten();
        let unit_due = existing_next.is_none_or(|t| t <= now);
        let sel = load_wanted_selection_state(&state.store, w.id)
            .await
            .ok()
            .flatten();
        let unit_wait = sel
            .as_ref()
            .and_then(|s| s.wait_until)
            .filter(|&wu| wu > now);
        let effective_wait = match (unit_wait, global_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let is_smart_waiting = matches!(w.status.as_str(), "waiting" | "awaiting_subtitles");
        let smart_target = if is_smart_waiting {
            let base = now + ChronoDuration::minutes(30);
            Some(effective_wait.map_or(base, |wu| base.min(wu)))
        } else {
            effective_wait
        };
        let needs_wait_clamp = smart_target
            .is_some_and(|target| existing_next.is_none_or(|cur| cur > target));
        if !did_active_search && !unit_due && !needs_wait_clamp {
            continue;
        }
        let next_attempts = if did_active_search && unit_due {
            w.search_attempts + 1
        } else {
            w.search_attempts
        };
        let mut next_at = if is_smart_waiting {
            // Smart-waiting / awaiting_subtitles units wake at min(now + 30m, wait_until) (Go pipeline.go:2204-2207).
            let base = now + ChronoDuration::minutes(30);
            effective_wait.map_or(base, |wu| base.min(wu))
        } else if pt_rss_controlled {
            now + ChronoDuration::hours(24)
        } else {
            let backoff_mins = next_attempts.clamp(1, 6) * 30;
            now + ChronoDuration::minutes(backoff_mins)
        };
        if let Some(sched) = schedule_next_search_at(
            now,
            &media.kind,
            &w.air_date,
            i64::from(sub_cfg.movie_release_grace_days),
        ) && sched > next_at
        {
            next_at = sched;
        }
        // Never push `next_search_at` past an active nearer `wait_until` deadline (Go pipeline.go:1104-1107).
        if let Some(wu) = effective_wait
            && wu < next_at
        {
            next_at = wu;
        }
        let next_iso = next_at.to_rfc3339();
        let _ = sqlx::query(
            "UPDATE subscription_wanted_items SET search_attempts = ?, next_search_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(next_attempts)
        .bind(&next_iso)
        .bind(&now_iso)
        .bind(w.id)
        .execute(state.store.pool())
        .await;
    }
}

async fn subscription_has_pending_upgrade_demand(
    state: &AppState,
    sub: &SubscriptionRow,
    wanted: &[SubscriptionWantedItemRow],
) -> bool {
    if !sub.upgrade_enabled {
        return false;
    }
    let fulfilled: Vec<&SubscriptionWantedItemRow> = wanted
        .iter()
        .filter(|w| w.in_scope && w.status == "fulfilled")
        .collect();
    if fulfilled.is_empty() {
        return false;
    }

    let mut eligible_states = Vec::new();
    for w in fulfilled {
        let sel = load_wanted_selection_state(&state.store, w.id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if sel.upgrade_pending || sel.phase.eq_ignore_ascii_case("locked") {
            continue;
        }
        eligible_states.push(sel);
    }
    if eligible_states.is_empty() {
        return false;
    }

    // Rule mode: honor the bound rule set's `upgrade_enabled`, `spec`, and `upgrade_ladder` cutoff.
    if sub.selection_mode.eq_ignore_ascii_case("rule")
        && let Some(rs_id) = sub.rule_set_id
        && rs_id > 0
        && let Ok(Some(rs)) = load_rule_set_by_id(&state.store, rs_id).await
    {
        if !rs.upgrade_enabled {
            return false;
        }
        return eligible_states.iter().any(|sel| {
            sel.current_quality
                .as_ref()
                .is_none_or(|q| !rule_upgrade_cutoff_reached(q, &rs.spec, &rs.upgrade_ladder))
        });
    }

    // Smart mode with an explicit per-subscription SmartPolicy override: honor its target resolution/source.
    if sub.selection_mode.eq_ignore_ascii_case("smart")
        && let Ok(Some(pref_row)) = state
            .store
            .get_user_preference("sub_smart_memory", &sub.id.to_string())
            .await
        && let Ok(policy) = serde_json::from_str::<SmartPolicy>(&pref_row.value_json)
    {
        if !policy.allow_upgrade {
            return false;
        }
        return eligible_states.iter().any(|sel| {
            sel.current_quality
                .as_ref()
                .is_none_or(|q| !target_met(&q.resolution, &q.source_tier, &policy))
        });
    }

    // Default/auto mode (D3-P2-3): require BOTH top resolution (2160p) AND top source tier (REMUX)
    // before concluding no upgrade demand remains, so 2160p WEB-DL -> 2160p BluRay/REMUX stays alive.
    for sel in &eligible_states {
        let at_top = sel.current_quality.as_ref().is_some_and(|q| {
            resolution_rank(&q.resolution) >= 4 && source_tier_rank(&q.source_tier) >= 5
        });
        if !at_top {
            return true;
        }
    }
    false
}

async fn subscription_has_active_part_followup(
    state: &AppState,
    wanted: &[SubscriptionWantedItemRow],
    now: DateTime<Utc>,
) -> bool {
    for w in wanted {
        if !w.in_scope || w.status != "fulfilled" {
            continue;
        }
        if let Ok(Some(sel)) = load_wanted_selection_state(&state.store, w.id).await
            && has_active_part_followup_window(&w.status, Some(&sel), now)
        {
            return true;
        }
    }
    false
}

fn is_hexpool_candidate_meta(source_instance_id: &str, source_kind: &str, provider: &str) -> bool {
    let is_hp = |s: &str| {
        let t = s.trim();
        t.eq_ignore_ascii_case("hexpool") || t.eq_ignore_ascii_case("hexpool_rapid")
    };
    is_hp(source_instance_id) || is_hp(source_kind) || is_hp(provider)
}

fn candidate_allowed_for_subscription(
    cfg: &HexgateConfig,
    sub: &SubscriptionRow,
    name_by_id: &HashMap<String, String>,
    bound_ids: &[String],
    source_instance_id: &str,
    source_kind: &str,
    provider: &str,
) -> bool {
    if is_hexpool_candidate_meta(source_instance_id, source_kind, provider) {
        return hexpool_allowed_for_subscription(cfg, sub);
    }
    if bound_ids.is_empty() {
        return true;
    }
    if source_allowed_by_bound(source_instance_id, source_kind, name_by_id, bound_ids) {
        return true;
    }
    if source_instance_id.trim().is_empty() && !provider.trim().is_empty() {
        return bound_ids
            .iter()
            .any(|tok| provider.trim().eq_ignore_ascii_case(tok.trim()));
    }
    false
}

fn filter_part_followup_plans_for_subscription(
    cfg: &HexgateConfig,
    sub: &SubscriptionRow,
    name_by_id: &HashMap<String, String>,
    plans: Vec<PartFollowupPlan>,
) -> Vec<PartFollowupPlan> {
    let bound_ids = parse_subscription_source_ids_ordered(&sub.source_ids_json);
    let mut out = Vec::with_capacity(plans.len());
    for mut plan in plans {
        if !plan.candidates.is_empty() {
            plan.candidates.retain(|c| {
                candidate_allowed_for_subscription(
                    cfg,
                    sub,
                    name_by_id,
                    &bound_ids,
                    &c.source_instance_id,
                    &c.source_kind,
                    &c.provider,
                )
            });
            if plan.candidates.is_empty() {
                continue;
            }
            plan.candidate_fingerprints = plan
                .candidates
                .iter()
                .map(|c| c.fingerprint.clone())
                .filter(|fp| !fp.trim().is_empty())
                .collect();
            if let Some(first) = plan.candidates.first() {
                plan.candidate_fingerprint = first.fingerprint.clone();
                if !first.title.trim().is_empty() {
                    plan.candidate_title = first.title.clone();
                }
            }
        }
        out.push(plan);
    }
    out
}

/// Dispatch detected variety / multi-part follow-up plans (`Part1/2/3/上/中/下`) by staging each
/// fulfilled unit into `part_followup` mode and routing the missing-part candidate through
/// `execute_subscription_dispatch_with_options`, rolling back cleanly on failure (D3-P2-1).
pub(crate) async fn dispatch_part_followup_plans_for_subscription(
    state: &AppState,
    sub_id: i64,
    media: &MediaItemRow,
    plans: &[PartFollowupPlan],
    candidates: &[CandidateInput],
    pref: &QualityPreference,
    now: DateTime<Utc>,
) -> usize {
    if plans.is_empty() {
        return 0;
    }

    let cfg = state.config_snapshot();
    let (_, name_by_id) = plugin_instance_name_map(&cfg);
    let sub_opt = state.store.get_subscription(sub_id).await.ok().flatten();
    let bound_ids = sub_opt
        .as_ref()
        .map(|s| parse_subscription_source_ids_ordered(&s.source_ids_json))
        .unwrap_or_default();
    let cand_allowed = |src_id: &str, src_kind: &str, provider: &str| -> bool {
        if let Some(sub) = sub_opt.as_ref() {
            candidate_allowed_for_subscription(
                &cfg,
                sub,
                &name_by_id,
                &bound_ids,
                src_id,
                src_kind,
                provider,
            )
        } else if is_hexpool_candidate_meta(src_id, src_kind, provider) {
            cfg.hexpool.enabled
                && !cfg.hexpool.pool_url.trim().is_empty()
                && !cfg.hexpool.node_token.trim().is_empty()
        } else {
            true
        }
    };

    let mut cand_by_fp: HashMap<String, CandidateInput> = HashMap::new();
    for c in candidates {
        if !c.fingerprint.trim().is_empty()
            && cand_allowed(&c.source_instance_id, &c.source_kind, &c.provider)
        {
            cand_by_fp
                .entry(c.fingerprint.trim().to_owned())
                .or_insert_with(|| c.clone());
        }
    }

    let missing_any_fp = plans.iter().any(|p| {
        if !p.candidates.is_empty() {
            return false;
        }
        if !p.candidate_fingerprints.is_empty() {
            p.candidate_fingerprints
                .iter()
                .map(|fp| fp.trim())
                .filter(|fp| !fp.is_empty())
                .any(|fp| !cand_by_fp.contains_key(fp))
        } else {
            let fp = p.candidate_fingerprint.trim();
            !fp.is_empty() && !cand_by_fp.contains_key(fp)
        }
    });
    if missing_any_fp
        && let Ok(rows) = state
            .store
            .list_candidates_for_media(
                &hexgate_db::MediaCandidateFilter {
                    tmdb_id: media.tmdb_id,
                    imdb_id: media.imdb_id.clone(),
                    douban_id: media.douban_id.clone(),
                    titles: vec![media.title.clone(), media.original_title.clone()],
                    now_iso: Some(now.to_rfc3339()),
                },
                200,
            )
            .await
    {
        for row in rows {
            if !row.fingerprint.trim().is_empty()
                && cand_allowed(&row.source_instance_id, &row.source_kind, &row.provider)
            {
                cand_by_fp
                    .entry(row.fingerprint.trim().to_owned())
                    .or_insert_with(|| CandidateInput::from(&row));
            }
        }
    }

    // Wave 20 D3-P1-3: Preserve the complete candidate set per `(wanted_id, missing_part_num)`
    // (using `plan.candidates`, falling back to `plan.candidate_fingerprints` / `candidate_fingerprint`
    // for legacy callers) and deduplicate so `execute_subscription_dispatch_with_options` performs
    // unified rule evaluation and automatic failover across all candidates for the missing part.
    struct MergedPartFollowupGroup {
        wanted_id: i64,
        missing_part_num: i32,
        fulfilled_parts: Vec<i32>,
        candidate_title: String,
        candidates: Vec<CandidateInput>,
        seen_fps: HashSet<String>,
    }

    let mut groups: Vec<MergedPartFollowupGroup> = Vec::new();
    let mut group_idx_by_key: HashMap<(i64, i32), usize> = HashMap::new();

    for plan in plans {
        let mut plan_cands: Vec<CandidateInput> = Vec::new();
        if !plan.candidates.is_empty() {
            plan_cands.extend(
                plan.candidates
                    .iter()
                    .filter(|c| cand_allowed(&c.source_instance_id, &c.source_kind, &c.provider))
                    .cloned(),
            );
        } else {
            let mut fps: Vec<&str> = plan
                .candidate_fingerprints
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            let primary_fp = plan.candidate_fingerprint.trim();
            if !primary_fp.is_empty() && !fps.contains(&primary_fp) {
                fps.push(primary_fp);
            }
            for fp in fps {
                if let Some(c) = cand_by_fp.get(fp) {
                    plan_cands.push(c.clone());
                }
            }
        }
        if plan_cands.is_empty() {
            continue;
        }

        let key = (plan.wanted_id, plan.missing_part_num);
        let grp = if let Some(&idx) = group_idx_by_key.get(&key) {
            let g = &mut groups[idx];
            g.fulfilled_parts = merge_unique_parts(&g.fulfilled_parts, &plan.fulfilled_parts);
            g
        } else {
            let idx = groups.len();
            group_idx_by_key.insert(key, idx);
            groups.push(MergedPartFollowupGroup {
                wanted_id: plan.wanted_id,
                missing_part_num: plan.missing_part_num,
                fulfilled_parts: plan.fulfilled_parts.clone(),
                candidate_title: plan.candidate_title.clone(),
                candidates: Vec::new(),
                seen_fps: HashSet::new(),
            });
            &mut groups[idx]
        };

        for cand in plan_cands {
            let fp = cand.fingerprint.trim().to_owned();
            if !fp.is_empty() && !grp.seen_fps.insert(fp) {
                continue;
            }
            grp.candidates.push(cand);
        }
    }

    let mut total_dispatched = 0usize;
    let mut dispatched_wanted_ids = HashSet::new();

    for group in groups {
        if dispatched_wanted_ids.contains(&group.wanted_id) || group.candidates.is_empty() {
            continue;
        }
        let Ok(wanted_rows) = state.store.list_wanted_items(sub_id).await else {
            continue;
        };
        let Some(mut w) = wanted_rows.into_iter().find(|r| r.id == group.wanted_id) else {
            continue;
        };
        if !w.in_scope || w.status != "fulfilled" {
            continue;
        }
        let prev_sel = load_wanted_selection_state(&state.store, w.id)
            .await
            .ok()
            .flatten();
        if !has_active_part_followup_window(&w.status, prev_sel.as_ref(), now) {
            continue;
        }
        if prev_sel
            .as_ref()
            .is_some_and(|s| has_part_num(&s.fulfilled_parts, group.missing_part_num))
        {
            continue;
        }

        let mut staged_sel = prev_sel.clone().unwrap_or_default();
        let existing_parts = merge_unique_parts(&staged_sel.fulfilled_parts, &group.fulfilled_parts);
        staged_sel.phase = "part_followup".into();
        staged_sel.reason = format!(
            "同集分片追更：补抓 Part{}（已有 {}）",
            group.missing_part_num,
            format_part_list_label(&existing_parts)
        );
        staged_sel.fulfilled_parts = existing_parts;
        staged_sel.active_part_nums = vec![group.missing_part_num];
        staged_sel.part_followup_pending = true;

        if save_wanted_selection_state(&state.store, w.id, Some(&staged_sel))
            .await
            .is_err()
        {
            continue;
        }
        let prev_updated = w.updated_at.clone();
        w.status = "wanted".into();
        w.updated_at = now.to_rfc3339();
        if state.store.upsert_wanted_item(&w).await.is_err() {
            let _ = save_wanted_selection_state(&state.store, w.id, prev_sel.as_ref()).await;
            continue;
        }

        let scope_key = hexgate_subscription::episode_claim_scope_key(sub_id, w.season_number);
        let _ = state
            .store
            .release_episode_claim(&scope_key, w.episode_number)
            .await;
        if media.tmdb_id > 0 {
            let legacy_scope = format!("tmdb:{}:s{}", media.tmdb_id, w.season_number);
            let _ = state
                .store
                .release_episode_claim(&legacy_scope, w.episode_number)
                .await;
        }

        match execute_subscription_dispatch_with_options(
            state,
            sub_id,
            media.tmdb_id,
            &group.candidates,
            pref,
            Some(w.id),
            true,
        )
        .await
        {
            Ok(outcome) if outcome.delivered_count > 0 => {
                dispatched_wanted_ids.insert(group.wanted_id);
                total_dispatched += outcome.delivered_count;
                let delivered_title = outcome
                    .deliveries
                    .iter()
                    .find(|d| {
                        !d.status.eq_ignore_ascii_case("failed")
                            && !d.status.eq_ignore_ascii_case("skipped")
                            && !d.title.trim().is_empty()
                    })
                    .map(|d| d.title.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| group.candidate_title.clone());
                let summary = format!(
                    "发现同集缺失分片（Part{}），已自动启动分片追更（{} 单元）: {}",
                    group.missing_part_num, outcome.delivered_count, delivered_title
                );
                let _ = state
                    .store
                    .record_subscription_activity(&SubscriptionActivityRow {
                        subscription_id: sub_id,
                        wanted_item_id: Some(w.id),
                        event_type: "episode_part_followup_dispatched".into(),
                        summary: summary.clone(),
                        ..Default::default()
                    })
                    .await;
                state.emit_topic_event(
                    "subscriptions",
                    json!({
                        "subscription_id": sub_id,
                        "part_followup_dispatched": outcome.delivered_count,
                        "missing_part_num": group.missing_part_num,
                    }),
                );
            }
            res => {
                if let Err(e) = res {
                    warn!(
                        subscription_id = sub_id,
                        wanted_id = w.id,
                        missing_part = group.missing_part_num,
                        error = %e,
                        "multi-part follow-up dispatch failed; rolling back fulfilled unit"
                    );
                }
                w.status = "fulfilled".into();
                w.updated_at = prev_updated;
                let _ = state.store.upsert_wanted_item(&w).await;
                let _ = save_wanted_selection_state(&state.store, w.id, prev_sel.as_ref()).await;
            }
        }
    }

    total_dispatched
}

/// Periodic active subscription sweep (P1-19):
/// 1. Recover stuck deliveries safely (protecting active attempts and non-terminal pipeline jobs).
/// 2. Sweep pinned cloud shares across active subscriptions.
/// 3. Strictly filter to DUE subscriptions (fixing the inverted `!due_ids.is_empty()` guard:
///    when 0 subscriptions are due, do NOT fall back to searching ALL subscriptions!), plus
///    due quality-upgrade (`washing`/洗版) subscriptions.
/// 4. Respect per-subscription `source_ids`, `pt_search_mode`, `source_order`, HexPool sources,
///    and stored candidate pools; persist fetched candidates into `resource_candidates` and update
///    `search_attempts` / `next_search_at` backoff so PT sites are never spammed.
pub(crate) async fn run_subscription_sweep(state: &AppState) -> usize {
    let cfg = state.config_snapshot();
    let sub_cfg = cfg.subscription.clone();
    if !sub_cfg.enabled {
        return 0;
    }

    let now = Utc::now();

    // 1. Recover genuinely stuck deliveries (safe against active attempts & non-terminal pipelines).
    let orchestrator = PostDeliveryOrchestrator::new(state.store.clone(), sub_cfg.clone());
    match orchestrator
        .recover_stuck_deliveries(DEFAULT_STUCK_DELIVERY_MINS, now)
        .await
    {
        Ok(rep)
            if rep.expired_claims_released > 0
                || rep.stuck_attempts_recovered > 0
                || rep.orphaned_grabbed_recovered > 0 =>
        {
            state.emit_system_log(
                "warn",
                "subscription",
                format!(
                    "订阅巡检卡死恢复：释放过期占坑 {}、回收卡死尝试 {}、重置孤儿单元 {}",
                    rep.expired_claims_released,
                    rep.stuck_attempts_recovered,
                    rep.orphaned_grabbed_recovered
                ),
                Some(json!(rep)),
            );
        }
        Ok(_) => {}
        Err(e) => warn!(error = %e, "subscription sweep recover_stuck_deliveries failed"),
    }

    // 2. Progress pinned cloud shares across all active subscriptions.
    let watcher = PinnedShareWatcher::new(state.store.clone());
    let fetcher = ServerShareListFetcher {
        state: state.clone(),
    };
    let transfer = ServerShareTransferBackend {
        state: state.clone(),
    };
    match watcher
        .watch_all_active_subscriptions(&fetcher, &transfer, false, now)
        .await
    {
        Ok(reports) => {
            for rep in reports
                .into_iter()
                .filter(|r| r.transferred_units > 0 || r.expired_shares > 0)
            {
                state.emit_system_log(
                    "info",
                    "subscription",
                    format!(
                        "订阅 #{} 固定分享追踪：转存 {} 单元、失效 {} 条",
                        rep.subscription_id, rep.transferred_units, rep.expired_shares
                    ),
                    Some(json!(rep)),
                );
                state.emit_topic_event("subscriptions", json!({ "pinned_share_watch": rep }));
            }
        }
        Err(e) => warn!(error = %e, "subscription sweep watch_all_active_subscriptions failed"),
    }

    let due_limit = if sub_cfg.search_groups_per_tick > 0 {
        sub_cfg.search_groups_per_tick as i64
    } else {
        100
    };
    let due_ids: HashSet<i64> = state
        .store
        .list_due_subscription_ids(due_limit)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut subs = match state.store.list_subscriptions().await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(error = %e, "subscription sweep failed to list subscriptions");
            return 0;
        }
    };

    // ADR-056 Phase 5: Prioritize subscriptions that users are actively watching in Lux.
    if let Some(catalog) = state.host_catalog()
        && !subs.is_empty()
    {
        let mut tmdb_by_media_item: HashMap<i64, i64> = HashMap::new();
        let mut tmdb_ids: Vec<i64> = Vec::new();
        for sub in &subs {
            if (sub.status == "active" || (sub.status == "completed" && sub.upgrade_enabled))
                && !tmdb_by_media_item.contains_key(&sub.media_item_id)
                && let Ok(Some(media)) = state.store.get_media_item(sub.media_item_id).await
                && media.tmdb_id > 0
            {
                tmdb_by_media_item.insert(sub.media_item_id, media.tmdb_id);
                tmdb_ids.push(media.tmdb_id);
            }
        }
        if !tmdb_ids.is_empty()
            && let Ok(activity_map) = catalog.watch_activity_by_tmdb_ids(&tmdb_ids).await
            && !activity_map.is_empty()
        {
            hexgate_subscription::prioritize_subscriptions_by_watch_activity(
                &mut subs,
                &tmdb_by_media_item,
                &activity_map,
                now.timestamp(),
            );
        }
    }

    let (_, name_by_id) = plugin_instance_name_map(&cfg);
    let pref = QualityPreference::default();
    let part_opts = PartFollowupOptions::default();
    let mut total_delivered = 0usize;

    for sub in subs
        .into_iter()
        .filter(|s| s.status == "active" || (s.status == "completed" && s.upgrade_enabled))
    {
        let is_due = due_ids.contains(&sub.id);
        let upgrade_pref_key = format!("sub_upgrade_next:{}", sub.id);
        let upgrade_due = if !is_due && sub.upgrade_enabled {
            let next_up = state
                .store
                .get_user_preference(SCHEDULER_META_USER_KEY, &upgrade_pref_key)
                .await
                .ok()
                .flatten()
                .and_then(|r| parse_compat_timestamp(r.value_json.trim().trim_matches('"')));
            next_up.is_none_or(|t| t <= now)
        } else {
            false
        };

        let part_followup_due = if !is_due && !upgrade_due && sub.status == "active" {
            let pre_wanted = state
                .store
                .list_wanted_items(sub.id)
                .await
                .unwrap_or_default();
            subscription_has_active_part_followup(state, &pre_wanted, now).await
        } else {
            false
        };

        // P1-19(a): NEVER fall back to searching ALL subscriptions when `due_ids` is empty!
        // Include active subscriptions with open variety part-followup windows.
        if !is_due && !upgrade_due && !part_followup_due {
            continue;
        }

        // 3. Reconcile against Emby shadow (movies & TV via StoreEmbyShadowLookup) BEFORE gap/candidate eval.
        if let Err(e) = state
            .subscription
            .reconcile_subscription_with_shadow(sub.id)
            .await
        {
            warn!(
                subscription_id = sub.id,
                error = %e,
                "subscription sweep reconcile_subscription_with_shadow failed"
            );
        }

        let Ok(Some(media)) = state.store.get_media_item(sub.media_item_id).await else {
            continue;
        };
        let wanted = state
            .store
            .list_wanted_items(sub.id)
            .await
            .unwrap_or_default();

        // Keep schedule obligations / movie release phases up to date.
        let seasons = state
            .store
            .list_media_seasons(media.id)
            .await
            .unwrap_or_default();
        let _ = sync_schedule_obligations(
            &state.store,
            &sub,
            &media,
            &seasons,
            &wanted,
            i64::from(sub_cfg.movie_release_grace_days),
            now,
        )
        .await;

        let gaps = state
            .subscription
            .compute_gaps(sub.id)
            .await
            .unwrap_or_default();
        let has_upgrade_demand =
            subscription_has_pending_upgrade_demand(state, &sub, &wanted).await;
        let has_part_followup = subscription_has_active_part_followup(state, &wanted, now).await;
        if gaps.is_empty() && !has_upgrade_demand && !has_part_followup {
            continue;
        }

        let pending_wanted: Vec<SubscriptionWantedItemRow> = wanted
            .iter()
            .filter(|w| {
                w.in_scope && matches!(w.status.as_str(), "wanted" | "waiting" | "awaiting_subtitles")
            })
            .cloned()
            .collect();
        let next_search_map = load_wanted_next_search_map(state, sub.id).await;

        // P1-19(c): Select sources honoring `sub.source_ids_json`, `source_order`, and `pt_search_mode`!
        let ordered_sources = select_ordered_sources_for_subscription(state, &cfg, &sub);
        let allow_pt =
            should_query_pt_sources(&sub_cfg, false, &pending_wanted, &next_search_map, now);
        let allow_hexpool = hexpool_allowed_for_subscription(&cfg, &sub);

        let distinct_seasons: Vec<Option<i32>> = {
            let mut set: BTreeSet<i32> = gaps
                .iter()
                .filter_map(|g| (g.season_number > 0).then_some(g.season_number as i32))
                .collect();
            if set.is_empty() && (has_upgrade_demand || has_part_followup) {
                for w in wanted.iter().filter(|w| w.status == "fulfilled" && w.season_number > 0) {
                    set.insert(w.season_number as i32);
                }
            }
            if set.is_empty() {
                vec![None]
            } else {
                set.into_iter().map(Some).collect()
            }
        };

        let mut candidates: Vec<CandidateInput> = Vec::new();
        let mut seen_fps: HashSet<String> = HashSet::new();
        let mut to_persist: Vec<ResourceCandidateRow> = Vec::new();
        let mut has_non_pt_source = false;
        let mut queried_pt = false;
        let mut queried_non_pt = false;

        let hp_pos = hexpool_source_order_position(&cfg, &sub);
        let mut hexpool_searched = false;
        let push_hexpool = |hp_items: Vec<(String, CandidateInput, ResourceCandidateRow)>,
                                candidates: &mut Vec<CandidateInput>,
                                seen_fps: &mut HashSet<String>,
                                to_persist: &mut Vec<ResourceCandidateRow>| {
            for (_, cand, row) in hp_items {
                if seen_fps.insert(cand.fingerprint.clone()) {
                    candidates.push(cand);
                    to_persist.push(row);
                }
            }
        };

        for (src_idx, src) in ordered_sources.iter().enumerate() {
            if allow_hexpool && !hexpool_searched && hp_pos.is_some_and(|p| p <= src_idx) {
                hexpool_searched = true;
                let hp_items = search_hexpool_candidates_for_media(&cfg, &media).await;
                push_hexpool(hp_items, &mut candidates, &mut seen_fps, &mut to_persist);
            }
            let is_pt = is_pt_source_kind(src.kind());
            if is_pt {
                if !allow_pt {
                    continue;
                }
            } else {
                has_non_pt_source = true;
            }

            for season in &distinct_seasons {
                let query = SearchQuery {
                    keyword: media.title.clone(),
                    tmdb_id: (media.tmdb_id > 0).then_some(media.tmdb_id),
                    imdb_id: (!media.imdb_id.trim().is_empty()).then_some(media.imdb_id.clone()),
                    media_type: media.kind.clone(),
                    season: *season,
                    episode: None,
                };
                match tokio::time::timeout(SOURCE_FETCH_TIMEOUT, src.search(&query)).await {
                    Ok(Ok(found)) => {
                        // Only mark queried on an actual successful search response so timeouts
                        // or transient errors never burn one-shot `initial_then_rss` budgets.
                        if is_pt {
                            queried_pt = true;
                        } else {
                            queried_non_pt = true;
                        }
                        for mut c in found {
                            if c.source_instance_id.trim().is_empty() {
                                c.source_instance_id = src.id().to_owned();
                            }
                            let row = candidate_input_to_persisted_row(
                                src.id(),
                                src.kind(),
                                &media,
                                &c,
                                now,
                            );
                            let fp = if !c.fingerprint.trim().is_empty() {
                                c.fingerprint.clone()
                            } else {
                                row.fingerprint.clone()
                            };
                            if seen_fps.insert(fp) {
                                candidates.push(c);
                                to_persist.push(row);
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        warn!(source = src.id(), ?season, error = %e, "subscription source search failed");
                    }
                    Err(_) => {
                        warn!(
                            source = src.id(),
                            ?season,
                            timeout_secs = SOURCE_FETCH_TIMEOUT.as_secs(),
                            "subscription source search timed out"
                        );
                    }
                }
            }
        }

        if allow_hexpool && !hexpool_searched {
            let hp_items = search_hexpool_candidates_for_media(&cfg, &media).await;
            push_hexpool(hp_items, &mut candidates, &mut seen_fps, &mut to_persist);
        }

        if !to_persist.is_empty()
            && let Err(e) = state
                .store
                .upsert_resource_candidates_batch(&to_persist)
                .await
        {
            warn!(subscription_id = sub.id, error = %e, "failed to persist sweep candidates");
        }

        // Also include existing stored `resource_candidates` (e.g. from passive RSS/feed polls)
        // filtered strictly by `sub.source_ids_json` so `rss_only` / `initial_then_rss` subs still
        // evaluate passively ingested candidates without making active PT search hits!
        let bound_ids = parse_subscription_source_ids_ordered(&sub.source_ids_json);
        let stored_rows = state
            .store
            .list_candidates_for_media(
                &hexgate_db::MediaCandidateFilter {
                    tmdb_id: media.tmdb_id,
                    imdb_id: media.imdb_id.clone(),
                    douban_id: media.douban_id.clone(),
                    titles: vec![media.title.clone(), media.original_title.clone()],
                    now_iso: Some(now.to_rfc3339()),
                },
                200,
            )
            .await
            .unwrap_or_default();
        for row in stored_rows {
            if !candidate_allowed_for_subscription(
                &cfg,
                &sub,
                &name_by_id,
                &bound_ids,
                &row.source_instance_id,
                &row.source_kind,
                &row.provider,
            ) {
                continue;
            }
            if seen_fps.insert(row.fingerprint.clone()) {
                candidates.push(CandidateInput::from(&row));
            }
        }

        if !candidates.is_empty() {
            match execute_subscription_dispatch(state, sub.id, media.tmdb_id, &candidates, &pref)
                .await
            {
                Ok(outcome) => {
                    total_delivered += outcome.delivered_count;
                    if outcome.delivered_count > 0 || outcome.failed_count > 0 {
                        info!(
                            subscription_id = sub.id,
                            delivered = outcome.delivered_count,
                            failed = outcome.failed_count,
                            "subscription sweep dispatched candidates"
                        );
                    }
                }
                Err(e) => {
                    warn!(subscription_id = sub.id, error = %e, "subscription sweep dispatch failed")
                }
            }
        }

        // D3-P2-1: Scan & dispatch variety/multi-part follow-up plans (`Part1/2/3/上/中/下`)
        // using both newly persisted candidates and stored DB candidates, strictly filtered by
        // `sub.source_ids_json` and `cfg.hexpool` enablement.
        if has_part_followup
            && let Ok(plans) = watcher
                .scan_part_followup_for_subscription(sub.id, &[], &part_opts, now)
                .await
        {
            let plans =
                filter_part_followup_plans_for_subscription(&cfg, &sub, &name_by_id, plans);
            if !plans.is_empty() {
                debug!(
                    subscription_id = sub.id,
                    part_plans = plans.len(),
                    "subscription sweep dispatching multi-part follow-up candidates"
                );
                let pf_delivered = dispatch_part_followup_plans_for_subscription(
                    state,
                    sub.id,
                    &media,
                    &plans,
                    &candidates,
                    &pref,
                    now,
                )
                .await;
                total_delivered += pf_delivered;
            }
        }

        // Advance search_attempts & next_search_at backoff for remaining pending wanted units
        // (matching Go `pipeline.go:1062-1120`) so `initial_then_rss` won't re-hit PT sites!
        let still_pending: Vec<SubscriptionWantedItemRow> = state
            .store
            .list_wanted_items(sub.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|w| {
                w.in_scope
                    && matches!(w.status.as_str(), "wanted" | "waiting" | "awaiting_subtitles")
            })
            .collect();
        if !still_pending.is_empty() {
            let did_active = queried_pt || queried_non_pt;
            let pt_rss_controlled =
                !has_non_pt_source && sub_cfg.effective_pt_search_mode() != "always_active";
            advance_wanted_search_backoff(
                state,
                &sub_cfg,
                &media,
                &still_pending,
                &next_search_map,
                did_active,
                pt_rss_controlled,
                None,
                now,
            )
            .await;
        }
        if upgrade_due {
            let next_up_at = (now + ChronoDuration::hours(6)).to_rfc3339();
            let _ = state
                .store
                .put_user_preference(SCHEDULER_META_USER_KEY, &upgrade_pref_key, &next_up_at)
                .await;
        }
    }
    total_delivered
}

/// Go-parity tiered TMDB metadata refresh cadence (`internal/subscription/media_service.go`):
/// airing TV = 12h, upcoming/unreleased = 24h, ended/released = 14d.
pub(crate) fn compute_next_metadata_refresh(
    now: DateTime<Utc>,
    kind: &str,
    status: &str,
    release_date: &str,
) -> DateTime<Utc> {
    let st = status.trim().to_ascii_lowercase();
    if kind.eq_ignore_ascii_case("tv")
        && matches!(
            st.as_str(),
            "returning series" | "in production" | "planned"
        )
    {
        return now + ChronoDuration::hours(12);
    }
    let rd = release_date.trim();
    if !rd.is_empty()
        && let Ok(parsed_date) = chrono::NaiveDate::parse_from_str(rd, "%Y-%m-%d")
        && parsed_date > now.date_naive()
    {
        return now + ChronoDuration::hours(24);
    }
    if matches!(
        st.as_str(),
        "planned" | "post production" | "in production" | "rumored"
    ) {
        return now + ChronoDuration::hours(24);
    }
    now + ChronoDuration::days(14)
}

/// Refresh TMDB metadata & episode schedules for due subscriptions (P1-19 / Go `RefreshDueMetadata`).
pub(crate) async fn run_refresh_due_metadata(state: &AppState, force_all: bool) -> Result<usize> {
    let Some(tmdb) = state.shared_tmdb_client() else {
        return Ok(0);
    };
    run_refresh_due_metadata_with_client(state, &tmdb, force_all, Utc::now()).await
}

pub(crate) async fn run_refresh_due_metadata_with_client(
    state: &AppState,
    tmdb: &TmdbClient,
    force_all: bool,
    now: DateTime<Utc>,
) -> Result<usize> {
    let subs = state.store.list_subscriptions().await?;
    if subs.is_empty() {
        return Ok(0);
    }

    let sub_cfg = state.config.read().subscription.clone();
    let grace_days = i64::from(sub_cfg.movie_release_grace_days);
    let mut refreshed_media_ids: HashSet<i64> = HashSet::new();
    let mut refreshed_subs = 0usize;

    for sub in subs {
        if sub.status == "paused" {
            continue;
        }
        if !force_all && sub.status != "active" {
            continue;
        }
        let Some(media) = state.store.get_media_item(sub.media_item_id).await? else {
            continue;
        };
        if media.tmdb_id <= 0 {
            continue;
        }

        if !force_all && !refreshed_media_ids.contains(&media.id) {
            let next_refresh: Option<String> = sqlx::query_scalar(
                "SELECT next_refresh_at FROM media_items WHERE id = ? LIMIT 1",
            )
            .bind(media.id)
            .fetch_optional(state.store.pool())
            .await
            .ok()
            .flatten()
            .flatten();
            if let Some(ref nr_str) = next_refresh
                && !nr_str.trim().is_empty()
                && let Some(nr_dt) = parse_compat_timestamp(nr_str)
                && nr_dt > now
            {
                continue;
            }
        }

        let details = match tmdb
            .fetch_subscription_details(&media.kind, media.tmdb_id)
            .await
        {
            Ok(d) => d,
            Err(e) => {
                warn!(
                    subscription_id = sub.id,
                    tmdb_id = media.tmdb_id,
                    error = %e,
                    "RefreshDueMetadata TMDB fetch failed"
                );
                continue;
            }
        };

        let next_refresh_at =
            compute_next_metadata_refresh(now, &media.kind, &details.status, &details.release_date)
                .to_rfc3339();
        let now_iso = now.to_rfc3339();

        let updated_media = MediaItemRow {
            id: media.id,
            kind: media.kind.clone(),
            tmdb_id: media.tmdb_id,
            imdb_id: if !details.imdb_id.trim().is_empty() {
                details.imdb_id.clone()
            } else {
                media.imdb_id.clone()
            },
            douban_id: media.douban_id.clone(),
            title: if !details.title.trim().is_empty() {
                details.title.clone()
            } else {
                media.title.clone()
            },
            original_title: if !details.original_title.trim().is_empty() {
                details.original_title.clone()
            } else {
                media.original_title.clone()
            },
            year: details
                .year
                .map(i64::from)
                .filter(|&y| y > 0)
                .unwrap_or(media.year),
            status: if !details.status.trim().is_empty() {
                details.status.clone()
            } else {
                media.status.clone()
            },
            release_date: if !details.release_date.trim().is_empty() {
                details.release_date.clone()
            } else {
                media.release_date.clone()
            },
            poster_path: if !details.poster_path.trim().is_empty() {
                details.poster_path.clone()
            } else {
                media.poster_path.clone()
            },
            backdrop_path: if !details.backdrop_path.trim().is_empty() {
                details.backdrop_path.clone()
            } else {
                media.backdrop_path.clone()
            },
            created_at: media.created_at.clone(),
            updated_at: now_iso.clone(),
        };
        let _ = state.store.upsert_media_item(&updated_media).await;
        let _ = sqlx::query(
            "UPDATE media_items SET metadata_refreshed_at = ?, next_refresh_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&now_iso)
        .bind(&next_refresh_at)
        .bind(&now_iso)
        .bind(media.id)
        .execute(state.store.pool())
        .await;

        let seasons: Vec<MediaSeasonRow> = details
            .seasons
            .iter()
            .map(|s| MediaSeasonRow {
                id: 0,
                media_item_id: media.id,
                season_number: s.season_number as i64,
                name: s.name.clone(),
                air_date: s.air_date.clone(),
                episode_count: s.episode_count.max(s.episodes.len() as i32) as i64,
                episodes_json: serde_json::to_string(&s.episodes)
                    .unwrap_or_else(|_| "[]".into()),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .collect();
        if !seasons.is_empty() {
            let _ = state.store.upsert_media_seasons(media.id, &seasons).await;
        }
        refreshed_media_ids.insert(media.id);

        let meta = MediaIdentityMeta::from_tmdb_subscription_details(&details);
        let _ = state
            .subscription
            .save_subscription_identity_meta(sub.id, &meta)
            .await;
        let _ = state
            .subscription
            .reconcile_subscription_with_shadow(sub.id)
            .await;
        if let Ok(wanted) = state.store.list_wanted_items(sub.id).await {
            let persisted_seasons = state
                .store
                .list_media_seasons(media.id)
                .await
                .unwrap_or(seasons);
            let _ = sync_schedule_obligations(
                &state.store,
                &sub,
                &updated_media,
                &persisted_seasons,
                &wanted,
                grace_days,
                now,
            )
            .await;
        }
        refreshed_subs += 1;
    }

    if refreshed_subs > 0 {
        state.emit_topic_event(
            "subscriptions",
            json!({ "metadata_refreshed": refreshed_subs }),
        );
    }
    Ok(refreshed_subs)
}

/// 26th background worker (P1-19 / Go `subscription_runtime.go:2599-2607`):
/// hourly `RefreshDueMetadata` loop shutting down cleanly on cooperative cancellation.
async fn run_subscription_metadata_refresh_loop(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
    registry: SchedulerJobRegistry,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel_rx) => {
                debug!("subscription hourly metadata refresh worker exited cleanly");
                break;
            }
            _ = tick.tick() => {
                let (sub_enabled, sched_enabled) = {
                    let cfg = state.config.read();
                    (
                        cfg.subscription.enabled,
                        cfg.subscription.effective_scheduler_enabled(),
                    )
                };
                if !sub_enabled || !sched_enabled {
                    continue;
                }
                let _guard = registry.begin("subscription_metadata_refresh");
                match run_refresh_due_metadata(&state, false).await {
                    Ok(n) if n > 0 => {
                        debug!(refreshed = n, "hourly RefreshDueMetadata updated due subscriptions");
                    }
                    Ok(_) => {}
                    Err(e) => {
                        warn!(error = %e, "hourly RefreshDueMetadata failed");
                    }
                }
            }
        }
    }
}

pub(crate) async fn run_pt_delivery_cycle_inner(state: &AppState) {
    let sub_cfg = state.config.read().subscription.clone();
    let scheduler_active = sub_cfg.enabled && sub_cfg.effective_scheduler_enabled();
    let orchestrator = PostDeliveryOrchestrator::new(state.store.clone(), sub_cfg);
    let pt_backend = ServerPtDeliveryBackend {
        state: state.clone(),
    };
    let now = Utc::now();

    if !scheduler_active {
        match orchestrator.poll_pt_cleanup_pending_only(&pt_backend).await {
            Ok(rep) => {
                if rep.seed_cleaned > 0 {
                    state.emit_system_log(
                        "info",
                        "subscription",
                        format!(
                            "保种清理巡检（调度暂停期间继续收敛）：已清理 {}",
                            rep.seed_cleaned
                        ),
                        Some(json!(rep)),
                    );
                    state.emit_topic_event("subscriptions", json!({ "post_delivery_tick": true }));
                }
            }
            Err(e) => {
                warn!(error = %e, "PostDeliveryOrchestrator::poll_pt_cleanup_pending_only failed")
            }
        }
        return;
    }

    match orchestrator.poll_pt_attempts(&pt_backend, now).await {
        Ok(rep) => {
            bind_snapshots_for_pipeline_jobs(state, &rep.pipeline_jobs_created).await;
            if rep.staged_uploaded > 0
                || rep.seed_cleaned > 0
                || rep.trial_started > 0
                || rep.stalled_fallback > 0
            {
                state.emit_system_log(
                    "info",
                    "subscription",
                    format!(
                        "PT 投递闭环：检查 {}、转存上传 {}、试下 {}、卡死换源 {}、做种清理 {}",
                        rep.checked_attempts,
                        rep.staged_uploaded,
                        rep.trial_started,
                        rep.stalled_fallback,
                        rep.seed_cleaned
                    ),
                    Some(json!(rep)),
                );
                state.emit_topic_event("subscriptions", json!({ "post_delivery_tick": true }));
            }
        }
        Err(e) => warn!(error = %e, "PostDeliveryOrchestrator::poll_pt_attempts failed"),
    }
}

pub(crate) async fn run_non_pt_post_delivery_cycle(state: &AppState) {
    let sub_cfg = state.config.read().subscription.clone();
    let scheduler_active = sub_cfg.enabled && sub_cfg.effective_scheduler_enabled();

    let orchestrator = PostDeliveryOrchestrator::new(state.store.clone(), sub_cfg);
    let wash_backend = ServerWashCleanupBackend {
        state: state.clone(),
    };
    let now = Utc::now();

    // P1-19(e) / Go `subscription_runtime.go:2536-2544`:
    // Even when the user pauses the subscription sweep scheduler, keep `poll_organizing_wanted`
    // running so already-downloaded items waiting to finish organizing NEVER stall forever!
    if !scheduler_active {
        match orchestrator.poll_organizing_wanted(&wash_backend, now).await {
            Ok(rep) => {
                if rep.fulfilled > 0 || rep.wash_deletions_enqueued > 0 || rep.wash_reverted > 0 {
                    state.emit_system_log(
                        "info",
                        "subscription",
                        format!(
                            "整理回执巡检（调度暂停期间继续收敛）：达标 {}、洗版回收入队 {}、洗版无损回退 {}",
                            rep.fulfilled, rep.wash_deletions_enqueued, rep.wash_reverted
                        ),
                        Some(json!(rep)),
                    );
                    state.emit_topic_event("subscriptions", json!({ "post_delivery_tick": true }));
                }
            }
            Err(e) => {
                warn!(error = %e, "PostDeliveryOrchestrator::poll_organizing_wanted (paused) failed")
            }
        }
        return;
    }

    let offline_poller = ServerOfflinePoller {
        state: state.clone(),
    };

    let mut any_activity = false;

    match orchestrator
        .poll_cloud_offline_attempts(&offline_poller, now)
        .await
    {
        Ok(rep) => {
            finalize_offline_pipeline_jobs(state, &rep.pipeline_jobs_created).await;
            if rep.completed > 0 || rep.timed_out_or_failed > 0 {
                any_activity = true;
                state.emit_system_log(
                    "info",
                    "subscription",
                    format!(
                        "离线投递轮询：检查 {}、完成 {}（新建整理流水线 {}）、超时/失败 {}",
                        rep.checked,
                        rep.completed,
                        rep.pipeline_jobs_created.len(),
                        rep.timed_out_or_failed
                    ),
                    Some(json!(rep)),
                );
            }
        }
        Err(e) => warn!(error = %e, "PostDeliveryOrchestrator::poll_cloud_offline_attempts failed"),
    }

    match orchestrator.poll_organizing_wanted(&wash_backend, now).await {
        Ok(rep) => {
            if rep.fulfilled > 0 || rep.wash_deletions_enqueued > 0 || rep.wash_reverted > 0 {
                any_activity = true;
                state.emit_system_log(
                    "info",
                    "subscription",
                    format!(
                        "整理回执巡检：达标 {}、洗版回收入队 {}、洗版无损回退 {}",
                        rep.fulfilled, rep.wash_deletions_enqueued, rep.wash_reverted
                    ),
                    Some(json!(rep)),
                );
            }
        }
        Err(e) => warn!(error = %e, "PostDeliveryOrchestrator::poll_organizing_wanted failed"),
    }

    match orchestrator
        .recover_stuck_deliveries(DEFAULT_STUCK_DELIVERY_MINS, now)
        .await
    {
        Ok(rep) => {
            if rep.expired_claims_released > 0
                || rep.stuck_attempts_recovered > 0
                || rep.orphaned_grabbed_recovered > 0
            {
                any_activity = true;
                state.emit_system_log(
                    "warn",
                    "subscription",
                    format!(
                        "卡死投递恢复：释放过期占坑 {}、回收卡死尝试 {}、重置孤儿单元 {}",
                        rep.expired_claims_released,
                        rep.stuck_attempts_recovered,
                        rep.orphaned_grabbed_recovered
                    ),
                    Some(json!(rep)),
                );
            }
        }
        Err(e) => warn!(error = %e, "PostDeliveryOrchestrator::recover_stuck_deliveries failed"),
    }

    if any_activity {
        state.emit_topic_event("subscriptions", json!({ "post_delivery_tick": true }));
    }
}

pub(crate) async fn run_post_delivery_cycle(state: &AppState) {
    run_non_pt_post_delivery_cycle(state).await;
    let _pt_poll_guard = state.pt_poll_lock.lock().await;
    run_pt_delivery_cycle_inner(state).await;
}

async fn run_pinned_share_watch_sweep(state: &AppState) {
    let cfg = state.config_snapshot();
    let sub_cfg = cfg.subscription.clone();
    if !sub_cfg.enabled || !sub_cfg.effective_scheduler_enabled() {
        return;
    }
    let (_, name_by_id) = plugin_instance_name_map(&cfg);
    let watcher = PinnedShareWatcher::new(state.store.clone());
    let fetcher = ServerShareListFetcher {
        state: state.clone(),
    };
    let transfer = ServerShareTransferBackend {
        state: state.clone(),
    };
    let now = Utc::now();

    match watcher
        .watch_all_active_subscriptions(&fetcher, &transfer, false, now)
        .await
    {
        Ok(reports) => {
            let part_opts = PartFollowupOptions::default();
            for rep in reports {
                if rep.transferred_units > 0 || rep.expired_shares > 0 {
                    state.emit_system_log(
                        "info",
                        "subscription",
                        format!(
                            "订阅 #{} 固定分享追踪：转存 {} 单元、失效 {} 条",
                            rep.subscription_id, rep.transferred_units, rep.expired_shares
                        ),
                        Some(json!(rep)),
                    );
                    state.emit_topic_event("subscriptions", json!({ "pinned_share_watch": rep }));
                }
                if let Ok(plans) = watcher
                    .scan_part_followup_for_subscription(rep.subscription_id, &[], &part_opts, now)
                    .await
                    && !plans.is_empty()
                    && let Ok(Some(sub)) = state.store.get_subscription(rep.subscription_id).await
                    && let Ok(Some(media)) = state.store.get_media_item(sub.media_item_id).await
                {
                    let plans =
                        filter_part_followup_plans_for_subscription(&cfg, &sub, &name_by_id, plans);
                    if !plans.is_empty() {
                        let _ = dispatch_part_followup_plans_for_subscription(
                            state,
                            rep.subscription_id,
                            &media,
                            &plans,
                            &[],
                            &QualityPreference::default(),
                            now,
                        )
                        .await;
                    }
                }
            }
        }
        Err(e) => {
            warn!(error = %e, "pinned share watch_all_active_subscriptions failed");
        }
    }
}

#[derive(Debug, Clone)]
struct DownloadWatchState {
    incomplete: bool,
    handled: bool,
    last_seen: Instant,
}

/// In-memory state-transition tracker matching Go `downloadCompleteOrganizerMonitor`:
/// prevents historical already-completed torrents from firing en masse at startup while ensuring
/// every `incomplete -> complete` transition (or freshly completed Hexgate-tagged torrent) triggers once.
#[derive(Debug, Default)]
pub(crate) struct DownloaderCompletionTracker {
    states: HashMap<String, DownloadWatchState>,
}

impl DownloaderCompletionTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn observe(
        &mut self,
        key: &str,
        completed: bool,
        completed_recently: bool,
        now: Instant,
    ) -> bool {
        if let Some(st) = self.states.get_mut(key) {
            st.last_seen = now;
            if st.handled {
                return false;
            }
            if !completed {
                st.incomplete = true;
                return false;
            }
            // Transitioned from incomplete -> complete (or previously seen complete but unhandled)
            return true;
        }
        if !completed {
            self.states.insert(
                key.to_owned(),
                DownloadWatchState {
                    incomplete: true,
                    handled: false,
                    last_seen: now,
                },
            );
            return false;
        }
        // First observation and already complete: trigger only if recently completed so boot
        // does not endlessly re-organize historical seeding torrents.
        if completed_recently {
            self.states.insert(
                key.to_owned(),
                DownloadWatchState {
                    incomplete: false,
                    handled: false,
                    last_seen: now,
                },
            );
            true
        } else {
            self.states.insert(
                key.to_owned(),
                DownloadWatchState {
                    incomplete: false,
                    handled: true,
                    last_seen: now,
                },
            );
            false
        }
    }

    pub(crate) fn mark_handled(&mut self, key: &str, now: Instant) {
        self.states.insert(
            key.to_owned(),
            DownloadWatchState {
                incomplete: false,
                handled: true,
                last_seen: now,
            },
        );
    }

    pub(crate) fn prune(&mut self, dl_prefix: &str, live_keys: &HashSet<String>, now: Instant) {
        let prefix = format!("{}:", dl_prefix.trim().to_ascii_lowercase());
        self.states.retain(|k, st| {
            if k.starts_with(&prefix) && !live_keys.contains(k) {
                return false;
            }
            now.saturating_duration_since(st.last_seen) < DOWNLOAD_COMPLETE_STATE_TTL
        });
    }
}

fn torrent_has_hexgate_tag(tags: &[String], category: &str) -> bool {
    if category
        .trim()
        .eq_ignore_ascii_case(DOWNLOAD_COMPLETE_HEXGATE_TAG)
    {
        return true;
    }
    tags.iter().any(|t| {
        t.split(',')
            .any(|seg| seg.trim().eq_ignore_ascii_case(DOWNLOAD_COMPLETE_HEXGATE_TAG))
    })
}

fn match_local_organizer_task_for_paths<'a>(
    cfg: &'a HexgateConfig,
    mapped_content_path: &str,
    mapped_save_path: &str,
) -> Option<(usize, &'a OrganizerTaskConfig)> {
    let candidates = [mapped_content_path.trim(), mapped_save_path.trim()];
    for (idx, task) in cfg.organizer.tasks.iter().enumerate() {
        if !task.enabled || !task.task_type.trim().eq_ignore_ascii_case("local") {
            continue;
        }
        let sp = task.source_path.trim().replace('\\', "/");
        let sp = sp.trim_end_matches('/');
        if sp.is_empty() {
            continue;
        }
        for cand in candidates {
            if cand.is_empty() {
                continue;
            }
            let c_norm = cand.replace('\\', "/");
            let c_trim = c_norm.trim_end_matches('/');
            if c_trim == sp || c_trim.starts_with(&format!("{sp}/")) {
                return Some((idx, task));
            }
        }
    }
    None
}

/// Monitor standalone (non-subscription) completed downloader tasks and hand them off to
/// matching local organizer tasks via `MediaPipelineJob` automatically (P0 #7.11).
///
/// Honors `"Hexgate"` tag/category WITHOUT requiring `subscription.auto_organize` to be enabled,
/// while still supporting untagged completed torrents when `subscription.auto_organize` is `true`,
/// and protects against duplicate re-organization via state-transition tracking + persisted markers.
/// Resolve a strict per-torrent target file or directory entry relative to `source_root` so
/// standalone completed downloads NEVER blindly scan the entire local inbox (P0-3).
fn resolve_standalone_download_top_level(
    source_root: &str,
    mapped_content: &str,
    mapped_save: &str,
    root_name: &str,
    task_name: &str,
) -> Vec<String> {
    let normalize_rel = |raw: &str| -> Option<String> {
        let cleaned = raw.trim().replace('\\', "/");
        let trimmed = cleaned.trim_matches('/');
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || trimmed.split('/').any(|seg| seg == "..")
        {
            return None;
        }
        Some(trimmed.to_owned())
    };
    let normalize_abs = |raw: &str| -> String {
        let mut s = raw.trim().replace('\\', "/");
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        s
    };

    let src_root_norm = normalize_abs(source_root);
    let src_root_path = Path::new(source_root.trim());

    let content_trimmed = mapped_content.trim();
    if !content_trimmed.is_empty() {
        let content_norm = normalize_abs(content_trimmed);
        if content_norm != "/" && content_norm != src_root_norm {
            if let Ok(rel) = Path::new(content_trimmed).strip_prefix(src_root_path)
                && let Some(clean_rel) = normalize_rel(&rel.to_string_lossy())
            {
                return vec![clean_rel];
            }
            if Path::new(content_trimmed).exists() {
                return vec![content_norm];
            }
        }
    }

    let save_rel_prefix = (!mapped_save.trim().is_empty())
        .then(|| Path::new(mapped_save.trim()).strip_prefix(src_root_path).ok())
        .flatten()
        .and_then(|rel| normalize_rel(&rel.to_string_lossy()));

    for raw_name in [root_name, task_name] {
        if let Some(clean_name) = normalize_rel(raw_name) {
            let entry = match save_rel_prefix {
                Some(ref prefix) => format!("{prefix}/{clean_name}"),
                None => clean_name,
            };
            return vec![entry];
        }
    }

    Vec::new()
}

/// Poll standalone completed downloads from configured BT downloaders and hand them off to local
/// organizer pipelines with a bound per-torrent snapshot (P0-3 + P0-4).
pub(crate) async fn poll_standalone_completed_downloads_with_tracker(
    state: &AppState,
    tracker: &mut DownloaderCompletionTracker,
) -> usize {
    let cfg = state.config_snapshot();
    if state.downloaders.is_empty() {
        return 0;
    }
    let has_local_org_task = cfg.organizer.tasks.iter().any(|t| {
        t.enabled
            && t.task_type.trim().eq_ignore_ascii_case("local")
            && !t.source_path.trim().is_empty()
    });
    if !has_local_org_task {
        return 0;
    }

    // Collect all info_hashes owned by any subscription PT attempt (including terminal/retained)
    // so standalone completion auto-organize never steals subscription-managed torrents.
    let sub_owned_hashes: HashSet<String> = state
        .store
        .list_attempts_by_statuses(
            Some("pt_upload"),
            &[
                "submitting",
                "active",
                "trial",
                "replacement_pending",
                "uploading",
                "cleanup_pending",
                "imported",
                "retained",
                "completed",
                "succeeded",
                "superseded",
                "cancelled",
                "failed",
            ],
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|a| a.info_hash.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect();

    let downloaders: Vec<(String, Arc<dyn DownloaderClient>)> = state
        .downloaders
        .iter()
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect();
    let mappings = effective_downloader_path_mappings(&cfg);
    let now_inst = Instant::now();
    let now_unix = Utc::now().timestamp();
    let mut handed_off = 0usize;
    let mut all_live_keys: HashSet<String> = HashSet::new();

    let fetched_lists = futures_util::future::join_all(downloaders.into_iter().map(
        |(dl_id, dl)| async move {
            let res = tokio::time::timeout(Duration::from_secs(30), dl.list_tasks()).await;
            (dl_id, dl, res)
        },
    ))
    .await;

    for (dl_id, dl, list_res) in fetched_lists {
        let Ok(Ok(tasks)) = list_res else {
            continue;
        };
        let dl_id_lower = dl_id.trim().to_ascii_lowercase();
        let mut live_keys = HashSet::new();

        for task in tasks {
            let raw_hash = if !task.info_hash.trim().is_empty() {
                task.info_hash.trim()
            } else {
                task.hash.trim()
            };
            let hash_lower = raw_hash.to_ascii_lowercase();
            let is_subscription_tagged = task.tags.iter().any(|t| {
                t.split(',').any(|seg| {
                    let s = seg.trim();
                    s.eq_ignore_ascii_case("subscription") || s.eq_ignore_ascii_case("trial")
                })
            });
            if hash_lower.is_empty()
                || sub_owned_hashes.contains(&hash_lower)
                || is_subscription_tagged
            {
                continue;
            }

            let watch_key = format!("{dl_id_lower}:{hash_lower}");
            live_keys.insert(watch_key.clone());
            all_live_keys.insert(watch_key.clone());

            let is_hexgate_tagged = torrent_has_hexgate_tag(&task.tags, &task.category);
            let has_hint = state.has_downloader_media_hint(&dl_id, &hash_lower);
            if !is_hexgate_tagged && !has_hint && !cfg.subscription.auto_organize {
                continue;
            }

            let st_lower = task.state.trim().to_ascii_lowercase();
            let completed = !matches!(
                st_lower.as_str(),
                "checking" | "error" | "downloading" | "queued" | "stalled"
            ) && (task.progress >= 0.999
                || st_lower == "seeding"
                || st_lower == "completed");
            let completed_recently = (task.completed_at > 0
                && now_unix.saturating_sub(task.completed_at)
                    <= DOWNLOAD_COMPLETE_RECENT_WINDOW_SECS)
                || has_hint;

            if !tracker.observe(&watch_key, completed, completed_recently, now_inst) {
                continue;
            }

            let pref_key = format!("standalone_dl_handled:{dl_id}:{hash_lower}");
            if state
                .store
                .get_user_preference(SCHEDULER_META_USER_KEY, &pref_key)
                .await
                .ok()
                .flatten()
                .is_some()
            {
                tracker.mark_handled(&watch_key, now_inst);
                let _ = state.take_downloader_media_hint(&dl_id, &hash_lower);
                continue;
            }

            let mapped_save = map_downloader_remote_path(&dl_id, &task.save_path, &mappings);
            let mapped_content = map_downloader_remote_path(&dl_id, &task.content_path, &mappings);
            let valid_local = (!mapped_content.is_empty() && Path::new(&mapped_content).exists())
                || (!mapped_save.is_empty() && Path::new(&mapped_save).is_dir());
            if !valid_local {
                continue;
            }

            let Some((org_idx, org_task)) =
                match_local_organizer_task_for_paths(&cfg, &mapped_content, &mapped_save)
            else {
                continue;
            };

            let strm_json = if org_task.auto_generate_strm {
                serde_json::to_string(&[org_task.strm_task_index]).unwrap_or_else(|_| "[]".into())
            } else {
                "[]".into()
            };

            // P1-25: Inherit preserved locked MediaHint registered by `organizer_sub.rs` on submit!
            // Peek first so the hint is only consumed after `create_media_pipeline_job` succeeds.
            let hint_opt = state.peek_downloader_media_hint(&dl_id, &hash_lower);
            let (
                identity_mode,
                origin,
                media_type,
                tmdb_id,
                canonical_title,
                original_title,
                media_year,
                season_number,
            ) = if let Some(h) = hint_opt
                && h.tmdb_id > 0
                && matches!(normalized_media_type(&h.media_type), "movie" | "tv")
            {
                let norm_mt = normalized_media_type(&h.media_type).to_owned();
                let ct = if !h.canonical_title.trim().is_empty() {
                    h.canonical_title.trim().to_owned()
                } else {
                    task.name.clone()
                };
                let ot = if !h.original_title.trim().is_empty() {
                    h.original_title.trim().to_owned()
                } else {
                    ct.clone()
                };
                let orig = if !h.origin.trim().is_empty() {
                    h.origin.trim().to_owned()
                } else {
                    "downloader".to_owned()
                };
                let season = if norm_mt == "movie" {
                    None
                } else {
                    h.season_number.filter(|&s| s >= 0)
                };
                (
                    "locked".to_owned(),
                    orig,
                    norm_mt,
                    h.tmdb_id,
                    ct,
                    ot,
                    h.media_year,
                    season,
                )
            } else {
                (
                    "infer".to_owned(),
                    "downloader".to_owned(),
                    String::new(),
                    0,
                    task.name.clone(),
                    task.name.clone(),
                    0,
                    None,
                )
            };

            let norm_trim_dir = |raw: &str| -> String {
                let mut s = raw.trim().replace('\\', "/");
                while s.len() > 1 && s.ends_with('/') {
                    s.pop();
                }
                s
            };
            let mapped_content_norm = norm_trim_dir(&mapped_content);
            let mapped_save_norm = norm_trim_dir(&mapped_save);
            let is_no_subfolder_layout =
                mapped_content_norm.is_empty() || mapped_content_norm == mapped_save_norm;
            let mut top_level = if is_no_subfolder_layout {
                let mut resolved = Vec::new();
                if let Ok(Some(detail)) = dl.get_task_detail(&hash_lower, true, false, false).await
                    && !detail.files.is_empty()
                {
                    let save_prefix = (!mapped_save.trim().is_empty())
                        .then(|| {
                            Path::new(mapped_save.trim())
                                .strip_prefix(Path::new(org_task.source_path.trim()))
                                .ok()
                        })
                        .flatten()
                        .map(|r| {
                            r.to_string_lossy()
                                .replace('\\', "/")
                                .trim_matches('/')
                                .to_owned()
                        })
                        .filter(|s| !s.is_empty() && s != "." && !s.contains(".."));
                    let mut seen_entries: BTreeSet<String> = BTreeSet::new();
                    for f in detail.files.iter().filter(|f| f.selected) {
                        let rel = f
                            .name
                            .trim()
                            .replace('\\', "/")
                            .trim_matches('/')
                            .to_owned();
                        if rel.is_empty() || rel.split('/').any(|seg| seg == "..") {
                            continue;
                        }
                        let entry = match &save_prefix {
                            Some(prefix) => format!("{prefix}/{rel}"),
                            None => rel,
                        };
                        seen_entries.insert(entry);
                    }
                    resolved.extend(seen_entries);
                }
                if resolved.is_empty() {
                    resolve_standalone_download_top_level(
                        &org_task.source_path,
                        "",
                        &mapped_save,
                        &task.root_name,
                        &task.name,
                    )
                } else {
                    resolved
                }
            } else {
                resolve_standalone_download_top_level(
                    &org_task.source_path,
                    &mapped_content,
                    &mapped_save,
                    &task.root_name,
                    &task.name,
                )
            };
            top_level.retain(|e| {
                let t = e.trim();
                !t.is_empty() && t != "/" && t != "."
            });
            let snapshot_id = if top_level.is_empty() {
                0
            } else {
                let snap = ShareTransferSnapshotRow {
                    share_code: format!("standalone_dl:{dl_id}:{hash_lower}"),
                    save_path: org_task.source_path.clone(),
                    task_index: org_idx as i64,
                    top_level_json: serde_json::to_string(&top_level)
                        .unwrap_or_else(|_| "[]".into()),
                    files_json: "[]".into(),
                    status: "pending".into(),
                    ..Default::default()
                };
                state
                    .store
                    .create_share_transfer_snapshot(&snap)
                    .await
                    .unwrap_or(0)
            };

            let (job_status, job_error_code, job_error_message) = if snapshot_id == 0 {
                (
                    "needs_review",
                    MEDIA_ERROR_SNAPSHOT_MISSING,
                    "独立下载完成但未能解析锁定目标文件或根目录，已阻止全目录扫描",
                )
            } else {
                ("pending", "", "")
            };

            let job = MediaPipelineJobRow {
                id: 0,
                correlation_id: format!(
                    "dl-{dl_id}-{hash_lower}-{}",
                    uuid::Uuid::new_v4().simple()
                ),
                identity_mode,
                origin,
                subscription_id: 0,
                media_request_id: 0,
                media_type,
                tmdb_id,
                canonical_title,
                original_title,
                media_year,
                season_number,
                start_episode_number: 0,
                total_episode_count: 1,
                organizer_task_index: org_idx as i64,
                strm_task_indexes_json: strm_json,
                auto_organize: true,
                auto_generate_strm: org_task.auto_generate_strm || cfg.subscription.auto_strm,
                overwrite_existing: false,
                snapshot_id,
                stage: "organize".into(),
                status: job_status.into(),
                error_code: job_error_code.into(),
                error_message: job_error_message.into(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            };
            if let Ok(job_id) = state.store.create_media_pipeline_job(&job).await {
                let _ = state.take_downloader_media_hint(&dl_id, &hash_lower);
                if snapshot_id > 0 {
                    let _ = state
                        .store
                        .bind_share_transfer_snapshot_pipeline(snapshot_id, job_id)
                        .await;
                }
                tracker.mark_handled(&watch_key, now_inst);
                let _ = state
                    .store
                    .put_user_preference(
                        SCHEDULER_META_USER_KEY,
                        &pref_key,
                        &json!({ "pipeline_job_id": job_id, "snapshot_id": snapshot_id, "name": task.name }).to_string(),
                    )
                    .await;
                state.emit_system_log(
                    if snapshot_id > 0 { "info" } else { "warn" },
                    "download",
                    if snapshot_id > 0 {
                        format!(
                            "下载任务「{}」完成，已建立锁片快照 #{} 并投递整理流水线 #{}",
                            task.name, snapshot_id, job_id
                        )
                    } else {
                        format!(
                            "下载任务「{}」完成但缺少可锁定目标范围，已转人工复核流水线 #{}",
                            task.name, job_id
                        )
                    },
                    None,
                );
                handed_off += 1;
            }
        }

        tracker.prune(&dl_id_lower, &live_keys, now_inst);
    }

    // Prune expired media hints while preserving slow torrents still present in `all_live_keys`.
    state.prune_downloader_media_hints(&all_live_keys, DOWNLOAD_COMPLETE_STATE_TTL.as_secs() as i64);
    handed_off
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SourceFeedPollSummary {
    pub polled_sources: usize,
    pub skipped_sources: usize,
    pub skipped_reason: String,
    pub received_items: usize,
    pub matched_subscriptions: usize,
    pub dispatched: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn feed_item_matches_media(
    item: &SourceItem,
    media_tmdb_id: i64,
    media_imdb_id: &str,
    media_title: &str,
    media_original_title: &str,
    aliases: &[String],
) -> bool {
    if media_tmdb_id > 0 && item.tmdb_id > 0 {
        return item.tmdb_id == media_tmdb_id;
    }
    let norm_imdb = media_imdb_id.trim().to_ascii_lowercase();
    if !norm_imdb.is_empty() && !item.imdb_id.trim().is_empty() {
        return item.imdb_id.trim().eq_ignore_ascii_case(&norm_imdb);
    }
    let raw_hay = format!("{} {}", item.title, item.subtitle);
    let norm_hay = normalize_title(&raw_hay);
    let raw_hay_lower = raw_hay.to_ascii_lowercase();
    for needle in [media_title, media_original_title]
        .into_iter()
        .chain(aliases.iter().map(String::as_str))
    {
        let t_raw = needle.trim();
        if t_raw.chars().count() < 2 {
            continue;
        }
        let t_norm = normalize_title(t_raw);
        if t_norm.chars().count() >= 2 && norm_hay.contains(&t_norm) {
            return true;
        }
        let t_lower = t_raw.to_ascii_lowercase();
        if raw_hay_lower.contains(&t_lower) {
            return true;
        }
    }
    false
}

async fn subscription_needs_passive_feed(
    state: &AppState,
    sub: &SubscriptionRow,
    now: DateTime<Utc>,
) -> bool {
    let wanted = match state.store.list_wanted_items(sub.id).await {
        Ok(rows) => rows,
        Err(_) => return true, // fail-open on DB read error
    };
    if wanted.is_empty() {
        return sub.status == "active";
    }
    let cutoff_str = (now + ChronoDuration::days(PASSIVE_FEED_AIR_LEAD_DAYS))
        .format("%Y-%m-%d")
        .to_string();
    for w in &wanted {
        if !w.in_scope || w.status.trim().eq_ignore_ascii_case("skipped") {
            continue;
        }
        match w.status.as_str() {
            "grabbed" | "downloading" | "uploading" | "organizing" | "waiting"
            | "awaiting_subtitles" | "failed" => return true,
            "fulfilled" => {
                if let Ok(Some(sel)) = load_wanted_selection_state(&state.store, w.id).await
                    && has_active_part_followup_window(&w.status, Some(&sel), now)
                {
                    return true;
                }
            }
            _ => {
                let air = w.air_date.trim();
                if air.is_empty()
                    || chrono::NaiveDate::parse_from_str(air, "%Y-%m-%d").is_err()
                    || air <= cutoff_str.as_str()
                {
                    return true;
                }
            }
        }
    }
    subscription_has_pending_upgrade_demand(state, sub, &wanted).await
}

/// Match newly polled passive feed `(source_id, source_kind, SourceItem)`s against active (or
/// upgrade-enabled) subscriptions strictly honoring each subscription's `source_ids_json`
/// (preventing cross-source mismatching!) and dispatch winning candidates.
async fn match_and_dispatch_feed_items_to_subscriptions(
    state: &AppState,
    cfg: &HexgateConfig,
    tagged_items: &[(String, String, SourceItem)],
    fallback_kind: &str,
) -> (usize, usize) {
    if tagged_items.is_empty() {
        return (0, 0);
    }
    let Ok(subs) = state.store.list_subscriptions().await else {
        return (0, 0);
    };
    let (_, name_by_id) = plugin_instance_name_map(cfg);
    let pref = QualityPreference::default();
    let mut matched_subs = 0usize;
    let mut total_dispatched = 0usize;

    for sub in subs
        .into_iter()
        .filter(|s| s.status == "active" || (s.status == "completed" && s.upgrade_enabled))
    {
        let Ok(Some(media)) = state.store.get_media_item(sub.media_item_id).await else {
            continue;
        };
        let identity_meta = state
            .subscription
            .load_media_identity_meta(media.id)
            .await
            .unwrap_or_default();
        let bound_ids = parse_subscription_source_ids_ordered(&sub.source_ids_json);
        let matched: Vec<CandidateInput> = tagged_items
            .iter()
            .filter(|(src_id, src_kind, it)| {
                source_allowed_by_bound(src_id, src_kind, &name_by_id, &bound_ids)
                    && feed_item_matches_media(
                        it,
                        media.tmdb_id,
                        &media.imdb_id,
                        &media.title,
                        &media.original_title,
                        &identity_meta.aliases,
                    )
            })
            .map(|(src_id, src_kind, it)| {
                let eff_kind = if src_kind.trim().is_empty() {
                    fallback_kind
                } else {
                    src_kind.as_str()
                };
                it.clone().into_candidate_input_for(src_id, eff_kind)
            })
            .collect();
        if matched.is_empty() {
            continue;
        }
        matched_subs += 1;
        match execute_subscription_dispatch(state, sub.id, media.tmdb_id, &matched, &pref).await {
            Ok(outcome) => {
                total_dispatched += outcome.delivered_count;
            }
            Err(e) => {
                warn!(
                    subscription_id = sub.id,
                    error = %e,
                    "passive feed subscription dispatch failed"
                );
            }
        }
        let now_pf = Utc::now();
        let watcher = PinnedShareWatcher::new(state.store.clone());
        let part_opts = PartFollowupOptions::default();
        if let Ok(plans) = watcher
            .scan_part_followup_for_subscription(sub.id, &[], &part_opts, now_pf)
            .await
        {
            let plans =
                filter_part_followup_plans_for_subscription(cfg, &sub, &name_by_id, plans);
            if !plans.is_empty() {
                total_dispatched += dispatch_part_followup_plans_for_subscription(
                    state,
                    sub.id,
                    &media,
                    &plans,
                    &matched,
                    &pref,
                    now_pf,
                )
                .await;
            }
        }
    }
    (matched_subs, total_dispatched)
}

/// Poll passive feeds from enabled non-PT sources (TG, Anime, PanSou, Dian115, etc.) for active
/// subscriptions, strictly enforcing per-source demand gating (`source_ids` + air-date/upgrade
/// demand) and persisting polled items into `resource_candidates` so `CandidatesPanel` shows them
/// (Audit 9.5 + P1-20).
pub(crate) async fn run_poll_all_source_feeds(state: &AppState) -> SourceFeedPollSummary {
    let cfg = state.config_snapshot();
    if !cfg.subscription.enabled {
        return SourceFeedPollSummary {
            skipped_reason: "subscription_disabled".into(),
            ..Default::default()
        };
    }

    let (disabled_ids, name_by_id) = plugin_instance_name_map(&cfg);

    let feed_sources: Vec<Arc<dyn ResourceSource>> = state
        .sources
        .iter()
        .filter(|e| {
            let src = e.value();
            !disabled_ids.contains(&src.id().trim().to_ascii_lowercase())
        })
        .map(|e| e.value().clone())
        .collect();

    if feed_sources.is_empty() {
        return SourceFeedPollSummary {
            skipped_reason: "no_feed_sources".into(),
            ..Default::default()
        };
    }

    // Per-source demand gating: idle cleanly with 0 network requests when no active/upgrade
    // subscriptions exist, and only poll sources demanded by at least one waking subscription!
    let eligible_subs: Vec<SubscriptionRow> = state
        .store
        .list_subscriptions()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.status == "active" || (s.status == "completed" && s.upgrade_enabled))
        .collect();
    if eligible_subs.is_empty() {
        return SourceFeedPollSummary {
            skipped_sources: feed_sources.len(),
            skipped_reason: "no_active_subscriptions".into(),
            ..Default::default()
        };
    }

    let now = Utc::now();
    let mut demanded_source_ids: HashSet<String> = HashSet::new();
    for sub in &eligible_subs {
        let bound_ids = parse_subscription_source_ids_ordered(&sub.source_ids_json);
        let referenced: Vec<&Arc<dyn ResourceSource>> = feed_sources
            .iter()
            .filter(|src| source_allowed_by_bound(src.id(), src.kind(), &name_by_id, &bound_ids))
            .collect();
        if referenced.is_empty() {
            continue;
        }
        if subscription_needs_passive_feed(state, sub, now).await {
            for src in referenced {
                demanded_source_ids.insert(src.id().trim().to_ascii_lowercase());
            }
        }
    }

    if demanded_source_ids.is_empty() {
        return SourceFeedPollSummary {
            skipped_sources: feed_sources.len(),
            skipped_reason: "all_subscriptions_sleeping".into(),
            ..Default::default()
        };
    }

    let now_unix = now.timestamp();
    let prev_state_val: Value = state
        .store
        .get_internal_state_json(STATE_KEY_SOURCE_FEED_POLL)
        .await
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let global_since_unix = prev_state_val
        .get("last_poll_unix")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| (now_unix - 24 * 3600).max(0));
    let mut per_source_poll_unix: HashMap<String, i64> = prev_state_val
        .get("per_source_poll_unix")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_i64().map(|ts| (k.clone(), ts)))
                .collect()
        })
        .unwrap_or_default();

    let mut summary = SourceFeedPollSummary::default();
    let mut collected_items: Vec<(String, String, SourceItem)> = Vec::new();
    let mut candidate_rows: Vec<ResourceCandidateRow> = Vec::new();

    for src in feed_sources {
        let src_id_lower = src.id().trim().to_ascii_lowercase();
        if !demanded_source_ids.contains(&src_id_lower) {
            summary.skipped_sources += 1;
            continue;
        }
        let src_since = per_source_poll_unix
            .get(&src_id_lower)
            .copied()
            .unwrap_or(global_since_unix);
        match tokio::time::timeout(SOURCE_FETCH_TIMEOUT, src.fetch_feed(src_since, 60)).await {
            Ok(Ok(resp)) => {
                summary.polled_sources += 1;
                summary.received_items += resp.items.len();
                summary.warnings.extend(resp.warnings);
                per_source_poll_unix.insert(src_id_lower.clone(), now_unix);
                let src_id = src.id().to_owned();
                let src_kind = src.kind().to_owned();
                for item in resp.items {
                    if let Some(row) =
                        source_item_to_candidate_row(&src_id, &src_kind, &item, now)
                    {
                        candidate_rows.push(row);
                    }
                    collected_items.push((src_id.clone(), src_kind.clone(), item));
                }
            }
            Ok(Err(HexError::Unsupported(_))) => {
                summary.skipped_sources += 1;
            }
            Ok(Err(e)) => {
                summary
                    .warnings
                    .push(format!("源 {} ({}) Feed 拉取失败: {e}", src.id(), src.kind()));
            }
            Err(_) => {
                let msg = format!(
                    "源 {} ({}) Feed 拉取超时 ({}s)",
                    src.id(),
                    src.kind(),
                    SOURCE_FETCH_TIMEOUT.as_secs()
                );
                warn!(source = src.id(), kind = src.kind(), "{}", msg);
                summary.warnings.push(msg);
            }
        }
    }

    // P1-20: Persist polled feed items into `resource_candidates` so `CandidatesPanel` displays them!
    if !candidate_rows.is_empty()
        && let Err(e) = state
            .store
            .upsert_resource_candidates_batch(&candidate_rows)
            .await
    {
        summary
            .warnings
            .push(format!("Feed 候选池入库失败: {e}"));
    }

    if !collected_items.is_empty() {
        let (matched, dispatched) =
            match_and_dispatch_feed_items_to_subscriptions(state, &cfg, &collected_items, "feed")
                .await;
        summary.matched_subscriptions = matched;
        summary.dispatched = dispatched;
    }

    let effective_global_unix = if summary.polled_sources > 0 && summary.warnings.is_empty() {
        now_unix
    } else {
        global_since_unix
    };
    let state_json = json!({
        "last_poll_unix": effective_global_unix,
        "per_source_poll_unix": per_source_poll_unix,
        "last_run_at": Utc::now().to_rfc3339(),
        "polled_sources": summary.polled_sources,
        "skipped_sources": summary.skipped_sources,
        "received_items": summary.received_items,
        "dispatched": summary.dispatched,
    });
    if let Ok(raw) = serde_json::to_string(&state_json) {
        let _ = state
            .store
            .set_internal_state_json(STATE_KEY_SOURCE_FEED_POLL, &raw)
            .await;
    }

    if summary.dispatched > 0 {
        state.emit_system_log(
            "info",
            "subscription",
            format!(
                "全源被动 Feed 轮询完成：轮询 {} 个源、获取 {} 条、命中 {} 个订阅并分发 {} 条",
                summary.polled_sources,
                summary.received_items,
                summary.matched_subscriptions,
                summary.dispatched
            ),
            Some(json!(summary)),
        );
        state.emit_topic_event("subscriptions", json!({ "source_feed_poll": summary }));
    }

    summary
}

/// Inspect `state.manual_offline_tracker` entries, poll 115 offline completion status via `pool115`,
/// and upon completion automatically enqueue a `MediaPipelineJob` (organize + targeted STRM) and
/// remove the finished entry (Audit 7.11).
pub(crate) async fn poll_manual_offline_tracker(state: &AppState) -> usize {
    let st = state.clone();
    poll_manual_offline_tracker_with_checker(state, move |entry| {
        let st_inner = st.clone();
        async move {
            let poller = ServerOfflinePoller { state: st_inner };
            poller
                .check_cloud_offline(&entry.account_name, &entry.info_hash, &entry.save_path)
                .await
        }
    })
    .await
}

pub(crate) async fn poll_manual_offline_tracker_with_checker<F, Fut>(
    state: &AppState,
    checker: F,
) -> usize
where
    F: Fn(ManualOfflineTrackEntry) -> Fut,
    Fut: Future<Output = Result<OfflineTaskStatus>>,
{
    if state.manual_offline_tracker.is_empty() {
        return 0;
    }

    let snapshot: Vec<(String, ManualOfflineTrackEntry)> = state
        .manual_offline_tracker
        .iter()
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect();
    let cfg = state.config_snapshot();
    let now_unix = Utc::now().timestamp();
    let mut enqueued = 0usize;

    for (key, entry) in snapshot {
        if entry.added_at > 0 && now_unix.saturating_sub(entry.added_at) > MANUAL_OFFLINE_TIMEOUT_SECS {
            state.manual_offline_tracker.remove(&key);
            continue;
        }

        let status = match checker(entry.clone()).await {
            Ok(st) => st,
            Err(e) => {
                debug!(
                    key = %key,
                    info_hash = %entry.info_hash,
                    error = %e,
                    "manual_offline_tracker check failed; will retry"
                );
                continue;
            }
        };

        match status.state {
            OfflineTaskState::Completed => {
                let hint_val: Value = serde_json::from_str(entry.hint_json.trim())
                    .unwrap_or_else(|_| json!({}));
                let hint_str = |keys: &[&str]| -> String {
                    for k in keys {
                        if let Some(s) = hint_val.get(*k).and_then(Value::as_str) {
                            let t = s.trim();
                            if !t.is_empty() {
                                return t.to_owned();
                            }
                        }
                    }
                    String::new()
                };
                let hint_i64 = |keys: &[&str]| -> i64 {
                    for k in keys {
                        if let Some(n) = hint_val.get(*k).and_then(Value::as_i64) {
                            return n;
                        }
                    }
                    0
                };

                let media_type = normalized_media_type(&hint_str(&["media_type", "type"])).to_owned();
                let tmdb_id = hint_i64(&["tmdb_id"]);
                let is_locked = tmdb_id > 0 && (media_type == "movie" || media_type == "tv");
                let canonical_title = {
                    let t = hint_str(&["canonical_title", "title", "name"]);
                    if !t.is_empty() {
                        t
                    } else if !status.item_name.trim().is_empty() {
                        status.item_name.trim().to_owned()
                    } else {
                        entry.info_hash.clone()
                    }
                };
                let original_title = {
                    let t = hint_str(&["original_title"]);
                    if !t.is_empty() {
                        t
                    } else {
                        canonical_title.clone()
                    }
                };
                let media_year = hint_i64(&["year", "media_year"]);
                let season_number = {
                    let s = hint_i64(&["season_number", "season"]);
                    (s > 0).then_some(s)
                };
                let subscription_id = hint_i64(&["subscription_id"]);
                let media_request_id = hint_i64(&["media_request_id"]);
                let overwrite_existing = hint_val
                    .get("overwrite_existing")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let origin = {
                    let o = hint_str(&["origin"]);
                    if !o.is_empty() { o } else { "external_api".to_owned() }
                };

                let save_path = if !entry.save_path.trim().is_empty() {
                    normalize_cloud_path(&entry.save_path)
                } else {
                    let sp = cfg.organizer.share_transfer.save_path.trim();
                    if sp.is_empty() {
                        DEFAULT_TRANSFER_INBOX_DIR.to_owned()
                    } else {
                        normalize_cloud_path(sp)
                    }
                };

                let preferred_idx = hint_val.get("organizer_task_index").and_then(Value::as_i64);
                let organizer_task_index: i64 = resolve_cloud_organizer_task_index(
                    &cfg,
                    preferred_idx,
                    &save_path,
                    &entry.account_name,
                )
                .map(|i| i as i64)
                .unwrap_or(-1);

                let strm_task_indexes_json = if entry.strm_task_index >= 0 {
                    format!("[{}]", entry.strm_task_index)
                } else if let Some(arr) = hint_val.get("strm_task_indexes").and_then(Value::as_array)
                {
                    serde_json::to_string(arr).unwrap_or_else(|_| "[-1]".into())
                } else {
                    "[-1]".to_owned()
                };

                let item_name = status.item_name.trim();
                let snapshot_id = if item_name.is_empty() {
                    0
                } else {
                    let snap = ShareTransferSnapshotRow {
                        share_code: format!("manual_offline:{}", entry.info_hash),
                        save_path: save_path.clone(),
                        task_index: organizer_task_index,
                        top_level_json: serde_json::to_string(&[item_name])
                            .unwrap_or_else(|_| "[]".into()),
                        files_json: "[]".into(),
                        status: "pending".into(),
                        ..Default::default()
                    };
                    state
                        .store
                        .create_share_transfer_snapshot(&snap)
                        .await
                        .unwrap_or(0)
                };

                let auto_organize = entry.auto_organize;
                let (job_stage, job_status, job_error_code, job_error_message) = if auto_organize
                    && snapshot_id == 0
                {
                    (
                        "organize",
                        "needs_review",
                        MEDIA_ERROR_SNAPSHOT_MISSING,
                        "手动离线完成但未能记录资源快照，已阻止自动整理",
                    )
                } else if auto_organize && organizer_task_index < 0 {
                    (
                        "organize",
                        "needs_review",
                        "",
                        "未找到可用的云端整理任务，无法自动整理手动离线结果",
                    )
                } else {
                    (
                        if auto_organize { "organize" } else { "strm" },
                        "pending",
                        "",
                        "",
                    )
                };
                let job = MediaPipelineJobRow {
                    id: 0,
                    correlation_id: format!(
                        "manual-offline-{}-{}",
                        entry.info_hash,
                        uuid::Uuid::new_v4().simple()
                    ),
                    identity_mode: if is_locked { "locked" } else { "infer" }.into(),
                    origin,
                    subscription_id,
                    media_request_id,
                    media_type,
                    tmdb_id,
                    canonical_title: canonical_title.clone(),
                    original_title,
                    media_year,
                    season_number,
                    start_episode_number: 0,
                    total_episode_count: 1,
                    organizer_task_index,
                    strm_task_indexes_json,
                    auto_organize,
                    auto_generate_strm: true,
                    overwrite_existing,
                    snapshot_id,
                    stage: job_stage.into(),
                    status: job_status.into(),
                    error_code: job_error_code.into(),
                    error_message: job_error_message.into(),
                    attempts: 0,
                    last_attempt_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                };
                match state.store.create_media_pipeline_job(&job).await {
                    Ok(job_id) => {
                        state.manual_offline_tracker.remove(&key);
                        if snapshot_id > 0 {
                            let _ = state
                                .store
                                .bind_share_transfer_snapshot_pipeline(snapshot_id, job_id)
                                .await;
                        }
                        enqueued += 1;
                        state.emit_system_log(
                            "info",
                            "organizer",
                            format!(
                                "手动 115 离线任务「{}」已完成，自动入队媒体流水线 #{}",
                                canonical_title, job_id
                            ),
                            Some(json!({
                                "info_hash": entry.info_hash,
                                "pipeline_job_id": job_id,
                                "snapshot_id": snapshot_id,
                                "save_path": save_path,
                            })),
                        );
                        state.emit_topic_event(
                            "dashboard",
                            json!({
                                "manual_offline_completed": entry.info_hash,
                                "pipeline_job_id": job_id,
                            }),
                        );
                    }
                    Err(e) => {
                        warn!(
                            info_hash = %entry.info_hash,
                            error = %e,
                            "failed to enqueue MediaPipelineJob for completed manual offline task"
                        );
                    }
                }
            }
            OfflineTaskState::Failed => {
                state.manual_offline_tracker.remove(&key);
                state.emit_system_log(
                    "error",
                    "organizer",
                    format!(
                        "手动 115 离线任务（{}）失败：{}",
                        entry.info_hash,
                        if status.message.trim().is_empty() {
                            "offline failed"
                        } else {
                            status.message.trim()
                        }
                    ),
                    None,
                );
            }
            OfflineTaskState::Running => {}
        }
    }

    enqueued
}

async fn run_subscription_and_delivery_loop(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
    registry: SchedulerJobRegistry,
) {
    // Initialize periodic markers to `None` so due sweeps execute on the first tick after startup
    // rather than idling for a full interval after restart.
    let mut last_sub_sweep: Option<Instant> = None;
    let mut last_feed_poll: Option<Instant> = None;
    let mut last_share_watch: Option<Instant> = None;
    let dl_tracker = Arc::new(tokio::sync::Mutex::new(DownloaderCompletionTracker::new()));
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel_rx) => {
                debug!("subscription & post-delivery loop exited cleanly");
                break;
            }
            _ = tick.tick() => {
                // 1a. Non-PT post-delivery loop (cloud offline, organizing convergence, stuck recovery,
                //     manual offline, standalone downloads) runs independently from PT stage+upload
                //     so multi-GB local uploads NEVER starve cloud/organizing/standalone polling.
                if let Ok(post_guard) = state.post_delivery_lock.clone().try_lock_owned() {
                    let st = state.clone();
                    let tracker = dl_tracker.clone();
                    tokio::spawn(async move {
                        let _guard = post_guard;
                        run_non_pt_post_delivery_cycle(&st).await;

                        let manual_enqueued = poll_manual_offline_tracker(&st).await;
                        if manual_enqueued > 0 {
                            debug!(
                                manual_enqueued,
                                "enqueued MediaPipelineJobs from completed manual offline tasks"
                            );
                        }

                        let mut t = tracker.lock().await;
                        let standalone =
                            poll_standalone_completed_downloads_with_tracker(&st, &mut t).await;
                        if standalone > 0 {
                            debug!(
                                standalone,
                                "handed off completed standalone downloads to pipeline"
                            );
                        }
                    });
                }

                // 1b. PT delivery & seed-guard cleanup lane (holds `pt_poll_lock` only).
                if let Ok(pt_guard) = state.pt_poll_lock.clone().try_lock_owned() {
                    let st = state.clone();
                    tokio::spawn(async move {
                        let _guard = pt_guard;
                        run_pt_delivery_cycle_inner(&st).await;
                    });
                }

                let (sub_enabled, sched_enabled, sweep_mins, feed_poll_mins, share_watch_mins) = {
                    let cfg = state.config.read();
                    (
                        cfg.subscription.enabled,
                        cfg.subscription.effective_scheduler_enabled(),
                        cfg.subscription
                            .effective_active_search_interval_minutes()
                            .max(5),
                        cfg.subscription.effective_feed_poll_interval_minutes().max(1),
                        if cfg.subscription.share_watch_interval_minutes > 0 {
                            cfg.subscription.share_watch_interval_minutes.max(10)
                        } else {
                            30
                        },
                    )
                };

                if !sub_enabled || !sched_enabled {
                    continue;
                }

                // 2. Demand-gated passive source feed poller (including PT/Torznab RSS) in its own lane
                let feed_due = last_feed_poll
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(feed_poll_mins * 60));
                if feed_due
                    && let Ok(feed_guard) = state.feed_poll_lock.clone().try_lock_owned()
                {
                    last_feed_poll = Some(Instant::now());
                    let st = state.clone();
                    let reg = registry.clone();
                    tokio::spawn(async move {
                        let _lock = feed_guard;
                        let _guard = reg.begin("source_feed_poll");
                        let feed_sum = run_poll_all_source_feeds(&st).await;
                        if feed_sum.dispatched > 0 {
                            debug!(
                                dispatched = feed_sum.dispatched,
                                "periodic PollAllSourceFeeds dispatched candidates"
                            );
                        }
                    });
                }

                // 3. Pinned share watcher sweep in its own lane
                let share_due = last_share_watch
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(share_watch_mins * 60));
                if share_due
                    && let Ok(share_guard) = state.share_watch_lock.clone().try_lock_owned()
                {
                    last_share_watch = Some(Instant::now());
                    let st = state.clone();
                    tokio::spawn(async move {
                        let _lock = share_guard;
                        run_pinned_share_watch_sweep(&st).await;
                    });
                }

                // 4. Periodic active subscription search & dispatch sweep in its own lane
                let sweep_due = last_sub_sweep
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(sweep_mins * 60));
                if sweep_due
                    && let Ok(sweep_guard) = state.sub_sweep_lock.clone().try_lock_owned()
                {
                    last_sub_sweep = Some(Instant::now());
                    let st = state.clone();
                    let reg = registry.clone();
                    tokio::spawn(async move {
                        let _lock = sweep_guard;
                        let _guard = reg.begin("subscription_sweep");
                        let delivered = run_subscription_sweep(&st).await;
                        if delivered > 0 {
                            debug!(delivered, "periodic subscription sweep delivered candidates");
                        }
                    });
                }
            }
        }
    }
}

// =============================================================================
// 7. Domain Service Workers: Emby Monitor, Segment Backfill, Delayed Deletions,
//    GraceWorker, PaymentReconciler, and HexPool Reverse Tunnel
// =============================================================================

fn is_emby_delete_source(source: &str) -> bool {
    let s = source.trim().to_ascii_lowercase();
    s == "emby" || s.starts_with("emby_") || s.starts_with("emby-")
}

fn resolve_local_strm_paths_for_deletion(
    strm_cfg: &StrmConfig,
    driver_name: &str,
    remote_path: &str,
    explicit_local_path: &str,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |p: PathBuf| {
        let key = p.to_string_lossy().into_owned();
        if !key.trim().is_empty() && seen.insert(key) {
            out.push(p);
        }
    };

    for part in explicit_local_path.split('|') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            push_unique(PathBuf::from(trimmed));
        }
    }

    // Skip meaningless `resolve_strm_output_path("/pickcode:<pc>")` for synthetic pickcode refs.
    if parse_pickcode_remote_ref(remote_path).is_none() {
        let norm_remote = normalize_cloud_path(remote_path);
        if !norm_remote.is_empty() && norm_remote != "/" {
            for task in &strm_cfg.tasks {
                if !driver_name.trim().is_empty()
                    && !task.storage_name.trim().is_empty()
                    && !task.storage_name.trim().eq_ignore_ascii_case(driver_name.trim())
                {
                    continue;
                }
                let out_dir = effective_strm_output_dir(task, strm_cfg);
                if out_dir.trim().is_empty() {
                    continue;
                }
                let root = normalize_cloud_path(&task.path);
                if path_under_cloud_root(&norm_remote, &root) {
                    if let Ok(Some((_, local_p))) = resolve_strm_output_path(
                        Path::new(&out_dir),
                        &norm_remote,
                        &root,
                        task.strip_prefix,
                    ) {
                        push_unique(local_p);
                    }
                    if root != "/"
                        && let Ok(Some((_, full_local_p))) =
                            resolve_strm_output_path(Path::new(&out_dir), &norm_remote, "/", 0)
                    {
                        push_unique(full_local_p);
                    }
                }
            }
        }
    }

    out
}

/// Clean local `.strm` files, `path_pickcode`, `files`, `remote_file_cache` (raw + canonical driver key),
/// and 115 direct cache for one purged deletion row.
/// All local file deletions (both explicit `item.local_path` and derived `.strm` paths) are strictly
/// guarded by `collect_allowed_local_deletion_roots` + `resolve_safe_local_deletion_path`, rejecting
/// `..` traversal, symlinks, non-regular files, and paths outside configured deletion roots.
/// Returns `(removed_strms, explicit_local_errors)`.
async fn cleanup_caches_and_strm_for_purged_deletion(
    state: &AppState,
    cfg: &HexgateConfig,
    item: &PendingDeletionRow,
    cached_pick_codes: &[String],
) -> (Vec<String>, Vec<String>) {
    let parsed_pickcode = parse_pickcode_remote_ref(&item.remote_path);
    let inline_pick_code = parsed_pickcode.as_ref().and_then(|r| r.as_ref().ok().copied());
    let norm_path = if parsed_pickcode.is_some() {
        String::new()
    } else {
        normalize_cloud_path(&item.remote_path)
    };

    // 1. Clean `path_pickcode` and `files` by BOTH path and pick_code(s), and evict 115 direct-link cache.
    if !norm_path.is_empty() && norm_path != "/" {
        let _ = state.store.delete_path_pickcode_by_path(&norm_path).await;
        if let Some(trimmed) = norm_path.strip_prefix('/')
            && !trimmed.is_empty()
        {
            let _ = state.store.delete_path_pickcode_by_path(trimmed).await;
        }
        let _ = state.store.delete_file_by_path(&norm_path).await;
    }
    let mut pick_codes_to_clean: BTreeSet<String> = cached_pick_codes
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(pc) = inline_pick_code {
        pick_codes_to_clean.insert(pc.to_owned());
    }
    for pc in &pick_codes_to_clean {
        let _ = state.store.delete_path_pickcode_by_pick_code(pc).await;
        let _ = state.pool115.evict_direct_cache_by_pickcode(pc);
    }

    // 2. Clean `remote_file_cache` by BOTH path and remote_file_id across raw and canonical driver keys.
    let canonical_driver = state
        .services
        .filemanager
        .resolve_canonical_driver_key(&item.driver_name);
    let mut driver_keys: BTreeSet<String> = BTreeSet::new();
    driver_keys.insert(item.driver_name.trim().to_owned());
    if !canonical_driver.trim().is_empty() {
        driver_keys.insert(canonical_driver.trim().to_owned());
    }
    for drv_key in &driver_keys {
        if !norm_path.is_empty() && norm_path != "/" {
            let _ = state
                .store
                .delete_remote_file_by_path(drv_key, &norm_path)
                .await;
        }
        if !item.remote_file_id.trim().is_empty() {
            let _ = state
                .store
                .delete_remote_file_by_remote_id(drv_key, item.remote_file_id.trim())
                .await;
        }
    }
    if !item.remote_file_id.trim().is_empty() {
        let _ = state
            .store
            .delete_file_by_fid(item.remote_file_id.trim())
            .await;
    }

    // D1-P2-2: Evict cached non-115 direct URLs for non-115 drivers across raw and canonical keys.
    let drv_trimmed = item.driver_name.trim();
    if !drv_trimmed.is_empty() {
        let is_115_driver = resolve_storage_driver(state, drv_trimmed, "")
            .map(|d| matches!(d.kind(), VfsKind::P115 | VfsKind::P115Open))
            .unwrap_or_else(|| {
                is_generic_115_driver_alias(strip_115_driver_ref_prefixes(drv_trimmed))
            });
        if !is_115_driver {
            let _ = state.evict_non115_url_cache(Some(drv_trimmed));
            let canon_trimmed = canonical_driver.trim();
            if !canon_trimmed.is_empty() && canon_trimmed != drv_trimmed {
                let _ = state.evict_non115_url_cache(Some(canon_trimmed));
            }
        }
    }

    // 3. Remove associated local `.strm` (or explicitly targeted local) files under strict safe-deletion guardrails.
    let allowed_roots = crate::state::collect_allowed_local_deletion_roots(state, cfg);
    let candidates = resolve_local_strm_paths_for_deletion(
        &cfg.strm,
        &item.driver_name,
        &item.remote_path,
        &item.local_path,
    );
    let mut removed_strms = Vec::new();
    let mut explicit_local_errors = Vec::new();
    for path in candidates {
        let is_strm = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("strm"));
        let is_explicit = !item.local_path.trim().is_empty()
            && item
                .local_path
                .split('|')
                .any(|p| Path::new(p.trim()) == path.as_path());
        if !is_strm && !is_explicit {
            continue;
        }

        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            let msg = format!(
                "local deletion path blocked by guardrail (parent traversal): {}",
                path.display()
            );
            warn!(path = %path.display(), "{msg}");
            if is_explicit {
                explicit_local_errors.push(msg);
            }
            continue;
        }

        match tokio::fs::symlink_metadata(&path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !crate::state::is_nonexistent_path_within_allowed_roots(&path, &allowed_roots) {
                    let msg = format!(
                        "local deletion path blocked by guardrail (outside allowed roots): {}",
                        path.display()
                    );
                    warn!(path = %path.display(), "{msg}");
                    if is_explicit {
                        explicit_local_errors.push(msg);
                    }
                }
            }
            Err(e) => {
                let msg = format!("failed to inspect local file {}: {e}", path.display());
                warn!(path = %path.display(), error = %e, "failed to inspect local file during delayed purge");
                if is_explicit {
                    explicit_local_errors.push(msg);
                }
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let msg = format!(
                        "local deletion path blocked by guardrail (symlink): {}",
                        path.display()
                    );
                    warn!(path = %path.display(), "{msg}");
                    if is_explicit {
                        explicit_local_errors.push(msg);
                    }
                    continue;
                }
                if !meta.file_type().is_file() {
                    let msg = format!(
                        "local deletion path blocked by guardrail (not a regular file): {}",
                        path.display()
                    );
                    warn!(path = %path.display(), "{msg}");
                    if is_explicit {
                        explicit_local_errors.push(msg);
                    }
                    continue;
                }
                let Some(safe_path) =
                    crate::state::resolve_safe_local_deletion_path(&path, &allowed_roots)
                else {
                    let msg = format!(
                        "local deletion path blocked by guardrail (outside allowed roots): {}",
                        path.display()
                    );
                    warn!(path = %path.display(), "{msg}");
                    if is_explicit {
                        explicit_local_errors.push(msg);
                    }
                    continue;
                };
                match tokio::fs::remove_file(&safe_path).await {
                    Ok(()) => {
                        if is_strm {
                            removed_strms.push(path.to_string_lossy().into_owned());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        let msg = format!("failed to remove local file {}: {e}", path.display());
                        warn!(path = %safe_path.display(), error = %e, "failed to remove local file during delayed purge");
                        if is_explicit {
                            explicit_local_errors.push(msg);
                        }
                    }
                }
            }
        }
    }

    (removed_strms, explicit_local_errors)
}

/// Execute delayed pending deletions strictly honoring `delete_remote_115_enabled` and user-configured
/// `auto_delete_batch_limit_files` & `auto_delete_batch_limit_gb` circuit breakers (P0 #12).
pub(crate) async fn run_delayed_pending_deletions_once(state: &AppState) -> Result<usize> {
    let cfg = state.config_snapshot();
    let limit_files = cfg.emby.effective_batch_limit_files();
    let limit_gb = cfg.emby.effective_batch_limit_gb();
    let max_bytes = limit_gb.saturating_mul(1024 * 1024 * 1024);

    // Query un-truncated due totals BEFORE fetching batches so SQL `LIMIT` can NEVER hide an excess batch!
    let (total_due_files, total_due_bytes) = state.store.summarize_due_pending_deletions().await?;
    if total_due_files <= 0 {
        return Ok(0);
    }

    // Fetch up to 10,000 due items (capped by Store) to filter by config switch accurately.
    let fetched = state
        .store
        .list_due_pending_deletions(total_due_files.min(10_000))
        .await?;
    if fetched.is_empty() {
        return Ok(0);
    }

    // P2-10(a)/(b) / Go `internal/server/scheduler.go:318-322`:
    // Gate general delayed deletions behind `emby.delayed_delete_enabled`; when disabled, ONLY
    // `"subscription_upgrade"` wash recycle rows remain eligible. Also honor
    // `emby.delete_remote_115_enabled` for Emby delete-sync cloud items.
    let mut eligible = Vec::with_capacity(fetched.len());
    let mut skipped_by_switch = 0usize;
    for row in fetched {
        if !cfg.emby.delayed_delete_enabled
            && !row.source.trim().eq_ignore_ascii_case("subscription_upgrade")
        {
            skipped_by_switch += 1;
            continue;
        }
        if is_emby_delete_source(&row.source)
            && (!row.remote_file_id.trim().is_empty() || !row.remote_path.trim().is_empty())
            && !cfg.emby.delete_remote_115_enabled
        {
            skipped_by_switch += 1;
            continue;
        }
        eligible.push(row);
    }
    if eligible.is_empty() {
        return Ok(0);
    }

    let (effective_files, effective_bytes): (usize, u64) = if skipped_by_switch == 0 {
        (total_due_files as usize, total_due_bytes.max(0) as u64)
    } else {
        let bytes: u64 = eligible.iter().map(|r| r.size_bytes.max(0) as u64).sum();
        (eligible.len(), bytes)
    };

    if effective_files > limit_files {
        let msg = format!(
            "延迟删片安全熔断：本批 {} 个待删文件超过单批上限 {} 个，已中止自动清理",
            effective_files, limit_files
        );
        state.emit_system_log("error", "filemanager", msg.clone(), None);
        let alert = NotificationMessage {
            title: "Hexgate 延迟删片触发安全熔断".into(),
            body: msg.clone(),
            throttle_key: Some("pending_deletion_guard_files".into()),
            throttle_secs: 3600,
        };
        let _ = state.notify_configured_channels(&alert).await;
        return Err(HexError::InvalidInput(msg));
    }

    if max_bytes > 0 && effective_bytes > max_bytes {
        let msg = format!(
            "延迟删片安全熔断：本批 {} 个待删文件总计 {:.2} GB，超过上限 {} GB，已中止自动清理",
            effective_files,
            effective_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            limit_gb
        );
        state.emit_system_log("error", "filemanager", msg.clone(), None);
        let alert = NotificationMessage {
            title: "Hexgate 延迟删片触发安全熔断".into(),
            body: msg.clone(),
            throttle_key: Some("pending_deletion_guard".into()),
            throttle_secs: 3600,
        };
        let _ = state.notify_configured_channels(&alert).await;
        return Err(HexError::InvalidInput(msg));
    }

    // Group eligible rows into local-only vs cloud batches per driver.
    // D1-P1-1: Only treat a row as `local_only` when BOTH `remote_file_id` and `remote_path` are
    // empty; rows carrying a non-empty `remote_path` with an empty `remote_file_id` MUST resolve
    // their real `file_id` via the storage driver before deleting remotely (or fail safely without
    // deleting `.strm` / marking `"purged"`).
    let mut grouped: BTreeMap<String, Vec<PendingDeletionRow>> = BTreeMap::new();
    let mut local_only: Vec<PendingDeletionRow> = Vec::new();
    for item in eligible {
        if item.remote_file_id.trim().is_empty() && item.remote_path.trim().is_empty() {
            local_only.push(item);
        } else {
            grouped
                .entry(item.driver_name.clone())
                .or_default()
                .push(item);
        }
    }

    let mut purged = 0usize;
    let mut all_removed_strms: Vec<String> = Vec::new();
    let mut seen_removed: HashSet<String> = HashSet::new();
    let mut push_removed = |paths: Vec<String>| {
        for p in paths {
            if seen_removed.insert(p.clone()) {
                all_removed_strms.push(p);
            }
        }
    };

    for item in local_only {
        let mut pick_codes = Vec::new();
        if let Some(Ok(pc)) = parse_pickcode_remote_ref(&item.remote_path) {
            pick_codes.push(pc.to_owned());
        } else if parse_pickcode_remote_ref(&item.remote_path).is_none() {
            let norm_path = normalize_cloud_path(&item.remote_path);
            if let Some(pc) =
                lookup_cached_pickcode_for_deletion(state, &item.driver_name, &norm_path).await
            {
                pick_codes.push(pc);
            }
        }
        // D1-P0-1: Execute safe local deletion & guardrail validation BEFORE marking `"purged"`.
        let (removed, explicit_local_errors) =
            cleanup_caches_and_strm_for_purged_deletion(state, &cfg, &item, &pick_codes).await;
        push_removed(removed);
        if !explicit_local_errors.is_empty() {
            let err_msg = explicit_local_errors.join("; ");
            let _ = state
                .store
                .update_pending_deletion_status(item.id, "failed", &err_msg)
                .await;
            continue;
        }
        let _ = state
            .store
            .update_pending_deletion_status(item.id, "purged", "")
            .await;
        purged += 1;
    }

    for (driver_name, rows) in grouped {
        let Some(driver) = resolve_storage_driver(state, &driver_name, "115") else {
            let err_msg = format!("storage driver unavailable for delayed purge: {driver_name}");
            for item in rows {
                let _ = state
                    .store
                    .update_pending_deletion_status(item.id, "failed", &err_msg)
                    .await;
            }
            continue;
        };

        let mut aborted_driver = false;
        let mut driver_deleted_any = false;
        let mut resolved_rows: Vec<(PendingDeletionRow, Vec<String>)> =
            Vec::with_capacity(rows.len());
        for mut item in rows {
            let mut known_pcs = Vec::new();
            if let Some(Ok(inline_pc)) = parse_pickcode_remote_ref(&item.remote_path) {
                known_pcs.push(inline_pc.to_owned());
            }
            if !item.remote_file_id.trim().is_empty() {
                resolved_rows.push((item, known_pcs));
                continue;
            }
            if aborted_driver {
                let _ = state
                    .store
                    .update_pending_deletion_status(
                        item.id,
                        "failed",
                        "aborted after upstream auth/rate-limit error",
                    )
                    .await;
                continue;
            }
            match resolve_remote_file_by_path(state, &driver_name, driver.as_ref(), &item.remote_path)
                .await
            {
                Ok(vfs_file) => {
                    item.remote_file_id = vfs_file.id.trim().to_owned();
                    let resolved_pc = vfs_file.pick_code.trim();
                    if !resolved_pc.is_empty() && !known_pcs.iter().any(|p| p == resolved_pc) {
                        known_pcs.push(resolved_pc.to_owned());
                    }
                    // Backfill real cloud path when resolved from a `pickcode:<pc>` reference so
                    // downstream path cache & .strm cleanup can remove associated artifacts too.
                    let resolved_path = vfs_file.path.trim();
                    if parse_pickcode_remote_ref(&item.remote_path).is_some()
                        && !resolved_path.is_empty()
                        && resolved_path != "/"
                        && parse_pickcode_remote_ref(resolved_path).is_none()
                    {
                        item.remote_path = normalize_cloud_path(resolved_path);
                    }
                    resolved_rows.push((item, known_pcs));
                }
                Err(e) => {
                    if e.is_rate_limited_or_risk() || e.is_auth() {
                        aborted_driver = true;
                    }
                    let msg = e.to_string();
                    warn!(
                        pending_deletion_id = item.id,
                        driver = %driver_name,
                        remote_path = %item.remote_path,
                        error = %msg,
                        "delayed purge failed to resolve remote_file_id by remote_path; preserving .strm and marking failed"
                    );
                    let _ = state
                        .store
                        .update_pending_deletion_status(item.id, "failed", &msg)
                        .await;
                }
            }
        }

        for chunk in resolved_rows.chunks(PURGE_BATCH_CHUNK) {
            if aborted_driver {
                for (item, _) in chunk {
                    let _ = state
                        .store
                        .update_pending_deletion_status(
                            item.id,
                            "failed",
                            "aborted after upstream auth/rate-limit error",
                        )
                        .await;
                }
                continue;
            }

            // Capture cached pick_codes BEFORE deleting so both path & pick_code caches get evicted.
            let mut chunk_pickcodes: Vec<Vec<String>> = Vec::with_capacity(chunk.len());
            for (item, known_pcs) in chunk {
                let mut pcs = known_pcs.clone();
                if let Some(Ok(inline_pc)) = parse_pickcode_remote_ref(&item.remote_path) {
                    if !pcs.iter().any(|p| p == inline_pc) {
                        pcs.push(inline_pc.to_owned());
                    }
                } else if parse_pickcode_remote_ref(&item.remote_path).is_none() {
                    let norm_path = normalize_cloud_path(&item.remote_path);
                    if let Some(pc) =
                        lookup_cached_pickcode_for_deletion(state, &item.driver_name, &norm_path)
                            .await
                        && !pcs.iter().any(|p| p == &pc)
                    {
                        pcs.push(pc);
                    }
                }
                chunk_pickcodes.push(pcs);
            }

            let file_ids: Vec<String> = chunk
                .iter()
                .map(|(r, _)| r.remote_file_id.trim().to_owned())
                .collect();

            match driver.delete_files(&file_ids).await {
                Ok(()) => {
                    driver_deleted_any = true;
                    for ((item, _), pcs) in chunk.iter().zip(chunk_pickcodes.iter()) {
                        let _ = state
                            .store
                            .update_pending_deletion_status(item.id, "purged", "")
                            .await;
                        let (removed, _explicit_errors) =
                            cleanup_caches_and_strm_for_purged_deletion(state, &cfg, item, pcs)
                                .await;
                        push_removed(removed);
                        purged += 1;
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    if e.is_rate_limited_or_risk() || e.is_auth() {
                        warn!(
                            driver = %driver_name,
                            error = %msg,
                            "aborting remaining delayed deletions after rate-limit/risk/auth error"
                        );
                        for (item, _) in chunk {
                            let _ = state
                                .store
                                .update_pending_deletion_status(item.id, "failed", &msg)
                                .await;
                        }
                        aborted_driver = true;
                        continue;
                    }
                    // Item-level fallback for non-fatal partial failures (e.g. one invalid file_id).
                    for (idx, ((item, _), pcs)) in chunk.iter().zip(chunk_pickcodes.iter()).enumerate() {
                        let fid = item.remote_file_id.trim().to_owned();
                        match driver.delete_files(std::slice::from_ref(&fid)).await {
                            Ok(()) => {
                                driver_deleted_any = true;
                                let _ = state
                                    .store
                                    .update_pending_deletion_status(item.id, "purged", "")
                                    .await;
                                let (removed, _explicit_errors) =
                                    cleanup_caches_and_strm_for_purged_deletion(
                                        state, &cfg, item, pcs,
                                    )
                                    .await;
                                push_removed(removed);
                                purged += 1;
                            }
                            Err(item_err) => {
                                let imsg = item_err.to_string();
                                let _ = state
                                    .store
                                    .update_pending_deletion_status(item.id, "failed", &imsg)
                                    .await;
                                if item_err.is_rate_limited_or_risk() || item_err.is_auth() {
                                    for (rem, _) in &chunk[idx + 1..] {
                                        let _ = state
                                            .store
                                            .update_pending_deletion_status(
                                                rem.id, "failed", &imsg,
                                            )
                                            .await;
                                    }
                                    aborted_driver = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if driver_deleted_any {
            let _ = state
                .services
                .filemanager
                .clear_remote_cache(&driver_name)
                .await;
            if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open)
                || is_generic_115_driver_alias(strip_115_driver_ref_prefixes(&driver_name))
            {
                let _ = state.pool115.clear_direct_cache();
            } else {
                let drv_trimmed = driver_name.trim();
                let canonical_driver = state
                    .services
                    .filemanager
                    .resolve_canonical_driver_key(drv_trimmed);
                let canon_trimmed = canonical_driver.trim();
                if !drv_trimmed.is_empty() {
                    let _ = state.evict_non115_url_cache(Some(drv_trimmed));
                }
                if !canon_trimmed.is_empty() && canon_trimmed != drv_trimmed {
                    let _ = state.evict_non115_url_cache(Some(canon_trimmed));
                }
            }
        }
    }

    if !all_removed_strms.is_empty() {
        state
            .notify_media_servers_paths(&[], &all_removed_strms)
            .await;
    }

    if purged > 0 {
        state.emit_system_log(
            "info",
            "filemanager",
            format!(
                "延迟删片队列执行完成：安全清理 {purged} 个到期文件（联动移除 {} 个 STRM）",
                all_removed_strms.len()
            ),
            Some(json!({
                "purged": purged,
                "removed_strms": all_removed_strms.len(),
            })),
        );
        state.emit_topic_event(
            "dashboard",
            json!({
                "purged_deletions": purged,
                "removed_strms": all_removed_strms.len(),
            }),
        );
    }
    Ok(purged)
}

async fn lookup_cached_pickcode_for_deletion(
    state: &AppState,
    driver_name: &str,
    norm_path: &str,
) -> Option<String> {
    if norm_path.is_empty() || norm_path == "/" {
        return None;
    }
    if let Ok(Some(row)) = state
        .store
        .get_remote_file_by_path(driver_name, norm_path)
        .await
        && !row.pick_code.trim().is_empty()
    {
        return Some(row.pick_code);
    }
    state
        .store
        .get_pickcode_by_path(norm_path, 0)
        .await
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
}

/// Drain due rows from `segment_backfill_queue` by syncing current Emby & segment configs onto
/// `state.services.segments` and delegating directly to `MediaSegmentBackfillWorker::drain_once`
/// (ensuring parent Series ProviderIds enrichment, runtime hydration, and circuit breakers run
/// identically for both manual triggers and the 60s periodic scheduler; D1-P1-1).
pub(crate) async fn run_segment_backfill_pass(
    state: &AppState,
    max_jobs: usize,
) -> Result<Vec<BackfillRunOutcome>> {
    let (emby_cfg, seg_cfg, proxy) = {
        let cfg = state.config.read();
        let p = (cfg.emby.media_segments.use_proxy && !cfg.system.proxy.trim().is_empty())
            .then(|| cfg.system.proxy.clone());
        (cfg.emby.clone(), cfg.emby.media_segments.clone(), p)
    };
    if !seg_cfg.enabled {
        return Ok(Vec::new());
    }

    // Keep MediaSegmentsService synced with current Emby & segment configs (preserving circuits/cache).
    let cur_emby = state.services.segments.emby_config();
    if cur_emby.as_ref().is_none_or(|c| {
        c.url.trim() != emby_cfg.url.trim() || c.api_key.trim() != emby_cfg.api_key.trim()
    }) {
        state.services.segments.update_emby_config(emby_cfg.clone());
    }
    let cur_seg = state.services.segments.config();
    if cur_seg.enabled != seg_cfg.enabled
        || cur_seg.introdb_enabled != seg_cfg.introdb_enabled
        || cur_seg.introdb_base_url != seg_cfg.introdb_base_url
        || cur_seg.is_todb_enabled() != seg_cfg.is_todb_enabled()
        || cur_seg.theintrodb_base_url != seg_cfg.theintrodb_base_url
        || cur_seg.todb_enabled != seg_cfg.todb_enabled
        || cur_seg.todb_api_key != seg_cfg.todb_api_key
        || cur_seg.use_proxy != seg_cfg.use_proxy
    {
        state
            .services
            .segments
            .update_config(seg_cfg.clone(), proxy.as_deref());
    }

    MediaSegmentBackfillWorker::new(state.services.segments.clone())
        .drain_once(max_jobs)
        .await
}

async fn run_emby_and_maintenance_loop(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
    registry: SchedulerJobRegistry,
) {
    // P2-10(c): Mark EmbyMonitorService running ONLY when `emby_monitor.enabled && emby_configured`
    // (synced dynamically on every tick and reset to `false` on worker exit).
    state
        .services
        .monitor
        .set_running(emby_monitor_should_run_with_state(&state, &state.config.read()));
    let monitor_for_drop = state.services.monitor.clone();
    let _monitor_running_guard = RunningFlagGuard::new(move || {
        monitor_for_drop.set_running(false);
    });

    let segment_worker = MediaSegmentBackfillWorker::new(state.services.segments.clone());
    if let Ok(recovered) = segment_worker.recover_stale(600).await
        && recovered > 0
    {
        info!(recovered, "recovered stale segment backfill jobs on startup");
    }

    let mut tick_fast = tokio::time::interval(Duration::from_secs(10));
    tick_fast.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick_fast.tick().await;

    let boot_at = Instant::now();
    let mut last_emby_poll = Instant::now();
    let mut last_segment_drain = Instant::now();
    let mut last_disabled_persist = Instant::now();
    let mut last_guest_vip_sync: Option<Instant> = None;
    let mut last_guest_cleanup = Instant::now();
    let mut last_session_gc = Instant::now();
    let mut last_coplay_gc = Instant::now();
    let mut last_purge = Instant::now();
    let mut last_hexpool_sync = Instant::now();

    loop {
        tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel_rx) => {
                debug!("emby monitor & maintenance loop exited cleanly");
                break;
            }
            _ = tick_fast.tick() => {
                // 1. Emby Monitor live session poll (`EmbyMonitorService::poll_sessions_once` uses
                //    `format_episode_display_title`, `record_playback_all`, and rich session snapshots)
                let (
                    emby_enabled,
                    poll_secs,
                    emby_configured,
                    segments_enabled,
                    guest_cleanup_enabled,
                    hexpool_enabled,
                    hexpool_interval_secs,
                ) = {
                    let cfg = state.config.read();
                    (
                        cfg.emby_monitor.enabled,
                        cfg.emby_monitor.poll_interval_seconds.max(10),
                        !cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty()
                            || state.host_users().is_some(),
                        cfg.emby.media_segments.enabled,
                        any_guest_cleanup_enabled(&cfg),
                        cfg.hexpool.enabled
                            && (cfg.hexpool.auto_sync
                                || cfg.hexpool.publish_enabled
                                || (!cfg.hexpool.pool_url.trim().is_empty()
                                    && !cfg.hexpool.node_token.trim().is_empty())),
                        cfg.hexpool.effective_auto_sync_interval_min() * 60,
                    )
                };
                state
                    .services
                    .monitor
                    .set_running(emby_enabled && emby_configured);
                if emby_enabled
                    && emby_configured
                    && last_emby_poll.elapsed() >= Duration::from_secs(poll_secs)
                {
                    last_emby_poll = Instant::now();
                    match state.services.monitor.poll_sessions_once().await {
                        Ok(summary) => {
                            for alert in &summary.alerts {
                                let msg = NotificationMessage {
                                    title: format!(
                                        "Emby 风控告警：{} ({})",
                                        alert.user_name, alert.risk_type
                                    ),
                                    body: alert.detail.clone(),
                                    throttle_key: Some(format!(
                                        "emby_risk:{}:{}",
                                        alert.user_id, alert.risk_type
                                    )),
                                    throttle_secs: 300,
                                };
                                let _ = state.notify_configured_channels(&msg).await;
                                state.emit_system_log(
                                    "warn",
                                    "emby",
                                    format!("Emby 风控告警：{}", alert.detail),
                                    Some(json!(alert)),
                                );
                                state.emit_topic_event("emby", json!({ "risk_alert": alert }));
                            }
                            if summary.live_sessions > 0 || summary.ended_sessions > 0 {
                                state.emit_topic_event(
                                    "playback",
                                    json!({
                                        "live_sessions": summary.live_sessions,
                                        "ended_sessions": summary.ended_sessions,
                                    }),
                                );
                            }
                        }
                        Err(e) => {
                            debug!(error = %e, "EmbyMonitorService::poll_sessions_once skipped/failed");
                        }
                    }
                }

                // 2. Persist auto-disabled 115 cookie accounts to `config.yaml` every 30s (P0 #17)
                if last_disabled_persist.elapsed() >= Duration::from_secs(30) {
                    last_disabled_persist = Instant::now();
                    let persisted = state.persist_disabled_115_accounts().await;
                    if persisted > 0 {
                        info!(persisted, "persisted auto-disabled 115 cookie accounts to config.yaml");
                    }
                }

                // 3. Sync real 115 guest VIP expiry timestamps shortly after boot (20s) + every 6h
                let guest_vip_due = match last_guest_vip_sync {
                    None => boot_at.elapsed() >= Duration::from_secs(20),
                    Some(prev) => prev.elapsed() >= Duration::from_secs(6 * 3600),
                };
                if guest_vip_due {
                    last_guest_vip_sync = Some(Instant::now());
                    let synced = state.pool115.sync_guest_vip_statuses().await;
                    if synced > 0 {
                        debug!(synced, "synced 115 guest account VIP expiry statuses");
                    }
                }

                // 4. MediaSegments Backfill Queue Consumer (every 60s, resolving parent Series ProviderIds)
                if segments_enabled && last_segment_drain.elapsed() >= Duration::from_secs(60) {
                    last_segment_drain = Instant::now();
                    let _guard = registry.begin("segment_backfill");
                    match run_segment_backfill_pass(&state, 5).await {
                        Ok(outcomes) if !outcomes.is_empty() => {
                            let saved: usize = outcomes.iter().map(|o| o.saved_segments).sum();
                            if saved > 0 {
                                state.emit_topic_event(
                                    "emby",
                                    json!({
                                        "segments_backfilled": saved,
                                        "items": outcomes.len(),
                                    }),
                                );
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            debug!(error = %e, "run_segment_backfill_pass failed");
                        }
                    }
                }

                // 5. Stale playback session & sticky cache GC (every 60s)
                if last_session_gc.elapsed() >= Duration::from_secs(60) {
                    last_session_gc = Instant::now();
                    let evicted = state.services.monitor.gc_stale_sessions();
                    if evicted > 0 {
                        debug!(evicted, "gc evicted stale playback sessions");
                    }
                    let sticky_evicted = state.pool115.clean_expired_sticky();
                    if sticky_evicted > 0 {
                        debug!(sticky_evicted, "gc evicted expired sticky routes");
                    }
                    if let Ok(refunded) = state.services.economy.refund_expired_coupons(100).await
                        && refunded > 0
                    {
                        debug!(refunded, "refunded expired user red packets");
                    }
                }

                // 5b. 115 Guest Space Watermark Cleanup every 5 minutes (local ledger first, Audit 3.9)
                if guest_cleanup_enabled && last_guest_cleanup.elapsed() >= Duration::from_secs(300) {
                    last_guest_cleanup = Instant::now();
                    let _guard = registry.begin("guest_cleanup");
                    let _ = run_guest_watermark_cleanup(&state, false).await;
                }

                // 6. Expired CoPlay copies cleanup (every 5 minutes)
                if last_coplay_gc.elapsed() >= Duration::from_secs(300) {
                    last_coplay_gc = Instant::now();
                    let cleaned = state.pool115.clean_expired_coplay_copies().await;
                    if cleaned > 0 {
                        debug!(cleaned, "gc cleaned expired CoPlay copy files");
                    }
                }

                // 7. Delayed pending deletions queue executor (every 5 minutes)
                if last_purge.elapsed() >= Duration::from_secs(300) {
                    last_purge = Instant::now();
                    let _guard = registry.begin("delayed_deletions");
                    if let Err(e) = run_delayed_pending_deletions_once(&state).await {
                        warn!(error = %e, "delayed pending deletion pass aborted/failed");
                    }
                }

                // 8. Periodic HexPool scan & published index sync (honoring effective_auto_sync_interval_min)
                if hexpool_enabled
                    && last_hexpool_sync.elapsed() >= Duration::from_secs(hexpool_interval_secs)
                {
                    last_hexpool_sync = Instant::now();
                    let _guard = registry.begin("hexpool_sync");
                    if let Err(e) = run_hexpool_sync_once(&state).await {
                        debug!(error = %e, "periodic HexPool publish sync failed");
                    }
                }
            }
        }
    }
    state.services.monitor.set_running(false);
}

/// D5-P1-1: Recover stale `pending` points redeem orders (warn-only, never interrupts loop).
pub(crate) async fn run_stale_pending_redeem_recovery_once(state: &AppState) -> usize {
    match state
        .services
        .economy
        .recover_stale_pending_redeem_orders(
            None,
            hexgate_services::economy::DEFAULT_STALE_PENDING_REDEEM_SECS,
        )
        .await
    {
        Ok(recovered) => {
            if recovered > 0 {
                warn!(
                    recovered,
                    "recovered stale pending points redeem orders"
                );
                state.emit_system_log(
                    "warn",
                    "economy",
                    format!("积分兑换遗留订单兜底恢复：已处理 {recovered} 笔超时 pending 订单"),
                    Some(json!({ "recovered": recovered })),
                );
            }
            recovered
        }
        Err(e) => {
            warn!(error = %e, "recover_stale_pending_redeem_orders pass failed");
            0
        }
    }
}

async fn run_economy_and_payment_loop(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
) {
    // Wire live shared `state.grace_worker` and `state.payment_reconciler` (NOT disconnected local copies!)
    let grace_worker = state.grace_worker.clone();
    let payment_reconciler = state.payment_reconciler.clone();
    grace_worker.set_running(true);
    payment_reconciler.set_running(true);
    let gw_for_drop = grace_worker.clone();
    let pr_for_drop = payment_reconciler.clone();
    let _running_guard = RunningFlagGuard::new(move || {
        gw_for_drop.set_running(false);
        pr_for_drop.set_running(false);
    });

    // D5-P1-1: Immediate startup recovery pass for stale `pending` points redeem orders.
    run_stale_pending_redeem_recovery_once(&state).await;

    let mut last_grace = Instant::now();
    let mut last_reconcile = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel_rx) => {
                debug!("economy grace & payment reconciler loop exited cleanly");
                break;
            }
            _ = tick.tick() => {
                // 0. D5-P1-1: Periodic fallback recovery for stale `pending` redeem orders even
                //    when GraceWorker is disabled or its hourly cadence has not elapsed yet.
                run_stale_pending_redeem_recovery_once(&state).await;

                // 1. Hourly Economy GraceWorker pass (deductions, 25d warning, 30d disablement, temp perk revoke)
                if last_grace.elapsed() >= Duration::from_secs(3600) {
                    last_grace = Instant::now();
                    match grace_worker.run_now().await {
                        Ok(sum) => {
                            if sum.grace_deducted > 0
                                || sum.grace_warned > 0
                                || sum.auto_banned > 0
                                || sum.temp_perks_reverted > 0
                            {
                                state.emit_system_log(
                                    "info",
                                    "economy",
                                    format!(
                                        "宽限期巡检完成：扣费 {}、25天警告 {}、30天禁号 {}、回收临时特权 {}",
                                        sum.grace_deducted,
                                        sum.grace_warned,
                                        sum.auto_banned,
                                        sum.temp_perks_reverted
                                    ),
                                    Some(json!(sum)),
                                );
                            }
                        }
                        Err(e) => warn!(error = %e, "GraceWorker hourly pass failed"),
                    }
                }

                // 2. PaymentReconciler periodic pass (query-before-expire, lost callback recovery, failed grant retries)
                let (pay_enabled, interval_secs) = {
                    let cfg = state.config.read();
                    (
                        cfg.payment.enabled,
                        cfg.payment.effective_query_interval_seconds(),
                    )
                };
                if last_reconcile.elapsed() >= Duration::from_secs(interval_secs) {
                    last_reconcile = Instant::now();
                    if pay_enabled {
                        match payment_reconciler.run_once().await {
                            Ok(sum) => {
                                if sum.paid_recovered > 0
                                    || sum.grants_retried > 0
                                    || sum.expired_closed > 0
                                    || sum.fee_errors > 0
                                {
                                    state.emit_system_log(
                                        "info",
                                        "payment",
                                        format!(
                                            "支付对账完成：补单 {}、重试发放 {}、关单 {}、金额异常 {}",
                                            sum.paid_recovered,
                                            sum.grants_retried,
                                            sum.expired_closed,
                                            sum.fee_errors
                                        ),
                                        Some(json!(sum)),
                                    );
                                }
                            }
                            Err(e) => warn!(error = %e, "PaymentReconciler pass failed"),
                        }
                    } else if let Ok(expired) = state.services.payment.expire_unpaid_orders(100).await
                        && expired > 0
                    {
                        debug!(expired, "expired unpaid payment orders while payment disabled");
                    }
                }
            }
        }
    }
}

async fn run_hexpool_tunnel_supervisor(
    state: AppState,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let mut cfg_events = state.events.subscribe();

    loop {
        if *cancel_rx.borrow() {
            break;
        }
        let hp = state.config.read().hexpool.clone();
        let active_target = (hp.enabled
            && !hp.pool_url.trim().is_empty()
            && !hp.node_token.trim().is_empty())
        .then(|| (hp.pool_url.trim().to_owned(), hp.node_token.trim().to_owned()));

        let Some((pool_url, node_token)) = active_target else {
            state.record_hexpool_ws_status(false, None);
            // Park quietly with 0 network traffic until shutdown or config change.
            tokio::select! {
                biased;
                _ = wait_cancel(&mut cancel_rx) => break,
                ev = cfg_events.recv() => {
                    match ev {
                        Ok(e) if e.topic.eq_ignore_ascii_case("config") => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            debug!(
                                skipped,
                                "HexPool tunnel supervisor lagged while parked; re-checking config snapshot"
                            );
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        _ => continue,
                    }
                }
            }
        };

        let status_state = state.clone();
        let on_status: HexPoolTunnelStatusHook = Arc::new(move |connected, last_err| {
            status_state.record_hexpool_ws_status(connected, last_err.as_deref());
        });
        let event_state = state.clone();
        let on_event: HexPoolTunnelEventHook = Arc::new(move || {
            event_state.record_hexpool_ws_event();
        });
        let tunnel = match HexPoolTunnelClient::new(
            state.services.hexpool.clone(),
            &pool_url,
            node_token.clone(),
        ) {
            Ok(t) => t.with_telemetry_hooks(Some(on_status), Some(on_event)),
            Err(e) => {
                let err_msg = e.to_string();
                state.record_hexpool_ws_status(false, Some(&err_msg));
                warn!(error = %e, "invalid HexPool tunnel configuration; waiting for config update");
                if sleep_or_cancel(Duration::from_secs(30), &mut cancel_rx).await {
                    break;
                }
                continue;
            }
        };

        let (child_tx, child_rx) = watch::channel(false);
        let mut tunnel_task = tokio::spawn(async move {
            tunnel.run_with_reconnect(child_rx).await;
        });

        let should_exit = loop {
            tokio::select! {
                biased;
                _ = wait_cancel(&mut cancel_rx) => {
                    let _ = child_tx.send(true);
                    let _ = tokio::time::timeout(Duration::from_secs(5), &mut tunnel_task).await;
                    break true;
                }
                _ = &mut tunnel_task => {
                    break *cancel_rx.borrow();
                }
                ev = cfg_events.recv() => {
                    let should_recheck = match ev {
                        Ok(e) if e.topic.eq_ignore_ascii_case("config") => true,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(
                                skipped,
                                "HexPool tunnel supervisor lagged behind broadcast channel; re-checking config snapshot"
                            );
                            true
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            let _ = child_tx.send(true);
                            let _ = tokio::time::timeout(Duration::from_secs(5), &mut tunnel_task).await;
                            break true;
                        }
                        _ => false,
                    };
                    if should_recheck {
                        let next_hp = state.config_snapshot().hexpool;
                        let changed = !next_hp.enabled
                            || next_hp.pool_url.trim() != pool_url
                            || next_hp.node_token.trim() != node_token;
                        if changed {
                            let _ = child_tx.send(true);
                            let _ = tokio::time::timeout(Duration::from_secs(5), &mut tunnel_task).await;
                            break false;
                        }
                    }
                }
            }
        };

        if should_exit {
            break;
        }
    }
    debug!("HexPool tunnel supervisor exited cleanly");
}

// =============================================================================
// 8. Unit Tests (Cron, Cooperative Cancellation, P0-16 Pipeline, Recovery, Guards)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::TimeZone;
    use hexgate_core::{
        BehaviorEvent, DownloadInfo, SpaceInfo, UploadOutcome, VfsFile, VfsKind,
    };
    use hexgate_db::{Database, DownloadEpisodePlanRow};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn cron_fire_tracker_matches_and_deduplicates_within_same_minute() {
        let mut tracker = CronFireTracker::new();
        let sched_0800 = CronSchedule::parse(CRON_DAILY_SIGNIN).unwrap();
        let sched_0420 = CronSchedule::parse(CRON_EMBY_SHADOW_FULL).unwrap();
        let sched_30m = CronSchedule::parse(CRON_EMBY_SHADOW_INC).unwrap();

        let t1 = Utc.with_ymd_and_hms(2026, 6, 15, 8, 0, 5).unwrap();
        let t1_again = Utc.with_ymd_and_hms(2026, 6, 15, 8, 0, 42).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 6, 15, 8, 1, 0).unwrap();
        let t_next_day = Utc.with_ymd_and_hms(2026, 6, 16, 8, 0, 1).unwrap();

        assert!(tracker.should_fire("signin", &sched_0800, &t1));
        assert!(!tracker.should_fire("signin", &sched_0800, &t1_again));
        assert!(!tracker.should_fire("signin", &sched_0800, &t2));
        assert!(tracker.should_fire("signin", &sched_0800, &t_next_day));

        let t0420 = Utc.with_ymd_and_hms(2026, 6, 15, 4, 20, 10).unwrap();
        assert!(tracker.should_fire("shadow_full", &sched_0420, &t0420));
        assert!(!tracker.should_fire("shadow_full", &sched_0420, &t0420));

        let t0430 = Utc.with_ymd_and_hms(2026, 6, 15, 4, 30, 3).unwrap();
        assert!(tracker.should_fire("shadow_inc", &sched_30m, &t0430));
        assert!(!tracker.should_fire("shadow_inc", &sched_30m, &t0430));
    }

    #[tokio::test]
    async fn scheduler_handle_cooperative_shutdown_converges_cleanly_without_abort() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let handle = spawn_scheduler(state.clone());
        assert!(handle.task_count() >= 8);
        assert!(!handle.is_finished());

        let converged = handle
            .shutdown_with_timeout(Duration::from_secs(5))
            .await;
        assert!(converged, "all scheduler tasks must converge cooperatively");

        // Also test shutdown via state.shutdown_tx + handle.abort() compatibility path
        let handle2 = spawn_background_scheduler(state.clone());
        let _ = state.shutdown_tx.send(true);
        handle2.abort();
        let converged2 = handle2
            .shutdown_with_timeout(Duration::from_secs(5))
            .await;
        assert!(converged2, "shutdown_tx + abort() compatibility path must converge");
    }

    #[tokio::test]
    async fn media_pipeline_startup_recovery_handles_interrupted_transfers_and_running_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let snap_id = state
            .store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                share_code: "sw_rec".into(),
                save_path: "/Inbox".into(),
                task_index: 0,
                top_level_json: r#"["Show"]"#.into(),
                files_json: "[]".into(),
                status: "processing".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let mk_job = |stage: &str, status: &str, snapshot_id: i64| MediaPipelineJobRow {
            id: 0,
            correlation_id: format!("rec-{stage}"),
            identity_mode: "locked".into(),
            origin: "subscription".into(),
            subscription_id: 1,
            media_request_id: 0,
            media_type: "tv".into(),
            tmdb_id: 95396,
            canonical_title: "Severance".into(),
            original_title: "Severance".into(),
            media_year: 2022,
            season_number: Some(2),
            start_episode_number: 1,
            total_episode_count: 1,
            organizer_task_index: 0,
            strm_task_indexes_json: "[0]".into(),
            auto_organize: true,
            auto_generate_strm: true,
            overwrite_existing: false,
            snapshot_id,
            stage: stage.into(),
            status: status.into(),
            error_code: String::new(),
            error_message: String::new(),
            attempts: 1,
            last_attempt_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        };

        let transfer_id = state
            .store
            .create_media_pipeline_job(&mk_job("transfer", "running", 0))
            .await
            .unwrap();
        let organize_id = state
            .store
            .create_media_pipeline_job(&mk_job("organize", "running", snap_id))
            .await
            .unwrap();
        let strm_id = state
            .store
            .create_media_pipeline_job(&mk_job("strm", "running", 0))
            .await
            .unwrap();

        let (interrupted, requeued) = recover_media_pipelines_on_startup(&state).await;
        assert_eq!(interrupted, 1);
        assert_eq!(requeued, 2);

        let j_tr = state
            .store
            .get_media_pipeline_job(transfer_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(j_tr.status, "needs_review");
        assert_eq!(j_tr.error_code, "TRANSFER_INTERRUPTED");

        let j_org = state
            .store
            .get_media_pipeline_job(organize_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(j_org.stage, "organize");
        assert_eq!(j_org.status, "pending");

        let snap_after = state
            .store
            .get_share_transfer_snapshot(snap_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap_after.status, "pending");

        let j_strm = state
            .store
            .get_media_pipeline_job(strm_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(j_strm.stage, "strm");
        assert_eq!(j_strm.status, "pending");
    }

    struct InMemoryCloudDriver {
        account: String,
        files: Mutex<HashMap<String, VfsFile>>,
        dirs: Mutex<HashMap<String, String>>,
        changes: Mutex<Vec<BehaviorEvent>>,
        deleted_ids: Mutex<Vec<String>>,
        uploaded_paths: Mutex<Vec<String>>,
        next_id: AtomicUsize,
        full_tree_scans: AtomicUsize,
    }

    impl InMemoryCloudDriver {
        fn new(initial_files: Vec<VfsFile>) -> Self {
            let mut dirs = HashMap::new();
            dirs.insert("/".into(), "0".into());
            dirs.insert("/Inbox".into(), "d_inbox".into());
            dirs.insert("/TV".into(), "d_tv".into());
            dirs.insert("/Movies".into(), "d_movies".into());
            let mut map = HashMap::new();
            for f in initial_files {
                map.insert(f.id.clone(), f);
            }
            Self {
                account: "mock115".into(),
                files: Mutex::new(map),
                dirs: Mutex::new(dirs),
                changes: Mutex::new(Vec::new()),
                deleted_ids: Mutex::new(Vec::new()),
                uploaded_paths: Mutex::new(Vec::new()),
                next_id: AtomicUsize::new(100),
                full_tree_scans: AtomicUsize::new(0),
            }
        }

        fn with_account_name(mut self, name: impl Into<String>) -> Self {
            self.account = name.into();
            self
        }

        fn with_dir(self, path: &str, id: &str) -> Self {
            self.dirs
                .lock()
                .unwrap()
                .insert(normalize_cloud_path(path), id.to_owned());
            self
        }

        fn dir_path_for_id(&self, id: &str) -> String {
            self.dirs
                .lock()
                .unwrap()
                .iter()
                .find_map(|(p, did)| (did == id).then(|| p.clone()))
                .unwrap_or_else(|| "/".into())
        }
    }

    #[async_trait]
    impl StorageDriver for InMemoryCloudDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }

        fn account_name(&self) -> &str {
            &self.account
        }

        async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
            let norm = normalize_cloud_path(path);
            let dirs = self.dirs.lock().unwrap();
            let Some(id) = dirs.get(&norm) else {
                return Err(HexError::NotFound(format!("dir not found: {norm}")));
            };
            Ok(VfsFile {
                id: id.clone(),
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
            let files = self.files.lock().unwrap();
            Ok(files
                .values()
                .filter(|f| f.parent_id == dir_id)
                .cloned()
                .collect())
        }

        async fn list_flat_tree(
            &self,
            dir_id: &str,
            root_path: &str,
            _file_type: Option<u8>,
        ) -> Result<Vec<VfsFile>> {
            self.full_tree_scans.fetch_add(1, Ordering::SeqCst);
            let norm = normalize_cloud_path(root_path);
            let files = self.files.lock().unwrap();
            Ok(files
                .values()
                .filter(|f| {
                    f.parent_id == dir_id
                        || f.path == norm
                        || f.path.starts_with(&format!("{norm}/"))
                })
                .cloned()
                .collect())
        }

        async fn resolve_download(&self, _pick_code: &str, _user_agent: &str) -> Result<DownloadInfo> {
            Err(HexError::Unsupported("not needed".into()))
        }

        async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
            let parent_path = self.dir_path_for_id(parent_id);
            let full = if parent_path == "/" {
                format!("/{name}")
            } else {
                format!("{parent_path}/{name}")
            };
            let mut dirs = self.dirs.lock().unwrap();
            if let Some(existing) = dirs.get(&full) {
                return Ok(existing.clone());
            }
            let id = format!("d_{}", self.next_id.fetch_add(1, Ordering::SeqCst));
            dirs.insert(full, id.clone());
            Ok(id)
        }

        async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
            let dst_path = self.dir_path_for_id(dst_dir_id);
            let mut files = self.files.lock().unwrap();
            for fid in file_ids {
                if let Some(f) = files.get_mut(fid) {
                    f.parent_id = dst_dir_id.to_owned();
                    f.path = if dst_path == "/" {
                        format!("/{}", f.name)
                    } else {
                        format!("{dst_path}/{}", f.name)
                    };
                }
            }
            Ok(())
        }

        async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
            let mut files = self.files.lock().unwrap();
            for (fid, new_name) in renames {
                if let Some(f) = files.get_mut(fid) {
                    f.name = new_name.clone();
                    let parent = Path::new(&f.path)
                        .parent()
                        .map(|p| normalize_cloud_path(&p.to_string_lossy()))
                        .unwrap_or_else(|| "/".into());
                    f.path = if parent == "/" {
                        format!("/{new_name}")
                    } else {
                        format!("{parent}/{new_name}")
                    };
                }
            }
            Ok(())
        }

        async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
            let mut files = self.files.lock().unwrap();
            let mut del = self.deleted_ids.lock().unwrap();
            for fid in file_ids {
                files.remove(fid);
                del.push(fid.clone());
            }
            Ok(())
        }

        async fn upload_file(
            &self,
            local_path: &Path,
            remote_dir_id: &str,
            remote_name: &str,
        ) -> Result<UploadOutcome> {
            let file_size = std::fs::metadata(local_path)
                .map(|m| m.len() as i64)
                .unwrap_or(0);
            let file_sha1 = compute_local_file_sha1_hex(local_path).await.unwrap_or_default();
            let dir_path = self.dir_path_for_id(remote_dir_id);
            let full_path = if dir_path == "/" {
                format!("/{remote_name}")
            } else {
                format!("{dir_path}/{remote_name}")
            };
            let seq = self.next_id.fetch_add(1, Ordering::SeqCst);
            let fid = format!("f_up_{seq}");
            let pc = format!("pc_up_{seq}");
            self.files.lock().unwrap().insert(
                fid.clone(),
                VfsFile {
                    id: fid,
                    parent_id: remote_dir_id.to_owned(),
                    name: remote_name.to_owned(),
                    path: full_path.clone(),
                    is_dir: false,
                    size: file_size,
                    pick_code: pc.clone(),
                    sha1: file_sha1.clone(),
                    ..Default::default()
                },
            );
            self.uploaded_paths.lock().unwrap().push(full_path);
            Ok(UploadOutcome {
                rapid: false,
                file_name: remote_name.to_owned(),
                file_size,
                sha1: file_sha1,
                remote_dir_id: remote_dir_id.to_owned(),
                pick_code: Some(pc),
            })
        }

        async fn list_changes(&self, offset: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
            let events = self.changes.lock().unwrap();
            Ok(events.iter().skip(offset).take(limit).cloned().collect())
        }

        async fn space_info(&self) -> Result<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    async fn spawn_emby_update_capture_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_srv = captured.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let cap_inner = cap_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut expected: Option<usize> = None;
                    while let Ok(n) = sock.read(&mut tmp).await {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if expected.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.trim()
                                        .eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            expected = Some(pos + 4 + cl);
                        }
                        if expected.is_some_and(|t| buf.len() >= t) {
                            break;
                        }
                    }
                    let raw_req = String::from_utf8_lossy(&buf).into_owned();
                    let first_line = raw_req.lines().next().unwrap_or("");
                    if first_line.starts_with("GET ")
                        && first_line.contains("/Library/VirtualFolders")
                    {
                        let body = r#"[{"Path":"/container/strm","Locations":["/container/strm"]}]"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if first_line.starts_with("GET ")
                        && first_line.contains("/Library/MediaFolders")
                    {
                        let body =
                            r#"{"Items":[{"Path":"/container/strm","Locations":["/container/strm"]}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    cap_inner.lock().unwrap().push(raw_req);
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        (format!("http://{addr}"), captured)
    }

    #[tokio::test]
    async fn media_pipeline_p0_16_runs_full_four_stage_organize_targeted_strm_emby_sse_loop() {
        let dir = tempfile::tempdir().unwrap();
        let strm_out = dir.path().join("strm_out");
        std::fs::create_dir_all(&strm_out).unwrap();
        let (emby_url, emby_reqs) = spawn_emby_update_capture_server().await;

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mock_driver = Arc::new(InMemoryCloudDriver::new(vec![VfsFile {
            id: "f_ep1".into(),
            parent_id: "d_inbox".into(),
            name: "Severance.S02E01.2160p.WEB-DL.mkv".into(),
            path: "/Inbox/Severance.S02E01.2160p.WEB-DL.mkv".into(),
            size: 200 * 1024 * 1024,
            is_dir: false,
            pick_code: "pc_sev_s02e01".into(),
            sha1: "AABBCC112233".into(),
            ..Default::default()
        }]));
        state.drivers.register("115", mock_driver.clone());

        {
            let mut cfg = state.config.write();
            cfg.system.host = "192.168.50.10".into();
            cfg.emby.url = emby_url;
            cfg.emby.api_key = "test-emby-key".into();
            cfg.emby.hexgate_strm_path = strm_out.to_string_lossy().into_owned();
            cfg.emby.emby_strm_path = "/container/strm".into();
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "cloud-org".into(),
                enabled: true,
                task_type: "cloud".into(),
                source_path: "/Inbox".into(),
                movie_dest_path: "/Movies".into(),
                tv_dest_path: "/TV".into(),
                driver_name: "115".into(),
                auto_generate_strm: true,
                strm_task_index: 0,
                ..Default::default()
            }];
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "tv-strm".into(),
                path: "/TV".into(),
                output_dir: strm_out.to_string_lossy().into_owned(),
                storage_name: "115".into(),
                storage_type: "115".into(),
                enabled: true,
                ..Default::default()
            }];
        }

        let job_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "p0-16-test".into(),
                identity_mode: "locked".into(),
                origin: "subscription".into(),
                subscription_id: 7,
                media_request_id: 0,
                media_type: "tv".into(),
                tmdb_id: 95396,
                canonical_title: "Severance".into(),
                original_title: "Severance".into(),
                media_year: 2022,
                season_number: Some(2),
                start_episode_number: 1,
                total_episode_count: 10,
                organizer_task_index: 0,
                strm_task_indexes_json: "[0]".into(),
                auto_organize: true,
                auto_generate_strm: true,
                overwrite_existing: false,
                snapshot_id: 0,
                stage: "organize".into(),
                status: "pending".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // Seed 3-coordinate EpisodePlan overriding library episode to S02E05
        state
            .store
            .upsert_episode_plan(&DownloadEpisodePlanRow {
                id: 0,
                plan_key: "plan-p016".into(),
                subscription_id: Some(7),
                attempt_id: None,
                pipeline_job_id: Some(job_id),
                organizer_record_id: None,
                tmdb_id: 95396,
                media_type: "tv".into(),
                media_title: "Severance".into(),
                file_index: 0,
                file_path: "/Inbox/Severance.S02E01.2160p.WEB-DL.mkv".into(),
                file_size: 200 * 1024 * 1024,
                source_season: 2,
                source_episode: 1,
                library_season: 2,
                library_episode: 5,
                canonical_season: 2,
                canonical_episode: 5,
                selected: true,
                organize_status: "pending".into(),
                target_path: String::new(),
                split_package_detected: false,
                split_package_reason: String::new(),
                note: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let mut sse_rx = state.events.subscribe();
        let consumed = process_queued_media_pipelines(&state).await;
        assert_eq!(consumed, 1);

        // 1. Verify pipeline reached terminal completed/succeeded (Go parity P0 #7.10)
        let final_job = state
            .store
            .get_media_pipeline_job(job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(final_job.status, "succeeded");
        assert_eq!(final_job.stage, "completed");

        // 2. Verify Stage 1 actually organized the file & persisted organizer_records using 3-coord S02E05!
        let records = state
            .store
            .list_succeeded_organizer_records_by_pipeline(job_id)
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].season, 2);
        assert_eq!(records[0].episode, 5);
        assert!(records[0].current_path.contains("S02E05"));

        // 3. Verify Stage 2 generated targeted .strm ONLY (1 scan for Inbox organize, 0 scans for /TV STRM!)
        assert_eq!(
            mock_driver.full_tree_scans.load(Ordering::SeqCst),
            1,
            "STRM stage must NOT trigger full-drive list_flat_tree rescan"
        );
        let mut strm_files = Vec::new();
        fn collect_strms(dir: &Path, out: &mut Vec<PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        collect_strms(&p, out);
                    } else if p.extension().and_then(|s| s.to_str()) == Some("strm") {
                        out.push(p);
                    }
                }
            }
        }
        collect_strms(&strm_out, &mut strm_files);
        assert_eq!(strm_files.len(), 1);
        assert!(strm_files[0].to_string_lossy().contains("S02E05"));
        let strm_content = std::fs::read_to_string(&strm_files[0]).unwrap();
        assert!(
            strm_content.contains("192.168.50.10"),
            "targeted STRM must inherit config.system.host, got: {strm_content}"
        );

        // 4. Verify Stage 3 sent container-mapped Emby /Library/Media/Updated notification
        let reqs = emby_reqs.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].contains("/emby/Library/Media/Updated"));
        assert!(reqs[0].contains("/container/strm"));

        // 5. Verify Stage 4 emitted strm / emby / dashboard SSE topics
        let mut topics = HashSet::new();
        while let Ok(ev) = sse_rx.try_recv() {
            topics.insert(ev.topic);
        }
        assert!(topics.contains("strm"));
        assert!(topics.contains("emby"));
        assert!(topics.contains("dashboard"));

        // 6. Verify ServerWashCleanupBackend inspects pipeline & enqueues wash deletion cleanly
        let wash = ServerWashCleanupBackend {
            state: state.clone(),
        };
        let insp = wash.inspect_pipeline_job(job_id).await.unwrap();
        assert_eq!(insp.status, "succeeded");
        assert!(insp.used_organizer);
        assert_eq!(insp.organized_files.len(), 1);
        assert_eq!(insp.organized_files[0].0, 2);
        assert_eq!(insp.organized_files[0].1, 5);

        let del_id = wash
            .enqueue_wash_deletion(&WashDeletionRequest {
                storage_id: "115".into(),
                old_remote_path: "/TV/Severance (2022)/Season 02/Severance - S02E05 - 1080p.mkv".into(),
                old_remote_file_id: "fid_old_1080p".into(),
                new_remote_path: records[0].current_path.clone(),
                reason: "washed to 2160p".into(),
            })
            .await
            .unwrap();
        assert!(del_id > 0);
        let del_row = state.store.get_pending_deletion(del_id).await.unwrap().unwrap();
        assert_eq!(del_row.remote_file_id, "fid_old_1080p");
    }

    #[tokio::test]
    async fn downloader_path_mapping_and_delayed_deletion_batch_limit_guard() {
        let mappings = vec![
            DownloaderPathMapping {
                downloader_id: "qb1".into(),
                remote_prefix: "/downloads".into(),
                local_prefix: "/mnt/host/dl".into(),
                ..Default::default()
            },
            DownloaderPathMapping {
                downloader_id: "qb1".into(),
                remote_prefix: "/downloads/tv".into(),
                local_prefix: "/mnt/host/tv_dl".into(),
                ..Default::default()
            },
        ];
        // Longest prefix wins
        assert_eq!(
            map_downloader_remote_path("qb1", "/downloads/tv/Show/ep1.mkv", &mappings),
            "/mnt/host/tv_dl/Show/ep1.mkv"
        );
        assert_eq!(
            map_downloader_remote_path("qb1", "/downloads/movies/a.mkv", &mappings),
            "/mnt/host/dl/movies/a.mkv"
        );

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.delayed_delete_enabled = true;
            cfg.emby.auto_delete_batch_limit_gb = 1;
        }

        let past = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_big".into(),
                remote_path: "/Movies/Big.mkv".into(),
                local_path: String::new(),
                size_bytes: 2 * 1024 * 1024 * 1024, // 2 GB > 1 GB limit
                reason: "test guard".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let err = run_delayed_pending_deletions_once(&state)
            .await
            .expect_err("batch exceeding auto_delete_batch_limit_gb must trigger safety guard");
        assert!(err.to_string().contains("安全熔断"));
    }

    #[tokio::test]
    async fn scheduler_bridge_lists_all_jobs_triggers_and_wires_live_worker_flags() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.emby.url = "http://127.0.0.1:8096".into();
            cfg.emby.api_key = "test-emby-key".into();
            cfg.emby_monitor.enabled = true;
            cfg.strm.tasks.push(StrmTaskConfig {
                name: "Movies STRM".into(),
                path: "/Movies".into(),
                schedule: true,
                cron_expr: "0 */2 * * *".into(),
                enabled: true,
                ..Default::default()
            });
            cfg.organizer.tasks.push(OrganizerTaskConfig {
                name: "Auto Org".into(),
                source_path: "/Inbox".into(),
                schedule: true,
                cron_expr: "30 * * * *".into(),
                enabled: true,
                ..Default::default()
            });
            cfg.upload.tasks.push(UploadTaskConfig {
                name: "Watch Upload".into(),
                local_dir: dir.path().to_string_lossy().into_owned(),
                remote_dir: "/Uploads".into(),
                watch: true,
                enabled: true,
                ..Default::default()
            });
        }

        let handle = spawn_scheduler(state.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Live worker running flags must reflect active loops
        assert!(state.grace_worker.status().running);
        assert!(state.payment_reconciler.status().running);
        assert!(state.services.monitor.is_running());

        let bridge = state
            .scheduler_bridge()
            .expect("spawn_scheduler must register SchedulerBridge");
        let jobs = bridge.list_jobs();
        let ids: HashSet<String> = jobs
            .iter()
            .filter_map(|j| j.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        for expected in [
            "db_cleanup",
            "115_signin",
            "guest_cleanup",
            "emby_shadow_sync",
            "segment_backfill",
            "subscription_sweep",
            "subscription_metadata_refresh",
            "source_feed_poll",
            "pt_keepalive",
            "pt_rss_autofill",
            "cookie_sync",
            "delayed_deletions",
            "hexpool_sync",
            "strm:0",
            "organizer:0",
            "upload:0",
        ] {
            assert!(ids.contains(expected), "missing scheduler job id: {expected}");
        }
        for job in &jobs {
            for field in [
                "id",
                "name",
                "category",
                "cron",
                "enabled",
                "running",
                "last_run",
                "next_run",
                "description",
            ] {
                assert!(job.get(field).is_some(), "job missing field {field}: {job}");
            }
        }

        // Trigger a built-in job and verify last_run is populated
        let res = bridge.trigger_job("db_cleanup").await.unwrap();
        assert_eq!(res["ok"], true);
        let jobs_after = bridge.list_jobs();
        let db_job = jobs_after
            .iter()
            .find(|j| j["id"] == "db_cleanup")
            .unwrap();
        assert!(db_job["last_run"].is_string());

        // Unknown job ID must return HexError::NotFound
        let err = bridge.trigger_job("does_not_exist").await.unwrap_err();
        assert!(matches!(err, HexError::NotFound(_)));

        // Shutdown must cleanly clear all live running flags
        assert!(handle.shutdown_with_timeout(Duration::from_secs(5)).await);
        assert!(!state.grace_worker.status().running);
        assert!(!state.payment_reconciler.status().running);
        assert!(!state.services.monitor.is_running());
    }

    #[tokio::test]
    async fn deletion_guard_enforces_file_count_breaker_switch_and_cleans_caches() {
        let dir = tempfile::tempdir().unwrap();
        let strm_out = dir.path().join("strm_del");
        std::fs::create_dir_all(&strm_out).unwrap();
        let strm_file = strm_out.join("Old.strm");
        std::fs::write(&strm_file, "http://127.0.0.1:2083/d/pc_old").unwrap();

        let (emby_url, emby_reqs) = spawn_emby_update_capture_server().await;
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mock_driver = Arc::new(InMemoryCloudDriver::new(vec![VfsFile {
            id: "fid_1".into(),
            parent_id: "d_movies".into(),
            name: "Old.mkv".into(),
            path: "/Movies/Old.mkv".into(),
            size: 1024,
            pick_code: "pc_old".into(),
            ..Default::default()
        }]));
        state.drivers.register("115", mock_driver.clone());

        {
            let mut cfg = state.config.write();
            cfg.emby.url = emby_url;
            cfg.emby.api_key = "k".into();
            cfg.emby.hexgate_strm_path = strm_out.to_string_lossy().into_owned();
            cfg.emby.emby_strm_path = "/container/strm".into();
            cfg.emby.delayed_delete_enabled = true;
            cfg.emby.auto_delete_batch_limit_files = 3;
            cfg.emby.delete_remote_115_enabled = false;
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "movies".into(),
                path: "/Movies".into(),
                output_dir: strm_out.to_string_lossy().into_owned(),
                storage_name: "115".into(),
                enabled: true,
                ..Default::default()
            }];
        }

        let past = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        // 1. Insert 4 due filemanager rows (> limit_files=3) -> circuit breaker must trip with 0 deletes!
        let mut ids = Vec::new();
        for i in 0..4 {
            let id = state
                .store
                .enqueue_pending_deletion(&PendingDeletionRow {
                    id: 0,
                    source: "filemanager".into(),
                    driver_name: "115".into(),
                    remote_file_id: format!("fid_excess_{i}"),
                    remote_path: format!("/Movies/Excess_{i}.mkv"),
                    local_path: String::new(),
                    size_bytes: 1024,
                    reason: "excess".into(),
                    status: "pending".into(),
                    purge_after: past.clone(),
                    error_message: String::new(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
            ids.push(id);
        }
        let err = run_delayed_pending_deletions_once(&state)
            .await
            .expect_err("4 due files must trip limit_files=3 circuit breaker (not hidden by SQL LIMIT)");
        assert!(err.to_string().contains("安全熔断"));
        assert!(mock_driver.deleted_ids.lock().unwrap().is_empty());

        // Restore those 4 excess items
        for id in ids {
            state
                .store
                .update_pending_deletion_status(id, "restored", "")
                .await
                .unwrap();
        }

        // 2. Enqueue emby_delete item + seed path_pickcode & remote_file_cache
        state
            .store
            .upsert_path_pickcodes_batch(&[("/Movies/Old.mkv".into(), "pc_old".into())], 1)
            .await
            .unwrap();
        state
            .store
            .upsert_remote_files_batch(&[hexgate_db::RemoteFileCacheRow {
                driver_name: "115".into(),
                file_id: "fid_1".into(),
                parent_id: "d_movies".into(),
                path: "/Movies/Old.mkv".into(),
                name: "Old.mkv".into(),
                is_dir: false,
                size: 1024,
                sha1: String::new(),
                pick_code: "pc_old".into(),
                ..Default::default()
            }])
            .await
            .unwrap();
        state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby_delete".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_1".into(),
                remote_path: "/Movies/Old.mkv".into(),
                local_path: String::new(),
                size_bytes: 1024,
                reason: "emby delete".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // With delete_remote_115_enabled == false, emby_delete cloud item is NOT purged!
        assert_eq!(run_delayed_pending_deletions_once(&state).await.unwrap(), 0);
        assert!(mock_driver.deleted_ids.lock().unwrap().is_empty());
        assert!(strm_file.exists());

        // Enable delete_remote_115_enabled -> purges cloud file, cleans caches + local .strm + notifies Emby!
        state.config.write().emby.delete_remote_115_enabled = true;
        assert_eq!(run_delayed_pending_deletions_once(&state).await.unwrap(), 1);
        assert_eq!(*mock_driver.deleted_ids.lock().unwrap(), vec!["fid_1"]);
        assert!(!strm_file.exists());
        assert!(
            state
                .store
                .get_pickcode_by_path("/Movies/Old.mkv", 0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .store
                .get_remote_file_by_path("115", "/Movies/Old.mkv")
                .await
                .unwrap()
                .is_none()
        );
        let reqs = emby_reqs.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].contains("Deleted"));
    }

    #[tokio::test]
    async fn strm_task_index_auto_match_and_scheduled_incremental_mode() {
        let dir = tempfile::tempdir().unwrap();
        let strm_out = dir.path().join("strm_inc");
        std::fs::create_dir_all(&strm_out).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mock_driver = Arc::new(InMemoryCloudDriver::new(vec![VfsFile {
            id: "f_m1".into(),
            parent_id: "d_movies".into(),
            name: "Dune.2021.mkv".into(),
            path: "/Movies/Dune.2021.mkv".into(),
            size: 1024 * 1024,
            is_dir: false,
            pick_code: "pc_dune".into(),
            sha1: "SHA1DUNE".into(),
            ..Default::default()
        }]));
        state.drivers.register("115", mock_driver.clone());

        {
            let mut cfg = state.config.write();
            cfg.system.host = "192.168.1.99".into();
            cfg.strm.tasks = vec![
                StrmTaskConfig {
                    name: "Movies".into(),
                    path: "/Movies".into(),
                    output_dir: strm_out.to_string_lossy().into_owned(),
                    storage_name: "115".into(),
                    storage_type: "115".into(),
                    enabled: true,
                    schedule: true,
                    cron_expr: "0 * * * *".into(),
                    ..Default::default()
                },
                StrmTaskConfig {
                    name: "TV".into(),
                    path: "/TV".into(),
                    output_dir: strm_out.to_string_lossy().into_owned(),
                    storage_name: "115".into(),
                    storage_type: "115".into(),
                    enabled: true,
                    ..Default::default()
                },
            ];
        }

        // 1. Test strm_task_index == -1 auto-match (exact prefix match + fallback to all matching driver)
        let strm_cfg = state.config.read().strm.clone();
        assert_eq!(
            resolve_matching_strm_task_indexes(
                &state,
                &strm_cfg,
                &[-1],
                "115",
                &["/TV/Show/S01E01.mkv".into()]
            ),
            vec![1]
        );
        assert_eq!(
            resolve_matching_strm_task_indexes(
                &state,
                &strm_cfg,
                &[-1],
                "115",
                &["/Other/Clip.mkv".into()]
            ),
            vec![0, 1]
        );

        // 2. First scheduled STRM run (no baseline): full scan + system_host written + baseline & cursor saved
        let task = strm_cfg.tasks[0].clone();
        let (_tx, rx) = watch::channel(false);
        let (rep1, used_inc1) = execute_scheduled_strm_task(
            &state,
            0,
            &task,
            &strm_cfg,
            "192.168.1.99",
            false,
            rx.clone(),
        )
        .await
        .unwrap();
        assert!(!used_inc1);
        assert_eq!(rep1.strm_written, 1);
        assert_eq!(mock_driver.full_tree_scans.load(Ordering::SeqCst), 1);
        let first_strm = std::fs::read_to_string(strm_out.join("Dune.2021.strm")).unwrap();
        assert!(first_strm.contains("http://192.168.1.99:2083"));

        // 3. Push a new 115 life-event and run scheduled STRM again -> MUST run incremental (0 new full scans!)
        let now_ts = Utc::now().timestamp() + 10;
        mock_driver.changes.lock().unwrap().push(BehaviorEvent {
            id: 5001,
            event_type: 1, // upload
            file_id: "f_m2".into(),
            parent_id: "d_movies".into(),
            file_name: "Arrival.2016.mkv".into(),
            pick_code: "pc_arrival".into(),
            sha1: "SHA1ARR".into(),
            update_time: now_ts,
        });

        let (rep2, used_inc2) =
            execute_scheduled_strm_task(&state, 0, &task, &strm_cfg, "192.168.1.99", false, rx)
                .await
                .unwrap();
        assert!(used_inc2, "second scheduled run with valid baseline must run incrementally");
        assert_eq!(
            mock_driver.full_tree_scans.load(Ordering::SeqCst),
            1,
            "incremental scheduled STRM must perform 0 additional full tree scans"
        );
        assert_eq!(rep2.strm_written, 1);
        let second_strm = std::fs::read_to_string(strm_out.join("Arrival.2016.strm")).unwrap();
        assert!(second_strm.contains("http://192.168.1.99:2083"));
    }

    #[tokio::test]
    async fn pt_auto_checkin_guard_and_downloader_hexgate_tag_transition() {
        // 1. PT keepalive auto_checkin guardrail (P0 #28)
        let mut pt_inst = PluginInstanceConfig {
            id: "pt-demo".into(),
            name: "DemoPT".into(),
            plugin_type: "pt".into(),
            enabled: true,
            ..Default::default()
        };
        // Default (omitted): auto_checkin is FALSE
        assert!(!should_run_pt_auto_checkin(&pt_inst, true, "web_visit"));
        assert!(should_run_pt_keepalive(&pt_inst, "web_visit"));
        // Explicit auto_checkin: false
        pt_inst
            .extra
            .insert("auto_checkin".into(), serde_yaml_ng::Value::Bool(false));
        assert!(!should_run_pt_auto_checkin(&pt_inst, true, "web_visit"));
        // Explicit auto_checkin: true on web_visit + supported -> TRUE
        pt_inst
            .extra
            .insert("auto_checkin".into(), serde_yaml_ng::Value::Bool(true));
        assert!(should_run_pt_auto_checkin(&pt_inst, true, "web_visit"));
        // Even with auto_checkin: true, manual_only or unsupported -> FALSE
        assert!(!should_run_pt_auto_checkin(&pt_inst, true, "manual_only"));
        assert!(!should_run_pt_auto_checkin(&pt_inst, false, "web_visit"));

        // 2. Downloader completion poller triggers on Hexgate-tagged torrent transition even when subscription.auto_organize == false
        struct MockDl {
            tasks: Mutex<Vec<hexgate_sources::DownloaderTask>>,
        }
        #[async_trait]
        impl DownloaderClient for MockDl {
            fn id(&self) -> &str {
                "qb-test"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(self.tasks.lock().unwrap().clone())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.subscription.auto_organize = false; // Explicitly FALSE!
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "local-dl".into(),
                enabled: true,
                task_type: "local".into(),
                source_path: dl_dir.to_string_lossy().into_owned(),
                auto_generate_strm: false,
                ..Default::default()
            }];
        }

        let dl = Arc::new(MockDl {
            tasks: Mutex::new(vec![hexgate_sources::DownloaderTask {
                hash: "abc123".into(),
                info_hash: "abc123".into(),
                name: "Dune.Part.Two.2024".into(),
                state: "downloading".into(),
                progress: 0.5,
                save_path: dl_dir.to_string_lossy().into_owned(),
                tags: vec!["Hexgate".into()],
                ..Default::default()
            }]),
        });
        state.downloaders.insert("qb-test".into(), dl.clone());

        let mut tracker = DownloaderCompletionTracker::new();
        // Poll 1: downloading -> observed as incomplete, 0 jobs created
        assert_eq!(
            poll_standalone_completed_downloads_with_tracker(&state, &mut tracker).await,
            0
        );
        // Transition to completed!
        {
            let mut guard = dl.tasks.lock().unwrap();
            guard[0].state = "completed".into();
            guard[0].progress = 1.0;
        }
        // Poll 2: incomplete -> complete triggers exactly 1 MediaPipelineJob even though subscription.auto_organize == false!
        assert_eq!(
            poll_standalone_completed_downloads_with_tracker(&state, &mut tracker).await,
            1
        );
        // Poll 3: already handled -> MUST NOT re-organize endlessly!
        assert_eq!(
            poll_standalone_completed_downloads_with_tracker(&state, &mut tracker).await,
            0
        );
    }

    #[tokio::test]
    async fn plugin_scheduler_cron_matching_startup_catchup_and_live_dian115_persistence() {
        // Spawn a mock Dian115 portal server handling browser-challenge, browser-session, and signin
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let signin_calls = Arc::new(AtomicUsize::new(0));
        let signin_srv = signin_calls.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let sc = signin_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut expected: Option<usize> = None;
                    while let Ok(n) = sock.read(&mut tmp).await {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if expected.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.trim()
                                        .eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            expected = Some(pos + 4 + cl);
                        }
                        if expected.is_some_and(|t| buf.len() >= t) {
                            break;
                        }
                    }
                    let raw = String::from_utf8_lossy(&buf);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let (body, extra) = if path.contains("/browser-challenge") {
                        (json!({ "code": "ok", "proof": "proof-ok", "ttl": 300 }).to_string(), "")
                    } else if path.contains("/browser-session") {
                        (
                            json!({ "code": "ok", "server_time_ms": Utc::now().timestamp_millis(), "ttl": 600 })
                                .to_string(),
                            "Set-Cookie: __Host-portal_browser=bs-1; Path=/\r\n",
                        )
                    } else if path.contains("/signin") || path.contains("/check-in") || path.contains("/checkin") {
                        sc.fetch_add(1, Ordering::SeqCst);
                        (
                            json!({
                                "code": "ok",
                                "message": "签到成功",
                                "points_delta": 10,
                                "points_balance": 120,
                                "consecutive_signin": 5,
                                "already_signed": false
                            })
                            .to_string(),
                            "",
                        )
                    } else {
                        (json!({ "code": "ok" }).to_string(), "")
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            let mut dian_inst = PluginInstanceConfig {
                id: "dian-main".into(),
                name: "颠影主号".into(),
                plugin_type: "dian115".into(),
                base_url: format!("http://{addr}"),
                token: "portal-tok-xyz".into(),
                enabled: true,
                ..Default::default()
            };
            dian_inst.extra.insert(
                "auto_signin".into(),
                serde_yaml_ng::Value::Bool(true),
            );
            dian_inst.extra.insert(
                "signin_mode".into(),
                serde_yaml_ng::Value::String("lucky".into()),
            );
            cfg.plugins.instances.push(dian_inst);
        }

        // 1. Collect built-in dian115 daily_signin spec ("5 8 * * *") and verify Cron matching
        let specs = collect_plugin_scheduled_jobs(&state.config_snapshot());
        let daily = specs
            .iter()
            .find(|s| s.job_id == "plugin:dian115:daily_signin")
            .expect("dian115 daily_signin spec must be collected");
        assert_eq!(daily.cron, "5 8 * * *");
        let sched = CronSchedule::parse(&daily.cron).unwrap();
        let mut cron_tracker = CronFireTracker::new();
        let sh = shanghai_offset();
        let t_0805 = sh.with_ymd_and_hms(2026, 6, 15, 8, 5, 12).unwrap();
        let t_0804 = sh.with_ymd_and_hms(2026, 6, 15, 8, 4, 59).unwrap();
        assert!(!cron_tracker.should_fire(&daily.job_id, &sched, &t_0804));
        assert!(cron_tracker.should_fire(&daily.job_id, &sched, &t_0805));
        assert!(!cron_tracker.should_fire(&daily.job_id, &sched, &t_0805));

        // 2. Startup catch-up window logic: 07:59 / 08:04 -> false; 09:30 -> true
        let t_0759_utc = sh.with_ymd_and_hms(2026, 6, 15, 7, 59, 0).unwrap().with_timezone(&Utc);
        let t_0804_utc = sh.with_ymd_and_hms(2026, 6, 15, 8, 4, 0).unwrap().with_timezone(&Utc);
        let t_0930_utc = sh.with_ymd_and_hms(2026, 6, 15, 9, 30, 0).unwrap().with_timezone(&Utc);
        assert!(!should_run_plugin_startup_catchup(daily, None, t_0759_utc));
        assert!(!should_run_plugin_startup_catchup(daily, None, t_0804_utc));
        assert!(should_run_plugin_startup_catchup(daily, None, t_0930_utc));

        // 3. Execute startup catch-up with mock executor -> persists to plugin_scheduler_state & skips repeat!
        let exec_calls = Arc::new(AtomicUsize::new(0));
        let ec1 = exec_calls.clone();
        let ran1 = run_plugin_scheduled_startup_catchup_with_executor(
            &state,
            t_0930_utc,
            None,
            move |_pid, _inst, action, params| {
                let c = ec1.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(action, "checkin");
                    assert_eq!(params["mode"], "lucky");
                    Ok(SourceActionResponse {
                        ok: true,
                        message: "补签成功 +10".into(),
                        data: json!({ "points_delta": 10 }),
                    })
                }
            },
        )
        .await;
        assert_eq!(ran1, 1);
        assert_eq!(exec_calls.load(Ordering::SeqCst), 1);

        // Verify persisted internal state JSON
        let raw_state = state
            .store
            .get_internal_state_json(STATE_KEY_PLUGIN_SCHEDULER)
            .await
            .unwrap()
            .expect("plugin_scheduler_state must be persisted");
        let parsed: PluginSchedulerPersistedState = serde_json::from_str(&raw_state).unwrap();
        let job_st = parsed
            .jobs
            .get("plugin:dian115:daily_signin")
            .expect("job state must be persisted");
        assert!(job_st.last_ok);
        assert_eq!(job_st.last_run_date, "2026-06-15");
        assert_eq!(job_st.last_trigger, "startup_catchup");

        // Second catch-up same day must skip cleanly!
        let ec2 = exec_calls.clone();
        let ran2 = run_plugin_scheduled_startup_catchup_with_executor(
            &state,
            t_0930_utc,
            None,
            move |_pid, _inst, _action, _params| {
                let c = ec2.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(SourceActionResponse::default())
                }
            },
        )
        .await;
        assert_eq!(ran2, 0);
        assert_eq!(exec_calls.load(Ordering::SeqCst), 1);

        // 4. Verify ServerSchedulerBridge exposes and manually triggers live Dian115Source::execute_action!
        let handle = spawn_scheduler(state.clone());
        let bridge = state.scheduler_bridge().unwrap();
        let listed = bridge.list_jobs();
        assert!(listed.iter().any(|j| j["id"] == "plugin:dian115:daily_signin"));
        let trig = bridge
            .trigger_job("plugin:dian115:daily_signin")
            .await
            .unwrap();
        assert_eq!(trig["ok"], true);
        assert!(signin_calls.load(Ordering::SeqCst) >= 1);
        assert!(handle.shutdown_with_timeout(Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn pt_keepalive_persists_status_and_pt_rss_autofill_fetches_and_deduplicates() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_url_srv = base_url.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let base_inner = base_url_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (ct, body) = if path.contains("torrentrss.php") {
                        (
                            "application/rss+xml; charset=utf-8",
                            format!(
                                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <title>MockPT</title>
    <item>
      <title>Severance.S02E01.2160p.WEB-DL.H265[人生切割术]</title>
      <guid>{base_inner}/details.php?id=88001</guid>
      <link>{base_inner}/details.php?id=88001</link>
      <enclosure url="{base_inner}/download.php?id=88001&amp;passkey=secretpass1234567890" length="4294967296" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="42" />
      <torznab:attr name="downloadvolumefactor" value="0" />
    </item>
  </channel>
</rss>"#
                            ),
                        )
                    } else if path.contains("attendance.php") {
                        (
                            "text/html; charset=utf-8",
                            "<html><body>签到成功，这是您的第 3 次签到，本次签到获得 20 魔力值</body></html>"
                                .to_owned(),
                        )
                    } else {
                        (
                            "text/html; charset=utf-8",
                            "<html><body>欢迎回来, tester | <a href=\"logout.php\">退出</a> | 魔力值: 999</body></html>"
                                .to_owned(),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.subscription.enabled = false;
            let mut pt_live = PluginInstanceConfig {
                id: "pt-live".into(),
                name: "MockNexusPT".into(),
                plugin_type: "pt".into(),
                base_url: base_url.clone(),
                token: "c_secure_uid=123; c_secure_pass=abc".into(),
                enabled: true,
                ..Default::default()
            };
            pt_live.extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("hdsky".into()),
            );
            pt_live.extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            pt_live.extra.insert(
                "auto_checkin".into(),
                serde_yaml_ng::Value::Bool(false),
            );
            pt_live.extra.insert(
                "rss_url".into(),
                serde_yaml_ng::Value::String(format!(
                    "{base_url}/torrentrss.php?passkey=secretpass1234567890"
                )),
            );

            let mut pt_mteam = PluginInstanceConfig {
                id: "pt-mteam".into(),
                name: "M-Team".into(),
                plugin_type: "pt".into(),
                base_url: "https://api.m-team.cc".into(),
                token: "api-key-only".into(),
                enabled: true,
                ..Default::default()
            };
            pt_mteam.extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("mteam".into()),
            );
            pt_mteam.extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("mteam_api".into()),
            );
            pt_mteam.extra.insert(
                "auto_checkin".into(),
                serde_yaml_ng::Value::Bool(true),
            );

            cfg.plugins.instances.push(pt_live);
            cfg.plugins.instances.push(pt_mteam);
        }

        // 1. PT Keepalive acquires state.pt_keepalive_lock, skips manual_only M-Team, persists pt_keepalive_status!
        let (ka_runs, ck_runs) = run_pt_keepalive_sweep(&state).await;
        assert_eq!(ka_runs, 1);
        assert_eq!(ck_runs, 0);

        let raw_ka = state
            .store
            .get_internal_state_json(STATE_KEY_PT_KEEPALIVE)
            .await
            .unwrap()
            .expect("pt_keepalive_status must be persisted");
        let ka_json: Value = serde_json::from_str(&raw_ka).unwrap();
        assert_eq!(ka_json["last_summary"]["total"], 2);
        assert_eq!(ka_json["last_summary"]["manual_only"], 1);
        assert!(ka_json["last_run_at"].is_string());
        assert_eq!(ka_json["sites"].as_object().unwrap().len(), 2);

        // 2. PT RSS Autofill fetches & parses via fetch_pt_rss_feed, persists pt_rss_autofill_state, deduplicates!
        let rss1 = run_pt_rss_autofill_pass(&state).await.unwrap();
        assert_eq!(rss1["ok"], true);
        assert_eq!(rss1["fetched_items"], 1);
        assert_eq!(rss1["new_items"], 1);

        let raw_rss = state
            .store
            .get_internal_state_json(STATE_KEY_PT_RSS_AUTOFILL)
            .await
            .unwrap()
            .expect("pt_rss_autofill_state must be persisted");
        let rss_state: Value = serde_json::from_str(&raw_rss).unwrap();
        assert_eq!(rss_state["sites"]["pt-live"]["last_new_count"], 1);
        assert!(
            !rss_state["sites"]["pt-live"]["effective_rss_url_masked"]
                .as_str()
                .unwrap_or("")
                .contains("secretpass1234567890"),
            "passkey must be redacted in persisted rss url"
        );

        let rss2 = run_pt_rss_autofill_pass(&state).await.unwrap();
        assert_eq!(rss2["fetched_items"], 1);
        assert_eq!(rss2["new_items"], 0, "second pass must deduplicate seen GUIDs");
    }

    #[tokio::test]
    async fn post_strm_hexpool_incremental_ingest_and_guest_cleanup_ledger_zero_listing() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // 1. Post-STRM HexPool incremental ingest & removal hook
        {
            let mut cfg = state.config.write();
            cfg.hexpool.enabled = true;
            cfg.hexpool.auto_sync = true;
            cfg.hexpool.min_file_size_mb = 50;
            cfg.hexpool.exclude_samples = true;
        }
        let sha1_valid = "0123456789ABCDEF0123456789ABCDEF01234567";
        let add_report = StrmRunReport {
            task_name: "Movies".into(),
            strm_written: 1,
            added_entries: vec![hexgate_strm::StrmGeneratedEntry {
                strm_path: "/strm/Movies/Dune.2021.2160p.strm".into(),
                remote_path: "/Movies/Dune.2021.2160p.mkv".into(),
                pick_code: "pc_dune_4k".into(),
                file_id: "fid_dune".into(),
                file_name: "Dune.2021.2160p.mkv".into(),
                file_size: 80 * 1024 * 1024, // 80 MiB >= 50 MiB
                sha1: sha1_valid.into(),
                driver_name: "115".into(),
                media_type: "movie".into(),
            }],
            ..Default::default()
        };
        let ingest_rep = sync_hexpool_from_strm_reports(&state, &[add_report])
            .await
            .expect("auto_sync enabled must ingest STRM additions");
        assert_eq!(ingest_rep.upserted, 1);
        assert_eq!(
            state
                .services
                .hexpool
                .browse_published("", 100)
                .await
                .unwrap()
                .len(),
            1
        );

        // Removing the path prunes it from HexPool published index
        let del_report = StrmRunReport {
            task_name: "Movies".into(),
            orphans_deleted: 1,
            removed_paths: vec!["/Movies/Dune.2021.2160p.mkv".into()],
            ..Default::default()
        };
        let prune_rep = sync_hexpool_from_strm_reports(&state, &[del_report])
            .await
            .expect("auto_sync enabled must prune removed STRM paths");
        assert_eq!(prune_rep.stale_pruned, 1);
        assert!(
            state
                .services
                .hexpool
                .browse_published("", 100)
                .await
                .unwrap()
                .is_empty()
        );

        // Periodic run_hexpool_sync_once scans driver roots via scan_and_sync_driver
        let mock_driver = Arc::new(InMemoryCloudDriver::new(vec![VfsFile {
            id: "f_scan1".into(),
            parent_id: "d_movies".into(),
            name: "Arrival.2016.2160p.mkv".into(),
            path: "/Movies/Arrival.2016.2160p.mkv".into(),
            size: 120 * 1024 * 1024,
            is_dir: false,
            pick_code: "pc_arr_4k".into(),
            sha1: "AABBCCDDEEFF00112233445566778899AABBCCDD".into(),
            ..Default::default()
        }]));
        state.drivers.register("115", mock_driver);
        state.config.write().strm.tasks.push(StrmTaskConfig {
            name: "Movies".into(),
            path: "/Movies".into(),
            storage_name: "115".into(),
            storage_type: "115".into(),
            enabled: true,
            ..Default::default()
        });
        let sync_res = run_hexpool_sync_once(&state).await.unwrap();
        assert_eq!(sync_res["upserted"], 1);
        assert_eq!(sync_res["published"], 1);

        // 2. GuestCleanup ledger zero-listing pass + empty_recycle_bin honoring
        struct MockGuestOp {
            space: SpaceInfo,
            list_calls: AtomicUsize,
            deleted_ids: Mutex<Vec<String>>,
            recycle_calls: AtomicUsize,
        }
        #[async_trait]
        impl hexgate_p115::GuestCleanupOperator for MockGuestOp {
            fn account_name(&self) -> &str {
                "guest-fast"
            }
            fn account_key(&self) -> &str {
                "uid:9001"
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(self.space.clone())
            }
            async fn get_dir_by_path(&self, _path: &str) -> Result<VfsFile> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(VfsFile::default())
            }
            async fn list_dir_files(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.deleted_ids.lock().unwrap().extend(file_ids.iter().cloned());
                Ok(())
            }
            async fn clean_recycle_bin(&self, _password: &str) -> Result<()> {
                self.recycle_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let ledger = hexgate_p115::GuestFileLedger::in_memory();
        ledger.record(hexgate_p115::GuestFileRecord {
            driver_name: "uid:9001".into(),
            parent_path: "/Hexgate秒传缓存".into(),
            path: "/Hexgate秒传缓存/old1.mkv".into(),
            file_id: "g_old1".into(),
            name: "old1.mkv".into(),
            size: 150,
            modified_at: 1_700_000_100,
            updated_at: 1_700_000_100,
            ..Default::default()
        });
        ledger.record(hexgate_p115::GuestFileRecord {
            driver_name: "uid:9001".into(),
            parent_path: "/Hexgate秒传缓存".into(),
            path: "/Hexgate秒传缓存/old2.mkv".into(),
            file_id: "g_old2".into(),
            name: "old2.mkv".into(),
            size: 100,
            modified_at: 1_700_000_200,
            updated_at: 1_700_000_200,
            ..Default::default()
        });

        let mut cookies_cfg = CookiesConfig {
            guest_cleanup_enabled: true,
            guest_cleanup_high_pct: 85,
            guest_cleanup_low_pct: 70,
            instant_transfer_dir: "/Hexgate秒传缓存".into(),
            ..Default::default()
        };
        cookies_cfg.extra.insert(
            "guest_cleanup_empty_recycle_bin".into(),
            serde_yaml_ng::Value::Bool(true),
        );

        let op = MockGuestOp {
            space: SpaceInfo {
                total_bytes: 1000,
                used_bytes: 900, // 90% >= 85%, target 70% = 700 -> need 200 bytes
                free_bytes: 100,
            },
            list_calls: AtomicUsize::new(0),
            deleted_ids: Mutex::new(Vec::new()),
            recycle_calls: AtomicUsize::new(0),
        };
        let rep = run_guest_cleanup_for_operator(&op, &cookies_cfg, Some(&ledger), false)
            .await
            .unwrap();
        assert!(rep.triggered);
        assert_eq!(rep.deleted_files, 2);
        assert_eq!(rep.deleted_file_ids, vec!["g_old1", "g_old2"]);
        assert_eq!(
            op.list_calls.load(Ordering::SeqCst),
            0,
            "ledger-first cleanup must make ZERO 115 folder-list calls"
        );
        assert!(rep.recycle_bin_cleaned);
        assert_eq!(op.recycle_calls.load(Ordering::SeqCst), 1);
        assert!(ledger.is_empty());
    }

    #[tokio::test]
    async fn manual_offline_tracker_completion_creates_pipeline_job_and_source_feed_demand_gates() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.organizer.tasks.push(hexgate_core::OrganizerTaskConfig {
                name: "cloud-inbox".into(),
                task_type: "cloud".into(),
                enabled: true,
                source_path: "/Inbox".into(),
                movie_dest_path: "/Media".into(),
                driver_name: "main115".into(),
                ..Default::default()
            });
        }

        // 1. manual_offline_tracker completion -> MediaPipelineJob creation + entry removal
        let hash = "deadbeef0123456789abcdef0123456789abcdef";
        state.manual_offline_tracker.insert(
            hash.into(),
            ManualOfflineTrackEntry {
                info_hash: hash.into(),
                account_name: "main115".into(),
                save_dir_id: "d_inbox".into(),
                save_path: "/Inbox".into(),
                hint_json: json!({
                    "tmdb_id": 693134,
                    "media_type": "movie",
                    "canonical_title": "Dune: Part Two",
                    "year": 2024
                })
                .to_string(),
                added_at: Utc::now().timestamp(),
                auto_organize: true,
                strm_task_index: 0,
            },
        );

        // Poll 1: still running -> 0 jobs created, entry stays tracked
        let n1 = poll_manual_offline_tracker_with_checker(&state, |_e| async {
            Ok(OfflineTaskStatus {
                state: OfflineTaskState::Running,
                item_name: "Dune.Part.Two.2024.mkv".into(),
                message: String::new(),
            })
        })
        .await;
        assert_eq!(n1, 0);
        assert!(state.manual_offline_tracker.contains_key(hash));

        // Poll 2: completed -> removes entry and enqueues locked MediaPipelineJob!
        let n2 = poll_manual_offline_tracker_with_checker(&state, |_e| async {
            Ok(OfflineTaskStatus {
                state: OfflineTaskState::Completed,
                item_name: "Dune.Part.Two.2024.mkv".into(),
                message: String::new(),
            })
        })
        .await;
        assert_eq!(n2, 1);
        assert!(!state.manual_offline_tracker.contains_key(hash));

        let (jobs, _) = state
            .store
            .query_media_pipeline_jobs(Some("pending"), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].identity_mode, "locked");
        assert_eq!(jobs[0].tmdb_id, 693134);
        assert_eq!(jobs[0].media_type, "movie");
        assert_eq!(jobs[0].canonical_title, "Dune: Part Two");
        assert_eq!(jobs[0].stage, "organize");
        assert!(jobs[0].auto_organize);
        assert!(jobs[0].auto_generate_strm);
        assert_eq!(jobs[0].strm_task_indexes_json, "[0]");
        assert!(jobs[0].snapshot_id > 0);

        // 2. PollAllSourceFeeds demand gating: 0 calls when no active subscriptions exist!
        struct MockFeedSource {
            feed_calls: AtomicUsize,
        }
        #[async_trait]
        impl ResourceSource for MockFeedSource {
            fn id(&self) -> &str {
                "tg-mock"
            }
            fn kind(&self) -> &str {
                "tg"
            }
            async fn search(&self, _q: &SearchQuery) -> Result<Vec<CandidateInput>> {
                Ok(Vec::new())
            }
            async fn fetch_feed(
                &self,
                _since_unix: i64,
                _limit: usize,
            ) -> Result<hexgate_sources::SourceItemsResponse> {
                self.feed_calls.fetch_add(1, Ordering::SeqCst);
                Ok(hexgate_sources::SourceItemsResponse {
                    items: vec![SourceItem {
                        external_id: "tg-msg-1".into(),
                        source_kind: "cloud_share".into(),
                        provider: "tg".into(),
                        title: "Severance S02E01 2160p".into(),
                        download_url: "https://115cdn.com/s/sw3test".into(),
                        tmdb_id: 95396,
                        ..Default::default()
                    }],
                    warnings: Vec::new(),
                })
            }
        }

        let feed_src = Arc::new(MockFeedSource {
            feed_calls: AtomicUsize::new(0),
        });
        state.sources.insert("tg-mock".into(), feed_src.clone());

        let idle_sum = run_poll_all_source_feeds(&state).await;
        assert_eq!(idle_sum.polled_sources, 0);
        assert_eq!(idle_sum.skipped_reason, "no_active_subscriptions");
        assert_eq!(feed_src.feed_calls.load(Ordering::SeqCst), 0);

        // Create an active subscription -> now PollAllSourceFeeds polls the non-PT source!
        let now_iso = Utc::now().to_rfc3339();
        let media_id = state
            .store
            .upsert_media_item(&hexgate_db::MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "returning".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let _sub_id = state
            .store
            .create_subscription(&hexgate_db::SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "auto".into(),
                rule_set_id: None,
                seasons_json: "[2]".into(),
                follow_future: true,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: String::new(),
                last_activity_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            })
            .await
            .unwrap();

        let active_sum = run_poll_all_source_feeds(&state).await;
        assert_eq!(active_sum.polled_sources, 1);
        assert_eq!(active_sum.received_items, 1);
        assert_eq!(feed_src.feed_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn media_segments_backfill_consumer_resolves_parent_series_ids_and_respects_circuit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_base = format!("http://{addr}");
        let series_fetches = Arc::new(AtomicUsize::new(0));
        let introdb_fetches = Arc::new(AtomicUsize::new(0));
        let sf_srv = series_fetches.clone();
        let if_srv = introdb_fetches.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let sf = sf_srv.clone();
                let idf = if_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = if path.contains("Ids=ep-101") {
                        // Episode item deliberately lacks ProviderIds; only points to parent SeriesId!
                        (
                            "200 OK",
                            json!({
                                "Items": [{
                                    "Id": "ep-101",
                                    "Name": "Pilot",
                                    "Type": "Episode",
                                    "SeriesId": "series-55",
                                    "SeriesName": "Severance",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 3,
                                    "RunTimeTicks": 30_000_000_000_i64,
                                    "ProviderIds": {}
                                }]
                            })
                            .to_string(),
                        )
                    } else if path.contains("Ids=series-55") {
                        sf.fetch_add(1, Ordering::SeqCst);
                        (
                            "200 OK",
                            json!({
                                "Items": [{
                                    "Id": "series-55",
                                    "Name": "Severance",
                                    "Type": "Series",
                                    "ProviderIds": {
                                        "Imdb": "tt11280740",
                                        "Tmdb": "95396"
                                    }
                                }]
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/segments?") && path.contains("imdb_id=tt11280740") {
                        idf.fetch_add(1, Ordering::SeqCst);
                        (
                            "200 OK",
                            json!({
                                "intro": {
                                    "start_sec": 10.0,
                                    "end_sec": 95.0,
                                    "confidence": 0.96
                                }
                            })
                            .to_string(),
                        )
                    } else {
                        ("404 Not Found", "{}".to_owned())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.emby.url = mock_base.clone();
            cfg.emby.api_key = "test-emby-key".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.introdb_enabled = true;
            cfg.emby.media_segments.introdb_base_url = mock_base.clone();
            cfg.emby.media_segments.todb_enabled = false;
        }

        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .enqueue_segment_backfill(
                &hexgate_db::SegmentBackfillQueueRow {
                    item_id: "ep-101".into(),
                    series_id: "series-55".into(),
                    series_key: String::new(),
                    series_name: "Severance".into(),
                    episode_name: "Pilot".into(),
                    imdb_id: String::new(), // Missing on episode! Must resolve from parent series-55!
                    tmdb_id: 0,
                    season_number: 1,
                    episode_number: 3,
                    reason: "playback_miss".into(),
                    priority: 10,
                    status: "pending".into(),
                    attempts: 0,
                    next_retry_at: now_iso.clone(),
                    last_error: String::new(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                },
                true,
            )
            .await
            .unwrap();

        let outcomes = run_segment_backfill_pass(&state, 5).await.unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].item_id, "ep-101");
        assert_eq!(outcomes[0].status, "done");
        assert_eq!(outcomes[0].saved_segments, 1);
        assert!(series_fetches.load(Ordering::SeqCst) >= 1);
        assert_eq!(introdb_fetches.load(Ordering::SeqCst), 1);

        let saved_segs = state.store.get_media_segments("ep-101").await.unwrap();
        assert_eq!(saved_segs.len(), 1);
        assert_eq!(saved_segs[0].segment_type, "intro");
        assert_eq!(saved_segs[0].start_ms, 10_000);
        assert_eq!(saved_segs[0].end_ms, 95_000);
        assert_eq!(saved_segs[0].imdb_id, "tt11280740");
        assert_eq!(saved_segs[0].tmdb_id, 95396);

        // Verify circuit breaker cooldown is respected: open introdb circuit -> skips HTTP & reschedules!
        let _ = state
            .services
            .segments
            .record_circuit_failure("introdb", 429, "rate limited", None, Utc::now())
            .await
            .unwrap();
        state
            .store
            .enqueue_segment_backfill(
                &hexgate_db::SegmentBackfillQueueRow {
                    item_id: "ep-102".into(),
                    series_id: "series-55".into(),
                    series_key: "tmdb:95396".into(),
                    series_name: "Severance".into(),
                    episode_name: "Ep4".into(),
                    imdb_id: "tt11280740".into(),
                    tmdb_id: 95396,
                    season_number: 1,
                    episode_number: 4,
                    reason: "playback_miss".into(),
                    priority: 10,
                    status: "pending".into(),
                    attempts: 0,
                    next_retry_at: now_iso.clone(),
                    last_error: String::new(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso,
                },
                true,
            )
            .await
            .unwrap();

        let cb_outcomes = run_segment_backfill_pass(&state, 5).await.unwrap();
        assert_eq!(cb_outcomes.len(), 1);
        assert_eq!(cb_outcomes[0].item_id, "ep-102");
        assert_eq!(cb_outcomes[0].status, "pending");
        assert!(cb_outcomes[0].error.contains("circuit"));
        assert_eq!(
            introdb_fetches.load(Ordering::SeqCst),
            1,
            "open circuit breaker must block additional IntroDB HTTP fetches"
        );
    }

    // =========================================================================
    // Wave 15+16 Stage 3E Regression Tests (P1-14, P1-19, P1-20, P1-25, P1-26, P2-10, P2-13)
    // =========================================================================

    #[tokio::test]
    async fn p1_14_upload_watcher_uses_real_task_index_effective_driver_and_single_strm_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let watch_dir = dir.path().join("watch_named");
        let strm_out = dir.path().join("strm_out");
        std::fs::create_dir_all(&watch_dir).unwrap();
        std::fs::create_dir_all(&strm_out).unwrap();
        let local_file = watch_dir.join("Watched.Movie.2025.mkv");
        std::fs::write(&local_file, b"watched-upload-video-bytes").unwrap();

        let (emby_url, emby_reqs) = spawn_emby_update_capture_server().await;
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let default_drv = Arc::new(
            InMemoryCloudDriver::new(Vec::new())
                .with_account_name("115")
                .with_dir("/Uploads", "d_up_default"),
        );
        let named_drv = Arc::new(
            InMemoryCloudDriver::new(Vec::new())
                .with_account_name("vip_cookie_acc")
                .with_dir("/Uploads", "d_up_vip"),
        );
        state.drivers.register("115", default_drv.clone());
        state.drivers.register("vip_cookie_acc", named_drv.clone());

        let mut task_two = UploadTaskConfig {
            name: "Named Cookie Watch".into(),
            local_dir: watch_dir.to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            account_name: String::new(), // Empty; must honor extra["cookie_name"] via effective_driver_name()!
            enabled: true,
            watch: true,
            generate_strm: true,
            strm_task_index: 0,
            ..Default::default()
        };
        task_two.extra.insert(
            "cookie_name".into(),
            serde_yaml_ng::Value::String("vip_cookie_acc".into()),
        );

        {
            let mut cfg = state.config.write();
            cfg.emby.url = emby_url;
            cfg.emby.api_key = "emby-k".into();
            cfg.emby.hexgate_strm_path = strm_out.to_string_lossy().into_owned();
            cfg.emby.emby_strm_path = "/container/strm".into();
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "Uploads STRM".into(),
                path: "/Uploads".into(),
                output_dir: strm_out.to_string_lossy().into_owned(),
                storage_name: "vip_cookie_acc".into(),
                enabled: true,
                ..Default::default()
            }];
            cfg.upload.tasks = vec![
                UploadTaskConfig {
                    name: "Task Zero".into(),
                    enabled: true,
                    ..Default::default()
                },
                UploadTaskConfig {
                    name: "Task One".into(),
                    enabled: true,
                    ..Default::default()
                },
                task_two,
            ];
        }

        let batch = WatchTriggerBatch {
            task_index: 2,
            task_name: "Named Cookie Watch".into(),
            generate_strm: true,
            strm_task_index: 0,
            paths: vec![local_file.clone()],
        };
        assert!(handle_watched_upload_batch(&state, &batch, None).await);

        // (a) Progress must be recorded under task_index == 2, NEVER overwriting task #0!
        let all_progress = state.upload.task_progress_map();
        assert!(
            !all_progress.contains_key(&0),
            "watched task #2 must NEVER overwrite task #0 progress snapshot"
        );
        let p2 = all_progress
            .get(&2)
            .expect("task #2 progress snapshot must exist");
        assert_eq!(p2.task_index, 2);
        assert_eq!(p2.task_name, "Named Cookie Watch");
        assert_eq!(p2.completed, 1);

        // (b) effective_driver_name() must route upload to `vip_cookie_acc`, NOT default `115`!
        assert!(default_drv.uploaded_paths.lock().unwrap().is_empty());
        assert_eq!(
            *named_drv.uploaded_paths.lock().unwrap(),
            vec!["/Uploads/Watched.Movie.2025.mkv"]
        );

        // (c) Post-upload STRM + Emby refresh must fire EXACTLY ONCE (via ServerPostUploadHook, no duplicate)!
        let strm_path = strm_out.join("Watched.Movie.2025.strm");
        assert!(strm_path.exists(), "post-upload hook must write STRM file");
        let reqs = emby_reqs.lock().unwrap().clone();
        assert_eq!(
            reqs.len(),
            1,
            "Emby targeted refresh must fire exactly once (no duplicate watcher refresh): {reqs:?}"
        );
    }

    #[tokio::test]
    async fn p1_19_sweep_due_guard_pt_search_mode_metadata_refresh_and_paused_organizing() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        struct CountingSource {
            id: String,
            kind: String,
            calls: AtomicUsize,
        }
        #[async_trait]
        impl ResourceSource for CountingSource {
            fn id(&self) -> &str {
                &self.id
            }
            fn kind(&self) -> &str {
                &self.kind
            }
            async fn search(&self, _q: &SearchQuery) -> Result<Vec<CandidateInput>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
        }

        let pt_src = Arc::new(CountingSource {
            id: "pt-mteam".into(),
            kind: "pt".into(),
            calls: AtomicUsize::new(0),
        });
        let tg_src = Arc::new(CountingSource {
            id: "tg-main".into(),
            kind: "tg".into(),
            calls: AtomicUsize::new(0),
        });
        state.sources.insert("pt-mteam".into(), pt_src.clone());
        state.sources.insert("tg-main".into(), tg_src.clone());

        let now_iso = Utc::now().to_rfc3339();
        let future_iso = (Utc::now() + ChronoDuration::hours(6)).to_rfc3339();
        let media_id = state
            .store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: "tt11280740".into(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_media_seasons(
                media_id,
                &[MediaSeasonRow {
                    id: 0,
                    media_item_id: media_id,
                    season_number: 2,
                    name: "Season 2".into(),
                    air_date: "2025-01-17".into(),
                    episode_count: 1,
                    episodes_json: json!([
                        { "episode_number": 1, "name": "Hello, Ms. Cobel", "air_date": "2025-01-17" }
                    ])
                    .to_string(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                }],
            )
            .await
            .unwrap();
        let sub_id = state
            .store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "auto".into(),
                rule_set_id: None,
                seasons_json: "[2]".into(),
                follow_future: true,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: r#"["pt-mteam"]"#.into(),
                downloader_id: String::new(),
                last_activity_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 2,
                episode_number: 1,
                in_scope: true,
                air_date: "2025-01-17".into(),
                status: "wanted".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let wanted_id = state.store.list_wanted_items(sub_id).await.unwrap()[0].id;

        // 1. P1-19(a): When 0 subscriptions are due (`next_search_at` in the future),
        //    run_subscription_sweep MUST NOT fall back to searching ALL subscriptions!
        sqlx::query("UPDATE subscription_wanted_items SET next_search_at = ? WHERE id = ?")
            .bind(&future_iso)
            .bind(wanted_id)
            .execute(state.store.pool())
            .await
            .unwrap();
        state.config.write().subscription.pt_search_mode = "always_active".into();
        let _ = run_subscription_sweep(&state).await;
        assert_eq!(
            pt_src.calls.load(Ordering::SeqCst),
            0,
            "0 due IDs must search 0 subscriptions"
        );
        assert_eq!(tg_src.calls.load(Ordering::SeqCst), 0);

        // 2. Make wanted due again & test `pt_search_mode = "rss_only"` -> 0 PT search hits!
        sqlx::query("UPDATE subscription_wanted_items SET next_search_at = NULL WHERE id = ?")
            .bind(wanted_id)
            .execute(state.store.pool())
            .await
            .unwrap();
        state.config.write().subscription.pt_search_mode = "rss_only".into();
        let _ = run_subscription_sweep(&state).await;
        assert_eq!(
            pt_src.calls.load(Ordering::SeqCst),
            0,
            "rss_only must never actively query PT sites"
        );
        assert_eq!(
            tg_src.calls.load(Ordering::SeqCst),
            0,
            "source_ids=['pt-mteam'] must exclude tg-main"
        );

        // 3. Test `pt_search_mode = "initial_then_rss"` -> searches PT ONCE on search_attempts == 0,
        //    increments search_attempts & backs off, then makes 0 calls on subsequent due pass!
        sqlx::query(
            "UPDATE subscription_wanted_items SET next_search_at = NULL, search_attempts = 0 WHERE id = ?",
        )
        .bind(wanted_id)
        .execute(state.store.pool())
        .await
        .unwrap();
        state.config.write().subscription.pt_search_mode = "initial_then_rss".into();
        let _ = run_subscription_sweep(&state).await;
        assert_eq!(
            pt_src.calls.load(Ordering::SeqCst),
            1,
            "initial_then_rss must search PT once when search_attempts == 0"
        );
        // Even if next_search_at is manually cleared, search_attempts == 1 blocks repeat PT active hits!
        sqlx::query("UPDATE subscription_wanted_items SET next_search_at = NULL WHERE id = ?")
            .bind(wanted_id)
            .execute(state.store.pool())
            .await
            .unwrap();
        let _ = run_subscription_sweep(&state).await;
        assert_eq!(
            pt_src.calls.load(Ordering::SeqCst),
            1,
            "initial_then_rss must NOT re-query PT once search_attempts > 0 (without 24h fallback)"
        );

        // 4. P1-19(d): Test RefreshDueMetadata against a local mock TMDB server!
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tmdb_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = tmdb_hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = if path.contains("/season/") {
                        json!({
                            "season_number": 2,
                            "name": "Season 2",
                            "air_date": "2025-01-17",
                            "episodes": [
                                { "episode_number": 1, "name": "Hello, Ms. Cobel", "air_date": "2025-01-17" },
                                { "episode_number": 2, "name": "Goodbye, Mrs. Selvig", "air_date": "2025-01-24" }
                            ]
                        })
                        .to_string()
                    } else {
                        h.fetch_add(1, Ordering::SeqCst);
                        json!({
                            "id": 95396,
                            "name": "Severance",
                            "original_name": "Severance",
                            "first_air_date": "2022-02-18",
                            "status": "Returning Series",
                            "original_language": "en",
                            "origin_country": ["US"],
                            "genres": [{"id": 18, "name": "Drama"}],
                            "external_ids": {"imdb_id": "tt11280740"},
                            "seasons": [{"season_number": 2, "name": "Season 2", "air_date": "2025-01-17", "episode_count": 2}]
                        })
                        .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let mock_tmdb = TmdbClient::new("test-tmdb-key", "zh-CN")
            .with_base_urls(vec![format!("http://{addr}")]);
        let refreshed_first =
            run_refresh_due_metadata_with_client(&state, &mock_tmdb, false, Utc::now())
                .await
                .unwrap();
        assert_eq!(refreshed_first, 1);
        assert_eq!(tmdb_hits.load(Ordering::SeqCst), 1);
        let seasons = state.store.list_media_seasons(media_id).await.unwrap();
        assert_eq!(seasons.len(), 1);
        assert_eq!(seasons[0].episode_count, 2);
        // Second call immediately after must skip because `next_refresh_at` is 12h in the future!
        let refreshed_second =
            run_refresh_due_metadata_with_client(&state, &mock_tmdb, false, Utc::now())
                .await
                .unwrap();
        assert_eq!(refreshed_second, 0);
        assert_eq!(tmdb_hits.load(Ordering::SeqCst), 1);

        // 5. P1-19(e): When subscription scheduler is PAUSED (`scheduler_enabled = Some(false)`),
        //    `run_post_delivery_cycle` MUST STILL run `poll_organizing_wanted` to finalize organizing units!
        let job_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "paused-org-test".into(),
                identity_mode: "locked".into(),
                origin: "subscription".into(),
                subscription_id: sub_id,
                media_request_id: 0,
                media_type: "tv".into(),
                tmdb_id: 95396,
                canonical_title: "Severance".into(),
                original_title: "Severance".into(),
                media_year: 2022,
                season_number: Some(2),
                start_episode_number: 1,
                total_episode_count: 1,
                organizer_task_index: 0,
                strm_task_indexes_json: "[0]".into(),
                auto_organize: true,
                auto_generate_strm: true,
                overwrite_existing: false,
                snapshot_id: 0,
                stage: "completed".into(),
                status: "succeeded".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 1,
                last_attempt_at: None,
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        state
            .store
            .insert_organizer_record(&OrganizerRecordRow {
                id: 0,
                pipeline_job_id: job_id,
                task_index: 0,
                task_name: "cloud".into(),
                media_type: "tv".into(),
                status: "success".into(),
                original_name: "Severance.S02E01.mkv".into(),
                original_path: "/Inbox/Severance.S02E01.mkv".into(),
                current_path: "/TV/Severance (2022)/Season 2/Severance - S02E01.mkv".into(),
                remote_file_id: "fid_s02e01".into(),
                pick_code: "pc_s02e01".into(),
                sha1: String::new(),
                file_size: 1024,
                target_name: "Severance - S02E01.mkv".into(),
                target_path: "/TV/Severance (2022)/Season 2/Severance - S02E01.mkv".into(),
                tmdb_id: 95396,
                tmdb_title: "Severance".into(),
                tmdb_year: 2022,
                season: 2,
                episode: 1,
                quality: "1080p".into(),
                source: "WEB-DL".into(),
                video_codec: "H264".into(),
                message: "ok".into(),
                manual_override: false,
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let mut org_wanted = state.store.get_wanted_item(wanted_id).await.unwrap().unwrap();
        org_wanted.status = "organizing".into();
        state.store.upsert_wanted_item(&org_wanted).await.unwrap();
        hexgate_subscription::save_wanted_selection_state(
            &state.store,
            wanted_id,
            Some(&hexgate_subscription::WantedSelectionState {
                pipeline_job_id: Some(job_id),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        // Pause scheduler!
        state.config.write().subscription.scheduler_enabled = Some(false);
        run_post_delivery_cycle(&state).await;

        let finalized = state.store.get_wanted_item(wanted_id).await.unwrap().unwrap();
        assert_eq!(
            finalized.status, "fulfilled",
            "paused subscription scheduler must still finalize organizing wanted items"
        );
    }

    #[tokio::test]
    async fn p1_20_source_feed_persists_resource_candidates_and_enforces_per_source_demand_gating() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        struct NamedFeedSource {
            id: String,
            item_title: String,
            tmdb_id: i64,
            calls: AtomicUsize,
        }
        #[async_trait]
        impl ResourceSource for NamedFeedSource {
            fn id(&self) -> &str {
                &self.id
            }
            fn kind(&self) -> &str {
                "tg"
            }
            async fn search(&self, _q: &SearchQuery) -> Result<Vec<CandidateInput>> {
                Ok(Vec::new())
            }
            async fn fetch_feed(
                &self,
                _since_unix: i64,
                _limit: usize,
            ) -> Result<hexgate_sources::SourceItemsResponse> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(hexgate_sources::SourceItemsResponse {
                    items: vec![SourceItem {
                        external_id: format!("ext-{}", self.id),
                        source_kind: "cloud_share".into(),
                        provider: "115".into(),
                        title: self.item_title.clone(),
                        download_url: format!("https://115cdn.com/s/sw_{}", self.id),
                        tmdb_id: self.tmdb_id,
                        ..Default::default()
                    }],
                    warnings: Vec::new(),
                })
            }
        }

        let src_a = Arc::new(NamedFeedSource {
            id: "tg-a".into(),
            item_title: "Andor S02E01 2160p".into(),
            tmdb_id: 83867,
            calls: AtomicUsize::new(0),
        });
        let src_b = Arc::new(NamedFeedSource {
            id: "tg-b".into(),
            item_title: "Andor S02E02 2160p".into(),
            tmdb_id: 83867,
            calls: AtomicUsize::new(0),
        });
        state.sources.insert("tg-a".into(), src_a.clone());
        state.sources.insert("tg-b".into(), src_b.clone());

        let now_iso = Utc::now().to_rfc3339();
        let media_id = state
            .store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 83867,
                imdb_id: "tt9253284".into(),
                douban_id: String::new(),
                title: "Andor".into(),
                original_title: "Andor".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-09-21".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let sub_id = state
            .store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "auto".into(),
                rule_set_id: None,
                seasons_json: "[2]".into(),
                follow_future: true,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: r#"["tg-a"]"#.into(), // Only demands `tg-a`, NOT `tg-b`!
                downloader_id: String::new(),
                last_activity_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 2,
                episode_number: 1,
                in_scope: true,
                air_date: "2025-04-22".into(),
                status: "wanted".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: now_iso.clone(),
                updated_at: now_iso,
            })
            .await
            .unwrap();

        let sum = run_poll_all_source_feeds(&state).await;
        assert_eq!(sum.polled_sources, 1, "only demanded source tg-a must be polled");
        assert_eq!(sum.skipped_sources, 1, "unreferenced source tg-b must be skipped");
        assert_eq!(sum.received_items, 1);
        assert_eq!(src_a.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            src_b.calls.load(Ordering::SeqCst),
            0,
            "tg-b must receive 0 network requests due to per-source demand gating"
        );

        // Persisted into `resource_candidates` so CandidatesPanel displays polled items!
        let persisted = state
            .store
            .list_resource_candidates(None, None, Some(83867), 20)
            .await
            .unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].source_instance_id, "tg-a");
        assert_eq!(persisted[0].title, "Andor S02E01 2160p");
    }

    #[tokio::test]
    async fn p1_25_missing_offline_task_never_falsely_completes_and_downloader_consumes_media_hint() {
        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("dl_hint_test");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // 1. Seed unrelated old files inside `/HexGate收件箱` and verify ServerOfflinePoller
        //    NEVER falsely declares a missing task_id Completed!
        let inbox_drv = Arc::new(
            InMemoryCloudDriver::new(vec![VfsFile {
                id: "f_old_unrelated".into(),
                parent_id: "d_hg_inbox".into(),
                name: "Completely.Unrelated.Old.Movie.2019.mkv".into(),
                path: "/HexGate收件箱/Completely.Unrelated.Old.Movie.2019.mkv".into(),
                size: 4096,
                pick_code: "pc_old_unrelated".into(),
                ..Default::default()
            }])
            .with_dir("/HexGate收件箱", "d_hg_inbox"),
        );
        state.drivers.register("115", inbox_drv);

        let poller = ServerOfflinePoller {
            state: state.clone(),
        };
        let status = poller
            .check_cloud_offline(
                "115",
                "abcdef0123456789abcdef0123456789abcdef01",
                "/HexGate收件箱",
            )
            .await
            .unwrap();
        assert_ne!(
            status.state,
            OfflineTaskState::Completed,
            "missing offline task_id must NEVER falsely complete just because unrelated files exist in inbox"
        );
        assert_eq!(status.state, OfflineTaskState::Running);
        assert!(offline_task_matches(
            "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
            "",
            "abcdef0123456789abcdef0123456789abcdef01",
            ""
        ));

        // 2. Standalone downloader completion consumes DownloaderMediaHintEntry -> locked MediaPipelineJob
        //    and prunes expired hints while retaining live active torrent hints!
        struct HintMockDl {
            tasks: Mutex<Vec<hexgate_sources::DownloaderTask>>,
        }
        #[async_trait]
        impl DownloaderClient for HintMockDl {
            fn id(&self) -> &str {
                "qb-hint"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(self.tasks.lock().unwrap().clone())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> Result<()> {
                Ok(())
            }
        }

        {
            let mut cfg = state.config.write();
            cfg.subscription.auto_organize = false;
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "local-hint-org".into(),
                enabled: true,
                task_type: "local".into(),
                source_path: dl_dir.to_string_lossy().into_owned(),
                auto_generate_strm: true,
                strm_task_index: 0,
                ..Default::default()
            }];
        }

        let completed_hash = "11223344556677889900aabbccddeeff00112233";
        let active_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let stale_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        assert!(state.register_downloader_media_hint(
            "qb-hint",
            completed_hash,
            crate::state::DownloaderMediaHintEntry {
                tmdb_id: 693134,
                media_type: "movie".into(),
                canonical_title: "Dune: Part Two".into(),
                original_title: "Dune: Part Two".into(),
                media_year: 2024,
                season_number: None,
                origin: "source_search".into(),
                recorded_at: Utc::now().timestamp(),
            },
        ));
        // Active downloading torrent hint (older than 48h) must NOT be pruned while live!
        assert!(state.register_downloader_media_hint(
            "qb-hint",
            active_hash,
            crate::state::DownloaderMediaHintEntry {
                tmdb_id: 1396,
                media_type: "tv".into(),
                canonical_title: "Breaking Bad".into(),
                original_title: "Breaking Bad".into(),
                media_year: 2008,
                season_number: Some(1),
                origin: "source_search".into(),
                recorded_at: Utc::now().timestamp() - 72 * 3600,
            },
        ));
        // Stale vanished torrent hint (older than 48h, absent from downloader) MUST be pruned!
        assert!(state.register_downloader_media_hint(
            "qb-hint",
            stale_hash,
            crate::state::DownloaderMediaHintEntry {
                tmdb_id: 999,
                media_type: "movie".into(),
                canonical_title: "Old Stale".into(),
                original_title: "Old Stale".into(),
                media_year: 2020,
                season_number: None,
                origin: "source_search".into(),
                recorded_at: Utc::now().timestamp() - 72 * 3600,
            },
        ));

        let dl = Arc::new(HintMockDl {
            tasks: Mutex::new(vec![
                hexgate_sources::DownloaderTask {
                    hash: completed_hash.into(),
                    info_hash: completed_hash.into(),
                    name: "Dune.Part.Two.2024.2160p.mkv".into(),
                    state: "completed".into(),
                    progress: 1.0,
                    save_path: dl_dir.to_string_lossy().into_owned(),
                    tags: Vec::new(), // Untagged; eligible because DownloaderMediaHintEntry is registered!
                    ..Default::default()
                },
                hexgate_sources::DownloaderTask {
                    hash: active_hash.into(),
                    info_hash: active_hash.into(),
                    name: "Breaking.Bad.S01".into(),
                    state: "downloading".into(),
                    progress: 0.2,
                    save_path: dl_dir.to_string_lossy().into_owned(),
                    tags: Vec::new(),
                    ..Default::default()
                },
            ]),
        });
        state.downloaders.insert("qb-hint".into(), dl);

        let mut tracker = DownloaderCompletionTracker::new();
        let handed = poll_standalone_completed_downloads_with_tracker(&state, &mut tracker).await;
        assert_eq!(handed, 1);

        // Consumed completed hint, kept active hint, pruned stale hint!
        assert!(!state.has_downloader_media_hint("qb-hint", completed_hash));
        assert!(state.has_downloader_media_hint("qb-hint", active_hash));
        assert!(!state.has_downloader_media_hint("qb-hint", stale_hash));

        let (jobs, _) = state
            .store
            .query_media_pipeline_jobs(Some("pending"), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].identity_mode, "locked");
        assert_eq!(jobs[0].tmdb_id, 693134);
        assert_eq!(jobs[0].media_type, "movie");
        assert_eq!(jobs[0].canonical_title, "Dune: Part Two");
        assert_eq!(jobs[0].media_year, 2024);
        assert_eq!(jobs[0].origin, "source_search");
    }

    #[tokio::test]
    async fn p1_26_pt_scheme_b_direct_upload_skips_inbox_and_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("pt_dl");
        let show_dir = dl_dir.join("Severance.S02.1080p");
        let stage_dir = dir.path().join("pt_stage");
        let strm_out = dir.path().join("pt_strm");
        std::fs::create_dir_all(&show_dir).unwrap();
        std::fs::create_dir_all(&strm_out).unwrap();
        let ep_file = show_dir.join("Severance.S02E03.1080p.WEB-DL.H264.mkv");
        std::fs::write(&ep_file, b"pt-scheme-b-episode-bytes").unwrap();

        let (emby_url, emby_reqs) = spawn_emby_update_capture_server().await;
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let cloud_drv = Arc::new(
            InMemoryCloudDriver::new(Vec::new())
                .with_account_name("115")
                .with_dir("/HexGate收件箱", "d_hg_inbox"),
        );
        state.drivers.register("115", cloud_drv.clone());

        {
            let mut cfg = state.config.write();
            cfg.emby.url = emby_url;
            cfg.emby.api_key = "k-emby".into();
            cfg.emby.hexgate_strm_path = strm_out.to_string_lossy().into_owned();
            cfg.emby.emby_strm_path = "/container/strm".into();
            cfg.organizer.share_transfer.auto_organize = true;
            cfg.organizer.share_transfer.save_path = "/HexGate收件箱".into();
            cfg.tv.0.clear(); // No country-dependent category rules needed without TMDB API key
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "Cloud Org".into(),
                enabled: true,
                task_type: "cloud".into(),
                driver_name: "115".into(),
                source_path: "/HexGate收件箱".into(),
                movie_dest_path: "/Movies".into(),
                tv_dest_path: "/TV".into(),
                auto_generate_strm: true,
                strm_task_index: 0,
                ..Default::default()
            }];
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "TV STRM".into(),
                path: "/TV".into(),
                output_dir: strm_out.to_string_lossy().into_owned(),
                storage_name: "115".into(),
                enabled: true,
                ..Default::default()
            }];
        }

        let backend = ServerPtDeliveryBackend {
            state: state.clone(),
        };
        let locked_ctx = LockedMediaContext::locked("tv", 95396, "Severance").with_year(2022);
        let outcome = backend
            .stage_and_upload(&PtStageUploadRequest {
                attempt_id: 77,
                storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                save_path: dl_dir.to_string_lossy().into_owned(),
                stage_dir: stage_dir.to_string_lossy().into_owned(),
                selected_file_indexes: vec![0],
                files: vec![PtTorrentFile {
                    index: 0,
                    name: "Severance.S02.1080p/Severance.S02E03.1080p.WEB-DL.H264.mkv".into(),
                    size: 25,
                    selected: true,
                    progress: 1.0,
                }],
                locked_context: locked_ctx.clone(),
                cleanup_staging: true,
                overwrite_existing: false,
            })
            .await
            .unwrap();

        // Scheme B must upload DIRECTLY to `/TV/Severance (2022)/Season 2/...`, NEVER `/HexGate收件箱`!
        assert!(
            outcome.remote_path.starts_with("/TV/"),
            "Scheme B must target final /TV library dir, got {}",
            outcome.remote_path
        );
        let uploaded = cloud_drv.uploaded_paths.lock().unwrap().clone();
        assert_eq!(uploaded.len(), 1);
        assert!(
            uploaded[0].starts_with("/TV/Severance (2022)/Season 2/")
                && uploaded[0].contains("S02E03"),
            "unexpected Scheme B direct cloud path: {}",
            uploaded[0]
        );
        assert!(
            !uploaded[0].contains("HexGate收件箱"),
            "Scheme B must bypass inbox"
        );
        // Original seeding file must remain intact and temp staging dir cleaned up.
        assert!(ep_file.exists());
        assert!(!stage_dir.join("pt_direct_77").exists());

        // Execute the pipeline job referencing Scheme B snapshot -> skips cloud organize, writes
        // OrganizerRecordRow, generates targeted STRM, and notifies Emby!
        let job_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "pt-direct-job-77".into(),
                identity_mode: "locked".into(),
                origin: "subscription".into(),
                subscription_id: 0,
                media_request_id: 0,
                media_type: "tv".into(),
                tmdb_id: 95396,
                canonical_title: "Severance".into(),
                original_title: "Severance".into(),
                media_year: 2022,
                season_number: Some(2),
                start_episode_number: 3,
                total_episode_count: 1,
                organizer_task_index: 0,
                strm_task_indexes_json: "[0]".into(),
                auto_organize: true,
                auto_generate_strm: true,
                overwrite_existing: false,
                snapshot_id: outcome.snapshot_id,
                stage: "organize".into(),
                status: "pending".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let processed = process_queued_media_pipelines(&state).await;
        assert_eq!(processed, 1);
        let done_job = state
            .store
            .get_media_pipeline_job(job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_job.status, "succeeded");
        let org_recs = state
            .store
            .list_succeeded_organizer_records_by_pipeline(job_id)
            .await
            .unwrap();
        assert_eq!(org_recs.len(), 1);
        assert_eq!(org_recs[0].season, 2);
        assert_eq!(org_recs[0].episode, 3);
        assert_eq!(org_recs[0].current_path, uploaded[0]);
        assert!(
            !emby_reqs.lock().unwrap().is_empty(),
            "Scheme B pipeline must notify Emby after targeted STRM generation"
        );

        // Fallback to Scheme A (inbox) when pack file cannot be parsed as an episode!
        let unparsed_file = show_dir.join("bonus_random_clip_without_ep.mkv");
        std::fs::write(&unparsed_file, b"ambiguous-clip").unwrap();
        let fallback_outcome = backend
            .stage_and_upload(&PtStageUploadRequest {
                attempt_id: 78,
                storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                save_path: dl_dir.to_string_lossy().into_owned(),
                stage_dir: stage_dir.to_string_lossy().into_owned(),
                selected_file_indexes: vec![1],
                files: vec![PtTorrentFile {
                    index: 1,
                    name: "Severance.S02.1080p/bonus_random_clip_without_ep.mkv".into(),
                    size: 14,
                    selected: true,
                    progress: 1.0,
                }],
                locked_context: locked_ctx,
                cleanup_staging: true,
                overwrite_existing: false,
            })
            .await
            .unwrap();
        assert_eq!(
            fallback_outcome.remote_path,
            "/HexGate收件箱/pt_attempt_78",
            "unparsed PT pack must cleanly fall back to Scheme A inbox upload"
        );
    }

    #[tokio::test]
    async fn p2_10_delayed_delete_gate_upgrade_source_emby_monitor_false_and_hexpool_telemetry() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mock_driver = Arc::new(InMemoryCloudDriver::new(vec![
            VfsFile {
                id: "fid_fm".into(),
                parent_id: "d_movies".into(),
                name: "FileManager.mkv".into(),
                path: "/Movies/FileManager.mkv".into(),
                size: 1024,
                pick_code: "pc_fm".into(),
                ..Default::default()
            },
            VfsFile {
                id: "fid_upg".into(),
                parent_id: "d_movies".into(),
                name: "Old1080p.mkv".into(),
                path: "/Movies/Old1080p.mkv".into(),
                size: 2048,
                pick_code: "pc_upg".into(),
                ..Default::default()
            },
        ]));
        state.drivers.register("115", mock_driver.clone());

        // 1. P2-10(b): ServerWashCleanupBackend must enqueue with unified source `"subscription_upgrade"`!
        let wash = ServerWashCleanupBackend {
            state: state.clone(),
        };
        let wash_id = wash
            .enqueue_wash_deletion(&WashDeletionRequest {
                storage_id: "115".into(),
                old_remote_path: "/Movies/Old1080p.mkv".into(),
                old_remote_file_id: "fid_upg".into(),
                new_remote_path: "/Movies/New2160p.mkv".into(),
                reason: "洗版升级 2160p".into(),
            })
            .await
            .unwrap();
        let past = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        sqlx::query("UPDATE pending_deletions SET purge_after = ? WHERE id = ?")
            .bind(&past)
            .bind(wash_id)
            .execute(state.store.pool())
            .await
            .unwrap();
        let rows = state.store.list_due_pending_deletions(20).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].source, "subscription_upgrade",
            "upgrade delayed deletion source label must be unified to subscription_upgrade"
        );

        // Enqueue a non-upgrade `filemanager` item alongside the `subscription_upgrade` item
        state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "filemanager".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_fm".into(),
                remote_path: "/Movies/FileManager.mkv".into(),
                local_path: String::new(),
                size_bytes: 1024,
                reason: "manual recycle".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // 2. P2-10(a): With `emby.delayed_delete_enabled == false`, `filemanager` is gated/skipped
        //    while `"subscription_upgrade"` is still purged!
        state.config.write().emby.delayed_delete_enabled = false;
        let purged_when_disabled = run_delayed_pending_deletions_once(&state).await.unwrap();
        assert_eq!(purged_when_disabled, 1);
        assert_eq!(*mock_driver.deleted_ids.lock().unwrap(), vec!["fid_upg"]);

        // Enabling `delayed_delete_enabled = true` now purges the remaining `filemanager` row!
        state.config.write().emby.delayed_delete_enabled = true;
        let purged_when_enabled = run_delayed_pending_deletions_once(&state).await.unwrap();
        assert_eq!(purged_when_enabled, 1);
        assert_eq!(
            *mock_driver.deleted_ids.lock().unwrap(),
            vec!["fid_upg", "fid_fm"]
        );

        // 3. P2-10(c): When `emby_monitor.enabled == false` (even with Emby configured!),
        //    `spawn_scheduler` must report `monitor.is_running() == false`!
        {
            let mut cfg = state.config.write();
            cfg.emby.url = "http://127.0.0.1:8096".into();
            cfg.emby.api_key = "test-key".into();
            cfg.emby_monitor.enabled = false;
        }
        let handle = spawn_scheduler(state.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !state.services.monitor.is_running(),
            "emby_monitor.enabled=false must keep monitor running=false"
        );
        assert!(handle.shutdown_with_timeout(Duration::from_secs(5)).await);

        // 4. P2-10(d): PT RSS autofill initial startup delay must be 5s (matching Go).
        assert_eq!(PT_RSS_AUTOFILL_INITIAL_DELAY, Duration::from_secs(5));

        // 5. P2-13: `run_hexpool_sync_once` must populate `hexpool_sync_telemetry`!
        let _sync_val = run_hexpool_sync_once(&state).await.unwrap();
        let telem = state.hexpool_telemetry_snapshot();
        assert!(!telem.sync_running);
        assert!(telem.last_sync_at.is_some());
        assert!(telem.last_sync_error.is_empty());
        assert!(telem.last_sync_summary.is_some());
    }

    #[tokio::test]
    async fn wave17_p0_3_and_p0_4_standalone_download_creates_bound_snapshot_and_quarantines_unresolvable() {
        struct StandaloneMockDl {
            tasks: Mutex<Vec<hexgate_sources::DownloaderTask>>,
        }
        #[async_trait]
        impl DownloaderClient for StandaloneMockDl {
            fn id(&self) -> &str {
                "qb-w17"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(self.tasks.lock().unwrap().clone())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        let movie_file = dl_dir.join("Dune.Part.Two.2024.2160p.mkv");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::write(&movie_file, b"movie-payload").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let dl_dir_str = dl_dir.to_string_lossy().into_owned();
        {
            let mut cfg = state.config.write();
            cfg.subscription.auto_organize = false;
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "local-dl".into(),
                enabled: true,
                task_type: "local".into(),
                source_path: dl_dir_str.clone(),
                auto_generate_strm: false,
                ..Default::default()
            }];
        }

        let ok_hash = "1111111111111111111111111111111111111111";
        let bad_hash = "2222222222222222222222222222222222222222";
        assert!(state.register_downloader_media_hint(
            "qb-w17",
            ok_hash,
            crate::state::DownloaderMediaHintEntry {
                tmdb_id: 693134,
                media_type: "movie".into(),
                canonical_title: "Dune: Part Two".into(),
                original_title: "Dune: Part Two".into(),
                media_year: 2024,
                season_number: None,
                origin: "source_search".into(),
                recorded_at: Utc::now().timestamp(),
            },
        ));

        let dl = Arc::new(StandaloneMockDl {
            tasks: Mutex::new(vec![
                hexgate_sources::DownloaderTask {
                    hash: ok_hash.into(),
                    info_hash: ok_hash.into(),
                    name: "Dune.Part.Two.2024.2160p.mkv".into(),
                    state: "completed".into(),
                    progress: 1.0,
                    save_path: dl_dir_str.clone(),
                    content_path: movie_file.to_string_lossy().into_owned(),
                    tags: vec!["Hexgate".into()],
                    ..Default::default()
                },
                // Unresolvable scope: content_path == source_root, root_name == "", name == ""
                hexgate_sources::DownloaderTask {
                    hash: bad_hash.into(),
                    info_hash: bad_hash.into(),
                    name: String::new(),
                    root_name: String::new(),
                    state: "completed".into(),
                    progress: 1.0,
                    completed_at: Utc::now().timestamp(),
                    save_path: dl_dir_str.clone(),
                    content_path: dl_dir_str.clone(),
                    tags: vec!["Hexgate".into()],
                    ..Default::default()
                },
            ]),
        });
        state.downloaders.insert("qb-w17".into(), dl);

        let mut tracker = DownloaderCompletionTracker::new();
        let handed = poll_standalone_completed_downloads_with_tracker(&state, &mut tracker).await;
        assert_eq!(handed, 2);

        let (pending_jobs, _) = state
            .store
            .query_media_pipeline_jobs(Some("pending"), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(pending_jobs.len(), 1);
        let ok_job = &pending_jobs[0];
        assert_eq!(ok_job.identity_mode, "locked");
        assert!(ok_job.snapshot_id > 0, "standalone locked job must carry real snapshot_id");
        let snap = state
            .store
            .get_share_transfer_snapshot(ok_job.snapshot_id)
            .await
            .unwrap()
            .expect("snapshot must exist");
        assert_eq!(snap.pipeline_job_id, ok_job.id, "P0-4: snapshot must be bound to pipeline_job_id");
        assert!(snap.top_level_json.contains("Dune.Part.Two.2024.2160p.mkv"));
        let protected = state
            .store
            .list_protected_pipeline_snapshots(&dl_dir_str, 0)
            .await
            .unwrap();
        assert_eq!(protected.len(), 1);

        let (review_jobs, _) = state
            .store
            .query_media_pipeline_jobs(Some("needs_review"), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(review_jobs.len(), 1);
        assert_eq!(review_jobs[0].snapshot_id, 0);
        assert_eq!(review_jobs[0].error_code, MEDIA_ERROR_SNAPSHOT_MISSING);
    }

    #[tokio::test]
    async fn wave17_p1_14_and_p1_15_pt_scheme_b_partial_failure_fails_and_success_backfills_remote_ids_and_raii_cleans_stage() {
        struct PartialFailCloudDriver {
            inner: InMemoryCloudDriver,
            fail_needle: Mutex<Option<String>>,
        }
        #[async_trait]
        impl StorageDriver for PartialFailCloudDriver {
            fn kind(&self) -> VfsKind {
                self.inner.kind()
            }
            fn account_name(&self) -> &str {
                self.inner.account_name()
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.inner.get_dir_by_path(path).await
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.inner.list_dir(dir_id).await
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                root_path: &str,
                file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.inner.list_flat_tree(dir_id, root_path, file_type).await
            }
            async fn resolve_download(&self, pick_code: &str, ua: &str) -> Result<DownloadInfo> {
                self.inner.resolve_download(pick_code, ua).await
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.inner.mkdir(parent_id, name).await
            }
            async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
                self.inner.move_files(dst_dir_id, file_ids).await
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                self.inner.batch_rename(renames).await
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.inner.delete_files(file_ids).await
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                if let Some(ref needle) = *self.fail_needle.lock().unwrap()
                    && remote_name.contains(needle.as_str())
                {
                    return Err(HexError::Other(format!("simulated upload failure for {remote_name}")));
                }
                self.inner
                    .upload_file(local_path, remote_dir_id, remote_name)
                    .await
            }
            async fn list_changes(&self, offset: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
                self.inner.list_changes(offset, limit).await
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                self.inner.space_info().await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("pt_dl");
        let show_dir = dl_dir.join("Severance.S02.1080p");
        let stage_dir = dir.path().join("pt_stage");
        std::fs::create_dir_all(&show_dir).unwrap();
        std::fs::write(show_dir.join("Severance.S02E01.1080p.WEB-DL.H264.mkv"), b"ep1").unwrap();
        std::fs::write(show_dir.join("Severance.S02E02.1080p.WEB-DL.H264.mkv"), b"ep2").unwrap();
        std::fs::write(show_dir.join("bonus_ambiguous_clip.mkv"), b"bonus").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let drv = Arc::new(PartialFailCloudDriver {
            inner: InMemoryCloudDriver::new(Vec::new())
                .with_account_name("115")
                .with_dir("/HexGate收件箱", "d_inbox"),
            fail_needle: Mutex::new(Some("S02E02".into())),
        });
        state.drivers.register("115", drv.clone());
        {
            let mut cfg = state.config.write();
            cfg.organizer.share_transfer.auto_organize = true;
            cfg.organizer.share_transfer.save_path = "/HexGate收件箱".into();
            cfg.tv.0.clear();
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "Cloud Org".into(),
                enabled: true,
                task_type: "cloud".into(),
                driver_name: "115".into(),
                source_path: "/HexGate收件箱".into(),
                movie_dest_path: "/Movies".into(),
                tv_dest_path: "/TV".into(),
                auto_generate_strm: false,
                ..Default::default()
            }];
        }

        let backend = ServerPtDeliveryBackend {
            state: state.clone(),
        };
        let locked_ctx = LockedMediaContext::locked("tv", 95396, "Severance").with_year(2022);

        // (a) P1-15: Partial failure (1 succeeded + 1 failed) MUST return Err and clean up stage_root!
        let partial_err = backend
            .stage_and_upload(&PtStageUploadRequest {
                attempt_id: 901,
                storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                save_path: dl_dir.to_string_lossy().into_owned(),
                stage_dir: stage_dir.to_string_lossy().into_owned(),
                selected_file_indexes: vec![0, 1],
                files: vec![
                    PtTorrentFile {
                        index: 0,
                        name: "Severance.S02.1080p/Severance.S02E01.1080p.WEB-DL.H264.mkv".into(),
                        size: 3,
                        selected: true,
                        progress: 1.0,
                    },
                    PtTorrentFile {
                        index: 1,
                        name: "Severance.S02.1080p/Severance.S02E02.1080p.WEB-DL.H264.mkv".into(),
                        size: 3,
                        selected: true,
                        progress: 1.0,
                    },
                ],
                locked_context: locked_ctx.clone(),
                cleanup_staging: true,
                overwrite_existing: false,
            })
            .await;
        assert!(partial_err.is_err(), "partial Scheme B failure MUST fail instead of marking fulfilled");
        assert!(
            !stage_dir.join("pt_direct_901").exists(),
            "Scheme B stage_root must be cleaned up on partial failure"
        );

        // (b) P1-14: Successful Scheme B upload backfills `remote_file_id` & `pick_code` onto OrganizerRecordRow!
        *drv.fail_needle.lock().unwrap() = None;
        let ok_out = backend
            .stage_and_upload(&PtStageUploadRequest {
                attempt_id: 902,
                storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                save_path: dl_dir.to_string_lossy().into_owned(),
                stage_dir: stage_dir.to_string_lossy().into_owned(),
                selected_file_indexes: vec![0],
                files: vec![PtTorrentFile {
                    index: 0,
                    name: "Severance.S02.1080p/Severance.S02E01.1080p.WEB-DL.H264.mkv".into(),
                    size: 3,
                    selected: true,
                    progress: 1.0,
                }],
                locked_context: locked_ctx.clone(),
                cleanup_staging: true,
                overwrite_existing: false,
            })
            .await
            .unwrap();
        let job_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "pt-direct-902".into(),
                identity_mode: "locked".into(),
                origin: "subscription".into(),
                subscription_id: 0,
                media_request_id: 0,
                media_type: "tv".into(),
                tmdb_id: 95396,
                canonical_title: "Severance".into(),
                original_title: "Severance".into(),
                media_year: 2022,
                season_number: Some(2),
                start_episode_number: 1,
                total_episode_count: 1,
                organizer_task_index: 0,
                strm_task_indexes_json: "[]".into(),
                auto_organize: true,
                auto_generate_strm: false,
                overwrite_existing: false,
                snapshot_id: ok_out.snapshot_id,
                stage: "organize".into(),
                status: "pending".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let _ = state
            .store
            .bind_share_transfer_snapshot_pipeline(ok_out.snapshot_id, job_id)
            .await;
        assert_eq!(process_queued_media_pipelines(&state).await, 1);
        let recs = state
            .store
            .list_succeeded_organizer_records_by_pipeline(job_id)
            .await
            .unwrap();
        assert_eq!(recs.len(), 1);
        assert!(!recs[0].remote_file_id.is_empty(), "Scheme B must backfill remote_file_id");
        assert!(!recs[0].pick_code.is_empty(), "Scheme B must backfill pick_code");

        // (c) P2: Scheme A failure automatically removes `stage_root` via RAII TempDirCleanupGuard!
        *drv.fail_needle.lock().unwrap() = Some("bonus_ambiguous_clip".into());
        let scheme_a_err = backend
            .stage_and_upload(&PtStageUploadRequest {
                attempt_id: 903,
                storage_id: "115".into(),
                downloader_id: "qb-1".into(),
                save_path: dl_dir.to_string_lossy().into_owned(),
                stage_dir: stage_dir.to_string_lossy().into_owned(),
                selected_file_indexes: vec![2],
                files: vec![PtTorrentFile {
                    index: 2,
                    name: "Severance.S02.1080p/bonus_ambiguous_clip.mkv".into(),
                    size: 5,
                    selected: true,
                    progress: 1.0,
                }],
                locked_context: locked_ctx,
                cleanup_staging: false, // Even when cleanup_staging=false, errors MUST clean up!
                overwrite_existing: false,
            })
            .await;
        assert!(scheme_a_err.is_err());
        assert!(
            !stage_dir.join("pt_attempt_903").exists(),
            "Scheme A RAII guard must clean up stage_root on upload failure"
        );
    }

    #[tokio::test]
    async fn wave17_p1_21_p1_22_p1_23_p1_24_sweep_no_tmdb_stamp_dynamic_cloud_index_and_empty_snapshot_needs_review() {
        // 1. P1-21: Unverified search result must NOT be stamped with subscription tmdb_id/imdb_id/douban_id!
        let media = MediaItemRow {
            id: 1,
            kind: "movie".into(),
            tmdb_id: 693134,
            imdb_id: "tt15239678".into(),
            douban_id: "35490167".into(),
            title: "Dune: Part Two".into(),
            original_title: "Dune: Part Two".into(),
            year: 2024,
            status: "Released".into(),
            release_date: "2024-03-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let cand = CandidateInput {
            fingerprint: "fp-unverified".into(),
            source_instance_id: "pt-mteam".into(),
            source_kind: "pt".into(),
            external_id: "998877".into(),
            title: "Unrelated.Movie.2020.1080p.mkv".into(),
            download_url: "mteam-id://998877".into(),
            receive_code: String::new(),
            size_bytes: 1_000_000_000,
            seeders: Some(10),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        };
        let persisted = candidate_input_to_persisted_row("pt-mteam", "pt", &media, &cand, Utc::now());
        assert_eq!(persisted.tmdb_id, 0);
        assert!(persisted.imdb_id.is_empty());
        assert!(persisted.douban_id.is_empty());
        assert_eq!(persisted.source_instance_id, "pt-mteam");
        assert_eq!(persisted.external_id, "998877");

        // 2. P1-22: resolve_cloud_organizer_task_index skips local task 0 and picks cloud task 1
        let mut cfg = HexgateConfig::default();
        cfg.organizer.tasks = vec![OrganizerTaskConfig {
            name: "Local Only".into(),
            enabled: true,
            task_type: "local".into(),
            source_path: "/local/dl".into(),
            ..Default::default()
        }];
        assert_eq!(resolve_cloud_organizer_task_index(&cfg, None, "/HexGate收件箱", "115"), None);
        cfg.organizer.tasks.push(OrganizerTaskConfig {
            name: "Cloud 115".into(),
            enabled: true,
            task_type: "cloud".into(),
            driver_name: "115".into(),
            source_path: "/HexGate收件箱".into(),
            ..Default::default()
        });
        assert_eq!(
            resolve_cloud_organizer_task_index(&cfg, None, "/HexGate收件箱", "115"),
            Some(1)
        );

        // 3. P1-23 & P2: Enforce 30s source timeout and 1-day passive lead window
        assert_eq!(SOURCE_FETCH_TIMEOUT, Duration::from_secs(30));
        assert_eq!(PASSIVE_FEED_AIR_LEAD_DAYS, 1);

        // 4. P0-4 + P1-24: ServerShareTransferBackend auto-creates missing inbox dir, binds snapshot,
        //    and routes empty top_level directly to needs_review(SNAPSHOT_MISSING)!
        struct ShareMockDriver {
            inner: InMemoryCloudDriver,
            emit_name: Mutex<Option<String>>,
        }
        #[async_trait]
        impl StorageDriver for ShareMockDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.inner.get_dir_by_path(path).await
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.inner.list_dir(dir_id).await
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                root_path: &str,
                file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.inner.list_flat_tree(dir_id, root_path, file_type).await
            }
            async fn resolve_download(&self, pick_code: &str, ua: &str) -> Result<DownloadInfo> {
                self.inner.resolve_download(pick_code, ua).await
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.inner.mkdir(parent_id, name).await
            }
            async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
                self.inner.move_files(dst_dir_id, file_ids).await
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                self.inner.batch_rename(renames).await
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.inner.delete_files(file_ids).await
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                self.inner
                    .upload_file(local_path, remote_dir_id, remote_name)
                    .await
            }
            async fn receive_share_selective(
                &self,
                _share_code: &str,
                _receive_code: &str,
                target_dir_id: &str,
                _file_ids: Option<&[String]>,
            ) -> Result<()> {
                if let Some(name) = self.emit_name.lock().unwrap().clone() {
                    let mut files = self.inner.files.lock().unwrap();
                    files.insert(
                        format!("f_sh_{name}"),
                        VfsFile {
                            id: format!("f_sh_{name}"),
                            parent_id: target_dir_id.to_owned(),
                            name,
                            is_dir: false,
                            ..Default::default()
                        },
                    );
                }
                Ok(())
            }
            async fn list_changes(&self, offset: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
                self.inner.list_changes(offset, limit).await
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                self.inner.space_info().await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut st_cfg = state.config.write();
            st_cfg.organizer.share_transfer.save_path = "/NewInbox/Sub".into();
            st_cfg.organizer.tasks = cfg.organizer.tasks.clone();
        }
        // Note: `/NewInbox/Sub` does NOT exist initially on `share_drv`!
        let share_drv = Arc::new(ShareMockDriver {
            inner: InMemoryCloudDriver::new(Vec::new()).with_account_name("115"),
            emit_name: Mutex::new(Some("Dune.Part.Two.2024.mkv".into())),
        });
        state.drivers.register("115", share_drv.clone());

        let share_backend = ServerShareTransferBackend {
            state: state.clone(),
        };
        let out_ok = share_backend
            .transfer_share(&ShareTransferRequest {
                subscription_id: 0,
                storage_id: "115".into(),
                share_url: "https://115cdn.com/s/sw_autocreate?password=abcd".into(),
                receive_code: "abcd".into(),
                provider: "115".into(),
                file_ids: vec!["f1".into()],
                file_names: Vec::new(),
                media_type: "movie".into(),
                tmdb_id: 693134,
                canonical_title: "Dune: Part Two".into(),
            })
            .await
            .unwrap();
        let jid_ok = out_ok.pipeline_job_id.unwrap();
        let job_ok = state.store.get_media_pipeline_job(jid_ok).await.unwrap().unwrap();
        assert_eq!(job_ok.status, "pending");
        assert_eq!(job_ok.organizer_task_index, 1, "must skip local task 0 and use cloud task 1");
        let snap_ok = state
            .store
            .get_share_transfer_snapshot(job_ok.snapshot_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap_ok.pipeline_job_id, jid_ok);
        assert_eq!(snap_ok.task_index, 1);

        // Empty transfer diff + empty file_names -> needs_review(SNAPSHOT_MISSING)
        *share_drv.emit_name.lock().unwrap() = None;
        let out_empty = share_backend
            .transfer_share(&ShareTransferRequest {
                subscription_id: 0,
                storage_id: "115".into(),
                share_url: "https://115cdn.com/s/sw_empty?password=abcd".into(),
                receive_code: "abcd".into(),
                provider: "115".into(),
                file_ids: vec!["f2".into()],
                file_names: Vec::new(),
                media_type: "movie".into(),
                tmdb_id: 693134,
                canonical_title: "Dune: Part Two".into(),
            })
            .await
            .unwrap();
        let jid_empty = out_empty.pipeline_job_id.unwrap();
        let job_empty = state
            .store
            .get_media_pipeline_job(jid_empty)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job_empty.snapshot_id, 0);
        assert_eq!(job_empty.status, "needs_review");
        assert_eq!(job_empty.error_code, MEDIA_ERROR_SNAPSHOT_MISSING);

        // Offline empty item_name -> snapshot_id == 0 -> finalize_offline_pipeline_jobs quarantines to needs_review!
        let poller = ServerOfflinePoller {
            state: state.clone(),
        };
        let empty_snap = poller
            .prepare_offline_snapshot(
                "115",
                "hash_empty",
                "",
                &LockedMediaContext::locked("movie", 693134, "Dune: Part Two"),
            )
            .await
            .unwrap();
        assert_eq!(empty_snap, 0);
        let offline_job_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "offline-empty-snap".into(),
                identity_mode: "locked".into(),
                origin: "subscription".into(),
                subscription_id: 0,
                media_request_id: 0,
                media_type: "movie".into(),
                tmdb_id: 693134,
                canonical_title: "Dune: Part Two".into(),
                original_title: "Dune: Part Two".into(),
                media_year: 2024,
                season_number: None,
                start_episode_number: 0,
                total_episode_count: 1,
                organizer_task_index: 1,
                strm_task_indexes_json: "[]".into(),
                auto_organize: true,
                auto_generate_strm: false,
                overwrite_existing: false,
                snapshot_id: 0,
                stage: "organize".into(),
                status: "pending".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        finalize_offline_pipeline_jobs(&state, &[offline_job_id]).await;
        let quarantined = state
            .store
            .get_media_pipeline_job(offline_job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(quarantined.status, "needs_review");
        assert_eq!(quarantined.error_code, MEDIA_ERROR_SNAPSHOT_MISSING);
    }

    #[tokio::test]
    async fn wave17_p1_38_p1_39_and_p2_hexpool_sync_paused_strm_empty_scope_revoke_and_ws_telemetry() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mock_driver = Arc::new(InMemoryCloudDriver::new(vec![VfsFile {
            id: "f_paused1".into(),
            parent_id: "d_movies".into(),
            name: "Interstellar.2014.2160p.mkv".into(),
            path: "/Movies/Interstellar.2014.2160p.mkv".into(),
            size: 120 * 1024 * 1024,
            is_dir: false,
            pick_code: "pc_inter_4k".into(),
            sha1: "1122334455667788990011223344556677889900".into(),
            ..Default::default()
        }]));
        state.drivers.register("115", mock_driver);

        // P1-38: Paused STRM task (`enabled: false`) must STILL be scanned by HexPool sync!
        state.config.write().strm.tasks.push(StrmTaskConfig {
            name: "Paused Movies".into(),
            path: "/Movies".into(),
            storage_name: "115".into(),
            storage_type: "115".into(),
            enabled: false,
            ..Default::default()
        });
        let first_sync = run_hexpool_sync_once(&state).await.unwrap();
        assert_eq!(first_sync["upserted"], 1);
        assert_eq!(first_sync["published"], 1);

        // P1-38 + P1-39: Emptying share scope must prune stale rows instead of republishing them!
        state.config.write().strm.tasks.clear();
        let empty_sync = run_hexpool_sync_once(&state).await.unwrap();
        assert_eq!(empty_sync["stale_pruned"], 1);
        assert_eq!(empty_sync["published"], 0);
        assert!(
            state
                .store
                .list_all_hexpool_published_files("", false)
                .await
                .unwrap()
                .is_empty()
        );

        // P2: HexPool WS telemetry hooks wire cleanly into AppState telemetry snapshot!
        let status_state = state.clone();
        let on_status: HexPoolTunnelStatusHook = Arc::new(move |connected, err| {
            status_state.record_hexpool_ws_status(connected, err.as_deref());
        });
        let event_state = state.clone();
        let on_event: HexPoolTunnelEventHook = Arc::new(move || {
            event_state.record_hexpool_ws_event();
        });
        let _tunnel = HexPoolTunnelClient::new(
            state.services.hexpool.clone(),
            "https://pool.example.com",
            "tok_123",
        )
        .unwrap()
        .with_telemetry_hooks(Some(on_status.clone()), Some(on_event.clone()));

        on_status(true, None);
        on_event();
        let t_conn = state.hexpool_telemetry_snapshot();
        assert!(t_conn.ws_connected);
        assert!(t_conn.ws_connected_at.is_some());
        assert!(t_conn.ws_last_event_at.is_some());
        assert!(t_conn.ws_last_error.is_empty());

        on_status(false, Some("idle read timeout".to_string()));
        let t_disc = state.hexpool_telemetry_snapshot();
        assert!(!t_disc.ws_connected);
        assert_eq!(t_disc.ws_last_error, "idle read timeout");
    }

    #[tokio::test]
    async fn wave18_d2_p1_4_resolve_storage_driver_and_strm_account_key_canonicalization() {
        use hexgate_core::config::CookieAccount;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let plugin_drv = Arc::new(InMemoryCloudDriver::new(vec![]).with_account_name("openlist-1"));
        state.drivers.register("openlist-1", plugin_drv);
        {
            let mut cfg = state.config.write();
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "openlist-1".into(),
                plugin_type: "openlist".into(),
                name: "My OpenList".into(),
                enabled: true,
                ..Default::default()
            });
            cfg.cookies.main_cookies = vec![CookieAccount {
                name: "主账号A 115 Web".into(),
                enabled: true,
                cookie: "UID=10001_A1_1; CID=c1; SEID=s1".into(),
                ..Default::default()
            }];
            cfg.cookies.guest_cookies = vec![CookieAccount {
                name: "客号B 115 Android".into(),
                enabled: true,
                cookie: "UID=20002_A1_1; CID=c2; SEID=s2".into(),
                ..Default::default()
            }];
        }
        let cookies_cfg = state.config.read().cookies.clone();
        state.pool115.sync_cookies_config(&cookies_cfg, None).unwrap();

        // storage:/plugin: prefix stripping & plugin inst.name -> inst.id alias resolution
        let d_by_id = resolve_storage_driver(&state, "plugin:openlist-1", "openlist");
        assert!(d_by_id.is_some());
        assert_eq!(d_by_id.unwrap().account_name(), "openlist-1");

        let d_by_name = resolve_storage_driver(&state, "storage:My OpenList", "openlist");
        assert!(d_by_name.is_some());
        assert_eq!(d_by_name.unwrap().account_name(), "openlist-1");

        let d_115_prefixed = resolve_storage_driver(&state, "storage:主账号A", "115");
        assert!(d_115_prefixed.is_some());
        assert_eq!(d_115_prefixed.unwrap().account_name(), "主账号A 115 Web");

        // resolve_strm_account_key canonicalizes storage:/115:/cookie:uid:/uid:/suffix-stripped & guest refs!
        let cfg_snap = state.config.read().clone();
        let p115_driver = InMemoryCloudDriver::new(vec![]).with_account_name("115");
        for raw_ref in [
            "storage:主账号A",
            "115:主账号A 115 Web",
            "cookie:uid:10001",
            "uid:10001",
            "storage:115:主账号A",
        ] {
            let task = StrmTaskConfig {
                storage_name: raw_ref.into(),
                storage_type: "115".into(),
                ..Default::default()
            };
            assert_eq!(
                crate::state::resolve_strm_account_key(&state, &cfg_snap, &task, &p115_driver),
                "uid:10001",
                "ref={raw_ref} must resolve to canonical uid:10001"
            );
        }

        let guest_task = StrmTaskConfig {
            storage_name: "storage:客号B".into(),
            storage_type: "115".into(),
            ..Default::default()
        };
        assert_eq!(
            crate::state::resolve_strm_account_key(&state, &cfg_snap, &guest_task, &p115_driver),
            "uid:20002"
        );
    }

    #[tokio::test]
    async fn wave18_d2_p1_5_scheduled_upload_passes_task_handle_and_binding_generation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let src_dir = dir.path().join("uploads");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("sample.mkv"), b"dummy-video-bytes").unwrap();

        let mock_driver = Arc::new(InMemoryCloudDriver::new(vec![]).with_dir("/Uploads", "d_up"));
        state.drivers.register("115", mock_driver);

        // Bump binding generation so high-water > 0
        let binding_gen = state
            .store
            .bump_binding_generation("strm:0", "fp", "/Uploads", "test")
            .await
            .unwrap();
        assert!(binding_gen > 0);
        assert_eq!(
            state
                .store
                .get_binding_generation_high_water()
                .await
                .unwrap(),
            binding_gen
        );

        let task = UploadTaskConfig {
            name: "Scheduled Upload".into(),
            local_dir: src_dir.to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            account_name: "115".into(),
            enabled: true,
            ..Default::default()
        };
        let started = spawn_scheduled_upload_task(state.clone(), 0, task.clone(), None);
        assert!(started);

        // Immediately request cancel through TaskRuntimeRegistry ("upload:0") and confirm no panic / duplicate entry
        let _ = state.runtime_tasks.cancel("upload:0");
        tokio::time::sleep(Duration::from_millis(80)).await;
        let active_upload_entries: Vec<_> = state
            .runtime_tasks
            .list(Some(TaskKind::Upload))
            .into_iter()
            .filter(|t| t.task_id == "upload:0")
            .collect();
        assert!(
            active_upload_entries.len() <= 1,
            "runtime_tasks must not duplicate upload:0 entries"
        );
    }

    #[tokio::test]
    async fn wave18_d2_p1_6_unnamed_multi_account_sync_and_signin_never_drop_or_misroute() {
        use hexgate_core::config::CookieAccount;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.cookies.sign_in_enabled = true;
            cfg.cookies.main_cookies = vec![
                CookieAccount {
                    name: String::new(),
                    enabled: true,
                    cookie: "UID=11111_A1_1; CID=c1; SEID=s1".into(),
                    ..Default::default()
                },
                CookieAccount {
                    name: String::new(),
                    enabled: true,
                    cookie: "UID=22222_A1_1; CID=c2; SEID=s2".into(),
                    ..Default::default()
                },
            ];
            cfg.cookies.guest_cookies = vec![CookieAccount {
                name: String::new(),
                enabled: true,
                cookie: "UID=33333_A1_1; CID=c3; SEID=s3".into(),
                ..Default::default()
            }];
        }
        let cookies_cfg = state.config.read().cookies.clone();
        state.pool115.sync_cookies_config(&cookies_cfg, None).unwrap();

        // Multi-account sync must include BOTH unnamed main accounts with distinct drivers
        let sync_targets = collect_multi_account_sync_targets(&state);
        assert_eq!(sync_targets.len(), 2, "unnamed 2nd main account must not be skipped");
        assert_eq!(sync_targets[0].account_key, "uid:11111");
        assert_eq!(sync_targets[1].account_key, "uid:22222");
        assert_eq!(sync_targets[0].driver.account_name(), "主账号 #1");
        assert_eq!(sync_targets[1].driver.account_name(), "主账号 #2");

        // Sign-in targets must include both unnamed main accounts + unnamed guest with their OWN drivers
        let signin_targets = collect_115_sign_in_targets(&state);
        assert_eq!(signin_targets.len(), 3);
        assert_eq!(signin_targets[0].1, "uid:11111");
        assert_eq!(signin_targets[0].2.quota_key(), "uid:11111");
        assert_eq!(signin_targets[1].1, "uid:22222");
        assert_eq!(signin_targets[1].2.quota_key(), "uid:22222");
        assert_eq!(signin_targets[2].1, "uid:33333");
        assert_eq!(signin_targets[2].2.quota_key(), "uid:33333");

        // Distinct-UID account NOT present in pool115 must NOT silently fall back to primary_driver!
        state.config.write().cookies.main_cookies.push(CookieAccount {
            name: String::new(),
            enabled: true,
            cookie: "UID=99999_A1_1; CID=c9; SEID=s9".into(),
            ..Default::default()
        });
        let signin_after = collect_115_sign_in_targets(&state);
        assert_eq!(
            signin_after.len(),
            3,
            "missing distinct-UID account must not fall back to primary_driver"
        );
    }

    #[tokio::test]
    async fn wave18_d3_p0_3_p1_6_p2_3_and_d5_p1_2_scheduler_fixes() {
        use hexgate_strm::StrmGeneratedEntry;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // 1. D3-P0-3: candidate_input_to_persisted_row preserves full CandidateInput metadata
        let media = MediaItemRow {
            id: 1,
            kind: "movie".into(),
            tmdb_id: 693134,
            imdb_id: "tt15239678".into(),
            douban_id: "35490167".into(),
            title: "沙丘2".into(),
            original_title: "Dune: Part Two".into(),
            year: 2024,
            status: "Released".into(),
            release_date: "2024-03-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let rich_cand = CandidateInput {
            fingerprint: "fp-rich-1".into(),
            source_instance_id: "pt-mteam".into(),
            source_kind: "pt".into(),
            provider: "mteam".into(),
            category: "401".into(),
            external_id: "12345".into(),
            title: "Dune.Part.Two.2024.2160p.WEB-DL.mkv".into(),
            subtitle: "沙丘2 中字双语".into(),
            tmdb_id: 693134,
            imdb_id: "tt15239678".into(),
            douban_id: "35490167".into(),
            download_url: "mteam-id://12345".into(),
            receive_code: String::new(),
            ed2k: "ed2k://|file|dune2.mkv|100|abcdef|/".into(),
            info_hash: "ABCDEF0123456789ABCDEF0123456789ABCDEF01".into(),
            files_hint: vec!["Dune.Part.Two.2024.2160p.mkv".into()],
            published_at: "2024-04-01T00:00:00Z".into(),
            size_bytes: 5_000_000_000,
            seeders: Some(25),
            hit_and_run: Some(false),
            download_factor: Some(0.0),
            ..Default::default()
        };
        let persisted =
            candidate_input_to_persisted_row("pt-mteam", "pt", &media, &rich_cand, Utc::now());
        assert_eq!(persisted.provider, "mteam");
        assert_eq!(persisted.category, "401");
        assert_eq!(persisted.subtitle, "沙丘2 中字双语");
        assert_eq!(persisted.tmdb_id, 693134);
        assert_eq!(persisted.imdb_id, "tt15239678");
        assert_eq!(persisted.douban_id, "35490167");
        assert_eq!(persisted.ed2k, "ed2k://|file|dune2.mkv|100|abcdef|/");
        assert_eq!(
            persisted.info_hash,
            "abcdef0123456789abcdef0123456789abcdef01"
        );
        assert_eq!(
            persisted.published_at.as_deref(),
            Some("2024-04-01T00:00:00Z")
        );

        // 2. D3-P1-6: Passive feed skips !in_scope / skipped units & matches Traditional CJK + aliases
        let tv_media = MediaItemRow {
            id: 0,
            kind: "tv".into(),
            tmdb_id: 95396,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "人生切割术".into(),
            original_title: "Severance".into(),
            year: 2022,
            status: "Returning Series".into(),
            release_date: "2022-02-18".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let sub_id = state
            .subscription
            .subscribe_media(&tv_media, &[(1, 2)], "115")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE subscription_wanted_items SET in_scope = 0 WHERE subscription_id = ? AND episode_number = 1",
        )
        .bind(sub_id)
        .execute(state.store.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE subscription_wanted_items SET status = 'skipped' WHERE subscription_id = ? AND episode_number = 2",
        )
        .bind(sub_id)
        .execute(state.store.pool())
        .await
        .unwrap();
        let sub_row = state.store.get_subscription(sub_id).await.unwrap().unwrap();
        assert!(
            !subscription_needs_passive_feed(&state, &sub_row, Utc::now()).await,
            "out-of-scope and skipped units must not keep passive feeds awake"
        );

        let trad_item = SourceItem {
            title: "人生切割術 S01E01 2160p WEB-DL".into(),
            ..Default::default()
        };
        assert!(
            feed_item_matches_media(&trad_item, 95396, "", "人生切割术", "Severance", &[]),
            "Traditional Chinese feed item must match Simplified media title via normalize_title"
        );
        let alias_item = SourceItem {
            title: "黑箱公司 S01E02 1080p".into(),
            ..Default::default()
        };
        assert!(
            feed_item_matches_media(
                &alias_item,
                95396,
                "",
                "人生切割术",
                "Severance",
                &["黑箱公司".to_owned()]
            ),
            "MediaIdentityMeta.aliases must match passive feed items"
        );

        // 3. D3-P2-3: PT Scheme B pipeline upserts remote_file_cache alongside organizer_records
        state.config.write().organizer.tasks.push(OrganizerTaskConfig {
            name: "Cloud 115".into(),
            enabled: true,
            task_type: "cloud".into(),
            driver_name: "115".into(),
            source_path: "/HexGate收件箱".into(),
            ..Default::default()
        });
        let scheme_b_rec = PtDirectUploadedRecord {
            source_path: "/downloads/Severance.S01E01.mkv".into(),
            remote_dir: "/TV/Severance (2022)/Season 01".into(),
            remote_file_name: "Severance - S01E01.mkv".into(),
            remote_target_path: "/TV/Severance (2022)/Season 01/Severance - S01E01.mkv".into(),
            remote_file_id: "fid_scheme_b_1".into(),
            pick_code: "pc_scheme_b_1".into(),
            sha1: "AABBCCDDEEFF00112233445566778899AABBCCDD".into(),
            file_size: 2_500_000_000,
            media_type: "tv".into(),
            tmdb_id: 95396,
            tmdb_title: "Severance".into(),
            tmdb_year: 2022,
            season: 1,
            episode: 1,
            quality: "2160p".into(),
            source: "WEB-DL".into(),
            video_codec: "HEVC".into(),
        };
        let snap_id = state
            .store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                share_code: "pt_direct:42".into(),
                save_path: "/TV/Severance (2022)/Season 01".into(),
                task_index: 0,
                top_level_json: "[]".into(),
                files_json: serde_json::to_string(&[scheme_b_rec]).unwrap(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let job_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "pt-direct-cache-test".into(),
                identity_mode: "locked".into(),
                origin: "subscription".into(),
                subscription_id: 0,
                media_request_id: 0,
                media_type: "tv".into(),
                tmdb_id: 95396,
                canonical_title: "Severance".into(),
                original_title: "Severance".into(),
                media_year: 2022,
                season_number: Some(1),
                start_episode_number: 1,
                total_episode_count: 1,
                organizer_task_index: 0,
                strm_task_indexes_json: "[]".into(),
                auto_organize: true,
                auto_generate_strm: false,
                overwrite_existing: false,
                snapshot_id: snap_id,
                stage: "organize".into(),
                status: "pending".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let job_row = state
            .store
            .get_media_pipeline_job(job_id)
            .await
            .unwrap()
            .unwrap();
        execute_single_media_pipeline_job(&state, &job_row, None).await;
        let cached = state
            .store
            .get_remote_file_by_path(
                "115",
                "/TV/Severance (2022)/Season 01/Severance - S01E01.mkv",
            )
            .await
            .unwrap()
            .expect("PT Scheme B direct upload must upsert remote_file_cache");
        assert_eq!(cached.file_id, "fid_scheme_b_1");
        assert_eq!(cached.pick_code, "pc_scheme_b_1");
        assert_eq!(cached.sha1, "AABBCCDDEEFF00112233445566778899AABBCCDD");

        // 4. D5-P1-2: HexPool sync & post-STRM ingest skip tasks with hexpool_exclude = true
        let mock_driver = Arc::new(
            InMemoryCloudDriver::new(vec![
                VfsFile {
                    id: "f_pub".into(),
                    parent_id: "d_pub".into(),
                    name: "Public.2024.2160p.mkv".into(),
                    path: "/Public/Public.2024.2160p.mkv".into(),
                    size: 120 * 1024 * 1024,
                    is_dir: false,
                    pick_code: "pc_pub".into(),
                    sha1: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
                    ..Default::default()
                },
                VfsFile {
                    id: "f_priv".into(),
                    parent_id: "d_priv".into(),
                    name: "Private.2024.2160p.mkv".into(),
                    path: "/Private/Private.2024.2160p.mkv".into(),
                    size: 120 * 1024 * 1024,
                    is_dir: false,
                    pick_code: "pc_priv".into(),
                    sha1: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".into(),
                    ..Default::default()
                },
            ])
            .with_dir("/Public", "d_pub")
            .with_dir("/Private", "d_priv"),
        );
        state.drivers.register("115", mock_driver);
        {
            let mut cfg = state.config.write();
            cfg.hexpool.enabled = true;
            cfg.hexpool.auto_sync = true;
            cfg.strm.tasks = vec![
                StrmTaskConfig {
                    name: "Public Task".into(),
                    path: "/Public".into(),
                    storage_name: "115".into(),
                    storage_type: "115".into(),
                    enabled: true,
                    hexpool_exclude: false,
                    ..Default::default()
                },
                StrmTaskConfig {
                    name: "Private Task".into(),
                    path: "/Private".into(),
                    storage_name: "115".into(),
                    storage_type: "115".into(),
                    enabled: true,
                    hexpool_exclude: true,
                    ..Default::default()
                },
            ];
        }
        let sync_res = run_hexpool_sync_once(&state).await.unwrap();
        assert_eq!(sync_res["upserted"], 1);
        let published = state
            .store
            .list_all_hexpool_published_files("", false)
            .await
            .unwrap();
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].file_path, "/Public/Public.2024.2160p.mkv");

        // Post-STRM report for excluded task must also be skipped by sync_hexpool_from_strm_reports
        let excluded_rep = StrmRunReport {
            task_name: "Private Task".into(),
            added_entries: vec![StrmGeneratedEntry {
                strm_path: "/strm/Private/Private.2024.2160p.strm".into(),
                remote_path: "/Private/Private.2024.2160p.mkv".into(),
                pick_code: "pc_priv".into(),
                file_id: "f_priv".into(),
                file_name: "Private.2024.2160p.mkv".into(),
                file_size: 120 * 1024 * 1024,
                sha1: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".into(),
                driver_name: "115".into(),
                media_type: "movie".into(),
            }],
            ..Default::default()
        };
        assert!(
            sync_hexpool_from_strm_reports(&state, &[excluded_rep])
                .await
                .is_none(),
            "excluded STRM task report must not be ingested into HexPool"
        );
    }

    // =========================================================================
    // Wave 19 Stage 3B Regression Tests
    // =========================================================================

    #[tokio::test]
    async fn d1_p1_1_segment_backfill_pass_overwrites_episode_ids_with_parent_series_ids() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_base = format!("http://{addr}");
        let series_fetches = Arc::new(AtomicUsize::new(0));
        let introdb_series_hits = Arc::new(AtomicUsize::new(0));
        let introdb_ep_hits = Arc::new(AtomicUsize::new(0));
        let sf_srv = series_fetches.clone();
        let is_srv = introdb_series_hits.clone();
        let ie_srv = introdb_ep_hits.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let sf = sf_srv.clone();
                let is_h = is_srv.clone();
                let ie_h = ie_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = if path.contains("Ids=ep-201") {
                        (
                            "200 OK",
                            json!({
                                "Items": [{
                                    "Id": "ep-201",
                                    "Name": "Episode 1",
                                    "Type": "Episode",
                                    "SeriesId": "series-88",
                                    "SeriesName": "Severance",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 1,
                                    "RunTimeTicks": 33_000_000_000_i64,
                                    "ProviderIds": {
                                        "Imdb": "tt9999999",
                                        "Tmdb": "888888"
                                    }
                                }]
                            })
                            .to_string(),
                        )
                    } else if path.contains("Ids=series-88") {
                        sf.fetch_add(1, Ordering::SeqCst);
                        (
                            "200 OK",
                            json!({
                                "Items": [{
                                    "Id": "series-88",
                                    "Name": "Severance",
                                    "Type": "Series",
                                    "ProviderIds": {
                                        "Imdb": "tt11280740",
                                        "Tmdb": "95396"
                                    }
                                }]
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/segments?") && path.contains("imdb_id=tt11280740") {
                        is_h.fetch_add(1, Ordering::SeqCst);
                        (
                            "200 OK",
                            json!({
                                "intro": {
                                    "start_sec": 12.0,
                                    "end_sec": 92.0,
                                    "confidence": 0.95
                                }
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/segments?") && path.contains("imdb_id=tt9999999") {
                        ie_h.fetch_add(1, Ordering::SeqCst);
                        ("404 Not Found", "{}".to_owned())
                    } else {
                        ("404 Not Found", "{}".to_owned())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = mock_base.clone();
            cfg.emby.api_key = "test-emby-key".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.introdb_enabled = true;
            cfg.emby.media_segments.introdb_base_url = mock_base;
            cfg.emby.media_segments.todb_enabled = false;
        }

        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .enqueue_segment_backfill(
                &hexgate_db::SegmentBackfillQueueRow {
                    item_id: "ep-201".into(),
                    series_id: "series-88".into(),
                    series_key: "tmdb:888888".into(),
                    series_name: "Severance".into(),
                    episode_name: "Episode 1".into(),
                    // Non-empty episode-level IDs on normal playback_miss must STILL resolve parent Series IDs!
                    imdb_id: "tt9999999".into(),
                    tmdb_id: 888888,
                    season_number: 1,
                    episode_number: 1,
                    reason: "playback_miss".into(),
                    priority: 10,
                    status: "pending".into(),
                    attempts: 0,
                    next_retry_at: now_iso.clone(),
                    last_error: String::new(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso,
                },
                true,
            )
            .await
            .unwrap();

        let outcomes = run_segment_backfill_pass(&state, 5).await.unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].status, "done");
        assert_eq!(outcomes[0].saved_segments, 1);
        assert!(series_fetches.load(Ordering::SeqCst) >= 1);
        assert_eq!(introdb_series_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            introdb_ep_hits.load(Ordering::SeqCst),
            0,
            "episode-level IMDb ID must be overwritten by parent Series ID before external fetch"
        );
        let segs = state.store.get_media_segments("ep-201").await.unwrap();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].imdb_id, "tt11280740");
        assert_eq!(segs[0].tmdb_id, 95396);
    }

    #[tokio::test]
    async fn d2_p1_2_scheduled_strm_baseline_scoped_by_root_path_and_output_dir() {
        let dir = tempfile::tempdir().unwrap();
        let out_a = dir.path().join("strm_a");
        let out_b = dir.path().join("strm_b");
        std::fs::create_dir_all(&out_a).unwrap();
        std::fs::create_dir_all(&out_b).unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let mock_driver = Arc::new(
            InMemoryCloudDriver::new(vec![
                VfsFile {
                    id: "f_m1".into(),
                    parent_id: "d_movies".into(),
                    name: "Dune.2021.mkv".into(),
                    path: "/Movies/Dune.2021.mkv".into(),
                    size: 1000,
                    is_dir: false,
                    pick_code: "pc_dune".into(),
                    sha1: "SHA1DUNE".into(),
                    ..Default::default()
                },
                VfsFile {
                    id: "f_t1".into(),
                    parent_id: "d_tv".into(),
                    name: "Severance.S01E01.mkv".into(),
                    path: "/TV/Severance.S01E01.mkv".into(),
                    size: 1000,
                    is_dir: false,
                    pick_code: "pc_sev".into(),
                    sha1: "SHA1SEV".into(),
                    ..Default::default()
                },
            ])
            .with_dir("/Movies", "d_movies")
            .with_dir("/TV", "d_tv"),
        );
        state.drivers.register("115", mock_driver.clone());

        let mut task = StrmTaskConfig {
            name: "Shared".into(),
            path: "/Movies".into(),
            output_dir: out_a.to_string_lossy().into_owned(),
            storage_name: "115".into(),
            storage_type: "115".into(),
            enabled: true,
            ..Default::default()
        };
        let mut strm_cfg = StrmConfig {
            tasks: vec![task.clone()],
            ..Default::default()
        };
        let (_tx, rx) = watch::channel(false);

        // 1. Initial run writes baseline scoped to ("/Movies", out_a).
        let (rep1, used_inc1) = execute_scheduled_strm_task(
            &state,
            0,
            &task,
            &strm_cfg,
            "127.0.0.1",
            false,
            rx.clone(),
        )
        .await
        .unwrap();
        assert!(!used_inc1);
        assert_eq!(rep1.strm_written, 1);
        assert_eq!(mock_driver.full_tree_scans.load(Ordering::SeqCst), 1);

        // 2. Editing output_dir (keeping same task name!) MUST NOT reuse out_a baseline.
        task.output_dir = out_b.to_string_lossy().into_owned();
        strm_cfg.tasks = vec![task.clone()];
        let (rep2, used_inc2) = execute_scheduled_strm_task(
            &state,
            0,
            &task,
            &strm_cfg,
            "127.0.0.1",
            false,
            rx.clone(),
        )
        .await
        .unwrap();
        assert!(
            !used_inc2,
            "edited output_dir must invalidate previous baseline and trigger full scan"
        );
        assert_eq!(rep2.strm_written, 1);
        assert_eq!(mock_driver.full_tree_scans.load(Ordering::SeqCst), 2);
        assert!(out_b.join("Dune.2021.strm").exists());

        // 3. Editing root_path (keeping same task name & output_dir!) MUST NOT reuse /Movies baseline.
        task.path = "/TV".into();
        strm_cfg.tasks = vec![task.clone()];
        let (rep3, used_inc3) = execute_scheduled_strm_task(
            &state,
            0,
            &task,
            &strm_cfg,
            "127.0.0.1",
            false,
            rx,
        )
        .await
        .unwrap();
        assert!(
            !used_inc3,
            "edited root_path must invalidate previous baseline and trigger full scan"
        );
        assert_eq!(rep3.strm_written, 1);
        assert_eq!(mock_driver.full_tree_scans.load(Ordering::SeqCst), 3);
        assert!(out_b.join("Severance.S01E01.strm").exists());
    }

    #[test]
    fn d2_p1_3_deferred_upload_batches_merge_without_dropping_paths() {
        let mut deferred: BTreeMap<usize, WatchTriggerBatch> = BTreeMap::new();
        merge_deferred_upload_batch(
            &mut deferred,
            WatchTriggerBatch {
                task_index: 0,
                task_name: "Inbox".into(),
                generate_strm: true,
                strm_task_index: -1,
                paths: vec![PathBuf::from("/inbox/a.mkv"), PathBuf::from("/inbox/b.mkv")],
            },
        );
        merge_deferred_upload_batch(
            &mut deferred,
            WatchTriggerBatch {
                task_index: 0,
                task_name: "Inbox".into(),
                generate_strm: true,
                strm_task_index: -1,
                paths: vec![PathBuf::from("/inbox/b.mkv"), PathBuf::from("/inbox/c.mkv")],
            },
        );
        let merged = deferred.get(&0).unwrap();
        assert_eq!(
            merged.paths,
            vec![
                PathBuf::from("/inbox/a.mkv"),
                PathBuf::from("/inbox/b.mkv"),
                PathBuf::from("/inbox/c.mkv"),
            ]
        );
        assert!(is_upload_task_busy_error(&HexError::InvalidInput(
            "上传任务 #0 正在运行中".into()
        )));
        assert!(!is_upload_task_busy_error(&HexError::InvalidInput(
            "unrelated error".into()
        )));
    }

    #[test]
    fn d2_p2_3_upload_task_cron_expr_evaluated_and_deduped_per_minute() {
        let mut due_task = UploadTaskConfig {
            name: "Nightly Upload".into(),
            enabled: true,
            watch: false,
            ..Default::default()
        };
        due_task.extra.insert(
            "cron_expr".into(),
            serde_yaml_ng::Value::String("30 2 * * *".into()),
        );

        let mut disabled_task = UploadTaskConfig {
            name: "Disabled Upload".into(),
            enabled: false,
            watch: false,
            ..Default::default()
        };
        disabled_task.extra.insert(
            "cron_expr".into(),
            serde_yaml_ng::Value::String("30 2 * * *".into()),
        );

        let watch_only_task = UploadTaskConfig {
            name: "Watch Only".into(),
            enabled: true,
            watch: true,
            ..Default::default()
        };

        let mut bad_cron_task = UploadTaskConfig {
            name: "Bad Cron".into(),
            enabled: true,
            watch: false,
            ..Default::default()
        };
        bad_cron_task.extra.insert(
            "cron_expr".into(),
            serde_yaml_ng::Value::String("not-a-cron".into()),
        );

        let tasks = vec![due_task, disabled_task, watch_only_task, bad_cron_task];
        let mut tracker = CronFireTracker::new();
        let t_match = Utc.with_ymd_and_hms(2026, 6, 15, 2, 30, 5).unwrap();
        let t_same_min = Utc.with_ymd_and_hms(2026, 6, 15, 2, 30, 45).unwrap();
        let t_next_min = Utc.with_ymd_and_hms(2026, 6, 15, 2, 31, 0).unwrap();

        assert_eq!(
            collect_due_upload_task_indexes(&tasks, &mut tracker, &t_match),
            vec![0]
        );
        assert!(
            collect_due_upload_task_indexes(&tasks, &mut tracker, &t_same_min).is_empty(),
            "same minute bucket must deduplicate upload cron trigger"
        );
        assert!(
            collect_due_upload_task_indexes(&tasks, &mut tracker, &t_next_min).is_empty(),
            "non-matching minute must not fire"
        );
    }

    #[tokio::test]
    async fn d3_p1_7_server_pt_delivery_backend_inspects_and_applies_trial_file_selection() {
        type SelectedCalls = Arc<Mutex<Vec<(String, Vec<usize>)>>>;
        struct TrialMockDl {
            selected_calls: SelectedCalls,
        }
        #[async_trait]
        impl DownloaderClient for TrialMockDl {
            fn id(&self) -> &str {
                "qb-trial"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(Vec::new())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> Result<()> {
                Ok(())
            }
            async fn get_task_detail(
                &self,
                hash: &str,
                _include_files: bool,
                _include_trackers: bool,
                _include_peers: bool,
            ) -> Result<Option<hexgate_sources::DownloaderTask>> {
                if hash.eq_ignore_ascii_case("hash_existing_1") {
                    Ok(Some(hexgate_sources::DownloaderTask {
                        hash: hash.to_owned(),
                        info_hash: hash.to_owned(),
                        name: "SeasonPack".into(),
                        files: vec![
                            hexgate_sources::DownloaderFile {
                                index: 0,
                                name: "Show.S01E01.mkv".into(),
                                size: 1_000_000,
                                selected: true,
                                ..Default::default()
                            },
                            hexgate_sources::DownloaderFile {
                                index: 1,
                                name: "Show.S01E02.mkv".into(),
                                size: 1_000_000,
                                selected: true,
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }))
                } else {
                    Ok(None)
                }
            }
            async fn set_file_selection(
                &self,
                hash: &str,
                selected_indices: &[usize],
            ) -> Result<bool> {
                self.selected_calls
                    .lock()
                    .unwrap()
                    .push((hash.to_owned(), selected_indices.to_vec()));
                Ok(true)
            }
        }

        // Spin up a tiny HTTP server serving a valid bencode .torrent for HTTP inspection fallback
        let (torrent_bytes, _probe_hash) = hexgate_sources::bencode::build_probe_torrent(
            "TrialPack",
            16 * 1024,
            &[
                hexgate_sources::bencode::ProbeTorrentFile {
                    name: "Show.S02E01.1080p.mkv".into(),
                    payload: vec![1u8; 16 * 1024],
                },
                hexgate_sources::bencode::ProbeTorrentFile {
                    name: "Show.S02E02.1080p.mkv".into(),
                    payload: vec![2u8; 16 * 1024],
                },
            ],
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tb_srv = torrent_bytes.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    tb_srv.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&tb_srv).await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let selected_calls = Arc::new(Mutex::new(Vec::new()));
        state.downloaders.insert(
            "qb-trial".into(),
            Arc::new(TrialMockDl {
                selected_calls: selected_calls.clone(),
            }),
        );

        let backend = ServerPtDeliveryBackend { state };

        // 1. Inspect via existing downloader task detail
        let cand_dl = ResourceCandidateRow {
            info_hash: "hash_existing_1".into(),
            ..Default::default()
        };
        let files_dl = backend
            .inspect_trial_torrent_files("qb-trial", &cand_dl)
            .await
            .unwrap();
        assert_eq!(files_dl.len(), 2);
        assert_eq!(files_dl[1].name, "Show.S01E02.mkv");

        // 2. Inspect via HTTP .torrent bencode metadata
        let cand_http = ResourceCandidateRow {
            download_url: format!("http://{addr}/trial.torrent"),
            ..Default::default()
        };
        let files_http = backend
            .inspect_trial_torrent_files("qb-trial", &cand_http)
            .await
            .unwrap();
        assert!(files_http.iter().any(|f| f.name.contains("Show.S02E02")));

        // 3. Apply selective file indices delegates to downloader `set_file_selection`
        backend
            .apply_trial_file_selection("qb-trial", "hash_existing_1", &[1])
            .await
            .unwrap();
        let calls = selected_calls.lock().unwrap().clone();
        assert_eq!(calls, vec![("hash_existing_1".to_owned(), vec![1])]);
    }

    #[tokio::test]
    async fn d3_p1_8_advance_wanted_search_backoff_clamps_to_nearer_wait_until() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let now_iso = now.to_rfc3339();

        let media = MediaItemRow {
            id: 0,
            kind: "tv".into(),
            tmdb_id: 95396,
            imdb_id: "tt11280740".into(),
            douban_id: String::new(),
            title: "Severance".into(),
            original_title: "Severance".into(),
            year: 2022,
            status: "Returning Series".into(),
            release_date: "2022-02-18".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
        };
        let media_id = state.store.upsert_media_item(&media).await.unwrap();
        let sub_id = state
            .store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: String::new(),
                last_activity_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 1,
                in_scope: true,
                air_date: "2026-06-14".into(),
                status: "waiting".into(),
                search_attempts: 2,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let wid = wanted[0].id;

        // 1. Unit smart-waiting with wait_until = now + 10m under pt_rss_controlled (24h backoff):
        //    next_search_at MUST be clamped to now + 10m!
        let near_wait = now + ChronoDuration::minutes(10);
        save_wanted_selection_state(
            &state.store,
            wid,
            Some(&hexgate_subscription::WantedSelectionState {
                phase: "waiting".into(),
                wait_until: Some(near_wait),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let sub_cfg = SubscriptionConfig::default();
        advance_wanted_search_backoff(
            &state,
            &sub_cfg,
            &media,
            &wanted,
            &HashMap::new(),
            true,
            true,
            None,
            now,
        )
        .await;
        let next_map = load_wanted_next_search_map(&state, sub_id).await;
        assert_eq!(next_map.get(&wid).copied().flatten(), Some(near_wait));

        // 2. Unit smart-waiting with wait_until = now + 4h:
        //    next_search_at MUST be min(now + 30m, wait_until) = now + 30m!
        let far_wait = now + ChronoDuration::hours(4);
        save_wanted_selection_state(
            &state.store,
            wid,
            Some(&hexgate_subscription::WantedSelectionState {
                phase: "awaiting_subtitles".into(),
                wait_until: Some(far_wait),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        advance_wanted_search_backoff(
            &state,
            &sub_cfg,
            &media,
            &wanted,
            &HashMap::new(),
            true,
            true,
            None,
            now,
        )
        .await;
        let next_map2 = load_wanted_next_search_map(&state, sub_id).await;
        assert_eq!(
            next_map2.get(&wid).copied().flatten(),
            Some(now + ChronoDuration::minutes(30))
        );

        // 3. Passing report.earliest_wait_until = now + 8m clamps even tighter!
        let report_wait = now + ChronoDuration::minutes(8);
        advance_wanted_search_backoff(
            &state,
            &sub_cfg,
            &media,
            &wanted,
            &next_map2,
            false,
            true,
            Some(report_wait),
            now,
        )
        .await;
        let next_map3 = load_wanted_next_search_map(&state, sub_id).await;
        assert_eq!(next_map3.get(&wid).copied().flatten(), Some(report_wait));
    }

    #[tokio::test]
    async fn d3_p2_1_variety_multipart_followup_dispatches_missing_part() {
        struct VarietyMockDl {
            added: Arc<Mutex<Vec<String>>>,
        }
        #[async_trait]
        impl DownloaderClient for VarietyMockDl {
            fn id(&self) -> &str {
                "qb-var"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(Vec::new())
            }
            async fn add_url(
                &self,
                url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                self.added.lock().unwrap().push(url.to_owned());
                Ok(())
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let added = Arc::new(Mutex::new(Vec::new()));
        state.downloaders.insert(
            "qb-var".into(),
            Arc::new(VarietyMockDl {
                added: added.clone(),
            }),
        );
        {
            let mut cfg = state.config.write();
            cfg.subscription.enabled = true;
            cfg.subscription.default_downloader_id = "qb-var".into();
        }

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let media = MediaItemRow {
            id: 0,
            kind: "tv".into(),
            tmdb_id: 240111,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "Star Variety".into(),
            original_title: "Star Variety".into(),
            year: 2025,
            status: "Returning Series".into(),
            release_date: "2025-01-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
        };
        let media_id = state.store.upsert_media_item(&media).await.unwrap();
        state
            .store
            .upsert_media_seasons(
                media_id,
                &[MediaSeasonRow {
                    id: 0,
                    media_item_id: media_id,
                    season_number: 1,
                    name: "Season 1".into(),
                    air_date: "2025-01-01".into(),
                    episode_count: 10,
                    episodes_json: "[]".into(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                }],
            )
            .await
            .unwrap();
        let sub_id = state
            .store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "auto".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: "qb-var".into(),
                last_activity_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();

        state
            .store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 3,
                in_scope: true,
                air_date: "2025-01-15".into(),
                status: "fulfilled".into(),
                search_attempts: 1,
                current_file_path: "/TV/Star Variety/S01E03.Part1.mkv".into(),
                current_storage_id: "115".into(),
                active_info_hash: String::new(),
                emby_synced: true,
                grabbed_at: Some(now_iso.clone()),
                fulfilled_at: Some(now_iso.clone()),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let wid = wanted[0].id;
        save_wanted_selection_state(
            &state.store,
            wid,
            Some(&hexgate_subscription::WantedSelectionState {
                fulfilled_parts: vec![1],
                part_window_until: Some(now + ChronoDuration::days(3)),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        // Persist a Part2 candidate matching S01E03
        let part2_magnet = "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let part2_cand = CandidateInput {
            fingerprint: "fp-star-s01e03-part2".into(),
            source_instance_id: "pt-demo".into(),
            source_kind: "pt".into(),
            title: "Star.Variety.2025.S01E03.Part2.1080p.WEB-DL.中字.mkv".into(),
            tmdb_id: 240111,
            download_url: part2_magnet.into(),
            size_bytes: 2_000_000_000,
            seeders: Some(15),
            ..Default::default()
        };
        let row = candidate_input_to_persisted_row("pt-demo", "pt", &media, &part2_cand, now);
        state
            .store
            .upsert_resource_candidates_batch(&[row])
            .await
            .unwrap();

        let watcher = PinnedShareWatcher::new(state.store.clone());
        let plans = watcher
            .scan_part_followup_for_subscription(
                sub_id,
                &[],
                &PartFollowupOptions::default(),
                now,
            )
            .await
            .unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].missing_part_num, 2);

        let dispatched = dispatch_part_followup_plans_for_subscription(
            &state,
            sub_id,
            &media,
            &plans,
            &[part2_cand],
            &QualityPreference::default(),
            now,
        )
        .await;
        assert_eq!(dispatched, 1, "missing Part2 follow-up must be dispatched");
        assert_eq!(added.lock().unwrap().len(), 1);

        let sel_after = load_wanted_selection_state(&state.store, wid)
            .await
            .unwrap()
            .unwrap();
        assert!(sel_after.part_followup_pending);
        assert_eq!(sel_after.fulfilled_parts, vec![1]);
        assert_eq!(sel_after.active_part_nums, vec![2]);

        let (acts, _) = state
            .store
            .list_subscription_activities(sub_id, 10, 0)
            .await
            .unwrap();
        assert!(
            acts.iter()
                .any(|a| a.event_type == "episode_part_followup_dispatched"),
            "expected episode_part_followup_dispatched activity"
        );
    }

    #[tokio::test]
    async fn d3_p2_3_upgrade_demand_allows_2160p_webdl_to_remux_and_stops_at_remux() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        let media_id = state
            .store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "movie".into(),
                tmdb_id: 693134,
                imdb_id: "tt15239678".into(),
                douban_id: String::new(),
                title: "Dune: Part Two".into(),
                original_title: "Dune: Part Two".into(),
                year: 2024,
                status: "Released".into(),
                release_date: "2024-03-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let sub = SubscriptionRow {
            id: 0,
            media_item_id: media_id,
            status: "completed".into(),
            selection_mode: "auto".into(),
            rule_set_id: None,
            seasons_json: "[]".into(),
            follow_future: false,
            target_storage_id: "115".into(),
            playback_storage_id: "115".into(),
            organizer_task_index: None,
            strm_task_indexes_json: "[]".into(),
            upgrade_enabled: true,
            source_ids_json: "[]".into(),
            downloader_id: String::new(),
            last_activity_at: now_iso.clone(),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
        };
        let sub_id = state.store.create_subscription(&sub).await.unwrap();
        let sub = state.store.get_subscription(sub_id).await.unwrap().unwrap();
        state
            .store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "movie".into(),
                season_number: 0,
                episode_number: 0,
                in_scope: true,
                air_date: "2024-03-01".into(),
                status: "fulfilled".into(),
                search_attempts: 1,
                current_file_path: "/Movies/Dune.Part.Two.2024.2160p.WEB-DL.mkv".into(),
                current_storage_id: "115".into(),
                active_info_hash: String::new(),
                emby_synced: true,
                grabbed_at: Some(now_iso.clone()),
                fulfilled_at: Some(now_iso.clone()),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            })
            .await
            .unwrap();
        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        let wid = wanted[0].id;

        // 1. 2160p WEB-DL with upgrade_enabled MUST report pending upgrade demand (for BluRay/REMUX!)
        save_wanted_selection_state(
            &state.store,
            wid,
            Some(&hexgate_subscription::WantedSelectionState {
                current_quality: Some(hexgate_subscription::QualitySnapshot {
                    version: 1,
                    resolution: "2160p".into(),
                    source_tier: "web-dl".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert!(
            subscription_has_pending_upgrade_demand(&state, &sub, &wanted).await,
            "2160p WEB-DL must still report pending upgrade demand for 2160p BluRay/REMUX"
        );

        // 2. Locked unit stops upgrade demand
        save_wanted_selection_state(
            &state.store,
            wid,
            Some(&hexgate_subscription::WantedSelectionState {
                phase: "locked".into(),
                current_quality: Some(hexgate_subscription::QualitySnapshot {
                    version: 1,
                    resolution: "2160p".into(),
                    source_tier: "web-dl".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert!(
            !subscription_has_pending_upgrade_demand(&state, &sub, &wanted).await,
            "locked unit must not report pending upgrade demand"
        );

        // 3. 2160p REMUX reaches top tier and stops upgrade demand
        save_wanted_selection_state(
            &state.store,
            wid,
            Some(&hexgate_subscription::WantedSelectionState {
                current_quality: Some(hexgate_subscription::QualitySnapshot {
                    version: 1,
                    resolution: "2160p".into(),
                    source_tier: "remux".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert!(
            !subscription_has_pending_upgrade_demand(&state, &sub, &wanted).await,
            "2160p REMUX has reached top tier"
        );
    }

    #[test]
    fn d4_p0_1_candidate_input_to_persisted_row_propagates_requires_unlock_and_cost() {
        let now = Utc::now();
        let media = MediaItemRow {
            id: 1,
            kind: "movie".into(),
            tmdb_id: 100,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "Test Movie".into(),
            original_title: "Test Movie".into(),
            year: 2025,
            status: "Released".into(),
            release_date: "2025-01-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
        };

        let explicit = CandidateInput {
            fingerprint: "fp-unlock-explicit".into(),
            source_instance_id: "dian115-1".into(),
            source_kind: "cloud_share".into(),
            title: "Test.Movie.2025.2160p.WEB-DL.mkv".into(),
            download_url: String::new(),
            requires_unlock: true,
            unlock_cost: 15,
            ..Default::default()
        };
        let row_explicit =
            candidate_input_to_persisted_row("dian115-1", "cloud_share", &media, &explicit, now);
        assert!(row_explicit.requires_unlock);
        assert_eq!(row_explicit.unlock_cost, 15);

        let locked_ref = CandidateInput {
            fingerprint: "fp-unlock-ref".into(),
            source_instance_id: "dian115-1".into(),
            source_kind: "cloud_share".into(),
            external_id: "share:9988".into(),
            title: "Test.Movie.2025.1080p.WEB-DL.mkv".into(),
            download_url: "dian115:share:9988".into(),
            requires_unlock: false,
            unlock_cost: 20,
            ..Default::default()
        };
        let row_ref =
            candidate_input_to_persisted_row("dian115-1", "cloud_share", &media, &locked_ref, now);
        assert!(
            row_ref.requires_unlock,
            "locked dian115 reference must mark requires_unlock = true"
        );
        assert_eq!(row_ref.unlock_cost, 20);
    }

    #[tokio::test]
    async fn d5_p1_1_sync_hexpool_from_strm_reports_gates_on_enabled_like_go() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let rep = StrmRunReport {
            task_name: "Movies".into(),
            added_entries: vec![hexgate_strm::StrmGeneratedEntry {
                strm_path: "/strm/Movies/Dune.2021.strm".into(),
                remote_path: "/Movies/Dune.2021.mkv".into(),
                pick_code: "pc_dune_go".into(),
                file_id: "fid_dune_go".into(),
                file_name: "Dune.2021.mkv".into(),
                file_size: 120 * 1024 * 1024,
                sha1: "0123456789ABCDEF0123456789ABCDEF01234567".into(),
                driver_name: "115".into(),
                media_type: "movie".into(),
            }],
            ..Default::default()
        };

        // Disabled HexPool skips ingest
        {
            let mut cfg = state.config.write();
            cfg.hexpool.enabled = false;
            cfg.hexpool.auto_sync = true;
        }
        assert!(sync_hexpool_from_strm_reports(&state, std::slice::from_ref(&rep))
            .await
            .is_none());

        // Enabled HexPool ingests even if auto_sync is false (matching Go manager.go / strm_ingest.go)
        {
            let mut cfg = state.config.write();
            cfg.hexpool.enabled = true;
            cfg.hexpool.auto_sync = false;
        }
        let ingested = sync_hexpool_from_strm_reports(&state, &[rep])
            .await
            .expect("enabled HexPool must ingest STRM reports like Go");
        assert_eq!(ingested.upserted, 1);
    }

    #[test]
    fn d5_p2_1_payment_effective_query_interval_honors_xorpay_override() {
        let mut pay = hexgate_core::config::PaymentConfig::default();
        pay.xorpay.query_interval_seconds = 90;
        assert_eq!(pay.effective_query_interval_seconds(), 90);
    }

    #[tokio::test]
    async fn wave20_d2_p1_1_scheduled_single_task_strm_isolates_sibling_task_and_shared_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let out_movies = dir.path().join("strm_movies");
        let out_tv = dir.path().join("strm_tv");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mock_driver = Arc::new(
            InMemoryCloudDriver::new(vec![
                VfsFile {
                    id: "f_m1".into(),
                    parent_id: "d_movies".into(),
                    name: "Dune.2021.mkv".into(),
                    path: "/Movies/Dune.2021.mkv".into(),
                    size: 1000,
                    is_dir: false,
                    pick_code: "pc_dune".into(),
                    sha1: "SHA1DUNE".into(),
                    ..Default::default()
                },
                VfsFile {
                    id: "f_t1".into(),
                    parent_id: "d_tv".into(),
                    name: "Andor.S01E01.mkv".into(),
                    path: "/TV/Andor.S01E01.mkv".into(),
                    size: 1000,
                    is_dir: false,
                    pick_code: "pc_andor1".into(),
                    sha1: "SHA1ANDOR1".into(),
                    ..Default::default()
                },
            ])
            .with_dir("/Movies", "d_movies")
            .with_dir("/TV", "d_tv"),
        );
        state.drivers.register("115", mock_driver.clone());

        let task_movies = StrmTaskConfig {
            name: "MoviesTask".into(),
            path: "/Movies".into(),
            output_dir: out_movies.to_string_lossy().into_owned(),
            storage_name: "115".into(),
            storage_type: "115".into(),
            enabled: true,
            ..Default::default()
        };
        let task_tv = StrmTaskConfig {
            name: "TvTask".into(),
            path: "/TV".into(),
            output_dir: out_tv.to_string_lossy().into_owned(),
            storage_name: "115".into(),
            storage_type: "115".into(),
            enabled: true,
            ..Default::default()
        };
        let strm_cfg = StrmConfig {
            tasks: vec![task_movies.clone(), task_tv.clone()],
            ..Default::default()
        };
        let (_tx, rx) = watch::channel(false);

        // 1. Initial full scans build independent baselines for both sibling tasks.
        let (rep_m1, used_inc_m1) = execute_scheduled_strm_task(
            &state,
            0,
            &task_movies,
            &strm_cfg,
            "127.0.0.1",
            false,
            rx.clone(),
        )
        .await
        .unwrap();
        assert!(!used_inc_m1);
        assert_eq!(rep_m1.strm_written, 1);

        let (rep_t1, used_inc_t1) = execute_scheduled_strm_task(
            &state,
            1,
            &task_tv,
            &strm_cfg,
            "127.0.0.1",
            false,
            rx.clone(),
        )
        .await
        .unwrap();
        assert!(!used_inc_t1);
        assert_eq!(rep_t1.strm_written, 1);

        let account_key = {
            let cfg_snap = state.config.read();
            crate::state::resolve_strm_account_key(
                &state,
                &cfg_snap,
                &task_movies,
                mock_driver.as_ref(),
            )
        };
        let shared_before = state
            .store
            .get_life_event_state(&account_key)
            .await
            .unwrap()
            .map(|s| s.cursor);

        // 2. Push events for BOTH /Movies and /TV onto the shared 115 account.
        let now_ts = Utc::now().timestamp() + 10;
        {
            let mut evs = mock_driver.changes.lock().unwrap();
            evs.push(BehaviorEvent {
                id: 7001,
                event_type: 1,
                file_id: "f_m2".into(),
                parent_id: "d_movies".into(),
                file_name: "Arrival.2016.mkv".into(),
                pick_code: "pc_arrival".into(),
                sha1: "SHA1ARRIVAL".into(),
                update_time: now_ts,
            });
            evs.push(BehaviorEvent {
                id: 7002,
                event_type: 1,
                file_id: "f_t2".into(),
                parent_id: "d_tv".into(),
                file_name: "Andor.S01E02.mkv".into(),
                pick_code: "pc_andor2".into(),
                sha1: "SHA1ANDOR2".into(),
                update_time: now_ts + 1,
            });
        }

        // 3. Scheduled incremental run for ONLY task 0 (Movies) MUST NOT advance the shared
        //    account life-event cursor or consume sibling task 1's event!
        let (rep_m2, used_inc_m2) = execute_scheduled_strm_task(
            &state,
            0,
            &task_movies,
            &strm_cfg,
            "127.0.0.1",
            false,
            rx.clone(),
        )
        .await
        .unwrap();
        assert!(used_inc_m2);
        assert_eq!(rep_m2.strm_written, 1);
        assert!(out_movies.join("Arrival.2016.strm").exists());
        assert!(!out_tv.join("Andor.S01E02.strm").exists());

        let shared_after_movies = state
            .store
            .get_life_event_state(&account_key)
            .await
            .unwrap()
            .map(|s| s.cursor);
        assert_eq!(
            shared_after_movies, shared_before,
            "single-task scheduled incremental STRM must not advance shared account cursor"
        );

        // 4. Sibling task 1 (TV) still receives its event 7002 cleanly via incremental sync!
        let (rep_t2, used_inc_t2) = execute_scheduled_strm_task(
            &state,
            1,
            &task_tv,
            &strm_cfg,
            "127.0.0.1",
            false,
            rx,
        )
        .await
        .unwrap();
        assert!(used_inc_t2);
        assert_eq!(rep_t2.strm_written, 1);
        assert!(
            out_tv.join("Andor.S01E02.strm").exists(),
            "sibling STRM task must not lose events after task 0 ran single-task incremental sync"
        );
        assert_eq!(
            mock_driver.full_tree_scans.load(Ordering::SeqCst),
            2,
            "both incremental runs must perform 0 additional full scans"
        );
    }

    #[tokio::test]
    async fn wave20_d2_p1_2_pt_scheme_a_and_b_uploads_run_ephemeral_without_conflicting_slot_zero() {
        struct GateableUploadDriver {
            inner: InMemoryCloudDriver,
            gate_prefix: String,
            started: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl StorageDriver for GateableUploadDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.inner.get_dir_by_path(path).await
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.inner.list_dir(dir_id).await
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                root_path: &str,
                file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.inner.list_flat_tree(dir_id, root_path, file_type).await
            }
            async fn resolve_download(&self, pick_code: &str, ua: &str) -> Result<DownloadInfo> {
                self.inner.resolve_download(pick_code, ua).await
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.inner.mkdir(parent_id, name).await
            }
            async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
                self.inner.move_files(dst_dir_id, file_ids).await
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                self.inner.batch_rename(renames).await
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.inner.delete_files(file_ids).await
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                if remote_name.starts_with(&self.gate_prefix) {
                    self.started.notify_one();
                    self.release.notified().await;
                }
                self.inner
                    .upload_file(local_path, remote_dir_id, remote_name)
                    .await
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                self.inner.space_info().await
            }
            async fn list_changes(&self, since_ts: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
                self.inner.list_changes(since_ts, limit).await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let slot0_dir = dir.path().join("slot0_local");
        let pt_save_a = dir.path().join("pt_save_a");
        let pt_save_b = dir.path().join("pt_save_b");
        let stage_dir = dir.path().join("pt_stage_root");
        std::fs::create_dir_all(&slot0_dir).unwrap();
        std::fs::create_dir_all(&pt_save_a).unwrap();
        std::fs::create_dir_all(&pt_save_b).unwrap();

        let slot0_file = slot0_dir.join("slot0_hold.mkv");
        let pt_file_a = pt_save_a.join("SchemeA.Clip.2025.mkv");
        let pt_file_b = pt_save_b.join("Dune.2021.1080p.WEB-DL.mkv");
        std::fs::write(&slot0_file, b"slot0-payload").unwrap();
        std::fs::write(&pt_file_a, b"scheme-a-payload").unwrap();
        std::fs::write(&pt_file_b, b"scheme-b-payload").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let drv = Arc::new(GateableUploadDriver {
            inner: InMemoryCloudDriver::new(vec![])
                .with_account_name("115")
                .with_dir("/HexGate收件箱", "d_hg_inbox")
                .with_dir("/Uploads", "d_uploads")
                .with_dir("/Movies", "d_movies")
                .with_dir("/TV", "d_tv"),
            gate_prefix: "slot0_hold".into(),
            started: started.clone(),
            release: release.clone(),
        });
        state.drivers.register("115", drv.clone());

        // Configure organizer task for Scheme B direct upload (local save -> /Movies)
        {
            let mut cfg = state.config.write();
            cfg.organizer.share_transfer.auto_organize = true;
            cfg.organizer.share_transfer.save_path = "/HexGate收件箱".into();
            cfg.movie.0.clear();
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "Cloud Org".into(),
                task_type: "cloud".into(),
                source_path: "/HexGate收件箱".into(),
                movie_dest_path: "/Movies".into(),
                tv_dest_path: "/TV".into(),
                driver_name: "115".into(),
                enabled: true,
                ..Default::default()
            }];
        }

        // 1. Occupy configured upload slot #0 with an active upload task.
        let slot0_task = UploadTaskConfig {
            name: "UserSlotZero".into(),
            local_dir: slot0_dir.to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            account_name: "115".into(),
            enabled: true,
            generate_strm: false,
            ..Default::default()
        };
        let state_slot0 = state.clone();
        let drv_slot0 = drv.clone();
        let slot0_path = slot0_file.clone();
        let slot0_handle = tokio::spawn(async move {
            state_slot0
                .upload
                .run_task_for_paths_with_options(
                    drv_slot0,
                    &slot0_task,
                    &[slot0_path],
                    0,
                    UploadRunOptions::default().with_task_index(0),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .expect("slot #0 upload must enter driver");
        assert!(state.upload.is_task_running(0));

        // 2. While slot #0 is actively occupied, BOTH PT Scheme A and PT Scheme B uploads MUST
        //    succeed concurrently via `run_ephemeral_task_for_paths` and never pollute slot #0!
        let backend = ServerPtDeliveryBackend {
            state: state.clone(),
        };

        // Scheme A (no locked context -> falls through to pt_stage_*)
        let outcome_a = backend
            .stage_and_upload(&PtStageUploadRequest {
                attempt_id: 501,
                downloader_id: "qb".into(),
                storage_id: "115".into(),
                save_path: pt_save_a.to_string_lossy().into_owned(),
                stage_dir: stage_dir.to_string_lossy().into_owned(),
                cleanup_staging: true,
                files: vec![PtTorrentFile {
                    index: 0,
                    name: "SchemeA.Clip.2025.mkv".into(),
                    size: 16,
                    selected: true,
                    progress: 1.0,
                }],
                selected_file_indexes: vec![0],
                locked_context: LockedMediaContext::default(),
                overwrite_existing: false,
            })
            .await
            .expect("PT Scheme A ephemeral upload must succeed while slot #0 is busy");
        assert_eq!(outcome_a.staged_file_count, 1);

        // Scheme B (with locked movie context -> pt_direct_*)
        let outcome_b = backend
            .stage_and_upload(&PtStageUploadRequest {
                attempt_id: 502,
                downloader_id: "qb".into(),
                storage_id: "115".into(),
                save_path: pt_save_b.to_string_lossy().into_owned(),
                stage_dir: stage_dir.to_string_lossy().into_owned(),
                cleanup_staging: true,
                files: vec![PtTorrentFile {
                    index: 0,
                    name: "Dune.2021.1080p.WEB-DL.mkv".into(),
                    size: 16,
                    selected: true,
                    progress: 1.0,
                }],
                selected_file_indexes: vec![0],
                locked_context: LockedMediaContext::locked("movie", 438631, "Dune").with_year(2021),
                overwrite_existing: false,
            })
            .await
            .expect("PT Scheme B ephemeral upload must succeed while slot #0 is busy");
        assert_eq!(outcome_b.staged_file_count, 1);
        assert!(
            outcome_b.remote_path.starts_with("/Movies/"),
            "Scheme B must upload directly to /Movies, got {}",
            outcome_b.remote_path
        );

        // Slot #0 progress snapshot must still belong exclusively to `UserSlotZero`!
        let p0 = state
            .upload
            .task_progress_map()
            .get(&0)
            .cloned()
            .expect("slot #0 progress must still exist");
        assert_eq!(p0.task_name, "UserSlotZero");

        // Release slot #0 and ensure clean completion.
        release.notify_one();
        let sum0 = slot0_handle.await.unwrap().unwrap();
        assert_eq!(sum0.uploaded_oss + sum0.uploaded_rapid, 1);
    }

    #[tokio::test]
    async fn wave20_d2_p1_3_watched_upload_registers_matching_runtime_task_id_while_running() {
        struct BarrierUploadDriver {
            inner: InMemoryCloudDriver,
            started: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl StorageDriver for BarrierUploadDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.inner.get_dir_by_path(path).await
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.inner.list_dir(dir_id).await
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                root_path: &str,
                file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.inner.list_flat_tree(dir_id, root_path, file_type).await
            }
            async fn resolve_download(&self, pick_code: &str, ua: &str) -> Result<DownloadInfo> {
                self.inner.resolve_download(pick_code, ua).await
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.inner.mkdir(parent_id, name).await
            }
            async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
                self.inner.move_files(dst_dir_id, file_ids).await
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                self.inner.batch_rename(renames).await
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.inner.delete_files(file_ids).await
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                self.started.notify_one();
                self.release.notified().await;
                self.inner
                    .upload_file(local_path, remote_dir_id, remote_name)
                    .await
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                self.inner.space_info().await
            }
            async fn list_changes(&self, since_ts: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
                self.inner.list_changes(since_ts, limit).await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let watch_dir = dir.path().join("watched_idx2");
        std::fs::create_dir_all(&watch_dir).unwrap();
        let local_file = watch_dir.join("Watched.RuntimeId.2025.mkv");
        std::fs::write(&local_file, b"watched-payload").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let drv = Arc::new(BarrierUploadDriver {
            inner: InMemoryCloudDriver::new(vec![]).with_dir("/Uploads", "d_uploads"),
            started: started.clone(),
            release: release.clone(),
        });
        state.drivers.register("115", drv);

        {
            let mut cfg = state.config.write();
            cfg.upload.tasks = vec![
                UploadTaskConfig {
                    name: "UploadZero".into(),
                    enabled: true,
                    ..Default::default()
                },
                UploadTaskConfig {
                    name: "UploadOne".into(),
                    enabled: true,
                    ..Default::default()
                },
                UploadTaskConfig {
                    name: "WatchedTwo".into(),
                    local_dir: watch_dir.to_string_lossy().into_owned(),
                    remote_dir: "/Uploads".into(),
                    account_name: "115".into(),
                    enabled: true,
                    watch: true,
                    generate_strm: false,
                    ..Default::default()
                },
            ];
        }

        let batch = WatchTriggerBatch {
            task_index: 2,
            task_name: "WatchedTwo".into(),
            generate_strm: false,
            strm_task_index: -1,
            paths: vec![local_file],
        };
        let state_bg = state.clone();
        let upload_fut = tokio::spawn(async move {
            handle_watched_upload_batch(&state_bg, &batch, None).await
        });

        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .expect("watched upload must start uploading");

        // While running, runtime_tasks MUST expose `"upload:2"` matching ServerSchedulerBridge::list_jobs!
        assert!(
            state.runtime_tasks.is_running("upload:2"),
            "watched upload task #2 must register runtime task ID `upload:2` while running"
        );
        assert!(!state.runtime_tasks.is_running("upload:0"));

        let (_tx, rx) = watch::channel(false);
        let bridge = ServerSchedulerBridge {
            state: state.clone(),
            registry: SchedulerJobRegistry::new(),
            cancel_rx: rx,
            arrival_coalescer: ArrivalCoalescer::new(
                Duration::from_secs(60),
                Duration::from_secs(120),
                |_| {},
            ),
        };
        let jobs = bridge.list_jobs();
        let upload2 = jobs
            .iter()
            .find(|j| j["id"] == "upload:2")
            .expect("scheduler job list must include upload:2");
        assert_eq!(
            upload2["running"], true,
            "scheduler job view must observe running=true for active watched upload:2"
        );

        release.notify_one();
        assert!(upload_fut.await.unwrap());
        assert!(!state.runtime_tasks.is_running("upload:2"));
    }

    #[tokio::test]
    async fn wave20_d3_p1_3_part_followup_passes_full_candidate_set_and_fails_over_to_valid_115() {
        struct FailoverShareDriver {
            inner: InMemoryCloudDriver,
            received_shares: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl StorageDriver for FailoverShareDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.inner.get_dir_by_path(path).await
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.inner.list_dir(dir_id).await
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                root_path: &str,
                file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.inner.list_flat_tree(dir_id, root_path, file_type).await
            }
            async fn resolve_download(&self, pick_code: &str, ua: &str) -> Result<DownloadInfo> {
                self.inner.resolve_download(pick_code, ua).await
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.inner.mkdir(parent_id, name).await
            }
            async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
                self.inner.move_files(dst_dir_id, file_ids).await
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                self.inner.batch_rename(renames).await
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.inner.delete_files(file_ids).await
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                self.inner
                    .upload_file(local_path, remote_dir_id, remote_name)
                    .await
            }
            async fn receive_share(
                &self,
                share_code: &str,
                _receive_code: &str,
                target_dir_id: &str,
            ) -> Result<()> {
                self.received_shares
                    .lock()
                    .unwrap()
                    .push(share_code.to_owned());
                let mut files = self.inner.files.lock().unwrap();
                files.insert(
                    format!("f_share_{share_code}"),
                    VfsFile {
                        id: format!("f_share_{share_code}"),
                        parent_id: target_dir_id.to_owned(),
                        name: "Star.Variety.2025.S01E03.Part2.1080p.WEB-DL.mkv".into(),
                        is_dir: false,
                        ..Default::default()
                    },
                );
                Ok(())
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                self.inner.space_info().await
            }
            async fn list_changes(&self, since_ts: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
                self.inner.list_changes(since_ts, limit).await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.subscription.default_save_dir = "/Inbox".into();
        }
        let drv = Arc::new(FailoverShareDriver {
            inner: InMemoryCloudDriver::new(vec![]).with_dir("/Inbox", "d_inbox"),
            received_shares: Mutex::new(Vec::new()),
        });
        state.drivers.register("115", drv.clone());

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let media = MediaItemRow {
            id: 0,
            kind: "tv".into(),
            tmdb_id: 240222,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "Star Variety Failover".into(),
            original_title: "Star Variety Failover".into(),
            year: 2025,
            status: "Returning Series".into(),
            release_date: "2025-01-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
        };
        let media_id = state.store.upsert_media_item(&media).await.unwrap();
        state
            .store
            .upsert_media_seasons(
                media_id,
                &[MediaSeasonRow {
                    id: 0,
                    media_item_id: media_id,
                    season_number: 1,
                    name: "Season 1".into(),
                    air_date: "2025-01-01".into(),
                    episode_count: 10,
                    episodes_json: "[]".into(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso.clone(),
                }],
            )
            .await
            .unwrap();
        let sub_id = state
            .store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "auto".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: String::new(),
                last_activity_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 3,
                in_scope: true,
                air_date: "2025-01-15".into(),
                status: "fulfilled".into(),
                search_attempts: 1,
                current_file_path: "/TV/Star Variety Failover/S01E03.Part1.mkv".into(),
                current_storage_id: "115".into(),
                active_info_hash: String::new(),
                emby_synced: true,
                grabbed_at: Some(now_iso.clone()),
                fulfilled_at: Some(now_iso.clone()),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let wid = state.store.list_wanted_items(sub_id).await.unwrap()[0].id;
        save_wanted_selection_state(
            &state.store,
            wid,
            Some(&hexgate_subscription::WantedSelectionState {
                fulfilled_parts: vec![1],
                part_window_until: Some(now + ChronoDuration::days(3)),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        // Persist TWO candidates for the same missing Part2:
        // 1st: Quark link (unroutable to 115 target storage, listed first with newer timestamp)
        // 2nd: Valid 115 share link (routable & succeeds on failover)
        let cand_quark = CandidateInput {
            fingerprint: "fp-part2-quark-unroutable".into(),
            source_instance_id: "tg-demo".into(),
            source_kind: "cloud_share".into(),
            title: "Star.Variety.Failover.2025.S01E03.Part2.2160p.WEB-DL.mkv".into(),
            tmdb_id: 240222,
            download_url: "https://pan.quark.cn/s/unroutable999".into(),
            size_bytes: 4_000_000_000,
            ..Default::default()
        };
        let cand_115 = CandidateInput {
            fingerprint: "fp-part2-115-valid".into(),
            source_instance_id: "tg-demo".into(),
            source_kind: "cloud_share".into(),
            title: "Star.Variety.Failover.2025.S01E03.Part2.1080p.WEB-DL.mkv".into(),
            tmdb_id: 240222,
            download_url: "https://115cdn.com/s/sw_part2valid?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 2_000_000_000,
            ..Default::default()
        };
        let row1 = candidate_input_to_persisted_row(
            "tg-demo",
            "cloud_share",
            &media,
            &cand_quark,
            now + ChronoDuration::seconds(5),
        );
        let row2 = candidate_input_to_persisted_row(
            "tg-demo",
            "cloud_share",
            &media,
            &cand_115,
            now,
        );
        state
            .store
            .upsert_resource_candidates_batch(&[row1, row2])
            .await
            .unwrap();

        let watcher = PinnedShareWatcher::new(state.store.clone());
        let plans = watcher
            .scan_part_followup_for_subscription(
                sub_id,
                &[],
                &PartFollowupOptions::default(),
                now,
            )
            .await
            .unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(
            plans[0].candidates.len(),
            2,
            "PartFollowupPlan must preserve both candidates for the same missing part"
        );
        assert_eq!(plans[0].candidate_fingerprint, "fp-part2-quark-unroutable");

        // Dispatch passes the full candidate set (NOT truncated to cand_quark), so delivery
        // automatically fails over past the unroutable Quark candidate to the valid 115 share!
        let dispatched = dispatch_part_followup_plans_for_subscription(
            &state,
            sub_id,
            &media,
            &plans,
            &[],
            &QualityPreference::default(),
            now,
        )
        .await;
        assert_eq!(
            dispatched, 1,
            "part follow-up must automatically fail over from unroutable Quark to valid 115 link"
        );
        assert_eq!(
            *drv.received_shares.lock().unwrap(),
            vec!["sw_part2valid".to_owned()]
        );
    }

    #[tokio::test]
    async fn wave20_d4_p1_1_and_p1_3_plugin_scheduled_default_off_external_dedup_and_dian115_cache_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // 1. D4-P1-1: dian115 instance WITHOUT explicit `extra.auto_signin = true` MUST NOT be scheduled!
        let dian_default = PluginInstanceConfig {
            id: "dian-default-off".into(),
            name: "DianDefaultOff".into(),
            plugin_type: "dian115".into(),
            enabled: true,
            base_url: "http://127.0.0.1:1".into(),
            token: "tok-1".into(),
            ..Default::default()
        };
        let mut dian_enabled = PluginInstanceConfig {
            id: "dian-explicit-on".into(),
            name: "DianExplicitOn".into(),
            plugin_type: "dian115".into(),
            enabled: true,
            base_url: "http://127.0.0.1:1".into(),
            token: "tok-2".into(),
            ..Default::default()
        };
        dian_enabled.extra.insert(
            "auto_signin".into(),
            serde_yaml_ng::Value::Bool(true),
        );
        {
            let mut cfg = state.config.write();
            cfg.plugins.instances = vec![dian_default.clone(), dian_enabled.clone()];
        }

        let cfg_snap = state.config_snapshot();
        let specs = collect_plugin_scheduled_jobs(&cfg_snap);
        let daily = specs
            .iter()
            .find(|s| s.job_id == "plugin:dian115:daily_signin")
            .expect("dian115 daily_signin spec collected");
        let targets = collect_plugin_scheduled_instances(&cfg_snap, daily);
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0].id, "dian-explicit-on",
            "only instances with explicit auto_signin=true may be scheduled"
        );

        // Even if a custom spec sets `enabled_by_default = true`, non-empty `enable_extra_key`
        // MUST strictly default to `false` (aligning with Go `isPluginScheduledActionEnabled`).
        let custom_spec_with_key = PluginScheduledJobSpec {
            job_id: "plugin:dian115:custom_key".into(),
            plugin_id: "dian115".into(),
            display_name: "颠影".into(),
            spec_id: "custom_key".into(),
            action_id: "custom_act".into(),
            name: "Custom".into(),
            description: String::new(),
            cron: "0 9 * * *".into(),
            enable_extra_key: "custom_flag".into(),
            mode_extra_key: String::new(),
            catchup_after_hour: None,
            enabled_by_default: true,
        };
        assert!(
            collect_plugin_scheduled_instances(&cfg_snap, &custom_spec_with_key).is_empty(),
            "non-empty enable_extra_key must strictly default to false"
        );
        let custom_spec_no_key = PluginScheduledJobSpec {
            enable_extra_key: String::new(),
            ..custom_spec_with_key
        };
        assert_eq!(
            collect_plugin_scheduled_instances(&cfg_snap, &custom_spec_no_key).len(),
            2,
            "empty enable_extra_key defaults to true for enabled instances"
        );

        // 2. D4-P1-3: External UDS plugin `manifest["scheduled_actions"]` scanning + (plugin_id, action_id) dedup!
        let running_ext = vec![
            ExternalPluginSnapshot {
                id: "dian115".into(),
                category: "source".into(),
                binary_path: String::new(),
                socket_path: String::new(),
                boot_id: "b1".into(),
                source: "override".into(),
                removable: false,
                has_builtin_fallback: true,
                running: true,
                manifest: json!({
                    "display_name": "颠影外置",
                    "scheduled_actions": [
                        {
                            "id": "auto_signin",
                            "action_id": "checkin",
                            "title": "自动签到（重复）",
                            "default_cron": "5 8 * * *",
                            "enable_extra_key": "auto_signin"
                        },
                        {
                            "id": "ext_refresh",
                            "action_id": "refresh_quota",
                            "title": "刷新额度",
                            "cron": "0 12 * * *",
                            "enable_extra_key": "auto_refresh"
                        }
                    ]
                }),
            },
            ExternalPluginSnapshot {
                id: "ext_rss".into(),
                category: "source".into(),
                binary_path: String::new(),
                socket_path: String::new(),
                boot_id: "b2".into(),
                source: "external".into(),
                removable: true,
                has_builtin_fallback: false,
                running: true,
                manifest: json!({
                    "display_name": "外置订阅源",
                    "scheduled_actions": [
                        {
                            "id": "sync_feed",
                            "action_id": "sync_feed",
                            "title": "同步外置源",
                            "cron": "*/30 * * * *"
                        }
                    ]
                }),
            },
        ];
        let merged_specs = collect_plugin_scheduled_jobs_with_external(&cfg_snap, &running_ext);
        assert_eq!(
            merged_specs
                .iter()
                .filter(|s| s.plugin_id == "dian115" && s.action_id == "checkin")
                .count(),
            1,
            "duplicate (dian115, checkin) from external manifest must be deduplicated against built-in"
        );
        assert!(
            merged_specs
                .iter()
                .any(|s| s.job_id == "plugin:dian115:ext_refresh"),
            "distinct external action on same plugin_id must be collected"
        );
        assert!(
            merged_specs
                .iter()
                .any(|s| s.job_id == "plugin:ext_rss:sync_feed"),
            "external UDS plugin scheduled action must be collected"
        );

        // 3. D4-P1-3: Live scheduled execution of `dian115` reuses cached `state.dian115_sources`!
        assert!(state.dian115_sources.get("dian-explicit-on").is_none());
        let err1 = execute_plugin_scheduled_action_live(
            &state,
            "dian115",
            &dian_enabled,
            "unsupported_cache_probe",
            &json!({}),
        )
        .await
        .expect_err("unknown action returns Unsupported after caching Dian115Source");
        assert!(matches!(err1, HexError::Unsupported(_)));

        let cached_1 = state
            .dian115_sources
            .get("dian-explicit-on")
            .map(|e| e.value().1.clone())
            .expect("scheduled execution must populate & reuse state.dian115_sources cache");

        let _ = execute_plugin_scheduled_action_live(
            &state,
            "dian115",
            &dian_enabled,
            "unsupported_cache_probe",
            &json!({}),
        )
        .await;
        let cached_2 = state
            .dian115_sources
            .get("dian-explicit-on")
            .map(|e| e.value().1.clone())
            .expect("cached Dian115Source must persist across scheduled runs");
        assert!(
            Arc::ptr_eq(&cached_1, &cached_2),
            "subsequent scheduled execution must reuse the exact same Arc<Dian115Source> instance"
        );
    }

    #[tokio::test]
    async fn wave20_d6_p2_1_config_reload_loop_recovers_config_change_after_broadcast_lag() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        assert!(
            !state.services.monitor.is_running(),
            "monitor starts stopped when emby_monitor is disabled"
        );

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let uw = Arc::new(Mutex::new(None));
        let ew = Arc::new(Mutex::new(None));
        let loop_handle = tokio::spawn(run_config_reload_loop(
            state.clone(),
            cancel_rx,
            uw,
            ew,
        ));

        // Let the reload loop subscribe to `state.events`.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Mutate config so `emby_monitor_should_run(&cfg)` becomes `true`, then synchronously
        // flood >1024 non-config events (overflowing the 1024-slot broadcast channel so the config
        // event is evicted and `rx.recv()` yields `RecvError::Lagged`).
        {
            let mut cfg = state.config.write();
            cfg.emby.url = "http://127.0.0.1:8096".into();
            cfg.emby.api_key = "emby-secret".into();
            cfg.emby_monitor.enabled = true;
        }
        state.emit_topic_event("config", json!({ "changed": true }));
        for i in 0..1500usize {
            state.emit_topic_event("logs", json!({ "seq": i }));
        }

        // The reload loop MUST handle `RecvError::Lagged` by re-reading `config_snapshot()` and
        // applying `services.monitor.set_running(true)`!
        let mut applied = false;
        for _ in 0..40 {
            if state.services.monitor.is_running() {
                applied = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            applied,
            "run_config_reload_loop must recover and apply latest config after broadcast RecvError::Lagged"
        );

        let _ = cancel_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), loop_handle).await;
    }

    #[tokio::test]
    async fn wave21_b4_delayed_pending_deletions_empty_id_with_remote_path_switch_lookup_and_fail_safe() {
        let dir = tempfile::tempdir().unwrap();
        let strm_dir = dir.path().join("strm");
        tokio::fs::create_dir_all(&strm_dir).await.unwrap();

        let strm_exists = strm_dir.join("Exists.strm");
        let strm_missing = strm_dir.join("Missing.strm");
        let strm_nodrv = strm_dir.join("NoDriver.strm");
        let strm_local = strm_dir.join("LocalOnly.strm");
        for p in [&strm_exists, &strm_missing, &strm_nodrv, &strm_local] {
            tokio::fs::write(p, "http://127.0.0.1/play").await.unwrap();
        }

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.delayed_delete_enabled = true;
            cfg.emby.delete_remote_115_enabled = false;
            cfg.emby.auto_delete_batch_limit_files = 50;
            cfg.emby.auto_delete_batch_limit_gb = 100;
            cfg.strm.output_dir = strm_dir.to_string_lossy().into_owned();
        }

        let mock_driver = Arc::new(
            InMemoryCloudDriver::new(vec![VfsFile {
                id: "fid_resolved_exists".into(),
                parent_id: "d_movies".into(),
                name: "Exists.mkv".into(),
                path: "/Movies/Exists.mkv".into(),
                size: 2048,
                pick_code: "pc_exists".into(),
                ..Default::default()
            }])
            .with_dir("/Movies", "d_movies"),
        );
        state.drivers.register("115", mock_driver.clone());

        let past = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        let id_emby = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby_delete".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/Exists.mkv".into(),
                local_path: strm_exists.to_string_lossy().into_owned(),
                size_bytes: 2048,
                reason: "emby deleted item without cached fid".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let id_missing = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "filemanager".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/Missing.mkv".into(),
                local_path: strm_missing.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "missing on remote".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let id_nodrv = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "filemanager".into(),
                driver_name: "ghost-drive".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/NoDriver.mkv".into(),
                local_path: strm_nodrv.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "driver offline".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let id_local = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "filemanager".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: strm_local.to_string_lossy().into_owned(),
                size_bytes: 0,
                reason: "pure local cleanup".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // Phase 1: `delete_remote_115_enabled = false` must protect `id_emby` even though its
        // `remote_file_id` is empty (because `remote_path` is non-empty); `id_missing` and
        // `id_nodrv` must fail safely preserving `.strm`; only `id_local` is purged as local_only.
        let purged_1 = run_delayed_pending_deletions_once(&state).await.unwrap();
        assert_eq!(purged_1, 1);
        assert!(mock_driver.deleted_ids.lock().unwrap().is_empty());

        let row_emby_1 = state.store.get_pending_deletion(id_emby).await.unwrap().unwrap();
        assert_eq!(row_emby_1.status, "pending");
        assert!(strm_exists.exists(), "emby row protected by switch must keep .strm");

        let row_missing_1 = state.store.get_pending_deletion(id_missing).await.unwrap().unwrap();
        assert_eq!(row_missing_1.status, "failed");
        assert!(!row_missing_1.error_message.is_empty());
        assert!(strm_missing.exists(), "unresolved remote_path must preserve .strm");

        let row_nodrv_1 = state.store.get_pending_deletion(id_nodrv).await.unwrap().unwrap();
        assert_eq!(row_nodrv_1.status, "failed");
        assert!(strm_nodrv.exists(), "unavailable driver must preserve .strm");

        let row_local_1 = state.store.get_pending_deletion(id_local).await.unwrap().unwrap();
        assert_eq!(row_local_1.status, "purged");
        assert!(!strm_local.exists(), "true local_only row must remove local .strm");

        // Phase 2: Enabling `delete_remote_115_enabled` resolves `id_emby`'s real `file_id` via
        // `get_dir_by_path` + `search_file_in_dir`, deletes it remotely, removes `.strm`, and marks purged.
        state.config.write().emby.delete_remote_115_enabled = true;
        let purged_2 = run_delayed_pending_deletions_once(&state).await.unwrap();
        assert_eq!(purged_2, 1);
        assert_eq!(
            *mock_driver.deleted_ids.lock().unwrap(),
            vec!["fid_resolved_exists".to_owned()]
        );
        let row_emby_2 = state.store.get_pending_deletion(id_emby).await.unwrap().unwrap();
        assert_eq!(row_emby_2.status, "purged");
        assert!(!strm_exists.exists(), "purged remote row must clean local .strm");
    }

    #[tokio::test]
    async fn wave21_b4_enqueue_wash_deletion_driver_fallback_and_same_physical_file_guard() {
        struct AliasAwareWashDriver {
            entries: Vec<VfsFile>,
        }

        #[async_trait]
        impl StorageDriver for AliasAwareWashDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                if norm == "/Movies" {
                    return Ok(VfsFile {
                        id: "d_movies".into(),
                        name: "Movies".into(),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(format!("dir not found: {norm}")))
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(self
                    .entries
                    .iter()
                    .filter(|e| e.parent_id == dir_id)
                    .cloned()
                    .collect())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.entries.clone())
            }
            async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> Result<DownloadInfo> {
                Err(HexError::Unsupported("not needed".into()))
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> Result<String> {
                Err(HexError::Unsupported("not needed".into()))
            }
            async fn move_files(&self, _dst_dir_id: &str, _file_ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _renames: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _file_ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(
                &self,
                _local_path: &Path,
                _remote_dir_id: &str,
                _remote_name: &str,
            ) -> Result<UploadOutcome> {
                Err(HexError::Unsupported("not needed".into()))
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_changes(&self, _since_ts: usize, _limit: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(Vec::new())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let drv = Arc::new(AliasAwareWashDriver {
            entries: vec![
                VfsFile {
                    id: "fid_old_drv".into(),
                    parent_id: "d_movies".into(),
                    name: "Old1080p.mkv".into(),
                    path: "/Movies/Old1080p.mkv".into(),
                    size: 4096,
                    ..Default::default()
                },
                VfsFile {
                    id: "fid_new_drv".into(),
                    parent_id: "d_movies".into(),
                    name: "New2160p.mkv".into(),
                    path: "/Movies/New2160p.mkv".into(),
                    size: 8192,
                    ..Default::default()
                },
                VfsFile {
                    id: "fid_same_phys".into(),
                    parent_id: "d_movies".into(),
                    name: "AliasOld.mkv".into(),
                    path: "/Movies/AliasOld.mkv".into(),
                    size: 5555,
                    ..Default::default()
                },
                VfsFile {
                    id: "fid_same_phys".into(),
                    parent_id: "d_movies".into(),
                    name: "AliasNew.mkv".into(),
                    path: "/Movies/AliasNew.mkv".into(),
                    size: 5555,
                    ..Default::default()
                },
            ],
        });
        state.drivers.register("115", drv);

        let wash = ServerWashCleanupBackend {
            state: state.clone(),
        };

        // 1. Cache miss + empty old_remote_file_id -> resolves file_id & size_bytes via driver!
        let del_id = wash
            .enqueue_wash_deletion(&WashDeletionRequest {
                storage_id: "115".into(),
                old_remote_path: "/Movies/Old1080p.mkv".into(),
                old_remote_file_id: String::new(),
                new_remote_path: "/Movies/New2160p.mkv".into(),
                reason: "wash upgrade".into(),
            })
            .await
            .unwrap();
        let row = state.store.get_pending_deletion(del_id).await.unwrap().unwrap();
        assert_eq!(row.remote_file_id, "fid_old_drv");
        assert_eq!(row.size_bytes, 4096);

        // 2. Cache miss + unresolved path -> returns Err and writes NO pending deletion row.
        let err_missing = wash
            .enqueue_wash_deletion(&WashDeletionRequest {
                storage_id: "115".into(),
                old_remote_path: "/Movies/Ghost.mkv".into(),
                old_remote_file_id: String::new(),
                new_remote_path: "/Movies/New2160p.mkv".into(),
                reason: "ghost file".into(),
            })
            .await
            .expect_err("unresolved old_remote_path must fail instead of enqueueing empty file_id");
        assert!(err_missing.to_string().contains("定位待回收旧云端文件"));

        // 3. Same physical cloud object (`old_file_id == new_file_id`) -> protected, returns Err!
        let err_same = wash
            .enqueue_wash_deletion(&WashDeletionRequest {
                storage_id: "115".into(),
                old_remote_path: "/Movies/AliasOld.mkv".into(),
                old_remote_file_id: String::new(),
                new_remote_path: "/Movies/AliasNew.mkv".into(),
                reason: "same object alias".into(),
            })
            .await
            .expect_err("same physical file_id must be rejected to protect sole copy");
        assert!(err_same.to_string().contains("同一物理对象"));

        let (total_rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM pending_deletions")
            .fetch_one(state.store.pool())
            .await
            .unwrap();
        assert_eq!(
            total_rows, 1,
            "only the valid resolved distinct wash row may be enqueued"
        );
    }

    #[tokio::test]
    async fn wave21_b4_part_followup_filters_hexpool_when_disabled_and_enforces_source_whitelist() {
        struct RecordingShareDriver {
            inner: InMemoryCloudDriver,
            received_shares: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl StorageDriver for RecordingShareDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                self.inner.account_name()
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.inner.get_dir_by_path(path).await
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.inner.list_dir(dir_id).await
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                root_path: &str,
                file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.inner.list_flat_tree(dir_id, root_path, file_type).await
            }
            async fn resolve_download(&self, pick_code: &str, ua: &str) -> Result<DownloadInfo> {
                self.inner.resolve_download(pick_code, ua).await
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.inner.mkdir(parent_id, name).await
            }
            async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
                self.inner.move_files(dst_dir_id, file_ids).await
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                self.inner.batch_rename(renames).await
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.inner.delete_files(file_ids).await
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                self.inner
                    .upload_file(local_path, remote_dir_id, remote_name)
                    .await
            }
            async fn receive_share(
                &self,
                share_code: &str,
                _receive_code: &str,
                target_dir_id: &str,
            ) -> Result<()> {
                self.received_shares
                    .lock()
                    .unwrap()
                    .push(share_code.to_owned());
                let mut files = self.inner.files.lock().unwrap();
                files.insert(
                    format!("f_share_{share_code}"),
                    VfsFile {
                        id: format!("f_share_{share_code}"),
                        parent_id: target_dir_id.to_owned(),
                        name: "Variety.Guard.2025.S01E03.Part2.1080p.mkv".into(),
                        is_dir: false,
                        ..Default::default()
                    },
                );
                Ok(())
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                self.inner.space_info().await
            }
            async fn list_changes(&self, since_ts: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
                self.inner.list_changes(since_ts, limit).await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.subscription.default_save_dir = "/Inbox".into();
            cfg.hexpool.enabled = false;
        }
        let drv = Arc::new(RecordingShareDriver {
            inner: InMemoryCloudDriver::new(vec![]).with_dir("/Inbox", "d_inbox"),
            received_shares: Mutex::new(Vec::new()),
        });
        state.drivers.register("115", drv.clone());

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let media = MediaItemRow {
            id: 0,
            kind: "tv".into(),
            tmdb_id: 240333,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: "Variety Guard".into(),
            original_title: "Variety Guard".into(),
            year: 2025,
            status: "Returning Series".into(),
            release_date: "2025-01-01".into(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
        };
        let media_id = state.store.upsert_media_item(&media).await.unwrap();
        let sub_id = state
            .store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "auto".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: false,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: None,
                strm_task_indexes_json: "[]".into(),
                upgrade_enabled: false,
                source_ids_json: r#"["dian115-main"]"#.into(),
                downloader_id: String::new(),
                last_activity_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 3,
                in_scope: true,
                air_date: "2025-01-15".into(),
                status: "fulfilled".into(),
                search_attempts: 1,
                current_file_path: "/TV/Variety Guard/S01E03.Part1.mkv".into(),
                current_storage_id: "115".into(),
                active_info_hash: String::new(),
                emby_synced: true,
                grabbed_at: Some(now_iso.clone()),
                fulfilled_at: Some(now_iso.clone()),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .await
            .unwrap();
        let wid = state.store.list_wanted_items(sub_id).await.unwrap()[0].id;
        save_wanted_selection_state(
            &state.store,
            wid,
            Some(&hexgate_subscription::WantedSelectionState {
                fulfilled_parts: vec![1],
                part_window_until: Some(now + ChronoDuration::days(3)),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        let cand_hexpool = CandidateInput {
            fingerprint: "fp-b4-hexpool".into(),
            source_instance_id: "legacy-feed".into(),
            source_kind: "cloud_share".into(),
            provider: "hexpool".into(),
            title: "Variety.Guard.2025.S01E03.Part2.2160p.mkv".into(),
            tmdb_id: 240333,
            download_url: "https://115cdn.com/s/sw_hexpool_blocked?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 4_000_000_000,
            ..Default::default()
        };
        let cand_hexpool_rapid = CandidateInput {
            fingerprint: "fp-b4-hexpool-rapid".into(),
            source_instance_id: "hexpool".into(),
            source_kind: "hexpool_rapid".into(),
            provider: "hexpool_rapid".into(),
            title: "Variety.Guard.2025.S01E03.Part2.2160p.mkv".into(),
            tmdb_id: 240333,
            download_url: "https://115cdn.com/s/sw_hprapid_blocked?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 4_000_000_000,
            ..Default::default()
        };
        let cand_unbound = CandidateInput {
            fingerprint: "fp-b4-unbound".into(),
            source_instance_id: "tg-unbound".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Variety.Guard.2025.S01E03.Part2.2160p.mkv".into(),
            tmdb_id: 240333,
            download_url: "https://115cdn.com/s/sw_unbound_blocked?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 3_000_000_000,
            ..Default::default()
        };
        let cand_bound = CandidateInput {
            fingerprint: "fp-b4-bound".into(),
            source_instance_id: "dian115-main".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "Variety.Guard.2025.S01E03.Part2.1080p.mkv".into(),
            tmdb_id: 240333,
            download_url: "https://115cdn.com/s/sw_bound_allowed?password=abcd".into(),
            receive_code: "abcd".into(),
            size_bytes: 2_000_000_000,
            ..Default::default()
        };

        // 1. HexPool-only plan with `cfg.hexpool.enabled = false` must be completely dropped!
        let hexpool_only_plan = PartFollowupPlan {
            wanted_id: wid,
            season_number: 1,
            episode_number: 3,
            missing_part_num: 2,
            fulfilled_parts: vec![1],
            candidate_fingerprint: cand_hexpool.fingerprint.clone(),
            candidate_title: cand_hexpool.title.clone(),
            candidate_fingerprints: vec![
                cand_hexpool.fingerprint.clone(),
                cand_hexpool_rapid.fingerprint.clone(),
            ],
            candidates: vec![cand_hexpool.clone(), cand_hexpool_rapid.clone()],
        };
        let cfg_snap = state.config_snapshot();
        let (_, name_by_id) = plugin_instance_name_map(&cfg_snap);
        let sub_row = state.store.get_subscription(sub_id).await.unwrap().unwrap();
        let filtered_hp = filter_part_followup_plans_for_subscription(
            &cfg_snap,
            &sub_row,
            &name_by_id,
            vec![hexpool_only_plan.clone()],
        );
        assert!(
            filtered_hp.is_empty(),
            "disabled hexpool must strip hexpool/hexpool_rapid part-followup plans"
        );
        let dispatched_hp = dispatch_part_followup_plans_for_subscription(
            &state,
            sub_id,
            &media,
            &[hexpool_only_plan],
            &[],
            &QualityPreference::default(),
            now,
        )
        .await;
        assert_eq!(dispatched_hp, 0);
        assert!(drv.received_shares.lock().unwrap().is_empty());

        // 2. Mixed plan (hexpool + unbound tg + bound dian115-main): ONLY bound source dispatches!
        let mixed_plan = PartFollowupPlan {
            wanted_id: wid,
            season_number: 1,
            episode_number: 3,
            missing_part_num: 2,
            fulfilled_parts: vec![1],
            candidate_fingerprint: cand_hexpool.fingerprint.clone(),
            candidate_title: cand_hexpool.title.clone(),
            candidate_fingerprints: vec![
                cand_hexpool.fingerprint.clone(),
                cand_unbound.fingerprint.clone(),
                cand_bound.fingerprint.clone(),
            ],
            candidates: vec![cand_hexpool, cand_unbound, cand_bound],
        };
        let dispatched_mixed = dispatch_part_followup_plans_for_subscription(
            &state,
            sub_id,
            &media,
            &[mixed_plan],
            &[],
            &QualityPreference::default(),
            now,
        )
        .await;
        assert_eq!(dispatched_mixed, 1);
        assert_eq!(
            *drv.received_shares.lock().unwrap(),
            vec!["sw_bound_allowed".to_owned()],
            "part follow-up dispatch must strictly filter out disabled HexPool and unbound sources"
        );
    }

    #[test]
    fn wave21_b4_collect_same_uid_115_aliases_aggregates_multi_terminal_names_and_logical_refs() {
        let mut cfg = HexgateConfig::default();
        cfg.cookies.main_cookies = vec![
            hexgate_core::CookieAccount {
                name: "主账号 115 Web".into(),
                enabled: true,
                cookie: "UID=12345_A1_1700000001; CID=aaa; SEID=bbb".into(),
                ..Default::default()
            },
            hexgate_core::CookieAccount {
                name: "主账号 115 App".into(),
                enabled: true,
                cookie: "UID=12345_R1_1700000002; CID=ccc; SEID=ddd".into(),
                ..Default::default()
            },
            hexgate_core::CookieAccount {
                name: "家庭主盘 (PC)".into(),
                enabled: true,
                cookie: "UID=12345_P1_1700000003; CID=eee; SEID=fff".into(),
                ..Default::default()
            },
            hexgate_core::CookieAccount {
                name: "禁用终端 115 iOS".into(),
                enabled: false,
                cookie: "UID=12345_I1_1700000004; CID=ggg; SEID=hhh".into(),
                ..Default::default()
            },
            hexgate_core::CookieAccount {
                name: "空Cookie终端".into(),
                enabled: true,
                cookie: "   ".into(),
                ..Default::default()
            },
            hexgate_core::CookieAccount {
                name: "副账号 115 Web".into(),
                enabled: true,
                cookie: "UID=99999_A1_1700000005; CID=xxx; SEID=yyy".into(),
                ..Default::default()
            },
        ];

        let aliases = collect_same_uid_115_aliases(&cfg, "uid:12345");
        assert_eq!(
            aliases,
            vec![
                "主账号 115 Web".to_owned(),
                "主账号".to_owned(),
                "主账号 115 App".to_owned(),
                "家庭主盘 (PC)".to_owned(),
                "家庭主盘".to_owned(),
            ],
            "must collect all enabled same-UID terminal slot names + deduplicated logical names"
        );
        assert!(collect_same_uid_115_aliases(&cfg, "").is_empty());
        assert_eq!(
            collect_same_uid_115_aliases(&cfg, "uid:99999"),
            vec!["副账号 115 Web".to_owned(), "副账号".to_owned()]
        );
    }

    #[tokio::test]
    async fn wave21_b4_economy_loop_recovers_stale_pending_redeem_orders_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let eco = &state.services.economy;
        eco.save_economy_settings(&hexgate_services::EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.save_shop_item(&hexgate_services::PointsShopItemRow {
            id: "shop_b4_pending".into(),
            name: "7天续费".into(),
            description: String::new(),
            item_type: "renew_days".into(),
            cost_granules: 120,
            duration_days: 7,
            ip_delta: 0,
            group_id: String::new(),
            valid_days: 0,
            stock: 10,
            sold: 3,
            per_user_limit: 5,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 1,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();
        eco.ensure_user_account("u-b4-stale", "stale_user")
            .await
            .unwrap();
        eco.ensure_user_account("u-b4-fresh", "fresh_user")
            .await
            .unwrap();

        let now = Utc::now();
        let stale_ts = (now
            - ChronoDuration::seconds(
                hexgate_services::economy::DEFAULT_STALE_PENDING_REDEEM_SECS + 120,
            ))
        .to_rfc3339();
        let fresh_ts = (now - ChronoDuration::seconds(30)).to_rfc3339();

        for (oid, uid, uname, ts) in [
            ("rdm_b4_stale", "u-b4-stale", "stale_user", &stale_ts),
            ("rdm_b4_fresh", "u-b4-fresh", "fresh_user", &fresh_ts),
        ] {
            sqlx::query(
                r#"INSERT INTO points_redeem_orders
                   (id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules,
                    status, result_summary, result_json, expires_at, revert_payload_json, created_at, updated_at)
                   VALUES (?, ?, ?, 'shop_b4_pending', '7天续费', 'renew_days', 120, 'pending', '', '{}', NULL, '', ?, ?)"#,
            )
            .bind(oid)
            .bind(uid)
            .bind(uname)
            .bind(ts)
            .bind(ts)
            .execute(state.store.pool())
            .await
            .unwrap();
        }

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let loop_handle = tokio::spawn(run_economy_and_payment_loop(state.clone(), cancel_rx));

        let mut recovered_stale = false;
        for _ in 0..40 {
            let (st,): (String,) =
                sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_b4_stale'")
                    .fetch_one(state.store.pool())
                    .await
                    .unwrap();
            if st == "failed" {
                recovered_stale = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            recovered_stale,
            "run_economy_and_payment_loop must recover stale pending redeem orders on startup even when grace_enabled=false"
        );
        assert_eq!(eco.get_user_balance("u-b4-stale").await.unwrap(), 120);
        let (sold_after,): (i64,) =
            sqlx::query_as("SELECT sold FROM points_shop_items WHERE id = 'shop_b4_pending'")
                .fetch_one(state.store.pool())
                .await
                .unwrap();
        assert_eq!(sold_after, 2);

        let (st_fresh,): (String,) =
            sqlx::query_as("SELECT status FROM points_redeem_orders WHERE id = 'rdm_b4_fresh'")
                .fetch_one(state.store.pool())
                .await
                .unwrap();
        assert_eq!(
            st_fresh, "pending",
            "fresh pending order within timeout must remain pending"
        );

        let _ = cancel_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), loop_handle)
            .await
            .expect("economy loop must exit cleanly on cancel");
    }

    #[tokio::test]
    async fn wave22_b4_delayed_pending_deletions_pickcode_prefix_resolve_and_cleanup() {
        struct GuardedPickcodeDeleteDriver {
            deleted_ids: Arc<std::sync::Mutex<Vec<String>>>,
            dir_lookups: Arc<std::sync::Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl StorageDriver for GuardedPickcodeDeleteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(Vec::new())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(Vec::new())
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.dir_lookups.lock().unwrap().push(path.to_owned());
                Err(HexError::NotFound(format!(
                    "unexpected get_dir_by_path({path}) for pickcode:<pc> ref"
                )))
            }
            async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> Result<DownloadInfo> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> Result<String> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn move_files(&self, _dst_dir_id: &str, _file_ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _renames: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, ids: &[String]) -> Result<()> {
                self.deleted_ids
                    .lock()
                    .unwrap()
                    .extend(ids.iter().cloned());
                Ok(())
            }
            async fn upload_file(
                &self,
                _local_path: &Path,
                _remote_dir_id: &str,
                _remote_name: &str,
            ) -> Result<UploadOutcome> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn list_changes(
                &self,
                _offset: usize,
                _limit: usize,
            ) -> Result<Vec<BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let strm_dir = dir.path().join("strm");
        tokio::fs::create_dir_all(strm_dir.join("Movies"))
            .await
            .unwrap();
        let strm_cache_hit = strm_dir.join("Movies").join("CacheHit.strm");
        tokio::fs::write(&strm_cache_hit, "http://127.0.0.1/play")
            .await
            .unwrap();
        let strm_explicit = strm_dir.join("ExplicitFilesHit.strm");
        tokio::fs::write(&strm_explicit, "http://127.0.0.1/play")
            .await
            .unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.delayed_delete_enabled = true;
            cfg.emby.delete_remote_115_enabled = true;
            cfg.emby.auto_delete_batch_limit_files = 50;
            cfg.emby.auto_delete_batch_limit_gb = 100;
            cfg.strm.output_dir = strm_dir.to_string_lossy().into_owned();
            cfg.strm.tasks.push(StrmTaskConfig {
                name: "Movies".into(),
                path: "/Movies".into(),
                output_dir: strm_dir.to_string_lossy().into_owned(),
                storage_name: "115".into(),
                storage_type: "115".into(),
                enabled: true,
                ..Default::default()
            });
        }

        let deleted_ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let dir_lookups = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        state.drivers.register(
            "115",
            Arc::new(GuardedPickcodeDeleteDriver {
                deleted_ids: deleted_ids.clone(),
                dir_lookups: dir_lookups.clone(),
            }),
        );

        // Case A: `remote_path = "pickcode:pc_cache_hit"` resolved from `remote_file_cache`,
        // backfilling real path `/Movies/CacheHit.mkv` for both cache & `.strm` cleanup.
        state
            .store
            .upsert_remote_files_batch(&[RemoteFileCacheRow {
                id: 0,
                driver_name: "115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/CacheHit.mkv".into(),
                file_id: "fid_from_cache".into(),
                parent_id: "cid_movies".into(),
                name: "CacheHit.mkv".into(),
                is_dir: false,
                size: 4096,
                modified_at: 0,
                pick_code: "pc_cache_hit".into(),
                sha1: String::new(),
                updated_at: String::new(),
            }])
            .await
            .unwrap();
        state
            .store
            .upsert_path_pickcodes_batch(
                &[("/Movies/CacheHit.mkv".to_owned(), "pc_cache_hit".to_owned())],
                0,
            )
            .await
            .unwrap();

        // Case B: `remote_path = "PICKCODE:pc_files_hit"` (case-insensitive) resolved from `files`
        // table with empty path, so cleanup must directly evict `pc_files_hit` and skip `/pickcode:...`.
        sqlx::query(
            "INSERT INTO files (fid, cid, name, path, size, pick_code, sha1, is_dir, type, mod_time, create_time, thumb_url) \
             VALUES ('fid_from_files', 'cid_root', 'FilesHit.mkv', '', 2048, 'pc_files_hit', '', 0, 1, 0, 0, '')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        state
            .store
            .upsert_path_pickcodes_batch(
                &[("/Other/FilesHit.mkv".to_owned(), "pc_files_hit".to_owned())],
                0,
            )
            .await
            .unwrap();

        // Case C: pre-populated `remote_file_id` + synthetic `remote_path = "pickcode:pc_inline"`
        // must still clean `pc_inline` from `path_pickcode` without root lookup.
        state
            .store
            .upsert_path_pickcodes_batch(
                &[("/Inline/Demo.mkv".to_owned(), "pc_inline".to_owned())],
                0,
            )
            .await
            .unwrap();

        let past = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        let id_a = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby_delete".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:pc_cache_hit".into(),
                local_path: String::new(),
                size_bytes: 4096,
                reason: "emby delete pickcode cache hit".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let id_b = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby_delete".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "PICKCODE:pc_files_hit".into(),
                local_path: strm_explicit.to_string_lossy().into_owned(),
                size_bytes: 2048,
                reason: "emby delete pickcode files hit".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let id_c = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "filemanager".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_inline".into(),
                remote_path: "pickcode:pc_inline".into(),
                local_path: String::new(),
                size_bytes: 1024,
                reason: "inline pickcode ref".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let purged = run_delayed_pending_deletions_once(&state).await.unwrap();
        assert_eq!(purged, 3);
        assert!(
            dir_lookups.lock().unwrap().is_empty(),
            "pickcode:<pc> must never fall back to normalize_cloud_path / get_dir_by_path('/')"
        );

        let mut deleted = deleted_ids.lock().unwrap().clone();
        deleted.sort();
        assert_eq!(
            deleted,
            vec![
                "fid_from_cache".to_owned(),
                "fid_from_files".to_owned(),
                "fid_inline".to_owned(),
            ]
        );

        for id in [id_a, id_b, id_c] {
            let row = state.store.get_pending_deletion(id).await.unwrap().unwrap();
            assert_eq!(row.status, "purged", "row #{id} must be purged");
        }
        assert!(
            !strm_cache_hit.exists(),
            "backfilled real remote_path must clean associated .strm file"
        );
        assert!(
            !strm_explicit.exists(),
            "explicit local_path .strm must still be removed"
        );
        assert!(
            state
                .store
                .get_pickcode_by_path("/Movies/CacheHit.mkv", 0)
                .await
                .unwrap()
                .is_none(),
            "pc_cache_hit must be evicted from path_pickcode"
        );
        assert!(
            state
                .store
                .get_pickcode_by_path("/Other/FilesHit.mkv", 0)
                .await
                .unwrap()
                .is_none(),
            "pc_files_hit must be evicted from path_pickcode"
        );
        assert!(
            state
                .store
                .get_pickcode_by_path("/Inline/Demo.mkv", 0)
                .await
                .unwrap()
                .is_none(),
            "pc_inline must be evicted from path_pickcode"
        );
        assert!(
            state
                .store
                .get_remote_file_by_pick_code("pc_cache_hit")
                .await
                .unwrap()
                .is_none(),
            "pc_cache_hit must be evicted from remote_file_cache"
        );
    }

    #[tokio::test]
    async fn wave22_b4_run_targeted_strm_for_paths_updates_scoped_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let strm_dir = dir.path().join("strm_movies");
        tokio::fs::create_dir_all(&strm_dir).await.unwrap();
        let strm_dir_str = strm_dir.to_string_lossy().into_owned();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let task = StrmTaskConfig {
            name: "Movies".into(),
            path: "/Movies".into(),
            output_dir: strm_dir_str.clone(),
            storage_name: "主账号".into(),
            storage_type: "115".into(),
            strm_format: "pickcode".into(),
            enabled: true,
            ..Default::default()
        };
        {
            let mut cfg = state.config.write();
            cfg.system.host = "http://127.0.0.1:8080".into();
            cfg.strm.output_dir = strm_dir_str.clone();
            cfg.cookies.main_cookies.push(hexgate_core::CookieAccount {
                name: "主账号".into(),
                cookie: "UID=778899_A1_1; CID=abc; SEID=def".into(),
                enabled: true,
                ..Default::default()
            });
            cfg.cookies.main_cookies.push(hexgate_core::CookieAccount {
                name: "副账号".into(),
                cookie: "UID=990011_A1_1; CID=xyz; SEID=uvw".into(),
                enabled: true,
                ..Default::default()
            });
            cfg.strm.tasks.push(task.clone());
        }

        let mock_driver = Arc::new(
            InMemoryCloudDriver::new(vec![VfsFile {
                id: "fid_new_movie".into(),
                parent_id: "cid_movies".into(),
                name: "Dune.2024.2160p.mkv".into(),
                path: "/Movies/Dune.2024.2160p.mkv".into(),
                size: 10_000_000,
                pick_code: "pc_dune_new".into(),
                sha1: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
                ..Default::default()
            }])
            .with_dir("/Movies", "cid_movies"),
        );
        state.drivers.register("主账号", mock_driver.clone());
        state.drivers.register("115", mock_driver.clone());

        // Verify `strm_task_matches_driver` delegates to unified multi-account matcher in `state.rs`.
        assert!(strm_task_matches_driver(&state, &task, "主账号"));
        assert!(strm_task_matches_driver(&state, &task, "cookie:uid:778899"));
        assert!(!strm_task_matches_driver(&state, &task, "副账号"));
        assert!(!strm_task_matches_driver(&state, &task, "cookie:uid:990011"));

        // Seed an active incremental baseline under the exact scoped key used by scheduled STRM.
        let acct_key = {
            let cfg_snap = state.config.read();
            crate::state::resolve_strm_account_key(&state, &cfg_snap, &task, mock_driver.as_ref())
        };
        assert_eq!(acct_key, "uid:778899");
        let scoped_key =
            scoped_baseline_task_key_for_task(&acct_key, &task.name, &task.path, &strm_dir_str);

        let mut seed_map = HashMap::new();
        seed_map.insert(
            "fid_old_movie".to_owned(),
            hexgate_strm::BaselineFileEntry {
                path: "/Movies/Old.2020.mkv".into(),
                pick_code: "pc_old".into(),
                name: "Old.2020.mkv".into(),
                size: 5_000_000,
                sha1: String::new(),
                is_media: true,
            },
        );
        let seed_snap = hexgate_strm::BaselineSnapshot {
            task_key: scoped_key.clone(),
            root_path: "/Movies".into(),
            root_dir_id: "cid_movies".into(),
            file_map: seed_map,
            files: vec![hexgate_strm::ObservedFile {
                file_id: "fid_old_movie".into(),
                path: "/Movies/Old.2020.mkv".into(),
                name: "Old.2020.mkv".into(),
                size: 5_000_000,
                sha1: String::new(),
                pick_code: "pc_old".into(),
            }],
            captured_at: Utc::now().timestamp(),
            ..Default::default()
        };
        hexgate_strm::save_baseline_snapshot(
            &state.store,
            &acct_key,
            &strm_dir_str,
            0,
            "cid_movies",
            &seed_snap,
        )
        .await
        .unwrap();

        let (reports, local_strms) = run_targeted_strm_for_paths(
            &state,
            &[-1],
            "cookie:uid:778899",
            &["/Movies/Dune.2024.2160p.mkv".to_owned()],
        )
        .await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].strm_written, 1);
        assert_eq!(local_strms.len(), 1);

        // Active scoped incremental baseline MUST now contain BOTH the prior entry AND the new targeted file!
        let loaded = hexgate_strm::load_baseline_snapshot_with_meta(&state.store, &scoped_key)
            .await
            .unwrap()
            .expect("active scoped baseline must exist");
        assert!(
            loaded.snapshot.file_map.contains_key("fid_old_movie"),
            "existing baseline entry must be preserved"
        );
        assert!(
            loaded.snapshot.file_map.contains_key("fid_new_movie"),
            "targeted STRM entry must be merged into active scoped baseline"
        );
        assert_eq!(
            loaded.snapshot.file_map["fid_new_movie"].path,
            "/Movies/Dune.2024.2160p.mkv"
        );
        assert_eq!(
            loaded.snapshot.file_map["fid_new_movie"].pick_code,
            "pc_dune_new"
        );
    }

    #[tokio::test]
    async fn wave23_b5_delayed_deletions_guardrail_blocks_unsafe_local_paths_and_marks_local_only_failed()
    {
        let dir = tempfile::tempdir().unwrap();
        let allowed_dir = dir.path().join("strm");
        let outside_dir = dir.path().join("outside");
        let subdir = allowed_dir.join("subdir");
        tokio::fs::create_dir_all(&subdir).await.unwrap();
        tokio::fs::create_dir_all(&outside_dir).await.unwrap();

        let outside_file = outside_dir.join("secret.strm");
        let valid_file = allowed_dir.join("ValidLocal.strm");
        tokio::fs::write(&outside_file, "do-not-delete")
            .await
            .unwrap();
        tokio::fs::write(&valid_file, "http://127.0.0.1/play")
            .await
            .unwrap();

        let traversal_path = allowed_dir.join("..").join("outside").join("secret.strm");
        #[cfg(unix)]
        let symlink_file = {
            let link = allowed_dir.join("escape_link.strm");
            std::os::unix::fs::symlink(&outside_file, &link).unwrap();
            link
        };

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.delayed_delete_enabled = true;
            cfg.emby.auto_delete_batch_limit_files = 50;
            cfg.emby.auto_delete_batch_limit_gb = 100;
            cfg.strm.output_dir = allowed_dir.to_string_lossy().into_owned();
        }

        let past = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        let mk_local_row = |local_path: String, reason: &str| PendingDeletionRow {
            id: 0,
            source: "filemanager".into(),
            driver_name: "115".into(),
            remote_file_id: String::new(),
            remote_path: String::new(),
            local_path,
            size_bytes: 0,
            reason: reason.into(),
            status: "pending".into(),
            purge_after: past.clone(),
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let id_outside = state
            .store
            .enqueue_pending_deletion(&mk_local_row(
                outside_file.to_string_lossy().into_owned(),
                "outside root",
            ))
            .await
            .unwrap();
        let id_traversal = state
            .store
            .enqueue_pending_deletion(&mk_local_row(
                traversal_path.to_string_lossy().into_owned(),
                "parent traversal",
            ))
            .await
            .unwrap();
        let id_dir = state
            .store
            .enqueue_pending_deletion(&mk_local_row(
                subdir.to_string_lossy().into_owned(),
                "non-regular directory",
            ))
            .await
            .unwrap();
        #[cfg(unix)]
        let id_symlink = state
            .store
            .enqueue_pending_deletion(&mk_local_row(
                symlink_file.to_string_lossy().into_owned(),
                "symlink escape",
            ))
            .await
            .unwrap();
        let id_valid = state
            .store
            .enqueue_pending_deletion(&mk_local_row(
                valid_file.to_string_lossy().into_owned(),
                "valid allowed local strm",
            ))
            .await
            .unwrap();

        let purged = run_delayed_pending_deletions_once(&state).await.unwrap();
        assert_eq!(purged, 1, "only the single validated file may be purged");

        let row_valid = state
            .store
            .get_pending_deletion(id_valid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_valid.status, "purged");
        assert!(!valid_file.exists(), "valid file inside allowed root must be removed");

        for (label, id) in [
            ("outside", id_outside),
            ("traversal", id_traversal),
            ("dir", id_dir),
        ] {
            let row = state.store.get_pending_deletion(id).await.unwrap().unwrap();
            assert_eq!(
                row.status, "failed",
                "{label} local_only deletion must be marked failed, never purged"
            );
            assert!(
                !row.error_message.trim().is_empty(),
                "{label} failure must record guardrail error message"
            );
        }
        assert!(outside_file.exists(), "outside file must remain untouched");
        assert!(subdir.exists(), "directory must remain untouched");

        #[cfg(unix)]
        {
            let row_sym = state
                .store
                .get_pending_deletion(id_symlink)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                row_sym.status, "failed",
                "symlink local_only deletion must be marked failed, never purged"
            );
            assert!(!row_sym.error_message.trim().is_empty());
            assert!(
                std::fs::symlink_metadata(&symlink_file).is_ok(),
                "symlink itself must not be removed"
            );
            assert!(
                outside_file.exists(),
                "symlink target must remain untouched"
            );
        }
    }

    #[tokio::test]
    async fn wave23_b5_pickcode_empty_rejected_offline_decode_p115open_and_post_delete_cache_cleanup()
    {
        struct Open115PickcodeTestDriver {
            deleted_ids: Arc<std::sync::Mutex<Vec<String>>>,
            dir_lookups: Arc<std::sync::Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl StorageDriver for Open115PickcodeTestDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115Open
            }
            fn account_name(&self) -> &str {
                "main115"
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(Vec::new())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(Vec::new())
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.dir_lookups.lock().unwrap().push(path.to_owned());
                if path == "/Movies" {
                    Ok(VfsFile {
                        id: "cid_movies".into(),
                        name: "Movies".into(),
                        path: "/Movies".into(),
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(format!("unexpected dir lookup: {path}")))
                }
            }
            async fn search_file_in_dir(
                &self,
                parent_dir_id: &str,
                name: &str,
            ) -> Result<Option<VfsFile>> {
                if parent_dir_id == "cid_movies" && name == "FallbackByPath.mkv" {
                    Ok(Some(VfsFile {
                        id: "fid_fallback_path".into(),
                        parent_id: "cid_movies".into(),
                        name: "FallbackByPath.mkv".into(),
                        path: "/Movies/FallbackByPath.mkv".into(),
                        size: 4096,
                        ..Default::default()
                    }))
                } else {
                    Ok(None)
                }
            }
            async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> Result<DownloadInfo> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> Result<String> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn move_files(&self, _dst_dir_id: &str, _file_ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _renames: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, ids: &[String]) -> Result<()> {
                self.deleted_ids
                    .lock()
                    .unwrap()
                    .extend(ids.iter().cloned());
                Ok(())
            }
            async fn upload_file(
                &self,
                _local_path: &Path,
                _remote_dir_id: &str,
                _remote_name: &str,
            ) -> Result<UploadOutcome> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn list_changes(
                &self,
                _offset: usize,
                _limit: usize,
            ) -> Result<Vec<BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        // 1. Unit checks for parse_pickcode_remote_ref (empty rejected, non-ASCII safe, case-insensitive)
        assert!(matches!(
            parse_pickcode_remote_ref("pickcode:"),
            Some(Err(HexError::InvalidInput(_)))
        ));
        assert!(matches!(
            parse_pickcode_remote_ref("PICKCODE:   "),
            Some(Err(HexError::InvalidInput(_)))
        ));
        assert!(parse_pickcode_remote_ref("中文路径/Movie.mkv").is_none());
        assert!(matches!(
            parse_pickcode_remote_ref("PiCkCoDe:a0xxxx"),
            Some(Ok("a0xxxx"))
        ));

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.delayed_delete_enabled = true;
            cfg.emby.delete_remote_115_enabled = true;
            cfg.emby.auto_delete_batch_limit_files = 50;
            cfg.emby.auto_delete_batch_limit_gb = 100;
        }

        let deleted_ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let dir_lookups = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let driver = Arc::new(Open115PickcodeTestDriver {
            deleted_ids: deleted_ids.clone(),
            dir_lookups: dir_lookups.clone(),
        });
        state.drivers.register("115open", driver.clone());
        state.drivers.register("dual115", driver.clone());
        state.drivers.register("115:main115", driver.clone());
        state.drivers.register("main115", driver.clone());

        // 2. Empty "pickcode:" must return InvalidInput and NEVER touch driver.get_dir_by_path("/")
        let empty_err = resolve_remote_file_by_path(&state, "115open", driver.as_ref(), "pickcode:")
            .await
            .unwrap_err();
        assert!(
            matches!(empty_err, HexError::InvalidInput(_)),
            "empty pickcode must fail with InvalidInput, got: {empty_err:?}"
        );
        assert!(
            dir_lookups.lock().unwrap().is_empty(),
            "empty pickcode must never fall back to root directory lookup"
        );

        // 3. P115Open / dual115 zero-request offline decode ("a0xxxx" -> file_id "15") + path backfill
        state
            .store
            .upsert_path_pickcodes_batch(
                &[("/Movies/Open115Offline.mkv".to_owned(), "a0xxxx".to_owned())],
                0,
            )
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO files (fid, cid, name, path, size, pick_code, sha1, is_dir, type, mod_time, create_time, thumb_url) \
             VALUES ('15', 'cid_movies', 'Open115Offline.mkv', '/Movies/Open115Offline.mkv', 8192, '', '', 0, 1, 0, 0, '')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        state
            .store
            .upsert_remote_files_batch(&[RemoteFileCacheRow {
                id: 0,
                driver_name: "main115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/Open115Offline.mkv".into(),
                file_id: "15".into(),
                parent_id: "cid_movies".into(),
                name: "Open115Offline.mkv".into(),
                is_dir: false,
                size: 8192,
                modified_at: 0,
                pick_code: String::new(),
                sha1: String::new(),
                updated_at: String::new(),
            }])
            .await
            .unwrap();

        let offline_resolved =
            resolve_remote_file_by_path(&state, "dual115", driver.as_ref(), "pickcode:a0xxxx")
                .await
                .unwrap();
        assert_eq!(offline_resolved.id, "15");
        assert_eq!(offline_resolved.path, "/Movies/Open115Offline.mkv");
        assert!(
            dir_lookups.lock().unwrap().is_empty(),
            "offline pickcode decode must perform zero remote directory lookups"
        );

        // 4. Non-decodable pickcode with `path_pickcode` entry falls back to driver real-path resolution
        state
            .store
            .upsert_path_pickcodes_batch(
                &[(
                    "/Movies/FallbackByPath.mkv".to_owned(),
                    "z_non_decodable".to_owned(),
                )],
                0,
            )
            .await
            .unwrap();
        let fallback_resolved = resolve_remote_file_by_path(
            &state,
            "115open",
            driver.as_ref(),
            "pickcode:z_non_decodable",
        )
        .await
        .unwrap();
        assert_eq!(fallback_resolved.id, "fid_fallback_path");
        assert_eq!(fallback_resolved.path, "/Movies/FallbackByPath.mkv");
        assert_eq!(
            *dir_lookups.lock().unwrap(),
            vec!["/Movies".to_owned()],
            "fallback resolution must query real parent dir from path_pickcode"
        );

        // 5. Delayed purge deletes decoded file_id and cleans `files`, canonical `remote_file_cache`, and `path_pickcode`
        let past = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        let id = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby_delete".into(),
                driver_name: "115:main115".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:a0xxxx".into(),
                local_path: String::new(),
                size_bytes: 8192,
                reason: "wave23 offline decode + canonical cache cleanup".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let purged = run_delayed_pending_deletions_once(&state).await.unwrap();
        assert_eq!(purged, 1);
        assert_eq!(*deleted_ids.lock().unwrap(), vec!["15".to_owned()]);
        let row = state.store.get_pending_deletion(id).await.unwrap().unwrap();
        assert_eq!(row.status, "purged");

        let (files_remaining,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM files WHERE path = ?")
                .bind("/Movies/Open115Offline.mkv")
                .fetch_one(state.store.pool())
                .await
                .unwrap();
        assert_eq!(
            files_remaining, 0,
            "files table entry for backfilled normalized path must be deleted"
        );
        assert!(
            state
                .store
                .get_remote_file_by_path("main115", "/Movies/Open115Offline.mkv")
                .await
                .unwrap()
                .is_none(),
            "remote_file_cache under canonical driver key must be cleared"
        );
        assert!(
            state
                .store
                .get_pickcode_by_path("/Movies/Open115Offline.mkv", 0)
                .await
                .unwrap()
                .is_none(),
            "path_pickcode must be cleared"
        );
    }

    #[tokio::test]
    async fn wave23_b5_pt_rss_config_respected_in_autofill_pass_list_jobs_and_web_visit_keepalive()
    {
        let rss_hits = Arc::new(AtomicUsize::new(0));
        let discover_hits = Arc::new(AtomicUsize::new(0));
        let rss_hits_srv = rss_hits.clone();
        let discover_hits_srv = discover_hits.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_url_srv = base_url.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let rss_c = rss_hits_srv.clone();
                let disc_c = discover_hits_srv.clone();
                let base_inner = base_url_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (ct, body) = if path.starts_with("/torrentrss.php") {
                        rss_c.fetch_add(1, Ordering::SeqCst);
                        let mut items = String::new();
                        for i in 1..=5 {
                            items.push_str(&format!(
                                "<item><title>Wave23.Show.S01E0{i}.2160p</title>\
                                 <guid>wave23-guid-{i}</guid>\
                                 <link>{base_inner}/details.php?id={i}</link>\
                                 <enclosure url=\"{base_inner}/download.php?id={i}&amp;passkey=secretkey123456\" length=\"1048576\" type=\"application/x-bittorrent\"/></item>"
                            ));
                        }
                        (
                            "application/rss+xml; charset=utf-8",
                            format!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Wave23PT</title>{items}</channel></rss>"
                            ),
                        )
                    } else {
                        disc_c.fetch_add(1, Ordering::SeqCst);
                        (
                            "text/html; charset=utf-8",
                            "<html><body>passkey=0123456789abcdef0123456789abcdef</body></html>"
                                .to_owned(),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            let mut site_with_rss = PluginInstanceConfig {
                id: "pt-rss-feed".into(),
                name: "Wave23Feed".into(),
                plugin_type: "pt".into(),
                base_url: base_url.clone(),
                token: "c_secure_uid=1".into(),
                enabled: true,
                ..Default::default()
            };
            site_with_rss.extra.insert(
                "rss_url".into(),
                serde_yaml_ng::Value::String(format!(
                    "{base_url}/torrentrss.php?passkey=secretkey123456"
                )),
            );

            let mut site_no_rss = PluginInstanceConfig {
                id: "pt-no-rss".into(),
                name: "Wave23Discover".into(),
                plugin_type: "pt".into(),
                base_url: base_url.clone(),
                token: "c_secure_uid=2".into(),
                enabled: true,
                ..Default::default()
            };
            site_no_rss.extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("hdsky".into()),
            );

            // Web-visit site with ONLY `extra.api_key` (no token / no cookie) must NOT be treated as having cookie
            let mut site_apikey_only = PluginInstanceConfig {
                id: "pt-web-apikey-only".into(),
                name: "WebVisitApiKeyOnly".into(),
                plugin_type: "pt".into(),
                base_url: base_url.clone(),
                token: String::new(),
                enabled: true,
                ..Default::default()
            };
            site_apikey_only.extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("hdsky".into()),
            );
            site_apikey_only.extra.insert(
                "api_key".into(),
                serde_yaml_ng::Value::String("api-only-key".into()),
            );
            site_apikey_only.extra.insert(
                "keepalive_enabled".into(),
                serde_yaml_ng::Value::Bool(true),
            );

            cfg.plugins.instances.push(site_with_rss);
            cfg.plugins.instances.push(site_no_rss);
            cfg.plugins.instances.push(site_apikey_only);
        }

        let (_tx, rx) = watch::channel(false);
        let bridge = ServerSchedulerBridge {
            state: state.clone(),
            registry: SchedulerJobRegistry::new(),
            cancel_rx: rx,
            arrival_coalescer: ArrivalCoalescer::new(
                Duration::from_secs(60),
                Duration::from_secs(120),
                |_| {},
            ),
        };

        // 1. enabled=false -> run_pt_rss_autofill_pass skips with 0 HTTP requests, list_jobs reflects cron & enabled=false
        state
            .store
            .set_internal_state_json(
                STATE_KEY_PT_RSS_CONFIG,
                &json!({
                    "enabled": false,
                    "auto_discover": false,
                    "poll_interval_minutes": 45,
                    "max_items_per_site": 2,
                    "max_cached_items": 100,
                    "redact_passkey": true
                })
                .to_string(),
            )
            .await
            .unwrap();

        let skipped = run_pt_rss_autofill_pass(&state).await.unwrap();
        assert_eq!(skipped["skipped"], true);
        assert_eq!(rss_hits.load(Ordering::SeqCst), 0);
        assert_eq!(discover_hits.load(Ordering::SeqCst), 0);

        let jobs_disabled = bridge.list_jobs();
        let rss_job_disabled = jobs_disabled
            .iter()
            .find(|j| j["id"] == "pt_rss_autofill")
            .unwrap();
        assert_eq!(rss_job_disabled["cron"], "@every 45m");
        assert_eq!(rss_job_disabled["enabled"], false);

        // 2. enabled=true, auto_discover=false, max_items_per_site=2 -> no discovery requests, feed truncated to 2 items
        state
            .store
            .set_internal_state_json(
                STATE_KEY_PT_RSS_CONFIG,
                &json!({
                    "enabled": true,
                    "auto_discover": false,
                    "poll_interval_minutes": 30,
                    "max_items_per_site": 2,
                    "max_cached_items": 100,
                    "redact_passkey": true
                })
                .to_string(),
            )
            .await
            .unwrap();

        let res = run_pt_rss_autofill_pass(&state).await.unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["discovered_count"], 0);
        assert_eq!(res["fetched_items"], 2, "feed items must be truncated to max_items_per_site=2");
        assert_eq!(res["new_items"], 2);
        assert_eq!(
            discover_hits.load(Ordering::SeqCst),
            0,
            "auto_discover=false must skip discover_rss HTTP calls"
        );
        assert_eq!(rss_hits.load(Ordering::SeqCst), 1);

        let jobs_enabled = bridge.list_jobs();
        let rss_job_enabled = jobs_enabled
            .iter()
            .find(|j| j["id"] == "pt_rss_autofill")
            .unwrap();
        assert_eq!(rss_job_enabled["cron"], "@every 30m");
        assert_eq!(rss_job_enabled["enabled"], true);

        // 3. web_visit keepalive with only extra.api_key (no token / cookie) must report no_cookie
        state.config.write().plugins.instances.retain(|i| i.id == "pt-web-apikey-only");
        let (ka_runs, ck_runs) = run_pt_keepalive_sweep(&state).await;
        assert_eq!(ka_runs, 0, "web_visit site with api_key only must not run keepalive");
        assert_eq!(ck_runs, 0);
        let raw_ka = state
            .store
            .get_internal_state_json(STATE_KEY_PT_KEEPALIVE)
            .await
            .unwrap()
            .unwrap();
        let ka_json: Value = serde_json::from_str(&raw_ka).unwrap();
        assert_eq!(
            ka_json["sites"]["pt-web-apikey-only"]["status"],
            "no_cookie"
        );
    }

    #[tokio::test]
    async fn wave23_b5_add_trial_torrent_uses_payload_fetcher_paused_selection_tags_and_resume() {
        type SelectedFileCalls = Arc<Mutex<Vec<(String, Vec<usize>)>>>;

        struct RecordingTrialDownloader {
            events: Arc<Mutex<Vec<String>>>,
            add_bytes_opts: Arc<Mutex<Vec<(usize, AddTorrentOptions)>>>,
            add_url_calls: Arc<Mutex<Vec<(String, AddTorrentOptions)>>>,
            selected_calls: SelectedFileCalls,
            resumed_hashes: Arc<Mutex<Vec<String>>>,
            selection_attempts: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl DownloaderClient for RecordingTrialDownloader {
            fn id(&self) -> &str {
                "qb-trial-b5"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(Vec::new())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn add_url_with_options(
                &self,
                url: &str,
                opts: &AddTorrentOptions,
            ) -> Result<hexgate_sources::downloaders::SubmitTorrentResult> {
                self.events.lock().unwrap().push("add_url".into());
                self.add_url_calls
                    .lock()
                    .unwrap()
                    .push((url.to_owned(), opts.clone()));
                Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                    info_hash: "mag_hash_001".into(),
                    name: "MagnetTrial".into(),
                    already_exists: false,
                })
            }
            async fn add_torrent_bytes(
                &self,
                torrent_bytes: &[u8],
                opts: &AddTorrentOptions,
            ) -> Result<hexgate_sources::downloaders::SubmitTorrentResult> {
                self.events.lock().unwrap().push("add_bytes".into());
                self.add_bytes_opts
                    .lock()
                    .unwrap()
                    .push((torrent_bytes.len(), opts.clone()));
                Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                    info_hash: String::new(),
                    name: "TrialPack".into(),
                    already_exists: false,
                })
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, hashes: &[String]) -> Result<()> {
                self.events.lock().unwrap().push("resume".into());
                self.resumed_hashes
                    .lock()
                    .unwrap()
                    .extend(hashes.iter().cloned());
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> Result<()> {
                Ok(())
            }
            async fn set_file_selection(
                &self,
                hash: &str,
                selected_indices: &[usize],
            ) -> Result<bool> {
                self.events.lock().unwrap().push("set_selection".into());
                self.selected_calls
                    .lock()
                    .unwrap()
                    .push((hash.to_owned(), selected_indices.to_vec()));
                let attempt = self.selection_attempts.fetch_add(1, Ordering::SeqCst);
                Ok(attempt >= 1)
            }
        }

        let (torrent_bytes, probe_hash) = hexgate_sources::bencode::build_probe_torrent(
            "TrialPackB5",
            16 * 1024,
            &[
                hexgate_sources::bencode::ProbeTorrentFile {
                    name: "Show.S03E01.1080p.mkv".into(),
                    payload: vec![1u8; 16 * 1024],
                },
                hexgate_sources::bencode::ProbeTorrentFile {
                    name: "Show.S03E02.1080p.mkv".into(),
                    payload: vec![2u8; 16 * 1024],
                },
            ],
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tb_srv = torrent_bytes.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let bytes = tb_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&bytes).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let events = Arc::new(Mutex::new(Vec::new()));
        let add_bytes_opts = Arc::new(Mutex::new(Vec::new()));
        let add_url_calls = Arc::new(Mutex::new(Vec::new()));
        let selected_calls = Arc::new(Mutex::new(Vec::new()));
        let resumed_hashes = Arc::new(Mutex::new(Vec::new()));
        let selection_attempts = Arc::new(AtomicUsize::new(0));
        state.downloaders.insert(
            "qb-trial-b5".into(),
            Arc::new(RecordingTrialDownloader {
                events: events.clone(),
                add_bytes_opts: add_bytes_opts.clone(),
                add_url_calls: add_url_calls.clone(),
                selected_calls: selected_calls.clone(),
                resumed_hashes: resumed_hashes.clone(),
                selection_attempts: selection_attempts.clone(),
            }),
        );

        let backend = ServerPtDeliveryBackend { state };
        let cand_http = ResourceCandidateRow {
            download_url: format!("http://{addr}/private-trial.torrent"),
            ..Default::default()
        };

        // 1. inspect_trial_torrent_files uses fetch_torrent_payload_bytes
        let inspected = backend
            .inspect_trial_torrent_files("qb-trial-b5", &cand_http)
            .await
            .unwrap();
        assert!(inspected.len() >= 2);
        assert!(inspected.iter().any(|f| f.name.contains("Show.S03E01")));
        assert!(inspected.iter().any(|f| f.name.contains("Show.S03E02")));

        // 2. add_trial_torrent with selected_files -> fetch_torrent_payload_bytes -> add_torrent_bytes(paused=true, category, tags) -> retry set_file_selection -> resume
        let sub_res = backend
            .add_trial_torrent("qb-trial-b5", &cand_http, &[1], inspected.len())
            .await
            .unwrap();
        assert_eq!(sub_res.info_hash, probe_hash);
        assert!(!sub_res.already_exists);

        let bytes_calls = add_bytes_opts.lock().unwrap().clone();
        assert_eq!(bytes_calls.len(), 1);
        assert_eq!(bytes_calls[0].0, torrent_bytes.len());
        assert_eq!(bytes_calls[0].1.category.as_deref(), Some("hexgate"));
        assert_eq!(
            bytes_calls[0].1.tags,
            vec!["Hexgate".to_owned(), "subscription".to_owned(), "trial".to_owned()]
        );
        assert!(bytes_calls[0].1.paused, "selective trial torrent must be added paused");

        let sel_calls = selected_calls.lock().unwrap().clone();
        assert_eq!(
            sel_calls.len(),
            2,
            "transient Ok(false) from set_file_selection must retry until Ok(true)"
        );
        assert_eq!(sel_calls[0], (probe_hash.clone(), vec![1]));
        assert_eq!(sel_calls[1], (probe_hash.clone(), vec![1]));

        assert_eq!(*resumed_hashes.lock().unwrap(), vec![probe_hash.clone()]);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "add_bytes".to_owned(),
                "set_selection".to_owned(),
                "set_selection".to_owned(),
                "resume".to_owned()
            ]
        );

        // 3. Magnet trial with empty selected_files -> add_url_with_options(paused=false, category, tags), no selection/resume
        let cand_mag = ResourceCandidateRow {
            download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
            ..Default::default()
        };
        let mag_res = backend
            .add_trial_torrent("qb-trial-b5", &cand_mag, &[], 0)
            .await
            .unwrap();
        assert_eq!(mag_res.info_hash, "mag_hash_001");
        assert!(!mag_res.already_exists);
        let url_calls = add_url_calls.lock().unwrap().clone();
        assert_eq!(url_calls.len(), 1);
        assert_eq!(url_calls[0].1.category.as_deref(), Some("hexgate"));
        assert_eq!(
            url_calls[0].1.tags,
            vec!["Hexgate".to_owned(), "subscription".to_owned(), "trial".to_owned()]
        );
        assert!(!url_calls[0].1.paused);
    }

    #[tokio::test]
    async fn wave24_b6_add_trial_torrent_selection_failure_never_resumes_and_cleans_owned_and_preserves_already_exists() {
        type DeleteCallLog = Arc<Mutex<Vec<(Vec<String>, bool)>>>;
        type SelectionCallLog = Arc<Mutex<Vec<Vec<usize>>>>;
        type DetailFileList = Arc<Mutex<Vec<hexgate_sources::DownloaderFile>>>;
        struct ConfigurableTrialDownloader {
            already_exists: Arc<AtomicBool>,
            selection_succeeds: Arc<AtomicBool>,
            return_empty_hash: Arc<AtomicBool>,
            tasks: Arc<Mutex<Vec<hexgate_sources::DownloaderTask>>>,
            detail_files: DetailFileList,
            add_url_calls: Arc<Mutex<Vec<(String, AddTorrentOptions)>>>,
            resumed: Arc<Mutex<Vec<String>>>,
            deleted: DeleteCallLog,
            selection_attempts: Arc<AtomicUsize>,
            selection_calls: SelectionCallLog,
        }

        #[async_trait]
        impl DownloaderClient for ConfigurableTrialDownloader {
            fn id(&self) -> &str {
                "qb-w24-b6"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(self.tasks.lock().unwrap().clone())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn add_url_with_options(
                &self,
                url: &str,
                opts: &AddTorrentOptions,
            ) -> Result<hexgate_sources::downloaders::SubmitTorrentResult> {
                self.add_url_calls
                    .lock()
                    .unwrap()
                    .push((url.to_owned(), opts.clone()));
                let ih = if self.return_empty_hash.load(Ordering::SeqCst) {
                    let mut guard = self.tasks.lock().unwrap();
                    if guard.is_empty() {
                        let recovered_hash = "fedcba9876543210fedcba9876543210fedcba98";
                        guard.push(hexgate_sources::DownloaderTask {
                            hash: recovered_hash.into(),
                            info_hash: recovered_hash.into(),
                            name: "RecoveredTrialShow".into(),
                            tags: vec!["Hexgate".into(), "trial".into()],
                            category: "hexgate".into(),
                            added_at: Utc::now().timestamp(),
                            ..Default::default()
                        });
                    }
                    String::new()
                } else {
                    hexgate_sources::extract_magnet_info_hash(url).unwrap_or_default()
                };
                Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                    info_hash: ih,
                    name: "TrialPackW24".into(),
                    already_exists: self.already_exists.load(Ordering::SeqCst),
                })
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, hashes: &[String]) -> Result<()> {
                self.resumed.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn delete(&self, hashes: &[String], delete_files: bool) -> Result<()> {
                self.deleted
                    .lock()
                    .unwrap()
                    .push((hashes.to_vec(), delete_files));
                Ok(())
            }
            async fn get_task_detail(
                &self,
                hash: &str,
                _include_files: bool,
                _include_trackers: bool,
                _include_peers: bool,
            ) -> Result<Option<hexgate_sources::DownloaderTask>> {
                let files = self.detail_files.lock().unwrap().clone();
                if files.is_empty() {
                    Err(HexError::Unsupported("mock".into()))
                } else {
                    Ok(Some(hexgate_sources::DownloaderTask {
                        hash: hash.to_owned(),
                        info_hash: hash.to_owned(),
                        files,
                        ..Default::default()
                    }))
                }
            }
            async fn set_file_selection(
                &self,
                _hash: &str,
                selected_indices: &[usize],
            ) -> Result<bool> {
                self.selection_attempts.fetch_add(1, Ordering::SeqCst);
                self.selection_calls
                    .lock()
                    .unwrap()
                    .push(selected_indices.to_vec());
                Ok(self.selection_succeeds.load(Ordering::SeqCst))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let already_exists = Arc::new(AtomicBool::new(false));
        let selection_succeeds = Arc::new(AtomicBool::new(false));
        let return_empty_hash = Arc::new(AtomicBool::new(false));
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let detail_files = Arc::new(Mutex::new(Vec::new()));
        let add_url_calls = Arc::new(Mutex::new(Vec::new()));
        let resumed = Arc::new(Mutex::new(Vec::new()));
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let selection_attempts = Arc::new(AtomicUsize::new(0));
        let selection_calls = Arc::new(Mutex::new(Vec::new()));

        state.downloaders.insert(
            "qb-w24-b6".into(),
            Arc::new(ConfigurableTrialDownloader {
                already_exists: already_exists.clone(),
                selection_succeeds: selection_succeeds.clone(),
                return_empty_hash: return_empty_hash.clone(),
                tasks: tasks.clone(),
                detail_files: detail_files.clone(),
                add_url_calls: add_url_calls.clone(),
                resumed: resumed.clone(),
                deleted: deleted.clone(),
                selection_attempts: selection_attempts.clone(),
                selection_calls: selection_calls.clone(),
            }),
        );

        let backend = ServerPtDeliveryBackend { state };
        let btih = "0123456789abcdef0123456789abcdef01234567";
        let cand_hash_only = ResourceCandidateRow {
            title: "TrialPackW24".into(),
            download_url: String::new(),
            info_hash: btih.into(),
            ..Default::default()
        };

        // 1. Owned selective torrent with empty download_url + non-empty info_hash:
        //    auto-builds magnet:?xt=urn:btih:..., retries selection 5x, NEVER resumes on failure, and deletes owned paused torrent.
        let err = backend
            .add_trial_torrent("qb-w24-b6", &cand_hash_only, &[1], 3)
            .await
            .expect_err("selection failure must return Err instead of resuming");
        assert!(err.to_string().contains("file selection failed"));
        let urls = add_url_calls.lock().unwrap().clone();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].0, format!("magnet:?xt=urn:btih:{btih}"));
        assert!(urls[0].1.paused);
        assert_eq!(selection_attempts.load(Ordering::SeqCst), 5);
        assert!(resumed.lock().unwrap().is_empty(), "must never call resume on selection failure");
        assert_eq!(
            *deleted.lock().unwrap(),
            vec![(vec![btih.to_owned()], true)],
            "owned paused trial torrent must be deleted on selection failure"
        );

        // 2. Pre-existing torrent (`already_exists = true`) whose additive union selection fails:
        //    MUST pass additive union `[0, 1]` (never deselecting existing file 0),
        //    MUST NOT call resume AND MUST NOT delete the pre-existing user torrent.
        resumed.lock().unwrap().clear();
        deleted.lock().unwrap().clear();
        selection_calls.lock().unwrap().clear();
        selection_attempts.store(0, Ordering::SeqCst);
        already_exists.store(true, Ordering::SeqCst);
        *detail_files.lock().unwrap() = vec![
            hexgate_sources::DownloaderFile {
                index: 0,
                name: "S01E01.mkv".into(),
                size: 1_000_000,
                progress: 1.0,
                priority: 1,
                selected: true,
            },
            hexgate_sources::DownloaderFile {
                index: 1,
                name: "S01E02.mkv".into(),
                size: 1_000_000,
                progress: 0.0,
                priority: 0,
                selected: false,
            },
            hexgate_sources::DownloaderFile {
                index: 2,
                name: "S01E03.mkv".into(),
                size: 1_000_000,
                progress: 0.0,
                priority: 0,
                selected: false,
            },
        ];
        let _ = backend
            .add_trial_torrent("qb-w24-b6", &cand_hash_only, &[1], 3)
            .await
            .expect_err("selection failure on existing torrent must still return Err");
        assert!(resumed.lock().unwrap().is_empty());
        assert!(
            deleted.lock().unwrap().is_empty(),
            "already_exists=true torrent must NEVER be deleted on selection failure"
        );
        let calls = selection_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 5);
        assert!(
            calls.iter().all(|c| c.as_slice() == [0, 1]),
            "pre-existing torrent selection must use additive union [0, 1], got: {calls:?}"
        );

        // 3. Pre-existing torrent where all files are selected (`selected.len() == total_files`):
        //    submitted unpaused, preserves `already_exists == true` in TrialTorrentSubmitResult.
        add_url_calls.lock().unwrap().clear();
        detail_files.lock().unwrap().clear();
        selection_succeeds.store(true, Ordering::SeqCst);
        let res_existing = backend
            .add_trial_torrent("qb-w24-b6", &cand_hash_only, &[0, 1], 2)
            .await
            .unwrap();
        assert_eq!(res_existing.info_hash, btih);
        assert!(res_existing.already_exists);
        assert!(
            !add_url_calls.lock().unwrap()[0].1.paused,
            "selecting all files must not pause torrent"
        );
        assert!(deleted.lock().unwrap().is_empty());

        // 4. Empty info_hash returned by downloader is recovered via list_tasks() polling
        //    (task appears in downloader AFTER submit, not in pre-existing snapshot).
        resumed.lock().unwrap().clear();
        tasks.lock().unwrap().clear();
        already_exists.store(false, Ordering::SeqCst);
        return_empty_hash.store(true, Ordering::SeqCst);
        let recovered_hash = "fedcba9876543210fedcba9876543210fedcba98";
        let cand_no_hash = ResourceCandidateRow {
            title: "RecoveredTrialShow".into(),
            download_url: "magnet:?dn=RecoveredTrialShow".into(),
            info_hash: String::new(),
            ..Default::default()
        };
        let res_rec = backend
            .add_trial_torrent("qb-w24-b6", &cand_no_hash, &[0], 2)
            .await
            .unwrap();
        assert_eq!(res_rec.info_hash, recovered_hash);
        assert!(!res_rec.already_exists);
        assert_eq!(*resumed.lock().unwrap(), vec![recovered_hash.to_owned()]);
    }

    #[tokio::test]
    async fn wave24_b6_emby_shadow_sync_preserves_movies_on_full_sync() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let now_iso = Utc::now().to_rfc3339();
        let stale_iso = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();

        // Pre-seed an existing movie row and a genuinely stale episode row before full sync.
        state
            .store
            .upsert_emby_shadow_episodes_batch(&[
                hexgate_db::EmbyShadowEpisodeRow {
                    id: 0,
                    item_id: "mov-pre-1".into(),
                    series_id: "tt15239678".into(),
                    series_name: "Dune: Part Two".into(),
                    tmdb_id: 693134,
                    season_number: 0,
                    episode_number: 0,
                    path: "/mnt/local/Dune2.mkv".into(),
                    emby_date_created: Some(stale_iso.clone()),
                    emby_date_last_saved: Some(stale_iso.clone()),
                    seen_at: stale_iso.clone(),
                    created_at: stale_iso.clone(),
                    updated_at: stale_iso.clone(),
                },
                hexgate_db::EmbyShadowEpisodeRow {
                    id: 0,
                    item_id: "ep-stale-99".into(),
                    series_id: "ser-stale".into(),
                    series_name: "Deleted Show".into(),
                    tmdb_id: 999999,
                    season_number: 1,
                    episode_number: 99,
                    path: "/mnt/local/Deleted.S01E99.mkv".into(),
                    emby_date_created: Some(stale_iso.clone()),
                    emby_date_last_saved: Some(stale_iso.clone()),
                    seen_at: stale_iso.clone(),
                    created_at: stale_iso.clone(),
                    updated_at: stale_iso.clone(),
                },
            ])
            .await
            .unwrap();

        let now_clone = now_iso.clone();
        let items_handler = move |axum::extract::Query(params): axum::extract::Query<
            HashMap<String, String>,
        >| {
            let ts = now_clone.clone();
            async move {
                let types = params.get("IncludeItemTypes").cloned().unwrap_or_default();
                if types.eq_ignore_ascii_case("Series") {
                    axum::Json(json!({
                        "TotalRecordCount": 1,
                        "Items": [{
                            "Id": "ser-single-1",
                            "Name": "Single Season Drama",
                            "ProviderIds": { "Tmdb": "55501" }
                        }]
                    }))
                } else if types.eq_ignore_ascii_case("Episode") {
                    axum::Json(json!({
                        "TotalRecordCount": 1,
                        "Items": [{
                            "Id": "ep-no-parent-season",
                            "SeriesId": "ser-single-1",
                            "SeriesName": "Single Season Drama",
                            "IndexNumber": 3,
                            "Path": "/mnt/local/SingleSeason.E03.mkv",
                            "DateCreated": ts,
                            "DateLastSaved": ts
                        }]
                    }))
                } else if types.eq_ignore_ascii_case("Movie") {
                    axum::Json(json!({
                        "TotalRecordCount": 1,
                        "Items": [{
                            "Id": "mov-pre-1",
                            "Name": "Dune: Part Two",
                            "ProviderIds": { "Tmdb": "693134", "Imdb": "tt15239678" },
                            "Path": "/mnt/local/Dune2.mkv",
                            "DateCreated": ts,
                            "DateLastSaved": ts
                        }]
                    }))
                } else {
                    axum::Json(json!({ "TotalRecordCount": 0, "Items": [] }))
                }
            }
        };

        let mock_emby = axum::Router::new()
            .route("/Items", axum::routing::get(items_handler.clone()))
            .route("/emby/Items", axum::routing::get(items_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "test-emby-key".into();
        }

        let summary = run_emby_shadow_sync(&state, true, "daily_0420").await;
        assert!(
            summary.get("error").is_none(),
            "full shadow sync must succeed, got: {summary}"
        );
        assert_eq!(summary["full"], true);
        assert_eq!(summary["movies_upserted"], 1);
        assert!(summary["episodes_upserted"].as_u64().unwrap_or(0) >= 2);
        assert!(summary["stale_deleted"].as_u64().unwrap_or(0) >= 1);

        let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT tmdb_id, season_number, episode_number FROM emby_shadow_episodes",
        )
        .fetch_all(state.store.pool())
        .await
        .unwrap();
        assert!(
            rows.contains(&(693134, 0, 0)),
            "full shadow sync MUST preserve movies (season=0, episode=0); rows={rows:?}"
        );
        assert!(
            rows.contains(&(55501, 1, 3)),
            "single-season episode omitting ParentIndexNumber must default to season 1; rows={rows:?}"
        );
        assert!(
            !rows.contains(&(999999, 1, 99)),
            "genuinely stale episode row must be pruned on full sync; rows={rows:?}"
        );
    }

    #[tokio::test]
    async fn wave25_d3_trial_hash_excludes_preexisting_and_apply_selection_rejects_false() {
        use hexgate_sources::{
            downloaders::SubmitTorrentResult, AddTorrentOptions, DownloaderClient, DownloaderFile,
            DownloaderTask,
        };
        use hexgate_subscription::orchestrator::PtDeliveryBackend;

        struct PreExistingMockDl {
            tasks: Arc<parking_lot::Mutex<Vec<DownloaderTask>>>,
            selection_ok: std::sync::atomic::AtomicBool,
            select_calls: std::sync::atomic::AtomicUsize,
        }

        #[async_trait::async_trait]
        impl DownloaderClient for PreExistingMockDl {
            fn id(&self) -> &str {
                "dl-w25-trial"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> hexgate_core::Result<Vec<DownloaderTask>> {
                Ok(self.tasks.lock().clone())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn get_task_detail(
                &self,
                _hash: &str,
                _include_files: bool,
                _include_trackers: bool,
                _include_peers: bool,
            ) -> hexgate_core::Result<Option<DownloaderTask>> {
                Ok(Some(DownloaderTask {
                    hash: "new-trial-hash".into(),
                    info_hash: "new-trial-hash".into(),
                    files: vec![
                        DownloaderFile {
                            index: 0,
                            name: "S01E01.mkv".into(),
                            size: 1_000_000,
                            progress: 0.0,
                            priority: 1,
                            selected: true,
                        },
                        DownloaderFile {
                            index: 1,
                            name: "S01E02.mkv".into(),
                            size: 1_000_000,
                            progress: 0.0,
                            priority: 1,
                            selected: true,
                        },
                    ],
                    ..Default::default()
                }))
            }
            async fn add_url_with_options(
                &self,
                _url: &str,
                _opts: &AddTorrentOptions,
            ) -> hexgate_core::Result<SubmitTorrentResult> {
                // Simulate qBittorrent returning empty info_hash with no new task visible yet
                Ok(SubmitTorrentResult {
                    info_hash: String::new(),
                    name: String::new(),
                    already_exists: false,
                })
            }
            async fn add_torrent_bytes(
                &self,
                _bytes: &[u8],
                _opts: &AddTorrentOptions,
            ) -> hexgate_core::Result<SubmitTorrentResult> {
                Ok(SubmitTorrentResult {
                    info_hash: String::new(),
                    name: String::new(),
                    already_exists: false,
                })
            }
            async fn set_file_selection(
                &self,
                _hash: &str,
                _selected_indices: &[usize],
            ) -> hexgate_core::Result<bool> {
                self.select_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(self.selection_ok.load(std::sync::atomic::Ordering::SeqCst))
            }
            async fn pause(&self, _hashes: &[String]) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn delete(
                &self,
                _hashes: &[String],
                _delete_files: bool,
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
        }

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let now_ts = Utc::now().timestamp();
        let mock_dl = Arc::new(PreExistingMockDl {
            tasks: Arc::new(parking_lot::Mutex::new(vec![DownloaderTask {
                hash: "unrelated-preexisting-trial".into(),
                info_hash: "unrelated-preexisting-trial".into(),
                name: "Unrelated.Other.Show.S01".into(),
                category: "hexgate".into(),
                tags: vec!["Hexgate".into(), "trial".into()],
                added_at: now_ts,
                ..Default::default()
            }])),
            selection_ok: std::sync::atomic::AtomicBool::new(false),
            select_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        state
            .downloaders
            .insert("dl-w25-trial".into(), mock_dl.clone());

        let backend = ServerPtDeliveryBackend {
            state: state.clone(),
        };
        let cand = hexgate_db::ResourceCandidateRow {
            title: "Brand.New.Target.Show.S01".into(),
            download_url: "magnet:?xt=urn:btmh:unknown".into(),
            ..Default::default()
        };

        // 1. D3-P1-2: Pre-existing unrelated trial torrent must NEVER be hijacked as our new hash!
        let submit = backend
            .add_trial_torrent("dl-w25-trial", &cand, &[], 0)
            .await
            .unwrap();
        assert!(
            submit.info_hash.is_empty(),
            "pre-existing unrelated trial torrent must be excluded; got: {}",
            submit.info_hash
        );

        // 2. D3-P1-3: apply_trial_file_selection must return Err when set_file_selection returns false
        let sel_err = backend
            .apply_trial_file_selection("dl-w25-trial", "new-trial-hash", &[0])
            .await;
        assert!(
            sel_err.is_err(),
            "apply_trial_file_selection must return Err on Ok(false)"
        );
        assert_eq!(
            mock_dl
                .select_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            5,
            "apply_trial_file_selection must retry up to 5 times"
        );

        // 3. D1-P2-2: delayed purge cleanup cleans `files` table by `remote_file_id` even on pure pickcode
        state
            .store
            .upsert_file(&hexgate_db::FileRow {
                fid: "fid-delayed-pc-1".into(),
                name: "DelayedPurePickCode.mkv".into(),
                path: "/Movies/DelayedPurePickCode.mkv".into(),
                pick_code: "pc_delayed_1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let cfg = state.config.read().clone();
        let item = hexgate_db::PendingDeletionRow {
            id: 1,
            source: "emby_webhook".into(),
            driver_name: "open_primary".into(),
            remote_file_id: "fid-delayed-pc-1".into(),
            remote_path: "pickcode:pc_delayed_1".into(),
            local_path: String::new(),
            size_bytes: 0,
            reason: "emby_delete".into(),
            status: "purged".into(),
            purge_after: String::new(),
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let _ = cleanup_caches_and_strm_for_purged_deletion(&state, &cfg, &item, &[]).await;
        assert!(
            state
                .store
                .get_file_by_path("/Movies/DelayedPurePickCode.mkv")
                .await
                .unwrap()
                .is_none(),
            "delayed purge must clean `files` table by remote_file_id for pure pickcode deletions"
        );
    }

    #[tokio::test]
    async fn wave26_d1_d3_delayed_purge_evicts_non115_cache_and_trial_already_exists_preserves_selection()
    {
        type SelectionCalls = Arc<Mutex<Vec<Vec<usize>>>>;
        type DetailFiles = Arc<Mutex<Vec<hexgate_sources::DownloaderFile>>>;

        struct AlreadyExistsAdditiveMockDl {
            detail_files: DetailFiles,
            selection_calls: SelectionCalls,
            resumed: Arc<Mutex<Vec<String>>>,
            deleted: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl DownloaderClient for AlreadyExistsAdditiveMockDl {
            fn id(&self) -> &str {
                "qb-w26-b7"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(Vec::new())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn add_url_with_options(
                &self,
                url: &str,
                _opts: &AddTorrentOptions,
            ) -> Result<hexgate_sources::downloaders::SubmitTorrentResult> {
                let ih = hexgate_sources::extract_magnet_info_hash(url).unwrap_or_default();
                Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                    info_hash: ih,
                    name: "ExistingSeasonPack".into(),
                    already_exists: true,
                })
            }
            async fn get_task_detail(
                &self,
                hash: &str,
                _include_files: bool,
                _include_trackers: bool,
                _include_peers: bool,
            ) -> Result<Option<hexgate_sources::DownloaderTask>> {
                Ok(Some(hexgate_sources::DownloaderTask {
                    hash: hash.to_owned(),
                    info_hash: hash.to_owned(),
                    files: self.detail_files.lock().unwrap().clone(),
                    ..Default::default()
                }))
            }
            async fn set_file_selection(
                &self,
                _hash: &str,
                selected_indices: &[usize],
            ) -> Result<bool> {
                self.selection_calls
                    .lock()
                    .unwrap()
                    .push(selected_indices.to_vec());
                Ok(true)
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, hashes: &[String]) -> Result<()> {
                self.resumed.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn delete(&self, hashes: &[String], _delete_files: bool) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
        }

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // 1. D1-P2-2: Delayed purge cleanup evicts `state.non115_url_cache` for the purged
        //    non-115 WebDAV driver while preserving entries belonging to other drivers.
        let now = Instant::now();
        state.non115_url_cache.insert(
            "webdav_nas|/Movies/Purged.mkv|UA".into(),
            crate::state::CachedNon115Url {
                resolution: hexgate_core::StreamResolution {
                    url: "https://nas.local/Movies/Purged.mkv".into(),
                    ..Default::default()
                },
                created_at: now,
                expires_at: now + Duration::from_secs(60),
            },
        );
        state.non115_url_cache.insert(
            "alist_other|/Movies/Keep.mkv|UA".into(),
            crate::state::CachedNon115Url {
                resolution: hexgate_core::StreamResolution {
                    url: "https://alist.local/Movies/Keep.mkv".into(),
                    ..Default::default()
                },
                created_at: now,
                expires_at: now + Duration::from_secs(60),
            },
        );

        let cfg = state.config.read().clone();
        let item = PendingDeletionRow {
            id: 101,
            source: "emby_webhook".into(),
            driver_name: "webdav_nas".into(),
            remote_file_id: "wd-fid-1".into(),
            remote_path: "/Movies/Purged.mkv".into(),
            local_path: String::new(),
            size_bytes: 1024,
            reason: "emby_delete".into(),
            status: "purged".into(),
            purge_after: String::new(),
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let _ = cleanup_caches_and_strm_for_purged_deletion(&state, &cfg, &item, &[]).await;
        assert!(
            !state
                .non115_url_cache
                .contains_key("webdav_nas|/Movies/Purged.mkv|UA"),
            "purged non-115 WebDAV driver cache entry must be evicted"
        );
        assert!(
            state
                .non115_url_cache
                .contains_key("alist_other|/Movies/Keep.mkv|UA"),
            "unrelated non-115 driver cache entry must be preserved"
        );

        // 2. D3-P1-1: `add_trial_torrent` on an `already_exists == true` torrent applies an
        //    additive union `[0, 1]` instead of deselecting file 0, and NEVER calls `resume`.
        let detail_files = Arc::new(Mutex::new(vec![
            hexgate_sources::DownloaderFile {
                index: 0,
                name: "S01E01.mkv".into(),
                size: 1_000_000,
                progress: 1.0,
                priority: 1,
                selected: true,
            },
            hexgate_sources::DownloaderFile {
                index: 1,
                name: "S01E02.mkv".into(),
                size: 1_000_000,
                progress: 0.0,
                priority: 0,
                selected: false,
            },
            hexgate_sources::DownloaderFile {
                index: 2,
                name: "S01E03.mkv".into(),
                size: 1_000_000,
                progress: 0.0,
                priority: 0,
                selected: false,
            },
        ]));
        let selection_calls = Arc::new(Mutex::new(Vec::new()));
        let resumed = Arc::new(Mutex::new(Vec::new()));
        let deleted = Arc::new(Mutex::new(Vec::new()));

        state.downloaders.insert(
            "qb-w26-b7".into(),
            Arc::new(AlreadyExistsAdditiveMockDl {
                detail_files: detail_files.clone(),
                selection_calls: selection_calls.clone(),
                resumed: resumed.clone(),
                deleted: deleted.clone(),
            }),
        );

        let backend = ServerPtDeliveryBackend { state };
        let btih = "abcdef0123456789abcdef0123456789abcdef01";
        let cand = ResourceCandidateRow {
            title: "ExistingSeasonPack".into(),
            download_url: String::new(),
            info_hash: btih.into(),
            ..Default::default()
        };

        let res = backend
            .add_trial_torrent("qb-w26-b7", &cand, &[1], 3)
            .await
            .unwrap();
        assert_eq!(res.info_hash, btih);
        assert!(res.already_exists);
        assert_eq!(
            *selection_calls.lock().unwrap(),
            vec![vec![0, 1]],
            "must send additive union [0, 1], never [1] alone"
        );
        assert!(
            resumed.lock().unwrap().is_empty(),
            "already_exists == true torrent must NEVER be resumed"
        );
        assert!(
            deleted.lock().unwrap().is_empty(),
            "already_exists == true torrent must NEVER be deleted"
        );

        // When wanted file is already selected in the existing torrent, skip set_file_selection cleanly.
        detail_files.lock().unwrap()[1].selected = true;
        selection_calls.lock().unwrap().clear();
        let res2 = backend
            .add_trial_torrent("qb-w26-b7", &cand, &[1], 3)
            .await
            .unwrap();
        assert!(res2.already_exists);
        assert!(
            selection_calls.lock().unwrap().is_empty(),
            "already-selected wanted files must skip set_file_selection"
        );
        assert!(resumed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn wave27_d3_scheme_b_falls_back_when_overwrite_existing_and_rejects_mismatched_skip() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let dl_dir = dir.path().join("pt_dl");
        let show_dir = dl_dir.join("Severance.S02.1080p");
        let stage_dir = dir.path().join("pt_stage");
        std::fs::create_dir_all(&show_dir).unwrap();
        let local_ep = show_dir.join("Severance.S02E01.1080p.WEB-DL.H264.mkv");
        let payload = b"new-remux-version-bytes";
        std::fs::write(&local_ep, payload).unwrap();
        let real_local_sha1 = compute_local_file_sha1_hex(&local_ep).await.unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let cloud_drv = Arc::new(
            InMemoryCloudDriver::new(Vec::new())
                .with_account_name("115")
                .with_dir("/HexGate收件箱", "d_inbox"),
        );
        state.drivers.register("115", cloud_drv.clone());
        {
            let mut cfg = state.config.write();
            cfg.organizer.share_transfer.auto_organize = true;
            cfg.organizer.share_transfer.save_path = "/HexGate收件箱".into();
            cfg.tv.0.clear();
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "Cloud Org".into(),
                enabled: true,
                task_type: "cloud".into(),
                driver_name: "115".into(),
                source_path: "/HexGate收件箱".into(),
                movie_dest_path: "/Movies".into(),
                tv_dest_path: "/TV".into(),
                auto_generate_strm: false,
                ..Default::default()
            }];
        }

        let cfg_snap = state.config_snapshot();
        let base_files = vec![PtTorrentFile {
            index: 0,
            name: "Severance.S02.1080p/Severance.S02E01.1080p.WEB-DL.H264.mkv".into(),
            size: payload.len() as i64,
            selected: true,
            progress: 1.0,
        }];
        let normal_ctx = LockedMediaContext::locked("tv", 95396, "Severance").with_year(2022);

        // (a) overwrite_existing == true MUST bypass Scheme B and fall back to Scheme A inbox upload.
        let wash_req = PtStageUploadRequest {
            attempt_id: 2701,
            storage_id: "115".into(),
            downloader_id: "qb-w27".into(),
            save_path: dl_dir.to_string_lossy().into_owned(),
            stage_dir: stage_dir.to_string_lossy().into_owned(),
            selected_file_indexes: vec![0],
            files: base_files.clone(),
            locked_context: normal_ctx.clone(),
            cleanup_staging: true,
            overwrite_existing: true,
        };
        assert!(
            try_plan_pt_scheme_b(
                &state,
                &cfg_snap,
                &wash_req,
                "/HexGate收件箱",
                std::slice::from_ref(&local_ep),
            )
            .await
            .is_none(),
            "try_plan_pt_scheme_b must return None when overwrite_existing == true"
        );

        let backend = ServerPtDeliveryBackend {
            state: state.clone(),
        };
        let wash_out = backend.stage_and_upload(&wash_req).await.unwrap();
        assert_eq!(
            wash_out.remote_path, "/HexGate收件箱/pt_attempt_2701",
            "wash replacement must fall back to Scheme A inbox path"
        );
        let wash_snap = state
            .store
            .get_share_transfer_snapshot(wash_out.snapshot_id)
            .await
            .unwrap()
            .expect("Scheme A fallback snapshot must exist");
        assert_eq!(wash_snap.share_code, "pt_stage:2701");

        // Discover the exact Scheme B destination path for overwrite_existing == false.
        let normal_req = PtStageUploadRequest {
            attempt_id: 2702,
            storage_id: "115".into(),
            downloader_id: "qb-w27".into(),
            save_path: dl_dir.to_string_lossy().into_owned(),
            stage_dir: stage_dir.to_string_lossy().into_owned(),
            selected_file_indexes: vec![0],
            files: base_files,
            locked_context: normal_ctx,
            cleanup_staging: true,
            overwrite_existing: false,
        };
        let (_, _, plan) = try_plan_pt_scheme_b(
            &state,
            &cfg_snap,
            &normal_req,
            "/HexGate收件箱",
            std::slice::from_ref(&local_ep),
        )
        .await
        .expect("normal locked request should plan Scheme B");
        let pf = plan.files.iter().find(|f| !f.skip).unwrap();
        let planned_dir = normalize_cloud_path(&pf.remote_dir);
        let planned_name = pf.remote_file_name.clone();
        let planned_target = normalize_cloud_path(&pf.remote_target_path);

        // (b) Pre-existing same-named cloud file with mismatched SHA-1 -> upload skips it, and
        //     Scheme B MUST reject with error instead of backfilling stale cloud metadata.
        cloud_drv
            .dirs
            .lock()
            .unwrap()
            .insert(planned_dir.clone(), "d_s2_conflict".into());
        cloud_drv.files.lock().unwrap().insert(
            "f_old_conflict".into(),
            VfsFile {
                id: "f_old_conflict".into(),
                parent_id: "d_s2_conflict".into(),
                name: planned_name,
                path: planned_target,
                is_dir: false,
                size: 999,
                pick_code: "pc_old_conflict".into(),
                sha1: "0000000000000000000000000000000000000000".into(),
                ..Default::default()
            },
        );
        let mismatch_err = backend.stage_and_upload(&normal_req).await;
        assert!(
            mismatch_err.is_err(),
            "Scheme B must reject skipped_existing when remote SHA-1 mismatches local SHA-1"
        );
        assert!(
            mismatch_err
                .unwrap_err()
                .to_string()
                .contains("SHA-1 mismatch"),
            "error should clearly report SHA-1 mismatch"
        );
        assert!(
            !stage_dir.join("pt_direct_2702").exists(),
            "Scheme B stage_root must be cleaned up on mismatch rejection"
        );

        // (c) When existing cloud file SHA-1 genuinely matches local SHA-1, Scheme B verifies and succeeds.
        {
            let mut files = cloud_drv.files.lock().unwrap();
            let entry = files.get_mut("f_old_conflict").unwrap();
            entry.sha1 = real_local_sha1.clone();
            entry.size = payload.len() as i64;
        }
        let matching_req = PtStageUploadRequest {
            attempt_id: 2703,
            ..normal_req
        };
        let matching_out = backend.stage_and_upload(&matching_req).await.unwrap();
        assert_eq!(matching_out.remote_path, planned_dir);
        let ok_snap = state
            .store
            .get_share_transfer_snapshot(matching_out.snapshot_id)
            .await
            .unwrap()
            .expect("matching SHA-1 Scheme B snapshot must exist");
        assert_eq!(ok_snap.share_code, "pt_direct:2703");
        assert!(ok_snap.files_json.contains("f_old_conflict"));
        assert!(ok_snap.files_json.contains(&real_local_sha1));
    }

    #[tokio::test]
    async fn wave27_d3_add_trial_torrent_already_exists_full_selection_unions_without_resume() {
        type SelectionCalls = Arc<Mutex<Vec<Vec<usize>>>>;
        type DetailFiles = Arc<Mutex<Vec<hexgate_sources::DownloaderFile>>>;

        struct FullSelAlreadyExistsMockDl {
            detail_files: DetailFiles,
            selection_calls: SelectionCalls,
            selection_ok: AtomicBool,
            resumed: Arc<Mutex<Vec<String>>>,
            deleted: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl DownloaderClient for FullSelAlreadyExistsMockDl {
            fn id(&self) -> &str {
                "qb-w27-full"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> Result<Vec<hexgate_sources::DownloaderTask>> {
                Ok(Vec::new())
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn add_url_with_options(
                &self,
                url: &str,
                _opts: &AddTorrentOptions,
            ) -> Result<hexgate_sources::downloaders::SubmitTorrentResult> {
                let ih = hexgate_sources::extract_magnet_info_hash(url).unwrap_or_default();
                Ok(hexgate_sources::downloaders::SubmitTorrentResult {
                    info_hash: ih,
                    name: "ExistingFullSeasonPack".into(),
                    already_exists: true,
                })
            }
            async fn get_task_detail(
                &self,
                hash: &str,
                _include_files: bool,
                _include_trackers: bool,
                _include_peers: bool,
            ) -> Result<Option<hexgate_sources::DownloaderTask>> {
                Ok(Some(hexgate_sources::DownloaderTask {
                    hash: hash.to_owned(),
                    info_hash: hash.to_owned(),
                    files: self.detail_files.lock().unwrap().clone(),
                    ..Default::default()
                }))
            }
            async fn set_file_selection(
                &self,
                _hash: &str,
                selected_indices: &[usize],
            ) -> Result<bool> {
                self.selection_calls
                    .lock()
                    .unwrap()
                    .push(selected_indices.to_vec());
                Ok(self.selection_ok.load(Ordering::SeqCst))
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, hashes: &[String]) -> Result<()> {
                self.resumed.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
            async fn delete(&self, hashes: &[String], _delete_files: bool) -> Result<()> {
                self.deleted.lock().unwrap().extend(hashes.iter().cloned());
                Ok(())
            }
        }

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let detail_files = Arc::new(Mutex::new(vec![
            hexgate_sources::DownloaderFile {
                index: 0,
                name: "S01E01.mkv".into(),
                size: 1_000_000,
                progress: 1.0,
                priority: 1,
                selected: true,
            },
            hexgate_sources::DownloaderFile {
                index: 1,
                name: "S01E02.mkv".into(),
                size: 1_000_000,
                progress: 0.0,
                priority: 0,
                selected: false,
            },
            hexgate_sources::DownloaderFile {
                index: 2,
                name: "S01E03.mkv".into(),
                size: 1_000_000,
                progress: 0.0,
                priority: 0,
                selected: false,
            },
        ]));
        let selection_calls = Arc::new(Mutex::new(Vec::new()));
        let resumed = Arc::new(Mutex::new(Vec::new()));
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let dl = Arc::new(FullSelAlreadyExistsMockDl {
            detail_files: detail_files.clone(),
            selection_calls: selection_calls.clone(),
            selection_ok: AtomicBool::new(true),
            resumed: resumed.clone(),
            deleted: deleted.clone(),
        });
        state.downloaders.insert("qb-w27-full".into(), dl.clone());

        let backend = ServerPtDeliveryBackend { state };
        let btih = "1122334455667788990011223344556677889900";
        let cand = ResourceCandidateRow {
            title: "ExistingFullSeasonPack".into(),
            download_url: String::new(),
            info_hash: btih.into(),
            ..Default::default()
        };

        // Case 1: selected.len() == total_files (3 == 3), so `paused_for_selection == false`,
        // yet `already_exists == true` has only file 0 selected -> MUST perform additive union [0, 1, 2]
        // without ever calling `resume` or `delete`.
        let res = backend
            .add_trial_torrent("qb-w27-full", &cand, &[0, 1, 2], 3)
            .await
            .unwrap();
        assert_eq!(res.info_hash, btih);
        assert!(res.already_exists);
        assert_eq!(
            *selection_calls.lock().unwrap(),
            vec![vec![0, 1, 2]],
            "already_exists with full selection must still union-select missing files"
        );
        assert!(
            resumed.lock().unwrap().is_empty(),
            "already_exists torrent must NEVER be resumed"
        );
        assert!(
            deleted.lock().unwrap().is_empty(),
            "already_exists torrent must NEVER be deleted"
        );

        // Case 2: Existing torrent has file 2 selected while caller passes selected=[0, 1] with
        // total_files=2 -> union must preserve file 2 (`[0, 1, 2]`), never deselecting it.
        {
            let mut f = detail_files.lock().unwrap();
            f[0].selected = false;
            f[1].selected = false;
            f[2].selected = true;
        }
        selection_calls.lock().unwrap().clear();
        let res2 = backend
            .add_trial_torrent("qb-w27-full", &cand, &[0, 1], 2)
            .await
            .unwrap();
        assert!(res2.already_exists);
        assert_eq!(*selection_calls.lock().unwrap(), vec![vec![0, 1, 2]]);
        assert!(resumed.lock().unwrap().is_empty());
        assert!(deleted.lock().unwrap().is_empty());

        // Case 3: Selection failure on already_exists must return Err and still NEVER delete or resume.
        dl.selection_ok.store(false, Ordering::SeqCst);
        let err = backend
            .add_trial_torrent("qb-w27-full", &cand, &[0, 1, 2], 3)
            .await;
        assert!(err.is_err());
        assert!(resumed.lock().unwrap().is_empty());
        assert!(
            deleted.lock().unwrap().is_empty(),
            "already_exists torrent must NEVER be deleted on selection failure"
        );
    }

    #[tokio::test]
    async fn wave27_d4_scheduler_pt_source_local_direct_and_api_key_keepalive_manual_only() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let state_dir = state.data_dir().join("plugins").join("state");

        // 1. Proxy resolution: explicit instance proxy > private/local URL ("direct") > global proxy
        let local_inst = PluginInstanceConfig {
            id: "pt-local-torznab".into(),
            name: "LocalProwlarr".into(),
            plugin_type: "torznab".into(),
            base_url: "http://127.0.0.1:9696/1/api".into(),
            token: "local-tz-key".into(),
            enabled: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_pt_instance_proxy(&local_inst, Some("http://127.0.0.1:7890")),
            "direct",
            "local/private PT base_url must bypass global proxy via direct"
        );

        let mut local_override = local_inst;
        local_override.extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://10.0.0.9:8080".into()),
        );
        assert_eq!(
            resolve_pt_instance_proxy(&local_override, Some("http://127.0.0.1:7890")),
            "http://10.0.0.9:8080",
            "explicit instance proxy_url must take precedence over local direct"
        );

        let public_inst = PluginInstanceConfig {
            id: "pt-public".into(),
            name: "PublicPT".into(),
            plugin_type: "pt".into(),
            base_url: "https://tracker.example.com".into(),
            token: "c_secure_uid=1".into(),
            enabled: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_pt_instance_proxy(&public_inst, Some("http://127.0.0.1:7890")),
            "",
            "public PT base_url without use_proxy must default to direct"
        );
        let public_inst_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..public_inst.clone()
        };
        assert_eq!(
            resolve_pt_instance_proxy(&public_inst_proxied, Some("http://127.0.0.1:7890")),
            "http://127.0.0.1:7890",
            "public PT base_url with use_proxy=true must inherit global proxy"
        );

        // 2. build_pt_source_from_instance forwards auth_type and forces manual_only on API-key sites
        let mut custom_api_inst = PluginInstanceConfig {
            id: "pt-nonpreset-apikey".into(),
            name: "CustomApiPT".into(),
            plugin_type: "pt".into(),
            base_url: "https://custom-api.example.com".into(),
            token: "secret-api-key-never-cookie".into(),
            enabled: true,
            ..Default::default()
        };
        custom_api_inst.extra.insert(
            "auth_type".into(),
            serde_yaml_ng::Value::String("apikey".into()),
        );
        let built_api = build_pt_source_from_instance(
            &state,
            &custom_api_inst,
            &state_dir,
            Some("http://127.0.0.1:7890"),
        )
        .expect("custom API-key PT source should build");
        assert_eq!(built_api.preset().effective_keepalive_mode(), "manual_only");
        assert!(!built_api.preset().supports_checkin());

        // 3. collect_changed_pt_cookie_instance_ids returns only newly created or cookie-updated PT IDs
        let mut updated_public = public_inst.clone();
        updated_public.token = "c_secure_uid=2".into();
        let created_pt = PluginInstanceConfig {
            id: "pt-new-site".into(),
            name: "NewSite".into(),
            plugin_type: "pt".into(),
            base_url: "https://new.example.com".into(),
            token: "c_secure_uid=9".into(),
            enabled: true,
            ..Default::default()
        };
        let changed_ids = collect_changed_pt_cookie_instance_ids(
            &[public_inst, custom_api_inst.clone()],
            &[updated_public, custom_api_inst, created_pt],
        );
        assert_eq!(changed_ids, vec!["pt-public", "pt-new-site"]);

        // 4. run_pt_keepalive_sweep_inner treats non-preset API-key (`apikey`/`token`) and `torznab`
        //    instances as `manual_only`, making ZERO HTTP requests and never sending `inst.token` as Cookie.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((_sock, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
            }
        });
        let local_base = format!("http://{addr}");

        {
            let mut cfg = state.config.write();
            let mut api_site = PluginInstanceConfig {
                id: "pt-sweep-apikey".into(),
                name: "SweepApiKey".into(),
                plugin_type: "pt".into(),
                base_url: local_base.clone(),
                token: "never-send-as-cookie-1".into(),
                enabled: true,
                ..Default::default()
            };
            api_site.extra.insert(
                "auth_type".into(),
                serde_yaml_ng::Value::String("apikey".into()),
            );
            api_site
                .extra
                .insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));
            api_site
                .extra
                .insert("auto_checkin".into(), serde_yaml_ng::Value::Bool(true));

            let mut token_site = PluginInstanceConfig {
                id: "pt-sweep-token".into(),
                name: "SweepToken".into(),
                plugin_type: "pt".into(),
                base_url: local_base.clone(),
                token: "never-send-as-cookie-2".into(),
                enabled: true,
                ..Default::default()
            };
            token_site.extra.insert(
                "auth_type".into(),
                serde_yaml_ng::Value::String("token".into()),
            );
            token_site
                .extra
                .insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));

            let mut tz_site = PluginInstanceConfig {
                id: "pt-sweep-torznab".into(),
                name: "SweepTorznab".into(),
                plugin_type: "torznab".into(),
                base_url: local_base,
                token: "never-send-as-cookie-3".into(),
                enabled: true,
                ..Default::default()
            };
            tz_site
                .extra
                .insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));

            cfg.plugins.instances = vec![api_site, token_site, tz_site];
        }

        let (ka_runs, ck_runs) = run_pt_keepalive_sweep(&state).await;
        server_task.abort();

        assert_eq!(ka_runs, 0, "API-key and torznab instances must not run keepalive");
        assert_eq!(ck_runs, 0, "API-key and torznab instances must not run auto checkin");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "zero HTTP requests should be sent for API-key/torznab sites"
        );
        let raw_ka = state
            .store
            .get_internal_state_json(STATE_KEY_PT_KEEPALIVE)
            .await
            .unwrap()
            .unwrap();
        let ka_json: Value = serde_json::from_str(&raw_ka).unwrap();
        assert_eq!(ka_json["last_summary"]["manual_only"], 3);
    }

    #[tokio::test]
    async fn load_pt_keepalive_persisted_state_migrates_legacy_go_json_file() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let legacy_path = state.data_dir().join("pt_keepalive_state.json");
        std::fs::create_dir_all(state.data_dir()).unwrap();
        let legacy_json = json!({
            "version": 1,
            "updated_at": "2026-04-01T08:00:00Z",
            "sites": {
                "pt-audiences": {
                    "instance_id": "pt-audiences",
                    "name": "Audiences",
                    "last_keepalive_status": "ok",
                    "last_checkin_status": "checked_in",
                    "last_checkin_date": "2026-04-01",
                    "checkin_streak": 7
                }
            }
        });
        std::fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&legacy_json).unwrap(),
        )
        .unwrap();

        let loaded = load_pt_keepalive_persisted_state(&state).await;
        let site = loaded
            .sites
            .get("pt-audiences")
            .expect("legacy Go pt_keepalive_state.json site must be migrated");
        assert_eq!(site.last_keepalive_status, "ok");
        assert_eq!(site.last_checkin_status, "checked_in");
        assert_eq!(site.last_checkin_date, "2026-04-01");
        assert_eq!(site.checkin_streak, 7);

        // Must be persisted into SQLite so removing the legacy file still preserves state.
        std::fs::remove_file(&legacy_path).unwrap();
        let persisted = state
            .store
            .get_internal_state_json(STATE_KEY_PT_KEEPALIVE)
            .await
            .unwrap()
            .expect("migrated keepalive state must be saved in SQLite");
        let parsed: Value = serde_json::from_str(&persisted).unwrap();
        assert_eq!(
            parsed["sites"]["pt-audiences"]["last_checkin_status"],
            json!("checked_in")
        );
    }
}
