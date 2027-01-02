use std::{
    collections::{HashMap, HashSet},
    fmt, io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

/// A plugin-backed Emby route must answer inside a normal HTTP request budget.
const EMBY_ROUTE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Map, Value, json};
use tokio::{
    fs,
    io::AsyncWriteExt,
    sync::{Mutex, RwLock, Semaphore},
};
use uuid::Uuid;

use crate::network::is_public_address;
use crate::{
    application::provider_cache::ProviderResponseCache,
    application::settings::login_background_plugin_id,
    application::{
        login_background_assets::{
            LoginBackgroundAssetError, LoginBackgroundAssetStore, StoredLoginBackgroundAsset,
        },
        plugin_protocol::{
            ALLOWED_SUBTITLE_FORMATS, CHAPTER_DETECT_CAPABILITY, CHAPTER_DETECT_METHOD,
            CHAPTER_FINGERPRINT_POINT_DURATION_TICKS, CHAPTER_FINGERPRINT_SAMPLE_RATE,
            CHAPTER_LOOKUP_CAPABILITY, CHAPTER_LOOKUP_METHOD,
            CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES, ChapterDetectRpcRequest, ChapterDetectRpcResult,
            ChapterLookupRpcRequest, ChapterLookupRpcResult, DANMAKU_FETCH_CAPABILITY,
            DANMAKU_FETCH_METHOD, DANMAKU_MATCH_CAPABILITY, DANMAKU_MATCH_METHOD,
            DANMAKU_SEARCH_CAPABILITY, DANMAKU_SEARCH_METHOD, DanmakuFetchResult,
            DanmakuFetchRpcRequest, DanmakuMatchRpcRequest, DanmakuMatchRpcResult,
            DanmakuMatchStatus, DanmakuSearchResult, DanmakuSearchRpcRequest,
            EMBY_MIGRATION_CAPABILITY, EVENT_DISPATCH_METHOD, EventDispatchRpcRequest,
            HTTP_PUBLIC_WEBHOOK_CAPABILITY, IP_LOCATION_CAPABILITY, IpLocationRpcRequest,
            IpLocationRpcResult, LOGIN_BACKGROUND_GET_CAPABILITY, LOGIN_BACKGROUND_GET_METHOD,
            LUX_EDITION_HEXGATE, LUX_EDITION_STANDARD, LoginBackgroundRpcResult,
            MAX_SUBTITLE_BYTES, MEDIA_PROBE_CACHE_MISS_ERROR_CODE, MEDIA_PROBE_CAPABILITY,
            MEDIA_PROBE_REPORT_CAPABILITY, MEDIA_PROBE_REPORT_METHOD, METADATA_SEARCH_CAPABILITY,
            MediaProbeReportRpcRequest, MediaProbeRpcResult, MediaProbeRpcStream,
            MediaProbeRpcStreamType, NOTIFICATION_SEND_CAPABILITY, NOTIFICATION_SEND_METHOD,
            NotificationSendRpcResult, PLUGIN_API_VERSION, PLUGIN_API_VERSION_V2,
            PLUGIN_API_VERSION_V3, PLUGIN_CATEGORY_MEDIA, PLUGIN_CATEGORY_MIGRATION,
            PLUGIN_CATEGORY_NETWORK, PLUGIN_CATEGORY_NOTIFICATION, PLUGIN_CATEGORY_SCRAPER,
            PLUGIN_CATEGORY_UTILITY, PLUGIN_TYPE_CHAPTER_DETECTOR, PLUGIN_TYPE_DANMAKU,
            PLUGIN_TYPE_DATA_MIGRATION, PLUGIN_TYPE_GENERAL, PLUGIN_TYPE_IP_LOCATION,
            PLUGIN_TYPE_LOGIN_BACKGROUND, PLUGIN_TYPE_MEDIA_PROBE, PLUGIN_TYPE_NOTIFICATION,
            PLUGIN_TYPE_STRM_RESOLVER, PLUGIN_TYPE_SUBTITLE, PLUGIN_UI_MOUNT_ADMIN_NAV,
            PLUGIN_UI_MOUNT_ADMIN_USER_DETAIL, PLUGIN_UI_MOUNT_PUBLIC_PAGE,
            PLUGIN_UI_MOUNT_USER_PORTAL_NAV, PluginConfigField, PluginConfigOption,
            PluginEmbyRouteRequest, PluginEmbyRouteResponse, PluginPublicWebhook, PluginUiMount,
            PluginUiPanelConfig, QUOTA_BALANCE_METHOD, QUOTA_CHARGE_HOOK_CAPABILITY,
            QUOTA_COMMIT_METHOD, QUOTA_REFUND_METHOD, QUOTA_RESERVE_METHOD, QuotaBalanceRpcRequest,
            QuotaBalanceRpcResult, QuotaCommitRpcRequest, QuotaCommitRpcResult,
            QuotaRefundRpcRequest, QuotaRefundRpcResult, QuotaReserveRpcRequest,
            QuotaReserveRpcResult, SECRET_CONFIG_FIELD_KEY, STRM_RESOLVE_CAPABILITY,
            STRM_RESOLVE_METHOD, SUBTITLE_DOWNLOAD_CAPABILITY, SUBTITLE_DOWNLOAD_METHOD,
            SUBTITLE_SEARCH_CAPABILITY, SUBTITLE_SEARCH_METHOD, StrmResolveRpcRequest,
            StrmResolveRpcResult, StrmResolveStatus, SubtitleDownloadRpcRequest,
            SubtitleDownloadRpcResult, SubtitleSearchRpcRequest, SubtitleSearchRpcResult,
            TASK_CANCEL_METHOD, TASK_RUN_METHOD, TASKS_RUN_CAPABILITY, TaskCancelRpcRequest,
            TaskCancelRpcResult, TaskRunRpcRequest, UI_PANEL_CAPABILITY,
            declares_danmaku_manual_match, is_plugin_custom_task_type,
            is_valid_login_background_asset_id,
        },
        plugin_runtime::{
            DiscoveredPlugin, PluginCatalog, PluginHealthReport, PluginLogEntry,
            PluginRuntimeError, PluginSupervisor,
        },
        plugin_store::{
            PluginStore, PluginStoreEntry, PluginStoreError, PluginStoreIndex, is_newer_version,
            merge_catalogs,
        },
        probe::{MediaProbeResult, MediaStreamResult, StreamType},
        schedule::{
            DEFAULT_CHAPTER_DETECTION_SCHEDULE, DEFAULT_DANMAKU_MATCH_SCHEDULE,
            DEFAULT_ONLINE_CHAPTER_DETECTION_SCHEDULE, DEFAULT_STRM_MEDIA_INFO_SCHEDULE,
            RATINGS_SYNC_TASK_TYPE, validate_cron,
        },
        strm_target::{StrmTargetKind, classify_strm_target},
    },
    domain::ids::LibraryId,
    storage::{Database, StorageError, StoredLibrary},
};
use tokio::sync::Notify;

pub const MEDIA_INFO_PLUGIN_ID: &str = "org.lux.strm-media-info";
pub const CHAPTER_DETECTOR_PLUGIN_ID: &str = "org.lux.intro-outro-detector";
const THEINTRODB_CHAPTER_SOURCE_ID: &str = "org.lux.theintrodb-chapter-source";
pub const MEDIA_INFO_LEGACY_PLUGIN_ID: &str = "org.lux.media-info";
pub const IP_HIOFD_PLUGIN_ID: &str = "org.lux.ip-hiofd";
pub const IP138_PLUGIN_ID: &str = "org.lux.qoo-ip138";
pub const DANMAKU_PLUGIN_ID: &str = "org.lux.danmaku";
pub const EMBY_MIGRATION_PLUGIN_ID: &str = "org.lux.emby-migration";
pub const TMDB_PLUGIN_ID: &str = "org.lux.tmdb";
pub const BUNDLED_PLUGINS_DIR_ENV: &str = "LUX_BUNDLED_PLUGINS_DIR";
const DEFAULT_BUNDLED_PLUGINS_DIR: &str = "/usr/local/share/lux/bundled-plugins";
const CONFIG_SOURCE_NONE: &str = "NONE";
const CONFIG_SOURCE_PLUGIN: &str = "PLUGIN_CONFIG";
const PLUGIN_CONFIG_DIR: &str = "plugin-config";
const MEDIA_INFO_EXISTING_INFO_POLICY_KEY: &str = "existingInfoPolicy";
const MEDIA_INFO_EXISTING_INFO_POLICY_SKIP: &str = "SKIP";
const MEDIA_INFO_EXISTING_INFO_POLICY_OVERWRITE: &str = "OVERWRITE";
/// Must exceed the plugin's own worst case (ffprobe 30s + duration ffprobe 30s + ffmpeg 60s) so the
/// plugin reports its classified error instead of being killed mid-probe by the host.
const MEDIA_PROBE_CALL_TIMEOUT: Duration = Duration::from_secs(130);
const STRM_RESOLVE_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MEDIA_PROBE_THUMBNAIL_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_STRM_THUMBNAIL_POSITION_PERCENT: i64 = 30;
pub const MIN_STRM_THUMBNAIL_POSITION_PERCENT: i64 = 1;
pub const MAX_STRM_THUMBNAIL_POSITION_PERCENT: i64 = 99;
const LOGIN_BACKGROUND_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
const LOGIN_BACKGROUND_REFRESH_AFTER: i64 = 24 * 60 * 60;
const LOGIN_BACKGROUND_CACHE_MAX_AGE: i64 = 48 * 60 * 60;
const LOGIN_BACKGROUND_RETRY_BASE: i64 = 60;
const LOGIN_BACKGROUND_RETRY_MAX: i64 = 6 * 60 * 60;
const PLUGIN_ICON_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_CACHED_PLUGIN_ICONS: usize = 128;
const PLUGIN_STORE_INDEX_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// Short TTL for skipping per-call `stat()` on warm plugin config and availability cache hits.
/// Intra-instance mutations still invalidate synchronously via `config_generation`.
const PLUGIN_CONFIG_STAT_TTL: Duration = Duration::from_secs(2);
/// In-memory TTL for validated login-background payloads and selected custom asset IDs.
const LOGIN_BACKGROUND_RESULT_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginIconAsset {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
}

#[derive(Clone)]
pub(super) struct CachedPluginIcon {
    pub(super) source_url: String,
    pub(super) loaded_at: Instant,
    pub(super) asset: PluginIconAsset,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaInfoSettings {
    pub library_ids: Vec<LibraryId>,
    pub concurrency: i64,
    pub include_ready: bool,
    pub write_sidecars: bool,
    pub media_info_enabled: bool,
    pub thumbnail_enabled: bool,
    pub thumbnail_position_percent: i64,
    pub schedule: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DanmakuSettings {
    pub library_ids: Vec<String>,
    pub match_original_filename: bool,
    pub match_simplified_traditional_titles: bool,
    pub match_english_title: bool,
    pub concurrency: i64,
    pub overwrite: bool,
    pub schedule: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChapterDetectorSettings {
    pub concurrency: i64,
    pub intro_window_seconds: i64,
    pub credits_window_seconds: i64,
    pub match_threshold: u32,
    pub schedule: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaProbeOutput {
    pub media: MediaProbeResult,
    pub thumbnail_jpeg: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug)]
struct LoginBackgroundRefreshFailure {
    attempts: u8,
    retry_at: i64,
    code: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileMetaStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileMetaStamp {
    pub(super) fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
                ino: metadata.ino(),
                ctime: metadata.ctime(),
                ctime_nsec: metadata.ctime_nsec(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ConfigFileStamp {
    pub(super) primary: Option<FileMetaStamp>,
    pub(super) legacy: Option<FileMetaStamp>,
}

#[derive(Clone)]
pub(super) struct CachedPluginConfig {
    pub(super) loaded_at: Instant,
    pub(super) config_generation: u64,
    pub(super) stamp: ConfigFileStamp,
    pub(super) values: Arc<Map<String, Value>>,
}

#[derive(Clone)]
pub(super) struct CachedLoginBackgroundResult {
    pub(super) loaded_at: Instant,
    pub(super) login_background_generation: u64,
    pub(super) installation_generation: u64,
    pub(super) config_generation: u64,
    pub(super) result: LoginBackgroundRpcResult,
}

#[derive(Clone)]
pub(super) struct CachedCustomLoginBackgroundAsset {
    pub(super) loaded_at: Instant,
    pub(super) login_background_generation: u64,
    pub(super) installation_generation: u64,
    pub(super) config_generation: u64,
    pub(super) asset_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PluginAvailability {
    pub(super) configured: bool,
    pub(super) available: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CachedPluginAvailability {
    pub(super) loaded_at: Instant,
    pub(super) config_generation: u64,
    pub(super) installation_generation: u64,
    pub(super) grants_generation: u64,
    pub(super) config_stamp: Option<ConfigFileStamp>,
    pub(super) availability: PluginAvailability,
}

/// Bounded TTL for cached `installed_plugins` status, host API grants, and availability so
/// multi-instance or out-of-band database edits become visible quickly while intra-instance writes
/// invalidate synchronously.
const PLUGIN_RUNTIME_CACHE_TTL: Duration = Duration::from_secs(5);

/// Revision-invalidated cache shared between [`PluginService`] and [`host_api::PluginHostApiHandler`].
///
/// Every entry is validated against a monotonic generation counter so an in-flight DB/disk read
/// started before a mutation can never overwrite newer invalidated state.
#[derive(Default)]
pub(crate) struct PluginRuntimeCache {
    pub(super) installation_generation: u64,
    pub(super) installation_statuses: HashMap<String, (Instant, Option<bool>)>,
    pub(super) grants_generation: u64,
    pub(super) granted_host_api: HashMap<String, (Instant, Arc<[String]>)>,
    pub(super) config_generation: u64,
    pub(super) config_values: HashMap<String, CachedPluginConfig>,
    pub(super) availabilities: HashMap<String, CachedPluginAvailability>,
    pub(super) login_background_generation: u64,
    pub(super) login_background_results: HashMap<String, CachedLoginBackgroundResult>,
    pub(super) selected_custom_login_background_asset_id: Option<CachedCustomLoginBackgroundAsset>,
    pub(super) scraper_backoff: Arc<crate::application::scraper::ScraperBackoffRegistry>,
}

impl PluginRuntimeCache {
    pub(super) fn get_installation_status(&self, plugin_id: &str) -> Option<Option<bool>> {
        self.installation_statuses
            .get(plugin_id)
            .and_then(|(loaded_at, status)| {
                (loaded_at.elapsed() < PLUGIN_RUNTIME_CACHE_TTL).then_some(*status)
            })
    }

    pub(super) fn insert_installation_status(
        &mut self,
        plugin_id: String,
        status: Option<bool>,
        observed_generation: u64,
    ) {
        if self.installation_generation == observed_generation {
            self.installation_statuses
                .insert(plugin_id, (Instant::now(), status));
        }
    }

    pub(super) fn get_granted_host_api(&self, plugin_id: &str) -> Result<Arc<[String]>, u64> {
        match self.granted_host_api.get(plugin_id) {
            Some((loaded_at, grants)) if loaded_at.elapsed() < PLUGIN_RUNTIME_CACHE_TTL => {
                Ok(Arc::clone(grants))
            }
            _ => Err(self.grants_generation),
        }
    }

    pub(super) fn insert_granted_host_api(
        &mut self,
        plugin_id: String,
        grants: Arc<[String]>,
        observed_generation: u64,
    ) {
        if self.grants_generation == observed_generation {
            self.granted_host_api
                .insert(plugin_id, (Instant::now(), grants));
        }
    }

    /// Returns a warm cached availability without `stat()`ing disk while the entry is still
    /// inside `ttl` and matches all current generation counters.
    pub(super) fn get_fresh_availability_without_stat(
        &self,
        plugin_id: &str,
        ttl: Duration,
    ) -> Option<PluginAvailability> {
        let cached = self.availabilities.get(plugin_id)?;
        if cached.loaded_at.elapsed() < ttl
            && cached.config_generation == self.config_generation
            && cached.installation_generation == self.installation_generation
            && cached.grants_generation == self.grants_generation
        {
            Some(cached.availability)
        } else {
            None
        }
    }

    pub(super) fn get_availability(
        &self,
        plugin_id: &str,
        config_stamp: Option<ConfigFileStamp>,
    ) -> Result<PluginAvailability, (u64, u64, u64)> {
        if let Some(cached) = self.availabilities.get(plugin_id)
            && cached.loaded_at.elapsed() < PLUGIN_RUNTIME_CACHE_TTL
            && cached.config_generation == self.config_generation
            && cached.installation_generation == self.installation_generation
            && cached.grants_generation == self.grants_generation
            && cached.config_stamp == config_stamp
        {
            return Ok(cached.availability);
        }
        Err((
            self.config_generation,
            self.installation_generation,
            self.grants_generation,
        ))
    }

    /// Refreshes `loaded_at` on a cached availability entry whose on-disk config stamp did not
    /// change across a stat revalidation.
    pub(super) fn touch_availability(
        &mut self,
        plugin_id: &str,
        config_stamp: Option<ConfigFileStamp>,
        observed_generations: (u64, u64, u64),
    ) {
        let (config_generation, installation_generation, grants_generation) = observed_generations;
        if self.config_generation == config_generation
            && self.installation_generation == installation_generation
            && self.grants_generation == grants_generation
            && let Some(cached) = self.availabilities.get_mut(plugin_id)
            && cached.config_stamp == config_stamp
        {
            cached.loaded_at = Instant::now();
        }
    }

    #[cfg(test)]
    pub(super) fn expire_config_stat_ttl_for_test(&mut self) {
        let aged = Instant::now()
            .checked_sub(PLUGIN_CONFIG_STAT_TTL + Duration::from_millis(50))
            .unwrap_or_else(Instant::now);
        for cached in self.availabilities.values_mut() {
            cached.loaded_at = aged;
        }
        for cached in self.config_values.values_mut() {
            cached.loaded_at = aged;
        }
    }

    pub(super) fn insert_availability(
        &mut self,
        plugin_id: String,
        availability: PluginAvailability,
        config_stamp: Option<ConfigFileStamp>,
        observed_generations: (u64, u64, u64),
    ) {
        let (config_generation, installation_generation, grants_generation) = observed_generations;
        if self.config_generation == config_generation
            && self.installation_generation == installation_generation
            && self.grants_generation == grants_generation
        {
            self.availabilities.insert(
                plugin_id,
                CachedPluginAvailability {
                    loaded_at: Instant::now(),
                    config_generation,
                    installation_generation,
                    grants_generation,
                    config_stamp,
                    availability,
                },
            );
        }
    }

    pub(super) fn get_login_background_result(
        &self,
        plugin_id: &str,
    ) -> Result<LoginBackgroundRpcResult, (u64, u64, u64)> {
        if let Some(cached) = self.login_background_results.get(plugin_id)
            && cached.loaded_at.elapsed() < LOGIN_BACKGROUND_RESULT_CACHE_TTL
            && cached.login_background_generation == self.login_background_generation
            && cached.installation_generation == self.installation_generation
            && cached.config_generation == self.config_generation
        {
            return Ok(cached.result.clone());
        }
        Err((
            self.login_background_generation,
            self.installation_generation,
            self.config_generation,
        ))
    }

    pub(super) fn insert_login_background_result(
        &mut self,
        plugin_id: String,
        result: LoginBackgroundRpcResult,
        observed_generations: (u64, u64, u64),
    ) {
        let (login_background_generation, installation_generation, config_generation) =
            observed_generations;
        if self.login_background_generation == login_background_generation
            && self.installation_generation == installation_generation
            && self.config_generation == config_generation
        {
            self.login_background_results.insert(
                plugin_id,
                CachedLoginBackgroundResult {
                    loaded_at: Instant::now(),
                    login_background_generation,
                    installation_generation,
                    config_generation,
                    result,
                },
            );
        }
    }

    pub(super) fn get_selected_custom_login_background_asset_id(
        &self,
    ) -> Result<Option<String>, (u64, u64, u64)> {
        if let Some(cached) = self.selected_custom_login_background_asset_id.as_ref()
            && cached.loaded_at.elapsed() < LOGIN_BACKGROUND_RESULT_CACHE_TTL
            && cached.login_background_generation == self.login_background_generation
            && cached.installation_generation == self.installation_generation
            && cached.config_generation == self.config_generation
        {
            return Ok(cached.asset_id.clone());
        }
        Err((
            self.login_background_generation,
            self.installation_generation,
            self.config_generation,
        ))
    }

    pub(super) fn insert_selected_custom_login_background_asset_id(
        &mut self,
        asset_id: Option<String>,
        observed_generations: (u64, u64, u64),
    ) {
        let (login_background_generation, installation_generation, config_generation) =
            observed_generations;
        if self.login_background_generation == login_background_generation
            && self.installation_generation == installation_generation
            && self.config_generation == config_generation
        {
            self.selected_custom_login_background_asset_id =
                Some(CachedCustomLoginBackgroundAsset {
                    loaded_at: Instant::now(),
                    login_background_generation,
                    installation_generation,
                    config_generation,
                    asset_id,
                });
        }
    }

    pub(super) fn invalidate_login_background(&mut self, plugin_id: Option<&str>) {
        self.login_background_generation = self.login_background_generation.wrapping_add(1);
        self.selected_custom_login_background_asset_id = None;
        match plugin_id {
            Some(plugin_id) => {
                self.login_background_results.remove(plugin_id);
            }
            None => {
                self.login_background_results.clear();
            }
        }
    }

    pub(super) fn invalidate_installation_and_grants(&mut self, plugin_id: Option<&str>) {
        self.installation_generation = self.installation_generation.wrapping_add(1);
        self.grants_generation = self.grants_generation.wrapping_add(1);
        self.selected_custom_login_background_asset_id = None;
        self.scraper_backoff.clear(plugin_id);
        match plugin_id {
            Some(plugin_id) => {
                self.installation_statuses.remove(plugin_id);
                self.granted_host_api.remove(plugin_id);
                self.availabilities.remove(plugin_id);
                self.availabilities.remove(IP138_PLUGIN_ID);
                self.login_background_results.remove(plugin_id);
            }
            None => {
                self.installation_statuses.clear();
                self.granted_host_api.clear();
                self.availabilities.clear();
                self.login_background_results.clear();
            }
        }
    }

    pub(super) fn invalidate_config(&mut self, plugin_id: Option<&str>) {
        self.config_generation = self.config_generation.wrapping_add(1);
        self.selected_custom_login_background_asset_id = None;
        self.scraper_backoff.clear(plugin_id);
        match plugin_id {
            Some(plugin_id) => {
                self.config_values.remove(plugin_id);
                self.availabilities.remove(plugin_id);
                self.login_background_results.remove(plugin_id);
            }
            None => {
                self.config_values.clear();
                self.availabilities.clear();
                self.login_background_results.clear();
            }
        }
    }

    pub(super) fn invalidate_all(&mut self) {
        self.invalidate_installation_and_grants(None);
        self.invalidate_config(None);
        self.invalidate_login_background(None);
    }
}

/// Returns `true` if `value` serializes to valid JSON within `limit` bytes without allocating a
/// buffer for the serialized output.
pub(super) fn json_encoded_size_within<T: serde::Serialize + ?Sized>(
    value: &T,
    limit: usize,
) -> bool {
    crate::application::plugin_protocol::json_encoded_size_within(value, limit)
}

type StoreIndexCacheCell = Arc<RwLock<Option<(Instant, Arc<PluginStoreIndex>)>>>;

#[derive(Clone)]
pub struct PluginService {
    database: Database,
    config_dir: PathBuf,
    metadata_dir: PathBuf,
    bundled_plugins_dir: PathBuf,
    proxy_url: Option<String>,
    catalog: Arc<RwLock<Arc<PluginCatalog>>>,
    runtime_cache: Arc<RwLock<PluginRuntimeCache>>,
    catalog_refresh_lock: Arc<Mutex<()>>,
    scraper_client_revision: Arc<AtomicU64>,
    dynamic_plugin_config_update_lock: Arc<Mutex<()>>,
    supervisor: PluginSupervisor,
    builtin_logs: Arc<builtin::BuiltinPluginLogBuffer>,
    store: Option<PluginStore>,
    store_index_cache: StoreIndexCacheCell,
    store_index_fetch_lock: Arc<Mutex<()>>,
    icon_cache: Arc<Mutex<HashMap<String, CachedPluginIcon>>>,
    provider_cache: ProviderResponseCache,
    login_background_refresh_notify: Arc<Notify>,
    /// Stop handle of the login-background refresh loop; empty before it starts (and in tests that
    /// deliberately build a service without it).
    login_background_refresh_worker: crate::application::background_loop::BackgroundLoopHandle,
    login_background_refresh_failures: Arc<Mutex<HashMap<String, LoginBackgroundRefreshFailure>>>,
    login_background_asset_upload_lock: Arc<Mutex<()>>,
    /// Deadline for one danmaku plugin RPC. Production keeps the supervisor default; tests lower
    /// it so the timeout path does not have to wait the full 30 s.
    danmaku_call_timeout: Duration,
    task_tracker: Arc<host_api::PluginTaskTracker>,
    host_api_handler: Arc<host_api::PluginHostApiHandler>,
    event_dispatch_semaphore: Arc<Semaphore>,
    probe_report_semaphore: Arc<Semaphore>,
    hexgate: Arc<std::sync::RwLock<Option<crate::application::hexgate::EmbeddedHexgateHandle>>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginTaskRunHandle {
    pub run_id: String,
    pub plugin_id: String,
    pub task_type: String,
    pub owner_id: String,
}

#[derive(Debug)]
pub enum PluginTaskStartError {
    AlreadyActive,
    Unavailable,
    Unsupported,
    Storage(StorageError),
}

impl_display_error! {
    PluginTaskStartError {
        Self::AlreadyActive => "plugin task is already running";
        Self::Unavailable => "plugin task is unavailable";
        Self::Unsupported => "plugin task is unsupported";
        Self::Storage(error) => delegate(error);
    }
    from {
        StorageError => Storage,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginEmbyRouteTarget {
    pub plugin_id: String,
    pub rpc_method: String,
    pub capabilities: Vec<String>,
}

#[derive(Debug)]
pub struct PluginPage {
    pub edition: String,
    pub plugins: Vec<PluginView>,
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
}

#[derive(Clone, Debug)]
pub struct ChapterSourcePage {
    pub sources: Vec<ChapterSourceView>,
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
}

#[derive(Clone, Debug)]
pub struct ChapterSourceView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    pub capabilities: Vec<String>,
    pub lookup: bool,
    pub supported_media_source_kinds: Vec<String>,
}

#[derive(Debug)]
pub struct PluginInstall {
    pub plugin: PluginView,
    pub was_installed: bool,
}

#[derive(Clone, Debug)]
pub struct PluginView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon_url: Option<String>,
    pub category: String,
    pub api_version: u32,
    pub version: Option<String>,
    pub runtime: Option<String>,
    pub provider_key: Option<String>,
    pub compatible_editions: Vec<String>,
    pub compatible: bool,
    pub capabilities: Vec<String>,
    pub has_ui_panel: bool,
    pub ui_panel: Option<PluginUiPanelConfig>,
    pub ui_mounts: Vec<PluginUiMount>,
    pub public_webhooks: Vec<PluginPublicWebhook>,
    pub subscribed_events: Vec<String>,
    pub declared_network_permissions: Vec<String>,
    pub declared_host_api: Vec<String>,
    pub granted_host_api: Vec<String>,
    pub requires_permission_approval: bool,
    pub status: String,
    pub running: bool,
    pub last_error: Option<String>,
    pub installed: bool,
    pub enabled: bool,
    pub configured: bool,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub configurable: bool,
    pub config_fields: Vec<PluginConfigField>,
    /// Credential metadata for notification plugins: the target secret field declared by the
    /// manifest. It is deliberately kept out of `config_fields`, because the value belongs to one
    /// notification destination instead of the plugin's own configuration.
    pub secret_field: Option<PluginConfigField>,
    pub config_source: String,
    pub config_values: serde_json::Map<String, Value>,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub builtin: bool,
    pub uninstallable: bool,
}

#[derive(Debug)]
pub enum PluginServiceError {
    UnknownPlugin(String),
    Unavailable(String),
    /// The installed plugin does not declare the capability the host asked for.
    Unsupported(&'static str),
    /// The host refused the caller's request before reaching the plugin. The payload is host-owned
    /// text, so it never carries an upstream address, token or user input.
    InvalidRequest(&'static str),
    InvalidConfig,
    /// Enabling this plugin requires explicit admin confirmation of its declared `permissions.hostApi`.
    PermissionApprovalRequired(Vec<String>),
    BuiltinPluginCannotBeUninstalled(String),
    IncompatibleEdition {
        plugin_id: String,
        current_edition: String,
        required_editions: Vec<String>,
    },
    NoUpdate,
    InvalidResponse,
    ImageAsset(LoginBackgroundAssetError),
    ConfigIo(io::Error),
    Runtime(PluginRuntimeError),
    Store(PluginStoreError),
    Storage(StorageError),
}

impl fmt::Display for PluginServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownPlugin(plugin_id) => write!(formatter, "unknown plugin: {plugin_id}"),
            Self::Unavailable(plugin_id) => {
                write!(formatter, "plugin is unavailable: {plugin_id}")
            }
            Self::Unsupported(capability) => {
                write!(
                    formatter,
                    "plugin capability is not supported: {capability}"
                )
            }
            Self::InvalidRequest(reason) => {
                write!(formatter, "invalid plugin request: {reason}")
            }
            Self::InvalidConfig => formatter.write_str("invalid plugin configuration"),
            Self::PermissionApprovalRequired(required) => write!(
                formatter,
                "explicit admin approval is required for hostApi permissions: {}",
                required.join(", ")
            ),
            Self::BuiltinPluginCannotBeUninstalled(plugin_id) => {
                write!(
                    formatter,
                    "built-in plugin cannot be uninstalled: {plugin_id}"
                )
            }
            Self::IncompatibleEdition {
                plugin_id,
                current_edition,
                required_editions,
            } => write!(
                formatter,
                "plugin {plugin_id} is incompatible with edition {current_edition} (requires {})",
                required_editions.join(", ")
            ),
            Self::NoUpdate => formatter.write_str("plugin is already up to date"),
            Self::InvalidResponse => formatter.write_str("plugin returned an invalid response"),
            Self::ImageAsset(error) => error.fmt(formatter),
            Self::ConfigIo(error) => write!(formatter, "plugin configuration IO error: {error}"),
            Self::Runtime(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for PluginServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConfigIo(error) => Some(error),
            Self::Runtime(error) => Some(error),
            Self::Store(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::ImageAsset(error) => Some(error),
            Self::UnknownPlugin(_)
            | Self::Unavailable(_)
            | Self::Unsupported(_)
            | Self::InvalidRequest(_)
            | Self::InvalidConfig
            | Self::PermissionApprovalRequired(_)
            | Self::BuiltinPluginCannotBeUninstalled(_)
            | Self::IncompatibleEdition { .. }
            | Self::NoUpdate
            | Self::InvalidResponse => None,
        }
    }
}

/// Maximum length of a client User-Agent forwarded to the media-info plugin.
///
/// The value is echoed verbatim, never trimmed or normalized, because providers that bind a link
/// to the requesting UA compare it byte for byte.
pub(crate) const MAX_MEDIA_PROBE_USER_AGENT_LEN: usize = 1024;

/// Whether a client User-Agent can be forwarded verbatim.
///
/// Control characters are rejected because the value ends up as an ffprobe argv entry, and the
/// length bound keeps a hostile client from inflating every probe request.
pub(crate) fn valid_media_probe_user_agent(user_agent: &str) -> bool {
    !user_agent.is_empty()
        && user_agent.len() <= MAX_MEDIA_PROBE_USER_AGENT_LEN
        && !user_agent.chars().any(char::is_control)
}

fn valid_media_probe_content_sha1(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn valid_media_probe_sha1_40(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_uppercase())
}

fn media_probe_params(
    url: &str,
    include_media_info: bool,
    include_thumbnail: bool,
    thumbnail_position_percent: i64,
    user_agent: Option<&str>,
    content_sha1: Option<&str>,
    source_size: Option<i64>,
) -> serde_json::Value {
    media_probe_params_with_mode(
        url,
        include_media_info,
        include_thumbnail,
        thumbnail_position_percent,
        user_agent,
        content_sha1,
        source_size,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn media_probe_params_with_mode(
    url: &str,
    include_media_info: bool,
    include_thumbnail: bool,
    thumbnail_position_percent: i64,
    user_agent: Option<&str>,
    content_sha1: Option<&str>,
    source_size: Option<i64>,
    cache_only: bool,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "url": url,
        "includeMediaInfo": include_media_info,
        "includeThumbnail": include_thumbnail,
        "thumbnailPositionPercent": thumbnail_position_percent,
    });
    if let Some(object) = params.as_object_mut() {
        if cache_only {
            object.insert("cacheOnly".to_owned(), serde_json::Value::Bool(true));
        }
        if let Some(user_agent) = user_agent.filter(|value| valid_media_probe_user_agent(value)) {
            object.insert(
                "userAgent".to_owned(),
                serde_json::Value::String(user_agent.to_owned()),
            );
        }
        if let Some(sha1) = content_sha1.and_then(valid_media_probe_content_sha1) {
            object.insert("sha1".to_owned(), serde_json::Value::String(sha1));
        }
        if let Some(size) = source_size.filter(|&value| value > 0) {
            object.insert("fileSize".to_owned(), serde_json::Value::from(size));
        }
    }
    params
}

fn media_probe_result_to_rpc(media: &MediaProbeResult) -> MediaProbeRpcResult {
    MediaProbeRpcResult {
        container: media.container.clone(),
        source_size: media.source_size,
        duration_ticks: media.duration_ticks,
        bitrate: media.bitrate,
        streams: media
            .streams
            .iter()
            .map(|stream| MediaProbeRpcStream {
                stream_index: stream.stream_index,
                stream_type: match stream.stream_type {
                    StreamType::Video => MediaProbeRpcStreamType::Video,
                    StreamType::Audio => MediaProbeRpcStreamType::Audio,
                    StreamType::Subtitle => MediaProbeRpcStreamType::Subtitle,
                },
                codec: stream.codec.clone(),
                language: stream.language.clone(),
                title: stream.title.clone(),
                is_default: stream.is_default,
                is_forced: stream.is_forced,
                details: stream.details.clone(),
            })
            .collect(),
        thumbnail_jpeg_base64: None,
    }
}

fn media_probe_output(response: MediaProbeRpcResult) -> Option<MediaProbeOutput> {
    if response
        .container
        .as_ref()
        .is_some_and(|value| value.len() > 128)
        || response.source_size.is_some_and(|value| value < 0)
        || response.duration_ticks.is_some_and(|value| value < 0)
        || response.bitrate.is_some_and(|value| value < 0)
        || response.streams.len() > 128
    {
        return None;
    }
    let mut indexes = HashSet::new();
    let streams = response
        .streams
        .into_iter()
        .map(|stream| {
            if stream.stream_index < 0
                || !indexes.insert(stream.stream_index)
                || stream.codec.as_ref().is_some_and(|value| value.len() > 256)
                || stream
                    .language
                    .as_ref()
                    .is_some_and(|value| value.len() > 256)
                || stream.title.as_ref().is_some_and(|value| value.len() > 512)
                || !json_encoded_size_within(&stream.details, 512 * 1024)
            {
                return None;
            }
            let stream_type = match stream.stream_type {
                MediaProbeRpcStreamType::Video => StreamType::Video,
                MediaProbeRpcStreamType::Audio => StreamType::Audio,
                MediaProbeRpcStreamType::Subtitle => StreamType::Subtitle,
            };
            Some(MediaStreamResult {
                stream_index: stream.stream_index,
                stream_type,
                codec: stream.codec,
                language: stream.language,
                title: stream.title,
                is_default: stream.is_default,
                is_forced: stream.is_forced,
                details: stream.details,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let thumbnail_jpeg = match response.thumbnail_jpeg_base64 {
        Some(value)
            if value.len() <= (MAX_MEDIA_PROBE_THUMBNAIL_BYTES * 4 / 3).saturating_add(4) =>
        {
            Some(BASE64.decode(value).ok()?)
        }
        Some(_) => return None,
        None => None,
    };
    if thumbnail_jpeg
        .as_ref()
        .is_some_and(|value| !is_valid_jpeg(value))
    {
        return None;
    }
    Some(MediaProbeOutput {
        media: MediaProbeResult {
            container: response.container,
            source_size: response.source_size,
            duration_ticks: response.duration_ticks,
            bitrate: response.bitrate,
            streams,
        },
        thumbnail_jpeg,
    })
}

fn is_valid_jpeg(bytes: &[u8]) -> bool {
    bytes.len() <= MAX_MEDIA_PROBE_THUMBNAIL_BYTES
        && bytes.len() >= 4
        && bytes.starts_with(&[0xff, 0xd8])
        && bytes.ends_with(&[0xff, 0xd9])
}

const MAX_IP_LOCATION_FIELD_CHARS: usize = 256;

fn normalize_ip_location_result(
    mut result: IpLocationRpcResult,
    query_ip: IpAddr,
) -> Option<IpLocationRpcResult> {
    let canonical_query = crate::network::canonical_ip(query_ip);
    let echoed_ip = result
        .ip
        .trim()
        .parse::<IpAddr>()
        .ok()
        .map(crate::network::canonical_ip);
    if echoed_ip != Some(canonical_query) {
        return None;
    }
    result.ip = canonical_query.to_string();
    result.country = normalize_ip_location_field(result.country);
    result.province = normalize_ip_location_field(result.province);
    result.city = normalize_ip_location_field(result.city);
    result.district = normalize_ip_location_field(result.district);
    result.street = normalize_ip_location_field(result.street);
    result.isp = normalize_ip_location_field(result.isp);
    result.latitude = normalize_ip_location_field(result.latitude);
    result.longitude = normalize_ip_location_field(result.longitude);
    if result.country.is_none()
        && result.province.is_none()
        && result.city.is_none()
        && result.district.is_none()
        && result.street.is_none()
        && result.isp.is_none()
    {
        return None;
    }
    Some(result)
}

fn normalize_ip_location_field(value: Option<String>) -> Option<String> {
    let value = value?.trim().to_owned();
    (!value.is_empty()
        && value.chars().count() <= MAX_IP_LOCATION_FIELD_CHARS
        && !value.chars().any(char::is_control))
    .then_some(value)
}

pub fn validate_strm_resolver_url(value: &str) -> bool {
    if value.chars().count() > 8 * 1024
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return false;
    }
    let Some((_, authority_and_path)) = value.split_once("://") else {
        return false;
    };
    if authority_and_path.starts_with('/') {
        return false;
    }
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn is_ip_location_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.plugin_type == PLUGIN_TYPE_IP_LOCATION
        && plugin.manifest.category == PLUGIN_CATEGORY_NETWORK
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == IP_LOCATION_CAPABILITY)
}

fn is_login_background_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.plugin_type == PLUGIN_TYPE_LOGIN_BACKGROUND
        && plugin.manifest.category == PLUGIN_CATEGORY_UTILITY
        && plugin.manifest.capabilities.as_slice() == [LOGIN_BACKGROUND_GET_CAPABILITY]
        && !plugin.manifest.permissions.image_hosts.is_empty()
}

fn current_epoch_seconds() -> i64 {
    crate::clock::unix_timestamp()
}

fn is_strm_resolver_plugin(plugin: &DiscoveredPlugin) -> bool {
    let declares_resolve = plugin
        .manifest
        .capabilities
        .iter()
        .any(|capability| capability == STRM_RESOLVE_CAPABILITY);
    if !declares_resolve {
        return false;
    }
    if plugin.manifest.plugin_type == PLUGIN_TYPE_STRM_RESOLVER {
        plugin.manifest.category == crate::application::plugin_protocol::PLUGIN_CATEGORY_MEDIA
    } else {
        plugin.manifest.api_version >= PLUGIN_API_VERSION_V2
            && plugin.manifest.plugin_type == PLUGIN_TYPE_GENERAL
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginUiMountScope {
    Admin,
    User,
    Public,
}

impl PluginUiMountScope {
    pub fn matches_placement(self, placement: &str) -> bool {
        match self {
            Self::Admin => matches!(
                placement,
                PLUGIN_UI_MOUNT_ADMIN_NAV | PLUGIN_UI_MOUNT_ADMIN_USER_DETAIL
            ),
            Self::User => placement == PLUGIN_UI_MOUNT_USER_PORTAL_NAV,
            Self::Public => placement == PLUGIN_UI_MOUNT_PUBLIC_PAGE,
        }
    }

    pub fn ui_base_url(self, plugin_id: &str) -> String {
        match self {
            Self::Admin => format!("/api/v1/admin/plugins/{plugin_id}/ui"),
            Self::User => format!("/api/v1/user/plugins/{plugin_id}/ui"),
            Self::Public => format!("/api/v1/public/plugins/{plugin_id}/ui"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ActivePluginUiMount {
    pub plugin_id: String,
    pub plugin_name: String,
    pub mount: PluginUiMount,
    pub ui_base_url: String,
}

pub(super) fn is_ui_panel_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.api_version >= PLUGIN_API_VERSION_V3
        && plugin
            .manifest
            .runtime
            .is_uds_http(plugin.manifest.api_version)
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == UI_PANEL_CAPABILITY)
}

pub(super) fn is_public_webhook_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.api_version >= PLUGIN_API_VERSION_V3
        && plugin
            .manifest
            .runtime
            .is_uds_http(plugin.manifest.api_version)
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == HTTP_PUBLIC_WEBHOOK_CAPABILITY)
        && !plugin.manifest.public_webhooks.is_empty()
}

pub(super) fn is_quota_charge_hook_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.api_version >= PLUGIN_API_VERSION_V2
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == QUOTA_CHARGE_HOOK_CAPABILITY)
}

fn is_media_probe_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.plugin_type == PLUGIN_TYPE_MEDIA_PROBE
        && plugin.manifest.category == PLUGIN_CATEGORY_MEDIA
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == MEDIA_PROBE_CAPABILITY)
}

fn is_danmaku_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.plugin_type == PLUGIN_TYPE_DANMAKU
        && plugin.manifest.category == PLUGIN_CATEGORY_MEDIA
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == DANMAKU_MATCH_CAPABILITY)
}

fn is_subtitle_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.plugin_type == PLUGIN_TYPE_SUBTITLE
        && plugin.manifest.category == PLUGIN_CATEGORY_MEDIA
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == SUBTITLE_SEARCH_CAPABILITY)
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == SUBTITLE_DOWNLOAD_CAPABILITY)
}

fn is_chapter_detector_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.plugin_type == PLUGIN_TYPE_CHAPTER_DETECTOR
        && plugin.manifest.category == PLUGIN_CATEGORY_MEDIA
        && plugin.manifest.capabilities.iter().any(|capability| {
            capability == CHAPTER_DETECT_CAPABILITY || capability == CHAPTER_LOOKUP_CAPABILITY
        })
}

fn is_chapter_lookup_plugin(plugin: &DiscoveredPlugin) -> bool {
    is_chapter_detector_plugin(plugin)
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == CHAPTER_LOOKUP_CAPABILITY)
}

fn is_notification_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.plugin_type == PLUGIN_TYPE_NOTIFICATION
        && plugin.manifest.category == PLUGIN_CATEGORY_NOTIFICATION
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == NOTIFICATION_SEND_CAPABILITY)
}

fn is_data_migration_plugin(plugin: &DiscoveredPlugin) -> bool {
    plugin.manifest.plugin_type == PLUGIN_TYPE_DATA_MIGRATION
        && plugin.manifest.category == PLUGIN_CATEGORY_MIGRATION
        && plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == EMBY_MIGRATION_CAPABILITY)
}

fn validate_chapter_detect_request(
    request: &ChapterDetectRpcRequest,
) -> Result<(), PluginServiceError> {
    if !(2..=64).contains(&request.episodes.len())
        || !(150_000_000..=3_000_000_000).contains(&request.intro_window_ticks)
        || !(150_000_000..=6_000_000_000).contains(&request.credits_window_ticks)
        || !(10_000_000..=1_200_000_000).contains(&request.minimum_match_duration_ticks)
        || !request.match_threshold.is_finite()
        || !(0.0..=1.0).contains(&request.match_threshold)
    {
        return Err(PluginServiceError::InvalidResponse);
    }
    let mut keys = HashSet::new();
    for episode in &request.episodes {
        let intro_bytes = BASE64.decode(&episode.intro_fingerprint_base64).ok();
        let credits_bytes = BASE64.decode(&episode.credits_fingerprint_base64).ok();
        if episode.key.is_empty()
            || episode.key.len() > 128
            || !keys.insert(episode.key.clone())
            || episode.sample_rate != CHAPTER_FINGERPRINT_SAMPLE_RATE
            || episode.fingerprint_point_duration_ticks != CHAPTER_FINGERPRINT_POINT_DURATION_TICKS
            || episode.intro_window_start_ticks < 0
            || episode.credits_window_start_ticks < 0
            || !(1..=request.intro_window_ticks).contains(&episode.intro_window_duration_ticks)
            || !(1..=request.credits_window_ticks).contains(&episode.credits_window_duration_ticks)
            || episode.intro_fingerprint_base64.len() > 512 * 1024
            || episode.credits_fingerprint_base64.len() > 512 * 1024
            || intro_bytes.as_ref().is_none_or(|bytes| {
                bytes.is_empty()
                    || bytes.len() > 384 * 1024
                    || bytes.len() % std::mem::size_of::<u32>() != 0
            })
            || credits_bytes.as_ref().is_none_or(|bytes| {
                bytes.is_empty()
                    || bytes.len() > 384 * 1024
                    || bytes.len() % std::mem::size_of::<u32>() != 0
            })
        {
            return Err(PluginServiceError::InvalidResponse);
        }
    }
    Ok(())
}

fn validate_chapter_lookup_request(
    request: &ChapterLookupRpcRequest,
) -> Result<(), PluginServiceError> {
    if !(1..=64).contains(&request.episodes.len()) {
        return Err(PluginServiceError::InvalidResponse);
    }
    let mut keys = HashSet::new();
    for episode in &request.episodes {
        let valid_imdb = episode.imdb_id.as_deref().is_none_or(|value| {
            !value.is_empty()
                && value.len() <= 32
                && value.starts_with("tt")
                && value[2..]
                    .chars()
                    .all(|character| character.is_ascii_digit())
        });
        if episode.key.is_empty()
            || episode.key.len() > 128
            || !keys.insert(episode.key.clone())
            || episode
                .tmdb_id
                .is_some_and(|value| !(1..=2_000_000_000).contains(&value))
            || episode
                .tvdb_id
                .is_some_and(|value| !(1..=2_000_000_000).contains(&value))
            || !valid_imdb
            || !(0..=1000).contains(&episode.season_number)
            || !(0..=10000).contains(&episode.episode_number)
            || episode
                .duration_ticks
                .is_some_and(|value| !(1..=3_600_000_000_000).contains(&value))
            || (episode.tmdb_id.is_none() && episode.tvdb_id.is_none() && episode.imdb_id.is_none())
        {
            return Err(PluginServiceError::InvalidResponse);
        }
    }
    Ok(())
}

fn validate_chapter_lookup_result(
    request: &ChapterLookupRpcRequest,
    result: &ChapterLookupRpcResult,
) -> Result<(), PluginServiceError> {
    if result.markers.len() > request.episodes.len().saturating_mul(3)
        || result.failed_keys.len() > request.episodes.len()
        || result.unprocessed_keys.len() > request.episodes.len()
        || result
            .rate_limited_retry_after_seconds
            .is_some_and(|seconds| seconds <= 0)
    {
        return Err(PluginServiceError::InvalidResponse);
    }
    let episodes = request
        .episodes
        .iter()
        .map(|episode| (episode.key.as_str(), episode))
        .collect::<std::collections::HashMap<_, _>>();
    let mut marker_keys = HashSet::new();
    let mut matched_episode_keys = HashSet::new();
    for marker in &result.markers {
        let Some(episode) = episodes.get(marker.key.as_str()) else {
            return Err(PluginServiceError::InvalidResponse);
        };
        if marker.start_position_ticks < 0
            || !marker.confidence.is_finite()
            || !(0.0..=1.0).contains(&marker.confidence)
            || marker
                .name
                .as_ref()
                .is_some_and(|name| name.chars().count() > 256)
            || !marker_keys.insert((marker.key.as_str(), marker.marker_type))
            || episode
                .duration_ticks
                .is_some_and(|duration| marker.start_position_ticks > duration)
        {
            return Err(PluginServiceError::InvalidResponse);
        }
        matched_episode_keys.insert(marker.key.as_str());
    }
    let mut failed_keys = HashSet::new();
    for key in &result.failed_keys {
        if !episodes.contains_key(key.as_str())
            || matched_episode_keys.contains(key.as_str())
            || !failed_keys.insert(key.as_str())
        {
            return Err(PluginServiceError::InvalidResponse);
        }
    }
    let mut unprocessed_keys = HashSet::new();
    for key in &result.unprocessed_keys {
        if !episodes.contains_key(key.as_str())
            || matched_episode_keys.contains(key.as_str())
            || failed_keys.contains(key.as_str())
            || !unprocessed_keys.insert(key.as_str())
        {
            return Err(PluginServiceError::InvalidResponse);
        }
    }
    Ok(())
}

fn validate_chapter_detect_result(
    request: &ChapterDetectRpcRequest,
    result: &ChapterDetectRpcResult,
) -> Result<(), PluginServiceError> {
    if result.markers.len() > request.episodes.len().saturating_mul(3) {
        return Err(PluginServiceError::InvalidResponse);
    }
    let episodes = request
        .episodes
        .iter()
        .map(|episode| (episode.key.as_str(), episode))
        .collect::<std::collections::HashMap<_, _>>();
    let mut marker_keys = HashSet::new();
    for marker in &result.markers {
        let Some(episode) = episodes.get(marker.key.as_str()) else {
            return Err(PluginServiceError::InvalidResponse);
        };
        if marker.start_position_ticks < 0
            || !marker.confidence.is_finite()
            || !(0.0..=1.0).contains(&marker.confidence)
            || marker
                .name
                .as_ref()
                .is_some_and(|name| name.chars().count() > 256)
        {
            return Err(PluginServiceError::InvalidResponse);
        }
        if !marker_keys.insert((marker.key.as_str(), marker.marker_type)) {
            return Err(PluginServiceError::InvalidResponse);
        }
        let valid_range = match marker.marker_type {
            crate::application::plugin_protocol::ChapterDetectMarkerType::IntroStart
            | crate::application::plugin_protocol::ChapterDetectMarkerType::IntroEnd => {
                marker.start_position_ticks >= episode.intro_window_start_ticks
                    && marker.start_position_ticks
                        <= episode
                            .intro_window_start_ticks
                            .saturating_add(episode.intro_window_duration_ticks)
            }
            crate::application::plugin_protocol::ChapterDetectMarkerType::CreditsStart => {
                marker.start_position_ticks >= episode.credits_window_start_ticks
                    && marker.start_position_ticks
                        <= episode
                            .credits_window_start_ticks
                            .saturating_add(episode.credits_window_duration_ticks)
            }
        };
        if !valid_range {
            return Err(PluginServiceError::InvalidResponse);
        }
    }
    Ok(())
}

impl From<StorageError> for PluginServiceError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl PluginService {
    /// Persists any pending debounced provider response cache entries during shutdown.
    pub(crate) async fn flush_provider_cache(&self) {
        self.provider_cache.flush().await;
    }
}

pub mod host_api;
pub use host_api::PluginTaskProgressSnapshot;
mod builtin;
mod catalog_and_install;
mod login_background;
mod media_capabilities;
mod rpc_and_events;
mod service;
mod settings_and_config;
#[allow(unused_imports)]
use catalog_and_install::*;
#[allow(unused_imports)]
use login_background::*;
#[allow(unused_imports)]
use media_capabilities::*;
#[allow(unused_imports)]
use rpc_and_events::*;
#[allow(unused_imports)]
use service::*;
#[allow(unused_imports)]
use settings_and_config::*;
#[cfg(test)]
mod plugins_tests;

#[cfg(test)]
mod availability_cache_tests {
    use super::*;

    #[test]
    fn runtime_cache_stores_and_invalidates_plugin_availability() {
        let mut cache = PluginRuntimeCache::default();
        let stamp_a = Some(ConfigFileStamp {
            primary: None,
            legacy: None,
        });
        let generations = cache
            .get_availability("org.lux.tmdb", stamp_a)
            .expect_err("cold cache should miss");
        let expected = PluginAvailability {
            configured: true,
            available: true,
        };
        cache.insert_availability("org.lux.tmdb".to_owned(), expected, stamp_a, generations);

        assert_eq!(
            cache.get_availability("org.lux.tmdb", stamp_a),
            Ok(expected)
        );

        // Direct on-disk edit changes the stamp and forces a cache miss.
        let stamp_b = Some(ConfigFileStamp {
            primary: Some(FileMetaStamp {
                len: 42,
                modified: None,
                #[cfg(unix)]
                ino: 7,
                #[cfg(unix)]
                ctime: 1,
                #[cfg(unix)]
                ctime_nsec: 2,
            }),
            legacy: None,
        });
        assert!(cache.get_availability("org.lux.tmdb", stamp_b).is_err());

        // Config invalidation evicts the entry and rejects stale writes from older generations.
        cache.invalidate_config(Some("org.lux.tmdb"));
        assert!(cache.get_availability("org.lux.tmdb", stamp_a).is_err());
        cache.insert_availability("org.lux.tmdb".to_owned(), expected, stamp_a, generations);
        assert!(cache.get_availability("org.lux.tmdb", stamp_a).is_err());

        // Installation/grant invalidation clears availability as well.
        let fresh_generations = cache
            .get_availability(IP138_PLUGIN_ID, None)
            .expect_err("cold cache should miss");
        cache.insert_availability(
            IP138_PLUGIN_ID.to_owned(),
            expected,
            None,
            fresh_generations,
        );
        assert_eq!(cache.get_availability(IP138_PLUGIN_ID, None), Ok(expected));
        cache.invalidate_installation_and_grants(Some(IP_HIOFD_PLUGIN_ID));
        assert!(cache.get_availability(IP138_PLUGIN_ID, None).is_err());
    }

    #[test]
    fn adr062_media_probe_cache_only_params_and_report_conversion() {
        let normal = media_probe_params(
            "https://example.com/a.mkv",
            true,
            false,
            10,
            None,
            Some("0123456789abcdef0123456789abcdef01234567"),
            Some(4096),
        );
        assert!(normal.get("cacheOnly").is_none());

        let cache_only = media_probe_params_with_mode(
            "",
            true,
            false,
            10,
            None,
            Some("0123456789abcdef0123456789abcdef01234567"),
            Some(4096),
            true,
        );
        assert_eq!(cache_only["cacheOnly"], Value::Bool(true));
        assert_eq!(
            valid_media_probe_sha1_40("0123456789abcdef0123456789abcdef01234567").as_deref(),
            Some("0123456789ABCDEF0123456789ABCDEF01234567")
        );
        assert!(valid_media_probe_sha1_40("too-short").is_none());

        let rpc = media_probe_result_to_rpc(&MediaProbeResult {
            container: Some("matroska".to_owned()),
            source_size: Some(4096),
            duration_ticks: Some(600_000_000),
            bitrate: Some(5_000_000),
            streams: vec![MediaStreamResult {
                stream_index: 0,
                stream_type: StreamType::Video,
                codec: Some("hevc".to_owned()),
                language: None,
                title: None,
                is_default: true,
                is_forced: false,
                details: std::collections::BTreeMap::new(),
            }],
        });
        assert!(rpc.thumbnail_jpeg_base64.is_none());
        assert_eq!(rpc.streams.len(), 1);
    }
}
