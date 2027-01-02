use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use hexgate_core::config::{extract_cookie_field, parse_sso_ent_from_uid, parse_user_id_from_uid};
use hexgate_core::vfs::{BehaviorEvent, DownloadInfo, SpaceInfo, UploadOutcome, VfsFile};
use hexgate_core::{HexError, Result};
use md5::{Digest as _, Md5};
use parking_lot::RwLock;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, ORIGIN, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::Sha1;

use crate::crypto::{digest, ec115::EcdhCipher, m115};
use crate::debug::{Debug115Event, is_debug_115_enabled, record_debug_115_event};
use crate::oss::{
    API_UPLOAD_INFO_V2, CALLBACK_203_RETRY_DELAYS, DynamicOssEndpointCache, OSS_DEFAULT_ENDPOINT,
    OSS_INTERNAL_DEFAULT_ENDPOINT, OSS_MULTIPART_THRESHOLD, OssCredentials, OssUploadParams,
    OssUploader, ResolvedOssEndpoint, parse_upload_endpoint_json,
};

pub use crate::debug::{
    DEBUG_115_RING_CAPACITY, clear_debug_115_events, list_debug_115_events,
    sanitize_debug_115_text, sanitize_debug_115_url, set_debug_115_enabled,
};
pub use crate::debug::{
    Debug115Event as SdkDebug115Event, is_debug_115_enabled as sdk_is_debug_115_enabled,
    record_debug_115_event as sdk_record_debug_115_event,
};

pub const UA_DEFAULT: &str = "Mozilla/5.0";
pub const UA_115_DISK: &str = "Mozilla/5.0 115disk/30.5.1";
pub const UA_115_BROWSER: &str = "Mozilla/5.0 115Browser/27.0.5.7";
pub const MAX_DIR_PAGE_LIMIT: usize = 1150;
pub const DOWNFOLDERS_PER_PAGE: usize = 5000;
const MD5_SALT: &str = "Qclm8MGWUv59TnrR0XPg";
const DEFAULT_APP_VER: &str = "30.5.1";
const APP_VER_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const APP_VER_FORCE_REFRESH_COOLDOWN: Duration = Duration::from_secs(15 * 60);
const APP_VER_FAILURE_BACKOFF: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Default)]
struct AppVerCacheState {
    ver: Option<String>,
    fetched_at: Option<std::time::Instant>,
    failed_at: Option<std::time::Instant>,
}

impl AppVerCacheState {
    fn cached_if_fresh(&self, now: std::time::Instant, force: bool) -> Option<&str> {
        if let (Some(ver), Some(ts)) = (self.ver.as_deref(), self.fetched_at) {
            let ttl = if force {
                APP_VER_FORCE_REFRESH_COOLDOWN
            } else {
                APP_VER_CACHE_TTL
            };
            if now.saturating_duration_since(ts) < ttl {
                return Some(ver);
            }
        }
        None
    }

    fn is_in_failure_backoff(&self, now: std::time::Instant) -> bool {
        self.failed_at
            .is_some_and(|ts| now.saturating_duration_since(ts) < APP_VER_FAILURE_BACKOFF)
    }
}

static GLOBAL_APP_VER_CACHE: RwLock<AppVerCacheState> = RwLock::new(AppVerCacheState {
    ver: None,
    fetched_at: None,
    failed_at: None,
});

// 115 API endpoints (strictly aligned with Hexgate docs/115-api-reference.md)
pub const API_LOGIN_CHECK: &str = "https://passportapi.115.com/app/1.0/web/1.0/check/sso";
pub const API_USER_INFO: &str = "https://my.115.com/?ct=ajax&ac=nav";
pub const API_STATUS_CHECK: &str = "https://my.115.com/?ct=guide&ac=status";
pub const API_DIR_ADD: &str = "https://webapi.115.com/files/add";
pub const API_DIR_NAME_2_CID: &str = "https://webapi.115.com/files/getid";
pub const API_FILE_DELETE: &str = "https://webapi.115.com/rb/delete";
pub const API_FILE_MOVE: &str = "https://webapi.115.com/files/move";
pub const API_FILE_COPY: &str = "https://webapi.115.com/files/copy";
pub const API_FILE_RENAME: &str = "https://webapi.115.com/files/batch_rename";
pub const API_FILE_INDEX_INFO: &str = "https://webapi.115.com/files/index_info";
pub const API_FILE_LIST: &str = "https://webapi.115.com/files";
pub const API_FILE_STAT: &str = "https://webapi.115.com/category/get";
pub const API_FILE_INFO: &str = "https://webapi.115.com/files/get_info";
pub const API_FILE_SEARCH: &str = "https://webapi.115.com/files/search";
pub const API_BEHAVIOR_DETAIL: &str = "https://webapi.115.com/behavior/detail";
pub const API_DOWNFOLDERS: &str = "https://proapi.115.com/app/chrome/downfolders";
pub const API_SHARE_SEND: &str = "https://webapi.115.com/share/send";
pub const API_SHARE_RECEIVE: &str = "https://webapi.115.com/share/receive";
pub const API_SHARE_SNAP: &str = "https://115cdn.com/webapi/share/snap";
pub const API_DOWNLOAD_GET_URL: &str = "https://proapi.115.com/app/chrome/downurl";
pub const API_DOWNLOAD_ANDROID_URL: &str = "https://proapi.115.com/android/2.0/ufile/download";
pub const API_OFFLINE_SPACE: &str = "https://115.com/?ct=offline&ac=space";
pub const API_OFFLINE_ADD_SINGLE: &str = "https://115.com/web/lixian/?ct=lixian&ac=add_task_url";
pub const API_OFFLINE_ADD_BATCH: &str = "https://115.com/web/lixian/?ct=lixian&ac=add_task_urls";
pub const API_OFFLINE_LIST: &str = "https://lixian.115.com/lixian/?ct=lixian&ac=task_lists";
pub const API_OFFLINE_DEL: &str = "https://lixian.115.com/lixian/?ct=lixian&ac=task_del";
pub const API_OFFLINE_CLEAR: &str = "https://lixian.115.com/lixian/?ct=lixian&ac=task_clear";
pub const API_UPLOAD_INFO: &str = "https://proapi.115.com/app/uploadinfo";
pub const API_UPLOAD_ENDPOINT: &str = "https://uplb.115.com/3.0/getuploadinfo.php";
pub const API_UPLOAD_INIT: &str = "https://uplb.115.com/4.0/initupload.php";
pub const API_UPLOAD_OSS_TOKEN: &str = "https://uplb.115.com/3.0/gettoken.php";
pub const API_GET_VERSION: &str = "https://appversion.115.com/1/web/1.0/api/chrome";
pub const API_QRCODE_TOKEN: &str = "https://qrcodeapi.115.com/api/1.0/web/1.0/token";
pub const API_QRCODE_STATUS: &str = "https://qrcodeapi.115.com/get/status/";
pub const API_QRCODE_LOGIN_FMT: &str = "https://passportapi.115.com/app/1.0/{app}/1.0/login/qrcode";
pub const API_POINTS_SIGN_IN: &str = "https://proapi.115.com/android/2.0/user/points_sign";
pub const API_RECYCLE_LIST: &str = "https://webapi.115.com/rb";
pub const API_RECYCLE_CLEAN: &str = "https://webapi.115.com/rb/clean";
pub const API_RECYCLE_REVERT: &str = "https://webapi.115.com/rb/revert";

/// Callback invoked when the SDK detects a deterministic 115 login/cookie failure.
/// Arguments: `(account_name, reason)`.
pub type CookieFailureHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

static GLOBAL_COOKIE_FAILURE_HOOK: RwLock<Option<CookieFailureHook>> = RwLock::new(None);

/// Register or clear the process-wide Cookie failure callback hook.
pub fn set_global_cookie_failure_hook(hook: Option<CookieFailureHook>) {
    *GLOBAL_COOKIE_FAILURE_HOOK.write() = hook;
}

/// Remove the process-wide Cookie failure callback hook.
pub fn clear_global_cookie_failure_hook() {
    *GLOBAL_COOKIE_FAILURE_HOOK.write() = None;
}

/// Returns true if `errno` is a deterministic 115 login/session invalidation code
/// (99, 990001, 40101017, 40101030, 40101032, 40101035, 40101037, 40101038).
pub fn is_deterministic_cookie_failure_code(errno: i64) -> bool {
    matches!(
        errno,
        99 | 990001 | 40101017 | 40101030 | 40101032 | 40101035 | 40101037 | 40101038
    )
}

/// Synthetic `HexError::Upstream { code, .. }` code returned when `proapi.115.com/android/2.0/user/points_sign`
/// rejects the current login terminal (e.g. Web `A1` cookie) with an auth error while `cookie_check()`
/// confirms the Cookie session itself is still valid.
pub const ERRNO_POINTS_SIGN_UNSUPPORTED_TERMINAL: i64 = -11599;

/// Returns `true` if `err` indicates that 115's Android `points_sign` endpoint rejected an
/// incompatible login terminal (such as Web `A1`) for a Cookie whose session is still valid.
pub fn is_points_sign_unsupported_terminal_error(err: &HexError) -> bool {
    matches!(
        err,
        HexError::Upstream {
            code: ERRNO_POINTS_SIGN_UNSUPPORTED_TERMINAL,
            ..
        }
    )
}

/// Returns `true` if an error message represents 115's idempotent "offline task already exists"
/// response (`errcode=10008` / `"任务已存在"` / `"任务已经存在"` / `"offline task existed"`).
pub fn is_offline_task_existed_error_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("offline task existed")
        || lower.contains("\"errcode\":10008")
        || lower.contains("\"errcode\":\"10008\"")
        || lower.contains("code=10008")
        || msg.contains("任务已存在")
        || msg.contains("任务已经存在")
}

/// Returns `true` if a `HexError` represents 115's idempotent "offline task already exists" error.
pub fn is_offline_task_existed_error(err: &HexError) -> bool {
    match err {
        HexError::Upstream { code: 10008, .. } => true,
        other => is_offline_task_existed_error_msg(&other.to_string()),
    }
}

/// Configurable 115 API endpoint URLs (defaults match official 115 endpoints; overridable for tests).
#[derive(Debug, Clone)]
pub struct ApiEndpoints {
    pub login_check: String,
    pub user_info: String,
    pub status_check: String,
    pub dir_add: String,
    pub dir_name_2_cid: String,
    pub file_delete: String,
    pub file_move: String,
    pub file_copy: String,
    pub file_rename: String,
    pub file_index_info: String,
    pub file_list: String,
    pub file_stat: String,
    pub file_info: String,
    pub file_search: String,
    pub behavior_detail: String,
    pub downfolders: String,
    pub share_send: String,
    pub share_receive: String,
    pub share_snap: String,
    pub download_get_url: String,
    pub download_android_url: String,
    pub offline_space: String,
    pub offline_add_single: String,
    pub offline_add_batch: String,
    pub offline_list: String,
    pub offline_del: String,
    pub offline_clear: String,
    pub upload_info: String,
    pub upload_info_v2: String,
    pub upload_endpoint: String,
    pub upload_init: String,
    pub upload_oss_token: String,
    pub app_version: String,
    pub points_sign_in: String,
    pub recycle_list: String,
    pub recycle_clean: String,
    pub recycle_revert: String,
}

impl Default for ApiEndpoints {
    fn default() -> Self {
        Self {
            login_check: API_LOGIN_CHECK.to_owned(),
            user_info: API_USER_INFO.to_owned(),
            status_check: API_STATUS_CHECK.to_owned(),
            dir_add: API_DIR_ADD.to_owned(),
            dir_name_2_cid: API_DIR_NAME_2_CID.to_owned(),
            file_delete: API_FILE_DELETE.to_owned(),
            file_move: API_FILE_MOVE.to_owned(),
            file_copy: API_FILE_COPY.to_owned(),
            file_rename: API_FILE_RENAME.to_owned(),
            file_index_info: API_FILE_INDEX_INFO.to_owned(),
            file_list: API_FILE_LIST.to_owned(),
            file_stat: API_FILE_STAT.to_owned(),
            file_info: API_FILE_INFO.to_owned(),
            file_search: API_FILE_SEARCH.to_owned(),
            behavior_detail: API_BEHAVIOR_DETAIL.to_owned(),
            downfolders: API_DOWNFOLDERS.to_owned(),
            share_send: API_SHARE_SEND.to_owned(),
            share_receive: API_SHARE_RECEIVE.to_owned(),
            share_snap: API_SHARE_SNAP.to_owned(),
            download_get_url: API_DOWNLOAD_GET_URL.to_owned(),
            download_android_url: API_DOWNLOAD_ANDROID_URL.to_owned(),
            offline_space: API_OFFLINE_SPACE.to_owned(),
            offline_add_single: API_OFFLINE_ADD_SINGLE.to_owned(),
            offline_add_batch: API_OFFLINE_ADD_BATCH.to_owned(),
            offline_list: API_OFFLINE_LIST.to_owned(),
            offline_del: API_OFFLINE_DEL.to_owned(),
            offline_clear: API_OFFLINE_CLEAR.to_owned(),
            upload_info: API_UPLOAD_INFO.to_owned(),
            upload_info_v2: API_UPLOAD_INFO_V2.to_owned(),
            upload_endpoint: API_UPLOAD_ENDPOINT.to_owned(),
            upload_init: API_UPLOAD_INIT.to_owned(),
            upload_oss_token: API_UPLOAD_OSS_TOKEN.to_owned(),
            app_version: API_GET_VERSION.to_owned(),
            points_sign_in: API_POINTS_SIGN_IN.to_owned(),
            recycle_list: API_RECYCLE_LIST.to_owned(),
            recycle_clean: API_RECYCLE_CLEAN.to_owned(),
            recycle_revert: API_RECYCLE_REVERT.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Credential {
    #[serde(rename = "UID")]
    pub uid: String,
    #[serde(rename = "CID")]
    pub cid: String,
    #[serde(rename = "SEID")]
    pub seid: String,
    #[serde(rename = "KID", default)]
    pub kid: String,
}

impl Credential {
    pub fn from_cookie(cookie: &str) -> Result<Self> {
        let uid = extract_cookie_field(cookie, "UID").unwrap_or_default();
        let cid = extract_cookie_field(cookie, "CID").unwrap_or_default();
        let seid = extract_cookie_field(cookie, "SEID").unwrap_or_default();
        let kid = extract_cookie_field(cookie, "KID").unwrap_or_default();
        if uid.is_empty() || cid.is_empty() || seid.is_empty() {
            return Err(HexError::Auth(
                "bad 115 cookie: missing UID, CID, or SEID".into(),
            ));
        }
        Ok(Self {
            uid,
            cid,
            seid,
            kid,
        })
    }

    pub fn to_cookie_header(&self) -> String {
        if self.kid.is_empty() {
            format!("UID={}; CID={}; SEID={}", self.uid, self.cid, self.seid)
        } else {
            format!(
                "UID={}; CID={}; SEID={}; KID={}",
                self.uid, self.cid, self.seid, self.kid
            )
        }
    }

    pub fn numeric_user_id(&self) -> Option<i64> {
        parse_user_id_from_uid(&self.uid)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QRCodeSession {
    pub qrcode: String,
    pub sign: String,
    pub time: i64,
    pub uid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QRCodeStatus {
    #[serde(default)]
    pub status: i32,
    #[serde(default)]
    pub msg: String,
    #[serde(default)]
    pub version: String,
}

impl QRCodeStatus {
    pub fn is_waiting(&self) -> bool {
        self.status == 0
    }
    pub fn is_scanned(&self) -> bool {
        self.status == 1
    }
    pub fn is_allowed(&self) -> bool {
        self.status == 2
    }
    pub fn is_expired(&self) -> bool {
        self.status == -1
    }
    pub fn is_canceled(&self) -> bool {
        self.status == -2
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserInfo {
    pub user_id: i64,
    pub user_name: String,
    pub is_vip: bool,
    pub vip_expire: i64,
    #[serde(default)]
    pub face: String,
    #[serde(default)]
    pub forever: bool,
    #[serde(default)]
    pub level_name: String,
}

impl UserInfo {
    /// Compute the effective VIP expiry unix timestamp for V2 guest playback gating:
    /// - Lifetime VIP (`forever == true`) returns `Some(i64::MAX)` (always playable).
    /// - Active timed VIP (`is_vip && vip_expire > 0`) returns `Some(vip_expire)`.
    /// - Free / expired user returns `Some(0)` so `GuestAccountSpec::is_playable_at` blocks playback.
    pub fn effective_vip_expire_at(&self) -> Option<i64> {
        if self.forever {
            Some(i64::MAX)
        } else if self.is_vip && self.vip_expire > 0 {
            Some(self.vip_expire)
        } else {
            Some(0)
        }
    }
}

/// Active login device item parsed from `GET https://webapi.115.com/files/index_info`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginDeviceInfo {
    #[serde(default)]
    pub is_current: i32,
    #[serde(default)]
    pub ssoent: String,
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub utime: i64,
    #[serde(default)]
    pub is_unusual: i32,
}

/// Combined space + active login devices payload returned in 1 request by `GET /files/index_info`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexInfo {
    pub space: SpaceInfo,
    #[serde(default)]
    pub login_devices: Vec<LoginDeviceInfo>,
}

/// Full 115 Cookie account profile matching Go `drivers/115/internal/p115.AccountInfoResponse`
/// and `/api/115/cookie/account/info` contract (fetched in 2 minimal requests: `get_user` + `index_info`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountInfo {
    pub user_id: String,
    pub user_name: String,
    pub face: String,
    pub level_name: String,
    pub is_vip: bool,
    pub forever: bool,
    pub expire: i64,
    pub total_size: u64,
    pub used_size: u64,
    pub free_size: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssoent: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_devices: Vec<LoginDeviceInfo>,
}

impl AccountInfo {
    /// Compute the effective VIP expiry unix timestamp for `Pool115` V2 guest gating.
    pub fn effective_vip_expire_at(&self) -> Option<i64> {
        if self.forever {
            Some(i64::MAX)
        } else if self.is_vip && self.expire > 0 {
            Some(self.expire)
        } else {
            Some(0)
        }
    }
}

/// Extract uppercased terminal/device SSOEnt tag (e.g. `A1`, `R1`, `D1`) from a 115 Cookie string.
pub fn parse_sso_ent_from_cookie(cookie: &str) -> String {
    extract_cookie_field(cookie, "UID")
        .and_then(|uid| parse_sso_ent_from_uid(&uid))
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownFolderItem {
    pub fid: String,
    pub pid: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirStat {
    pub file_count: i64,
    pub folder_count: i64,
    pub pick_code: String,
    pub sha1: String,
    pub parents: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareSendOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receive_code: Option<String>,
    /// Share validity duration in days (e.g. 1, 3, 5, 7, 15, or -1 for permanent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_duration_days: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareSendInfo {
    pub share_code: String,
    pub receive_code: String,
    pub share_url: String,
    pub share_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareSnapItem {
    pub file_id: String,
    pub parent_id: String,
    pub name: String,
    pub size: i64,
    pub is_dir: bool,
    pub sha1: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareSnapPage {
    pub items: Vec<ShareSnapItem>,
    pub count: usize,
    pub share_title: String,
    pub forbid_reason: String,
    pub have_vio_file: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecycleBinItem {
    pub file_id: String,
    pub file_name: String,
    pub file_size: i64,
    pub parent_id: String,
    pub parent_name: String,
    pub delete_time: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OfflineTaskItem {
    pub info_hash: String,
    pub name: String,
    pub size: i64,
    pub url: String,
    pub status: i32,
    pub percent_done: f64,
    pub file_id: String,
    pub dir_id: String,
    #[serde(default)]
    pub add_time: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OfflineTaskListResponse {
    pub page: i64,
    pub page_count: i64,
    pub page_row: i64,
    pub count: i64,
    pub total: i64,
    pub quota_total: i64,
    pub quota_remain: i64,
    pub tasks: Vec<OfflineTaskItem>,
}

#[derive(Debug, Default)]
struct ClientDebugCounters {
    total_requests: AtomicU64,
    auth_failures: AtomicU64,
    rate_limit_hits: AtomicU64,
    waf_risk_hits: AtomicU64,
    cookie_failure_hooks_fired: AtomicU64,
    last_error: RwLock<Option<String>>,
}

/// Alias matching stage 3 server references (`P115Client`).
pub type P115Client = Pan115Client;

#[derive(Debug, Clone, Default)]
struct UploadSessionMeta {
    user_id: i64,
    user_key: String,
    size_limit: u64,
}

#[derive(Debug, Clone)]
pub struct UploadInitResult {
    pub status: i32,
    pub pick_code: String,
    pub sign_key: String,
    pub sign_check: String,
    pub oss_params: Option<OssUploadParams>,
}

#[derive(Clone)]
pub struct Pan115Client {
    http: reqwest::Client,
    oss_http: reqwest::Client,
    cred: Arc<RwLock<Option<Credential>>>,
    upload_meta: Arc<RwLock<UploadSessionMeta>>,
    app_ver: Arc<RwLock<String>>,
    app_ver_fetched_at: Arc<RwLock<Option<std::time::Instant>>>,
    app_ver_failed_at: Arc<RwLock<Option<std::time::Instant>>>,
    use_internal_oss: bool,
    account_name: Arc<RwLock<String>>,
    cookie_failure_hook: Arc<RwLock<Option<CookieFailureHook>>>,
    oss_endpoint_cache: Arc<DynamicOssEndpointCache>,
    endpoints: Arc<RwLock<ApiEndpoints>>,
    counters: Arc<ClientDebugCounters>,
}

impl Pan115Client {
    pub fn new(proxy: Option<&str>) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(16)
            .user_agent(UA_115_DISK);
        // Dedicated OSS uploader client: no short whole-request timeout so large objects/parts
        // never abort prematurely on home broadband connections.
        let mut oss_builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(30))
            .pool_max_idle_per_host(8);
        if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
            if matches!(p.to_ascii_lowercase().as_str(), "direct" | "none" | "off") {
                builder = builder.no_proxy();
                oss_builder = oss_builder.no_proxy();
            } else {
                let proxy_obj = reqwest::Proxy::all(p)
                    .map_err(|e| HexError::Config(format!("invalid proxy {p}: {e}")))?;
                builder = builder.proxy(proxy_obj.clone());
                oss_builder = oss_builder.proxy(proxy_obj);
            }
        }
        let http = builder
            .build()
            .map_err(|e| HexError::Network(format!("failed to build HTTP client: {e}")))?;
        let oss_http = oss_builder
            .build()
            .map_err(|e| HexError::Network(format!("failed to build OSS HTTP client: {e}")))?;

        Ok(Self {
            http,
            oss_http,
            cred: Arc::new(RwLock::new(None)),
            upload_meta: Arc::new(RwLock::new(UploadSessionMeta::default())),
            app_ver: Arc::new(RwLock::new(DEFAULT_APP_VER.to_owned())),
            app_ver_fetched_at: Arc::new(RwLock::new(None)),
            app_ver_failed_at: Arc::new(RwLock::new(None)),
            use_internal_oss: false,
            account_name: Arc::new(RwLock::new(String::new())),
            cookie_failure_hook: Arc::new(RwLock::new(None)),
            oss_endpoint_cache: Arc::new(DynamicOssEndpointCache::default()),
            endpoints: Arc::new(RwLock::new(ApiEndpoints::default())),
            counters: Arc::new(ClientDebugCounters::default()),
        })
    }

    pub fn from_cookie(cookie: &str, proxy: Option<&str>) -> Result<Self> {
        let client = Self::new(proxy)?;
        let cred = Credential::from_cookie(cookie)?;
        client.set_credential(cred);
        Ok(client)
    }

    pub fn set_credential(&self, cred: Credential) {
        if let Some(uid) = cred.numeric_user_id() {
            self.upload_meta.write().user_id = uid;
        }
        *self.cred.write() = Some(cred);
    }

    pub fn credential(&self) -> Option<Credential> {
        self.cred.read().clone()
    }

    pub fn set_account_name(&self, name: impl Into<String>) {
        *self.account_name.write() = name.into().trim().to_owned();
    }

    pub fn account_name(&self) -> String {
        let name = self.account_name.read().clone();
        if !name.is_empty() {
            return name;
        }
        if let Some(uid) = self
            .cred
            .read()
            .as_ref()
            .and_then(Credential::numeric_user_id)
        {
            return format!("uid:{uid}");
        }
        String::new()
    }

    pub fn set_cookie_failure_hook(&self, hook: Option<CookieFailureHook>) {
        *self.cookie_failure_hook.write() = hook;
    }

    pub fn set_api_endpoints(&self, endpoints: ApiEndpoints) {
        *self.endpoints.write() = endpoints;
    }

    pub fn app_ver(&self) -> String {
        self.app_ver.read().clone()
    }

    pub fn set_app_ver(&self, ver: impl Into<String>) {
        let trimmed = ver.into().trim().to_owned();
        if !trimmed.is_empty() {
            *self.app_ver.write() = trimmed;
            *self.app_ver_fetched_at.write() = Some(std::time::Instant::now());
            *self.app_ver_failed_at.write() = None;
        }
    }

    /// Fetch latest official 115 client version (`GET appversion.115.com/1/web/1.0/api/chrome`),
    /// matching Go `Pan115Client.GetAppVersion` + `fetchLatestAppVerForClient` (prefers `android`,
    /// then `win`, then first non-empty `version_code`).
    pub async fn fetch_latest_app_ver(&self) -> Result<String> {
        let url = self.endpoints.read().app_version.clone();
        let req = self.http.get(&url);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        // Pure check: `appversion.115.com` is an unauthenticated endpoint; HTTP 403/WAF errors
        // must NEVER invoke `notify_cookie_failure` and poison a healthy 115 account cookie.
        Self::check_raw_http_status(status, &body)?;
        if body.iter().all(|b| b.is_ascii_whitespace()) {
            return Err(HexError::Upstream {
                code: status as i64,
                message: format!("115 app version response empty (HTTP {status})"),
            });
        }
        let json: Value =
            serde_json::from_slice(&body).map_err(|e| HexError::Serialization(e.to_string()))?;
        Self::check_http_and_json_status(status, &json)?;
        let Some(data) = json.get("data").and_then(Value::as_object) else {
            return Err(HexError::Upstream {
                code: 0,
                message: "115 app version response missing data object".into(),
            });
        };
        let extract_ver = |key: &str| -> Option<String> {
            data.get(key)
                .and_then(|v| v.get("version_code"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let resolved = extract_ver("android")
            .or_else(|| extract_ver("win"))
            .or_else(|| {
                data.values().find_map(|v| {
                    v.get("version_code")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
            })
            .ok_or_else(|| HexError::Upstream {
                code: 0,
                message: "115 app version response contained no version_code".into(),
            })?;
        self.set_app_ver(&resolved);
        if url == API_GET_VERSION {
            let mut global = GLOBAL_APP_VER_CACHE.write();
            global.ver = Some(resolved.clone());
            global.fetched_at = Some(std::time::Instant::now());
            global.failed_at = None;
        }
        Ok(resolved)
    }

    /// Ensure `app_ver` is refreshed (24h TTL, process-global cache for the default endpoint,
    /// 15-minute cooldown on forced refresh, and 5-minute failure backoff) before `initupload.php` calls.
    /// Avoids hitting live `appversion.115.com` when a test overrides `upload_init` without overriding `app_version`.
    async fn ensure_latest_app_ver(&self, force: bool) -> String {
        let (upload_init_ep, app_ver_ep) = {
            let eps = self.endpoints.read();
            (eps.upload_init.clone(), eps.app_version.clone())
        };
        if upload_init_ep != API_UPLOAD_INIT && app_ver_ep == API_GET_VERSION {
            return self.app_ver();
        }

        let now = std::time::Instant::now();
        let ttl = if force {
            APP_VER_FORCE_REFRESH_COOLDOWN
        } else {
            APP_VER_CACHE_TTL
        };
        if let Some(ts) = *self.app_ver_fetched_at.read()
            && now.saturating_duration_since(ts) < ttl
        {
            return self.app_ver();
        }

        let use_global = app_ver_ep == API_GET_VERSION;
        if use_global {
            let global = GLOBAL_APP_VER_CACHE.read();
            if let Some(ver) = global.cached_if_fresh(now, force) {
                let ver = ver.to_owned();
                let ts = global.fetched_at;
                drop(global);
                *self.app_ver.write() = ver.clone();
                *self.app_ver_fetched_at.write() = ts;
                *self.app_ver_failed_at.write() = None;
                return ver;
            }
            if global.is_in_failure_backoff(now) {
                return self.app_ver();
            }
        } else if self
            .app_ver_failed_at
            .read()
            .is_some_and(|ts| now.saturating_duration_since(ts) < APP_VER_FAILURE_BACKOFF)
        {
            return self.app_ver();
        }

        match self.fetch_latest_app_ver().await {
            Ok(v) => v,
            Err(e) => {
                let failed_now = std::time::Instant::now();
                *self.app_ver_failed_at.write() = Some(failed_now);
                if use_global {
                    GLOBAL_APP_VER_CACHE.write().failed_at = Some(failed_now);
                }
                tracing::warn!(error = %e, fallback = %self.app_ver(), "failed to fetch latest 115 app version; keeping fallback");
                self.app_ver()
            }
        }
    }

    pub fn api_endpoints(&self) -> ApiEndpoints {
        self.endpoints.read().clone()
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn oss_http_client(&self) -> &reqwest::Client {
        &self.oss_http
    }

    pub fn use_internal_oss(&self) -> bool {
        self.use_internal_oss
    }

    pub fn with_internal_oss(mut self, enabled: bool) -> Self {
        self.use_internal_oss = enabled;
        self.oss_endpoint_cache.clear();
        self
    }

    pub fn oss_endpoint(&self) -> &'static str {
        if self.use_internal_oss {
            "https://oss-cn-shenzhen-internal.aliyuncs.com"
        } else {
            "https://oss-cn-shenzhen.aliyuncs.com"
        }
    }

    /// Return the currently cached dynamic OSS host, falling back to the default regional host.
    pub fn current_oss_endpoint(&self) -> String {
        if let Some(ep) = self.oss_endpoint_cache.get() {
            return ep.endpoint;
        }
        if self.use_internal_oss {
            OSS_INTERNAL_DEFAULT_ENDPOINT.to_owned()
        } else {
            OSS_DEFAULT_ENDPOINT.to_owned()
        }
    }

    pub fn invalidate_oss_endpoint_cache(&self) {
        self.oss_endpoint_cache.clear();
    }

    pub fn has_cached_oss_endpoint(&self) -> bool {
        self.oss_endpoint_cache.get().is_some()
    }

    /// Dynamically fetch and cache the real Aliyun OSS upload endpoint from 115
    /// (`/app/2.0/u/uploadinfo`, falling back to `3.0/getuploadinfo.php` and default host).
    pub async fn resolve_oss_endpoint(&self) -> Result<ResolvedOssEndpoint> {
        if let Some(cached) = self.oss_endpoint_cache.get() {
            return Ok(cached);
        }

        let (v2_url, fallback_url) = {
            let eps = self.endpoints.read();
            (eps.upload_info_v2.clone(), eps.upload_endpoint.clone())
        };

        for url in [v2_url, fallback_url] {
            if url.trim().is_empty() {
                continue;
            }
            let headers = self.auth_headers(None)?;
            let req = self.http.get(&url).headers(headers);
            let (status, body) = match self.send_traced("GET", &url, req).await {
                Ok(v) => v,
                Err(_) => continue,
            };
            match self.parse_checked_json_for_client(status, &body) {
                Ok(json) => {
                    if let Some(resolved) = parse_upload_endpoint_json(&json, self.use_internal_oss)
                    {
                        self.oss_endpoint_cache.set(resolved.clone());
                        return Ok(resolved);
                    }
                }
                Err(err) if err.is_auth() || err.is_rate_limited_or_risk() => return Err(err),
                Err(_) => continue,
            }
        }

        let fallback = ResolvedOssEndpoint {
            endpoint: if self.use_internal_oss {
                OSS_INTERNAL_DEFAULT_ENDPOINT.to_owned()
            } else {
                OSS_DEFAULT_ENDPOINT.to_owned()
            },
            get_token_url: None,
            dynamic: false,
        };
        self.oss_endpoint_cache.set(fallback.clone());
        Ok(fallback)
    }

    pub(crate) fn notify_cookie_failure(&self, reason: &str) {
        self.counters
            .cookie_failure_hooks_fired
            .fetch_add(1, Ordering::Relaxed);
        let acct = self.account_name();
        let instance_hook = self.cookie_failure_hook.read().clone();
        if let Some(hook) = instance_hook {
            hook(&acct, reason);
        }
        let global_hook = GLOBAL_COOKIE_FAILURE_HOOK.read().clone();
        if let Some(hook) = global_hook {
            hook(&acct, reason);
        }
    }

    pub(crate) fn observe_client_error(&self, err: &HexError) {
        *self.counters.last_error.write() = Some(err.to_string());
        match err {
            HexError::RateLimited(_) => {
                self.counters
                    .rate_limit_hits
                    .fetch_add(1, Ordering::Relaxed);
            }
            HexError::RiskBlocked(_) => {
                self.counters.waf_risk_hits.fetch_add(1, Ordering::Relaxed);
            }
            HexError::Auth(_) => {
                self.counters.auth_failures.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        if is_debug_115_enabled() {
            record_debug_115_event(Debug115Event::new(
                "sdk",
                self.account_name(),
                "ERROR",
                "sdk.observe_client_error",
                0,
                0,
                false,
                err.to_string(),
            ));
        }
    }

    async fn send_traced(
        &self,
        method: &str,
        url: &str,
        req: reqwest::RequestBuilder,
    ) -> Result<(u16, bytes::Bytes)> {
        let started = std::time::Instant::now();
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                match resp.bytes().await {
                    Ok(body) => {
                        if is_debug_115_enabled() {
                            record_debug_115_event(Debug115Event::new(
                                "sdk",
                                self.account_name(),
                                method,
                                url,
                                status,
                                started.elapsed().as_millis() as u64,
                                status < 400,
                                format!("bytes={}", body.len()),
                            ));
                        }
                        Ok((status, body))
                    }
                    Err(e) => {
                        let mapped = Self::map_reqwest_err(e);
                        if is_debug_115_enabled() {
                            record_debug_115_event(Debug115Event::new(
                                "sdk",
                                self.account_name(),
                                method,
                                url,
                                status,
                                started.elapsed().as_millis() as u64,
                                false,
                                mapped.to_string(),
                            ));
                        }
                        Err(mapped)
                    }
                }
            }
            Err(e) => {
                let mapped = Self::map_reqwest_err(e);
                if is_debug_115_enabled() {
                    record_debug_115_event(Debug115Event::new(
                        "sdk",
                        self.account_name(),
                        method,
                        url,
                        0,
                        started.elapsed().as_millis() as u64,
                        false,
                        mapped.to_string(),
                    ));
                }
                Err(mapped)
            }
        }
    }

    pub(crate) fn check_raw_http_status_for_client(&self, status: u16, body: &[u8]) -> Result<()> {
        self.counters.total_requests.fetch_add(1, Ordering::Relaxed);
        match Self::check_raw_http_status(status, body) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.observe_client_error(&err);
                // Only fire deterministic cookie-failure hook on genuine HTTP auth failures,
                // never on transient WAF/HTML RiskBlocked 403 pages.
                if matches!(err, HexError::Auth(_)) {
                    self.notify_cookie_failure(&format!("115 HTTP {status} auth failure"));
                }
                Err(err)
            }
        }
    }

    pub(crate) fn parse_checked_json_for_client(&self, status: u16, body: &[u8]) -> Result<Value> {
        self.check_raw_http_status_for_client(status, body)?;
        if body.iter().all(|b| b.is_ascii_whitespace()) {
            let err = HexError::Upstream {
                code: status as i64,
                message: format!("115 API returned empty response body (HTTP {status})"),
            };
            self.observe_client_error(&err);
            return Err(err);
        }
        let json: Value =
            serde_json::from_slice(body).map_err(|e| HexError::Serialization(e.to_string()))?;
        match Self::check_http_and_json_status(status, &json) {
            Ok(()) => Ok(json),
            Err(err) => {
                self.observe_client_error(&err);
                let errno = json_i64(&json, &["errno", "errNo", "errcode", "code"]).unwrap_or(0);
                if is_deterministic_cookie_failure_code(errno) {
                    self.notify_cookie_failure(&format!(
                        "115 login/cookie invalid (errno={errno})"
                    ));
                }
                Err(err)
            }
        }
    }

    fn check_upload_init_status_for_client(&self, json: &Value) -> Result<()> {
        match Self::check_upload_init_status(json) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.observe_client_error(&err);
                let code = json_i64(json, &["statuscode", "errno", "errcode"]).unwrap_or(0);
                if is_deterministic_cookie_failure_code(code) {
                    self.notify_cookie_failure(&format!(
                        "115 initupload login/cookie invalid (errno={code})"
                    ));
                }
                Err(err)
            }
        }
    }

    /// Structured diagnostic snapshot for `/api/debug/115`.
    pub fn debug_snapshot(&self) -> Value {
        let cred = self.cred.read();
        let uid = cred.as_ref().and_then(Credential::numeric_user_id);
        let has_credential = cred.is_some();
        drop(cred);

        let cached_ep = self.oss_endpoint_cache.get();
        let oss_endpoint = cached_ep
            .as_ref()
            .map(|e| e.endpoint.clone())
            .unwrap_or_else(|| self.current_oss_endpoint());
        let oss_endpoint_dynamic = cached_ep.as_ref().is_some_and(|e| e.dynamic);

        serde_json::json!({
            "account_name": self.account_name(),
            "uid": uid,
            "has_credential": has_credential,
            "use_internal_oss": self.use_internal_oss,
            "oss_endpoint": oss_endpoint,
            "oss_endpoint_dynamic": oss_endpoint_dynamic,
            "total_requests": self.counters.total_requests.load(Ordering::Relaxed),
            "auth_failures": self.counters.auth_failures.load(Ordering::Relaxed),
            "rate_limit_hits": self.counters.rate_limit_hits.load(Ordering::Relaxed),
            "waf_risk_hits": self.counters.waf_risk_hits.load(Ordering::Relaxed),
            "cookie_failure_hooks_fired": self.counters.cookie_failure_hooks_fired.load(Ordering::Relaxed),
            "last_error": self.counters.last_error.read().clone(),
            "has_instance_cookie_hook": self.cookie_failure_hook.read().is_some(),
            "has_global_cookie_hook": GLOBAL_COOKIE_FAILURE_HOOK.read().is_some(),
            "debug_115_enabled": is_debug_115_enabled(),
        })
    }

    fn auth_headers(&self, custom_ua: Option<&str>) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        if let Some(cred) = self.cred.read().as_ref() {
            let val = HeaderValue::from_str(&cred.to_cookie_header())
                .map_err(|e| HexError::Auth(format!("invalid cookie header: {e}")))?;
            headers.insert(COOKIE, val);
        }
        if let Some(ua) = custom_ua.filter(|s| !s.trim().is_empty())
            && let Ok(val) = HeaderValue::from_str(ua)
        {
            headers.insert(USER_AGENT, val);
        }
        Ok(headers)
    }

    fn map_reqwest_err(e: reqwest::Error) -> HexError {
        if e.is_timeout() {
            HexError::Network(format!("request timeout: {e}"))
        } else {
            HexError::Network(e.to_string())
        }
    }

    fn contains_waf_or_risk_html(body_preview: &str) -> bool {
        let lower = body_preview.to_ascii_lowercase();
        lower.contains("<html")
            || lower.contains("<!doctype")
            || lower.contains("errors.aliyun.com")
            || body_preview.contains("访问被阻断")
            || body_preview.contains("访问的URL可能对网站造成安全威胁")
            || lower.contains("访问的url可能对网站造成安全威胁")
    }

    fn is_rate_limit_message(msg: &str) -> bool {
        let lower = msg.to_ascii_lowercase();
        msg.contains("请求过于频繁")
            || msg.contains("频率限制")
            || msg.contains("操作频繁")
            || msg.contains("限流")
            || lower.contains("too many requests")
            || lower.contains("rate limit")
    }

    fn is_risk_message(msg: &str) -> bool {
        let lower = msg.to_ascii_lowercase();
        msg.contains("访问被阻断")
            || msg.contains("访问的URL可能对网站造成安全威胁")
            || lower.contains("访问的url可能对网站造成安全威胁")
            || lower.contains("errors.aliyun.com")
            || lower.contains("risk blocked")
            || msg.contains("安全验证")
    }

    pub(crate) fn check_raw_http_status(status: u16, body: &[u8]) -> Result<()> {
        if status == 405 || status == 429 {
            return Err(HexError::RateLimited(format!("115 returned HTTP {status}")));
        }
        let preview_len = body.len().min(2048);
        let preview = String::from_utf8_lossy(&body[..preview_len]);
        if Self::contains_waf_or_risk_html(&preview) {
            return Err(HexError::RiskBlocked(format!(
                "115 returned WAF/HTML risk block page (HTTP {status})"
            )));
        }
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!("115 returned HTTP {status}")));
        }
        if status >= 400 {
            return Err(HexError::Upstream {
                code: status as i64,
                message: format!("115 HTTP {status}"),
            });
        }
        Ok(())
    }

    pub(crate) fn parse_checked_json(status: u16, body: &[u8]) -> Result<Value> {
        Self::check_raw_http_status(status, body)?;
        let json: Value =
            serde_json::from_slice(body).map_err(|e| HexError::Serialization(e.to_string()))?;
        Self::check_http_and_json_status(status, &json)?;
        Ok(json)
    }

    fn check_http_and_json_status(status: u16, json: &Value) -> Result<()> {
        if status == 405 || status == 429 {
            return Err(HexError::RateLimited(format!("115 returned HTTP {status}")));
        }
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!("115 returned HTTP {status}")));
        }
        if status >= 400 {
            return Err(HexError::Upstream {
                code: status as i64,
                message: format!("115 HTTP {status}"),
            });
        }
        let state = json
            .get("state")
            .map(|v| match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                Value::String(s) => s == "true" || s == "1",
                _ => true,
            })
            .unwrap_or(true);
        let errno = json_i64(json, &["errno", "errNo", "errcode", "code"]).unwrap_or(0);
        let raw_msg = json_str(json, &["error", "error_msg", "msg", "message", "statusmsg"]);
        if let Some(ref m) = raw_msg {
            if Self::is_rate_limit_message(m) {
                return Err(HexError::RateLimited(format!(
                    "115 rate limited ({errno}): {m}"
                )));
            }
            if Self::is_risk_message(m) {
                return Err(HexError::RiskBlocked(format!(
                    "115 risk blocked ({errno}): {m}"
                )));
            }
        }
        if !state || (errno != 0 && errno != 200) {
            let msg = raw_msg.unwrap_or_else(|| "115 API error".to_owned());
            if is_deterministic_cookie_failure_code(errno) {
                return Err(HexError::Auth(format!("115 auth error ({errno}): {msg}")));
            }
            if matches!(errno, 405 | 429 | 911) {
                return Err(HexError::RiskBlocked(format!(
                    "115 risk/rate error ({errno}): {msg}"
                )));
            }
            if !state {
                return Err(HexError::Upstream {
                    code: errno,
                    message: msg,
                });
            }
        }
        Ok(())
    }

    // ---- Auth & QR Code ----

    pub async fn cookie_check(&self) -> Result<()> {
        let url = self.endpoints.read().status_check.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .get(&url)
            .query(&[("_", now_millis().to_string())])
            .headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        self.check_raw_http_status_for_client(status, &body)?;
        let json: Value =
            serde_json::from_slice(&body).map_err(|e| HexError::Serialization(e.to_string()))?;
        let state_ok = json
            .get("state")
            .map(|v| match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                Value::String(s) => s == "true" || s == "1",
                _ => false,
            })
            .unwrap_or(false);
        if !state_ok {
            if let Err(err) = Self::check_http_and_json_status(status, &json) {
                self.observe_client_error(&err);
                let errno = json_i64(&json, &["errno", "errNo", "errcode", "code"]).unwrap_or(0);
                if is_deterministic_cookie_failure_code(errno) || err.is_auth() {
                    self.notify_cookie_failure(&format!("115 cookie_check failed (errno={errno})"));
                }
                return Err(err);
            }
            let err = HexError::Auth("115 cookie invalid or expired".into());
            self.observe_client_error(&err);
            self.notify_cookie_failure("115 cookie_check returned state=false");
            return Err(err);
        }
        Ok(())
    }

    pub async fn get_user(&self) -> Result<UserInfo> {
        let url = self.endpoints.read().user_info.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .get(&url)
            .query(&[("_", now_secs().to_string())])
            .headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        let data = json.get("data").unwrap_or(&json);
        let user_id = json_i64(data, &["user_id", "uid"]).unwrap_or(0);
        if user_id > 0 {
            self.upload_meta.write().user_id = user_id;
        }
        let forever = json_bool(data, &["forever"]);
        let is_priv = json_bool(data, &["is_privilege"]);
        let priv_obj = data.get("privilege").filter(|v| v.is_object());
        let priv_state = priv_obj.is_some_and(|p| json_bool(p, &["state"]));
        let priv_expire = priv_obj.and_then(|p| json_i64(p, &["expire"])).unwrap_or(0);
        let vip_num = json_i64(data, &["vip", "is_vip"]).unwrap_or(0);
        let raw_expire = json_i64(data, &["expire"]).unwrap_or(0);
        let max_expire = raw_expire.max(priv_expire);
        let (level_name, vip_expire, is_vip) = if forever {
            ("永久 VIP".to_owned(), max_expire, true)
        } else if is_priv || priv_state {
            ("超级 VIP".to_owned(), max_expire, true)
        } else if vip_num > 0 {
            ("VIP".to_owned(), max_expire, true)
        } else {
            ("普通用户".to_owned(), 0, false)
        };
        let face = extract_user_face_url(data);
        Ok(UserInfo {
            user_id,
            user_name: json_str(data, &["user_name", "name"]).unwrap_or_default(),
            is_vip,
            vip_expire,
            face,
            forever,
            level_name,
        })
    }

    /// Single-request fetch of full-drive capacity AND active login devices (`GET /files/index_info`),
    /// strictly honoring `docs/115-api-reference.md` minimal-request principles.
    pub async fn index_info(&self) -> Result<IndexInfo> {
        let url = self.endpoints.read().file_index_info.clone();
        let headers = self.auth_headers(None)?;
        let req = self.http.get(&url).headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        let data = json.get("data").filter(|d| d.is_object()).unwrap_or(&json);
        let space_obj = data
            .get("space_info")
            .filter(|s| s.is_object())
            .unwrap_or(data);
        let total = space_obj
            .get("all_total")
            .and_then(|v| json_i64(v, &["size"]))
            .unwrap_or(0)
            .max(0) as u64;
        let used = space_obj
            .get("all_use")
            .and_then(|v| json_i64(v, &["size"]))
            .unwrap_or(0)
            .max(0) as u64;
        let free = space_obj
            .get("all_remain")
            .and_then(|v| json_i64(v, &["size"]))
            .map(|n| n.max(0) as u64)
            .unwrap_or_else(|| total.saturating_sub(used));

        let mut login_devices = Vec::new();
        if let Some(list) = data
            .get("login_devices_info")
            .filter(|v| v.is_object())
            .and_then(|v| v.get("list"))
            .and_then(Value::as_array)
        {
            for dev in list {
                if !dev.is_object() {
                    continue;
                }
                let ssoent = json_str(dev, &["ssoent"])
                    .map(|s| s.trim().to_ascii_uppercase())
                    .unwrap_or_default();
                login_devices.push(LoginDeviceInfo {
                    is_current: json_i64(dev, &["is_current"]).unwrap_or(0) as i32,
                    ssoent,
                    device: json_str(dev, &["device"]).unwrap_or_default(),
                    name: json_str(dev, &["name"]).unwrap_or_default(),
                    ip: json_str(dev, &["ip"]).unwrap_or_default(),
                    city: json_str(dev, &["city"]).unwrap_or_default(),
                    utime: json_i64(dev, &["utime"]).unwrap_or(0),
                    is_unusual: json_i64(dev, &["is_unusual"]).unwrap_or(0) as i32,
                });
            }
        }

        Ok(IndexInfo {
            space: SpaceInfo {
                total_bytes: total,
                used_bytes: used,
                free_bytes: free,
            },
            login_devices,
        })
    }

    pub async fn space_info(&self) -> Result<SpaceInfo> {
        self.index_info().await.map(|i| i.space)
    }

    /// Fetch complete 115 account info (profile, VIP level/expiry, space, ssoent, login_devices)
    /// using 2 minimal calls (`get_user` + `index_info`), 1:1 with Go `Driver115.GetAccountInfo`.
    pub async fn get_account_info(&self) -> Result<AccountInfo> {
        let user = self.get_user().await?;
        let idx = self.index_info().await?;
        Ok(self.assemble_account_info(&user, idx))
    }

    pub(crate) fn assemble_account_info(&self, user: &UserInfo, idx: IndexInfo) -> AccountInfo {
        let cred = self.cred.read().clone();
        let user_id = if user.user_id > 0 {
            user.user_id.to_string()
        } else {
            cred.as_ref()
                .and_then(Credential::numeric_user_id)
                .map(|id| id.to_string())
                .unwrap_or_default()
        };
        let mut ssoent = cred
            .as_ref()
            .and_then(|c| parse_sso_ent_from_uid(&c.uid))
            .unwrap_or_default();
        for dev in &idx.login_devices {
            if dev.is_current == 1 && !dev.ssoent.trim().is_empty() {
                ssoent = dev.ssoent.trim().to_ascii_uppercase();
                break;
            }
        }
        AccountInfo {
            user_id,
            user_name: user.user_name.clone(),
            face: user.face.clone(),
            level_name: user.level_name.clone(),
            is_vip: user.is_vip,
            forever: user.forever,
            expire: user.vip_expire,
            total_size: idx.space.total_bytes,
            used_size: idx.space.used_bytes,
            free_size: idx.space.free_bytes,
            ssoent,
            login_devices: idx.login_devices,
        }
    }

    pub async fn qrcode_start(&self) -> Result<QRCodeSession> {
        let req = self.http.get(API_QRCODE_TOKEN);
        let (status, body) = self.send_traced("GET", API_QRCODE_TOKEN, req).await?;
        let json = Self::parse_checked_json(status, &body)?;
        let data = json.get("data").cloned().unwrap_or(Value::Null);
        serde_json::from_value(data).map_err(|e| HexError::Serialization(e.to_string()))
    }

    pub async fn qrcode_status(&self, session: &QRCodeSession) -> Result<QRCodeStatus> {
        let req = self
            .http
            .get(API_QRCODE_STATUS)
            .timeout(Duration::from_secs(60))
            .query(&[
                ("uid", session.uid.as_str()),
                ("time", &session.time.to_string()),
                ("sign", session.sign.as_str()),
                ("_", &now_secs().to_string()),
            ]);
        let (status, body) = self.send_traced("GET", API_QRCODE_STATUS, req).await?;
        Self::check_raw_http_status(status, &body)?;
        let json: Value =
            serde_json::from_slice(&body).map_err(|e| HexError::Serialization(e.to_string()))?;
        let code = json_i64(&json, &["code", "errno", "errNo", "errcode"]).unwrap_or(0);
        if code == 40199002 {
            let msg = json_str(&json, &["message", "msg", "error"])
                .unwrap_or_else(|| "二维码已过期".to_owned());
            return Ok(QRCodeStatus {
                status: -1,
                msg,
                version: String::new(),
            });
        }
        Self::check_http_and_json_status(status, &json)?;
        let data = json.get("data").cloned().unwrap_or(Value::Null);
        match &data {
            Value::Null => Ok(QRCodeStatus {
                status: 0,
                msg: String::new(),
                version: String::new(),
            }),
            Value::Array(arr) if arr.is_empty() => Ok(QRCodeStatus {
                status: 0,
                msg: String::new(),
                version: String::new(),
            }),
            _ => serde_json::from_value(data).map_err(|e| HexError::Serialization(e.to_string())),
        }
    }

    async fn qrcode_login_with_app_at_url(
        &self,
        url: &str,
        uid: &str,
        app: &str,
    ) -> Result<Credential> {
        let req = self.http.post(url).form(&[("account", uid), ("app", app)]);
        let (status, body) = self.send_traced("POST", url, req).await?;
        let json = Self::parse_checked_json(status, &body)?;
        let cookie_obj = json
            .get("data")
            .and_then(|d| d.get("cookie"))
            .cloned()
            .unwrap_or(Value::Null);
        serde_json::from_value(cookie_obj).map_err(|e| HexError::Serialization(e.to_string()))
    }

    /// Exchange a confirmed QR login `uid` for a 115 `Credential` without modifying shared
    /// `self.cred` or `self.upload_meta`. Safe to call concurrently on a shared anonymous
    /// `Pan115Client` without cross-session credential clobbering.
    pub async fn qrcode_login_with_app_detached(&self, uid: &str, app: &str) -> Result<Credential> {
        let url = API_QRCODE_LOGIN_FMT.replace("{app}", app);
        self.qrcode_login_with_app_at_url(&url, uid, app).await
    }

    pub async fn qrcode_login_with_app(
        &self,
        session: &QRCodeSession,
        app: &str,
    ) -> Result<Credential> {
        let cred = self
            .qrcode_login_with_app_detached(session.uid.as_str(), app)
            .await?;
        self.set_credential(cred.clone());
        Ok(cred)
    }

    // ---- Low-Request Directory, Flat Scan & Incremental Behavior APIs ----

    /// Single-request path -> CID lookup (`GET /files/getid`, leading `/` stripped to match Go p115).
    pub async fn dir_name_to_cid(&self, path: &str) -> Result<String> {
        let clean = path.trim().trim_start_matches('/').trim_end_matches('/');
        if clean.is_empty() {
            return Ok("0".to_owned());
        }
        let url = self.endpoints.read().dir_name_2_cid.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .get(&url)
            .query(&[("path", clean)])
            .headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        let id = json_str(&json, &["id"]).unwrap_or_default();
        if id.is_empty() || id == "0" {
            return Err(HexError::NotFound(format!(
                "115 directory not found: {clean}"
            )));
        }
        Ok(id)
    }

    pub async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let url = self.endpoints.read().dir_add.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .post(&url)
            .headers(headers)
            .form(&[("pid", parent_id), ("cname", name)]);
        let (status, body) = self.send_traced("POST", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        json_str(&json, &["cid", "file_id"]).ok_or_else(|| HexError::Upstream {
            code: 0,
            message: "mkdir returned empty cid".into(),
        })
    }

    /// Fetch one page of files returning `(parsed_items, total_count, raw_page_len)`.
    /// Uses `asc=1&fc_mix=0` matching Go p115 for stable deterministic pagination.
    pub async fn list_page_raw(
        &self,
        dir_id: &str,
        offset: usize,
        limit: usize,
        show_dir: bool,
        file_type: Option<u8>,
    ) -> Result<(Vec<VfsFile>, usize, usize)> {
        let cid = if dir_id.is_empty() { "0" } else { dir_id };
        let eff_limit = limit.clamp(1, MAX_DIR_PAGE_LIMIT);
        let mut query = vec![
            ("aid", "1".to_owned()),
            ("cid", cid.to_owned()),
            ("o", "user_ptime".to_owned()),
            ("asc", "1".to_owned()),
            ("fc_mix", "0".to_owned()),
            ("offset", offset.to_string()),
            ("show_dir", if show_dir { "1" } else { "0" }.to_owned()),
            ("limit", eff_limit.to_string()),
            ("snap", "0".to_owned()),
            ("natsort", "0".to_owned()),
            ("record_open_time", "1".to_owned()),
            ("format", "json".to_owned()),
        ];
        if let Some(ft) = file_type.filter(|&t| t > 0) {
            query.push(("type", ft.to_string()));
        }

        let url = self.endpoints.read().file_list.clone();
        let headers = self.auth_headers(None)?;
        let req = self.http.get(&url).query(&query).headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let total = json_i64(&json, &["count"]).unwrap_or(0).max(0) as usize;
        // 115 silently falls back to root ("0") when the requested cid has been deleted or is invalid.
        // Reject such mismatches so callers never treat root directory entries as the requested subfolder.
        if cid != "0"
            && let Some(returned_cid) = json_str(&json, &["cid"])
            && !returned_cid.is_empty()
            && returned_cid != cid
        {
            return Err(HexError::NotFound(format!(
                "115 directory {cid} not found (upstream fell back to cid={returned_cid})"
            )));
        }
        let raw_arr = json.get("data").and_then(Value::as_array);
        let raw_len = raw_arr.map(Vec::len).unwrap_or(0);
        let items = raw_arr
            .map(|arr| arr.iter().filter_map(parse_file_item).collect())
            .unwrap_or_default();
        Ok((items, total, raw_len))
    }

    /// Fetch one page of files (`show_dir = true` for single level, `false` for flat recursive).
    /// Supports `limit=1150` and optional server-side `file_type=4` (video only).
    pub async fn list_page(
        &self,
        dir_id: &str,
        offset: usize,
        limit: usize,
        show_dir: bool,
        file_type: Option<u8>,
    ) -> Result<(Vec<VfsFile>, usize)> {
        let (items, total, _) = self
            .list_page_raw(dir_id, offset, limit, show_dir, file_type)
            .await?;
        Ok((items, total))
    }

    /// Single page of `proapi/downfolders` (5000/page, Browser UA) so callers can pace & charge every page.
    pub async fn download_dir_folders_page(
        &self,
        root_pick_code: &str,
        page: usize,
    ) -> Result<(Vec<DownFolderItem>, bool)> {
        let url = self.endpoints.read().downfolders.clone();
        let headers = self.auth_headers(Some(UA_115_BROWSER))?;
        let req = self
            .http
            .get(&url)
            .query(&[
                ("pickcode", root_pick_code),
                ("per_page", &DOWNFOLDERS_PER_PAGE.to_string()),
                ("page", &page.max(1).to_string()),
            ])
            .headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let data = json.get("data").unwrap_or(&json);
        let list = data
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut items = Vec::with_capacity(list.len());
        for item in &list {
            let fid = json_str(item, &["fid", "cid"]).unwrap_or_default();
            let pid = json_str(item, &["pid"]).unwrap_or_default();
            let name = json_str(item, &["fn", "n"]).unwrap_or_default();
            if !fid.is_empty() {
                items.push(DownFolderItem { fid, pid, name });
            }
        }
        let has_next = data
            .get("has_next_page")
            .map(|v| match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                _ => false,
            })
            .unwrap_or(false);
        Ok((items, has_next && !list.is_empty()))
    }

    /// High-throughput recursive folder hierarchy pull (`proapi/downfolders`, 5000/page).
    pub async fn download_dir_folders(&self, root_pick_code: &str) -> Result<Vec<DownFolderItem>> {
        const MAX_PAGES: usize = 10_000;
        let mut all = Vec::new();
        let mut seen_fids: HashSet<String> = HashSet::new();
        for page in 1..=MAX_PAGES {
            let (items, has_next) = self.download_dir_folders_page(root_pick_code, page).await?;
            let mut added_new = 0usize;
            for item in items {
                if seen_fids.insert(item.fid.clone()) {
                    all.push(item);
                    added_new += 1;
                }
            }
            if !has_next {
                return Ok(all);
            }
            if added_new == 0 {
                tracing::warn!(
                    root_pick_code = %root_pick_code,
                    page = page,
                    "115 downfolders pagination made zero progress while claiming has_next; stopping"
                );
                return Err(HexError::Upstream {
                    code: 0,
                    message: format!(
                        "115 downfolders pagination stalled at page {page} with repeated folder IDs"
                    ),
                });
            }
        }
        Err(HexError::Upstream {
            code: 0,
            message: format!("115 downfolders pagination exceeded max pages ({MAX_PAGES})"),
        })
    }

    /// Lightweight single-file/directory info lookup (`GET /files/get_info?file_id=<id>`).
    pub async fn get_file_info(&self, file_id: &str) -> Result<VfsFile> {
        let url = self.endpoints.read().file_info.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .get(&url)
            .query(&[("file_id", file_id)])
            .headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        let item = json
            .get("data")
            .and_then(|d| {
                if let Some(arr) = d.as_array() {
                    arr.first()
                } else if d.is_object() {
                    Some(d)
                } else {
                    None
                }
            })
            .unwrap_or(&json);
        let is_dir = json_str(item, &["file_category"]).as_deref() == Some("0")
            || item.get("is_dir").and_then(Value::as_bool).unwrap_or(false);
        let id = json_str(item, &["file_id", "cid", "fid"]).unwrap_or_else(|| file_id.to_owned());
        let name = json_str(item, &["file_name", "name", "n"]).unwrap_or_default();
        let pick_code = json_str(item, &["pick_code", "pickcode", "pc"]).unwrap_or_default();
        let sha1 = json_str(item, &["sha1", "sha"]).unwrap_or_default();
        let size = json_i64(item, &["size_byte", "file_size", "size", "s"]).unwrap_or(0);
        let parent_id = json_str(item, &["parent_id", "pid", "cid"]).unwrap_or_else(|| "0".into());
        Ok(VfsFile {
            id,
            parent_id,
            name,
            path: String::new(),
            size,
            is_dir,
            pick_code,
            sha1,
            ..Default::default()
        })
    }

    /// Single-request directory stats & ancestor path chain (`GET /category/get`).
    pub async fn stat(&self, dir_id: &str) -> Result<DirStat> {
        let url = self.endpoints.read().file_stat.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .get(&url)
            .query(&[("aid", "1"), ("cid", dir_id)])
            .headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let mut parents = Vec::new();
        if let Some(arr) = json.get("paths").and_then(Value::as_array) {
            for p in arr {
                let id = json_str(p, &["file_id", "cid"]).unwrap_or_default();
                let name = json_str(p, &["file_name", "name"]).unwrap_or_default();
                if !id.is_empty() {
                    parents.push((id, name));
                }
            }
        }
        Ok(DirStat {
            file_count: json_i64(&json, &["count"]).unwrap_or(0),
            folder_count: json_i64(&json, &["folder_count"]).unwrap_or(0),
            pick_code: json_str(&json, &["pick_code"]).unwrap_or_default(),
            sha1: json_str(&json, &["sha1"]).unwrap_or_default(),
            parents,
        })
    }

    /// Fetch full file metadata (name, size, sha1, pick_code, parent_id, path) for a file ID (`GET /category/get`).
    pub async fn get_file_stat(&self, file_id: &str) -> Result<VfsFile> {
        let url = self.endpoints.read().file_stat.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .get(&url)
            .query(&[("aid", "1"), ("cid", file_id)])
            .headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let name = json_str(&json, &["file_name", "name"]).unwrap_or_default();
        let mut parent_id = String::from("0");
        let mut path_parts = Vec::new();
        if let Some(arr) = json.get("paths").and_then(Value::as_array) {
            for p in arr {
                let cid = json_str(p, &["file_id", "cid"]).unwrap_or_default();
                let pname = json_str(p, &["file_name", "name"]).unwrap_or_default();
                if !cid.is_empty() && cid != "0" {
                    parent_id = cid;
                }
                if !pname.is_empty() && pname != "根目录" {
                    path_parts.push(pname);
                }
            }
        }
        if !name.is_empty() {
            path_parts.push(name.clone());
        }
        let path = if path_parts.is_empty() {
            String::new()
        } else {
            format!("/{}", path_parts.join("/"))
        };
        let is_dir = json_str(&json, &["file_category"]).as_deref() == Some("0");
        Ok(VfsFile {
            id: json_str(&json, &["file_id", "cid"]).unwrap_or_else(|| file_id.to_owned()),
            parent_id,
            name,
            path,
            size: json_i64(&json, &["size_byte", "file_size", "size"]).unwrap_or(0),
            is_dir,
            pick_code: json_str(&json, &["pick_code", "pickcode"]).unwrap_or_default(),
            sha1: json_str(&json, &["sha1"]).unwrap_or_default(),
            ..Default::default()
        })
    }

    /// Full-account incremental change stream (`GET /behavior/detail`, up to 500/page).
    pub async fn get_behavior_detail(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<BehaviorEvent>> {
        let eff_limit = limit.clamp(1, 500);
        let url = self.endpoints.read().behavior_detail.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .get(&url)
            .query(&[
                ("type", "".to_owned()),
                ("offset", offset.to_string()),
                ("limit", eff_limit.to_string()),
            ])
            .headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let raw_list = json
            .get("data")
            .and_then(|d| d.get("list"))
            .and_then(Value::as_array)
            .or_else(|| json.get("list").and_then(Value::as_array))
            .cloned()
            .unwrap_or_default();

        let mut events = Vec::with_capacity(raw_list.len());
        for item in raw_list {
            let raw_name = json_str(&item, &["file_name"]).unwrap_or_default();
            events.push(BehaviorEvent {
                id: json_i64(&item, &["id"]).unwrap_or(0),
                event_type: json_i64(&item, &["type"]).unwrap_or(0) as i32,
                file_id: json_str(&item, &["file_id"]).unwrap_or_default(),
                parent_id: json_str(&item, &["parent_id"]).unwrap_or_default(),
                file_name: unescape_html_entities(&raw_name),
                pick_code: json_str(&item, &["pick_code"]).unwrap_or_default(),
                sha1: json_str(&item, &["sha1"]).unwrap_or_default(),
                update_time: json_i64(&item, &["update_time"]).unwrap_or(0),
            });
        }
        Ok(events)
    }

    /// Server-side cross-directory search (`GET /files/search`, default limit 1150).
    pub async fn search(
        &self,
        cid: &str,
        keyword: &str,
        file_type: Option<u8>,
        suffix: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<VfsFile>> {
        let eff_limit = limit.clamp(1, MAX_DIR_PAGE_LIMIT);
        let mut query = vec![
            ("aid", "7".to_owned()),
            ("cid", if cid.is_empty() { "0" } else { cid }.to_owned()),
            ("format", "json".to_owned()),
            ("offset", offset.to_string()),
            ("limit", eff_limit.to_string()),
            ("search_value", keyword.to_owned()),
            ("type", file_type.unwrap_or(0).to_string()),
            ("count_folders", "1".to_owned()),
            ("o", "file_name".to_owned()),
            ("asc", "1".to_owned()),
        ];
        if let Some(sfx) = suffix.filter(|s| !s.is_empty()) {
            query.push(("suffix", sfx.to_owned()));
        }
        let url = self.endpoints.read().file_search.clone();
        let headers = self.auth_headers(None)?;
        let req = self.http.get(&url).query(&query).headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        Ok(json
            .get("data")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(parse_file_item).collect())
            .unwrap_or_default())
    }

    // ---- Batch Write Operations ----

    pub async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let form: Vec<(String, String)> = file_ids
            .iter()
            .enumerate()
            .map(|(i, fid)| (format!("fid[{i}]"), fid.clone()))
            .collect();
        let url = self.endpoints.read().file_delete.clone();
        self.post_basic_form(&url, &form).await
    }

    pub async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let mut form = vec![("pid".to_owned(), dst_dir_id.to_owned())];
        for (i, fid) in file_ids.iter().enumerate() {
            form.push((format!("fid[{i}]"), fid.clone()));
        }
        let url = self.endpoints.read().file_move.clone();
        self.post_basic_form(&url, &form).await
    }

    pub async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let mut form = vec![("pid".to_owned(), dst_dir_id.to_owned())];
        for (i, fid) in file_ids.iter().enumerate() {
            form.push((format!("fid[{i}]"), fid.clone()));
        }
        let url = self.endpoints.read().file_copy.clone();
        self.post_basic_form(&url, &form).await
    }

    pub async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        if renames.is_empty() {
            return Ok(());
        }
        let mut form = Vec::with_capacity(renames.len() + 2);
        let mut first = true;
        for (fid, new_name) in renames {
            if fid.is_empty() || new_name.is_empty() {
                continue;
            }
            if first {
                form.push(("fid".to_owned(), fid.clone()));
                form.push(("file_name".to_owned(), new_name.clone()));
                first = false;
            }
            form.push((format!("files_new_name[{fid}]"), new_name.clone()));
        }
        if first {
            return Ok(());
        }
        let url = self.endpoints.read().file_rename.clone();
        self.post_basic_form(&url, &form).await
    }

    async fn post_basic_form(&self, url: &str, form: &[(String, String)]) -> Result<()> {
        let headers = self.auth_headers(None)?;
        let req = self.http.post(url).headers(headers).form(form);
        let (status, body) = self.send_traced("POST", url, req).await?;
        let _ = self.parse_checked_json_for_client(status, &body)?;
        Ok(())
    }

    // ---- Recycle Bin Operations ----

    /// List items in the 115 recycle bin (`GET /rb`).
    pub async fn rb_list(&self, offset: usize, limit: usize) -> Result<Vec<RecycleBinItem>> {
        let url = self.endpoints.read().recycle_list.clone();
        let eff_limit = limit.clamp(1, 1150);
        let headers = self.auth_headers(None)?;
        let req = self.http.get(&url).headers(headers).query(&[
            ("aid", "7".to_owned()),
            ("cid", "0".to_owned()),
            ("format", "json".to_owned()),
            ("offset", offset.to_string()),
            ("limit", eff_limit.to_string()),
        ]);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let arr = json
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .iter()
            .filter_map(|item| {
                let file_id = json_str(item, &["id", "file_id"])?;
                Some(RecycleBinItem {
                    file_id,
                    file_name: json_str(item, &["file_name", "name"]).unwrap_or_default(),
                    file_size: json_i64(item, &["file_size", "size"]).unwrap_or(0),
                    parent_id: json_str(item, &["cid", "parent_id"]).unwrap_or_else(|| "0".into()),
                    parent_name: json_str(item, &["parent_name"]).unwrap_or_default(),
                    delete_time: json_i64(item, &["dtime", "delete_time"]).unwrap_or(0),
                })
            })
            .collect())
    }

    /// Permanently delete selected items from the recycle bin, or empty it completely when `rids` is empty (`POST /rb/clean`).
    pub async fn rb_clean(&self, password: &str, rids: &[String]) -> Result<()> {
        let mut form = vec![("password".to_owned(), password.to_owned())];
        for (idx, rid) in rids.iter().filter(|s| !s.trim().is_empty()).enumerate() {
            form.push((format!("rid[{idx}]"), rid.trim().to_owned()));
        }
        let url = self.endpoints.read().recycle_clean.clone();
        self.post_basic_form(&url, &form).await
    }

    /// Restore items from the recycle bin (`POST /rb/revert`).
    pub async fn rb_revert(&self, rids: &[String]) -> Result<()> {
        let clean_ids: Vec<&str> = rids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if clean_ids.is_empty() {
            return Ok(());
        }
        let form: Vec<(String, String)> = clean_ids
            .into_iter()
            .enumerate()
            .map(|(idx, rid)| (format!("rid[{idx}]"), rid.to_owned()))
            .collect();
        let url = self.endpoints.read().recycle_revert.clone();
        self.post_basic_form(&url, &form).await
    }

    // ---- Share & Offline Operations ----

    /// Create a 115 share link (`POST /share/send`) with optional custom receive code & validity duration.
    pub async fn share_send(
        &self,
        file_ids: &[String],
        opts: Option<&ShareSendOptions>,
    ) -> Result<ShareSendInfo> {
        let clean_ids: Vec<&str> = file_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if clean_ids.is_empty() {
            return Err(HexError::InvalidInput("file_ids cannot be empty".into()));
        }
        let mut form = vec![
            ("file_ids".to_owned(), clean_ids.join(",")),
            ("is_asc".to_owned(), "1".to_owned()),
            ("order".to_owned(), "file_name".to_owned()),
            ("ignore_warn".to_owned(), "1".to_owned()),
        ];

        let user_id = opts
            .and_then(|o| o.user_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                self.cred
                    .read()
                    .as_ref()
                    .and_then(Credential::numeric_user_id)
                    .map(|id| id.to_string())
            });
        if let Some(uid) = user_id {
            form.push(("user_id".to_owned(), uid));
        }
        if let Some(o) = opts {
            if let Some(ref rc) = o.receive_code {
                let trimmed = rc.trim();
                if !trimmed.is_empty() {
                    form.push(("receive_code".to_owned(), trimmed.to_owned()));
                }
            }
            if let Some(days) = o.share_duration_days {
                form.push(("share_duration".to_owned(), days.to_string()));
            }
        }

        let url = self.endpoints.read().share_send.clone();
        let headers = self.auth_headers(None)?;
        let req = self.http.post(&url).headers(headers).form(&form);
        let (status, body) = self.send_traced("POST", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        let data = json.get("data").unwrap_or(&json);
        let share_code = json_str(data, &["share_code"]).unwrap_or_default();
        let receive_code = json_str(data, &["receive_code"]).unwrap_or_default();
        let share_id = json_str(data, &["share_id"]).unwrap_or_default();
        let mut share_url = json_str(data, &["share_url"]).unwrap_or_default();
        if share_url.is_empty() && !share_code.is_empty() {
            share_url = if receive_code.is_empty() {
                format!("https://115cdn.com/s/{share_code}")
            } else {
                format!("https://115cdn.com/s/{share_code}?password={receive_code}")
            };
        }
        if share_code.is_empty() && share_url.is_empty() {
            return Err(HexError::Upstream {
                code: 0,
                message: "115 share/send returned empty share_code".into(),
            });
        }
        Ok(ShareSendInfo {
            share_code,
            receive_code,
            share_url,
            share_id,
        })
    }

    pub async fn share_snap_page(
        &self,
        share_code: &str,
        receive_code: &str,
        cid: &str,
        offset: usize,
        limit: usize,
    ) -> Result<ShareSnapPage> {
        let mut headers = self.auth_headers(None)?;
        let referer = format!("https://115cdn.com/s/{share_code}?password={receive_code}&");
        if let Ok(val) = HeaderValue::from_str(&referer) {
            headers.insert(REFERER, val);
        }
        let url = self.endpoints.read().share_snap.clone();
        let req = self.http.get(&url).headers(headers).query(&[
            ("share_code", share_code),
            ("receive_code", receive_code),
            ("cid", cid),
            ("limit", &limit.clamp(1, 1000).to_string()),
            ("offset", &offset.to_string()),
            ("asc", "0"),
            ("format", "json"),
        ]);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        let data = json.get("data").unwrap_or(&json);
        let shareinfo = data.get("shareinfo");
        let share_title = shareinfo
            .and_then(|s| json_str(s, &["share_title"]))
            .unwrap_or_default();
        let forbid_reason = shareinfo
            .and_then(|s| json_str(s, &["forbid_reason"]))
            .unwrap_or_default();
        let have_vio_file = shareinfo
            .and_then(|s| json_i64(s, &["have_vio_file"]))
            .unwrap_or(0);
        let list = data
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let count = json_i64(data, &["count"])
            .unwrap_or(list.len() as i64)
            .max(0) as usize;
        let items = list
            .iter()
            .map(|item| {
                let fid = json_str(item, &["fid", "file_id", "id"]).unwrap_or_default();
                let cid_val = json_str(item, &["cid"]).unwrap_or_default();
                let fc = json_i64(item, &["fc"]);
                let is_dir = (fid.is_empty() && !cid_val.is_empty())
                    || (fc == Some(0) && !cid_val.is_empty() && json_str(item, &["fid"]).is_none());
                ShareSnapItem {
                    file_id: if is_dir { cid_val.clone() } else { fid },
                    parent_id: json_str(item, &["pid"]).unwrap_or(cid_val),
                    name: json_str(item, &["n", "fn"]).unwrap_or_default(),
                    size: json_i64(item, &["s", "fs"]).unwrap_or(0),
                    is_dir,
                    sha1: json_str(item, &["sha"]).unwrap_or_default(),
                }
            })
            .collect();
        Ok(ShareSnapPage {
            items,
            count,
            share_title,
            forbid_reason,
            have_vio_file,
        })
    }

    pub async fn share_snap(
        &self,
        share_code: &str,
        receive_code: &str,
        cid: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ShareSnapItem>> {
        self.share_snap_page(share_code, receive_code, cid, offset, limit)
            .await
            .map(|p| p.items)
    }

    /// Recursively browse a 115 share link with depth, directory-count, and pagination guards
    /// (matching Go `list115ShareFilesRecursive`: default depth 4, max depth 8, max 40 dirs, 10 pages/dir).
    pub async fn list_share_files_recursive(
        &self,
        share_code: &str,
        receive_code: &str,
        max_depth: usize,
    ) -> Result<Vec<VfsFile>> {
        let eff_max_depth = if max_depth == 0 { 4 } else { max_depth.min(8) };
        const PAGE_LIMIT: usize = 1000;
        const MAX_PAGES_PER_DIR: usize = 10;
        const MAX_DIRS_VISITED: usize = 40;

        let fetch_all_pages = |cid: String| async move {
            let mut items = Vec::new();
            let mut active_cid = cid;
            let mut meta_title = String::new();
            for page_idx in 0..MAX_PAGES_PER_DIR {
                let offset = page_idx * PAGE_LIMIT;
                let mut page = self
                    .share_snap_page(share_code, receive_code, &active_cid, offset, PAGE_LIMIT)
                    .await?;
                if page_idx == 0 {
                    if !page.forbid_reason.is_empty() || page.have_vio_file > 0 {
                        return Err(HexError::RiskBlocked(format!(
                            "share content forbidden or violated: {}",
                            page.forbid_reason
                        )));
                    }
                    meta_title = page.share_title.clone();
                    if page.items.is_empty() && active_cid == "0" {
                        active_cid = String::new();
                        page = self
                            .share_snap_page(share_code, receive_code, "", 0, PAGE_LIMIT)
                            .await?;
                    }
                }
                let got = page.items.len();
                let total = page.count;
                items.extend(page.items);
                if got < PAGE_LIMIT || items.len() >= total {
                    break;
                }
            }
            Ok::<(Vec<ShareSnapItem>, String), HexError>((items, meta_title))
        };

        let (root_items, _title) = fetch_all_pages("0".to_owned()).await?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();

        append_share_snap_items(
            root_items,
            "",
            0,
            eff_max_depth,
            &mut seen,
            &mut queue,
            &mut out,
        );

        let mut visited_dirs = 0usize;
        while let Some((cid, prefix, depth)) = queue.pop_front() {
            if visited_dirs >= MAX_DIRS_VISITED {
                break;
            }
            visited_dirs += 1;
            match fetch_all_pages(cid).await {
                Ok((sub_items, _)) => append_share_snap_items(
                    sub_items,
                    &prefix,
                    depth,
                    eff_max_depth,
                    &mut seen,
                    &mut queue,
                    &mut out,
                ),
                Err(e) if e.is_rate_limited_or_risk() || e.is_auth() => return Err(e),
                Err(_) => continue,
            }
        }

        Ok(out)
    }

    pub async fn share_receive(
        &self,
        share_code: &str,
        receive_code: &str,
        dst_dir_id: &str,
        file_ids: &[String],
    ) -> Result<()> {
        if file_ids.is_empty() {
            return Err(HexError::InvalidInput("file_ids cannot be empty".into()));
        }
        let mut headers = self.auth_headers(None)?;
        let referer = format!("https://115cdn.com/s/{share_code}?password={receive_code}&");
        if let Ok(val) = HeaderValue::from_str(&referer) {
            headers.insert(REFERER, val);
        }
        let url = self.endpoints.read().share_receive.clone();
        let req = self.http.post(&url).headers(headers).form(&[
            ("share_code", share_code),
            ("receive_code", receive_code),
            (
                "cid",
                if dst_dir_id.is_empty() {
                    "0"
                } else {
                    dst_dir_id
                },
            ),
            ("file_id", &file_ids.join(",")),
            ("is_check", "0"),
        ]);
        let (status, body) = self.send_traced("POST", &url, req).await?;
        let _ = self.parse_checked_json_for_client(status, &body)?;
        Ok(())
    }

    /// List offline tasks with complete pagination & quota metadata (`POST lixian/?ct=lixian&ac=task_lists`).
    pub async fn offline_list(&self, page: u64) -> Result<OfflineTaskListResponse> {
        let url = self.endpoints.read().offline_list.clone();
        let headers = self.auth_headers(None)?;
        let req = self
            .http
            .post(&url)
            .headers(headers)
            .query(&[("page", page.to_string())]);
        let (status, body) = self.send_traced("POST", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        let raw_tasks = json
            .get("tasks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let tasks: Vec<OfflineTaskItem> = raw_tasks
            .iter()
            .map(|t| OfflineTaskItem {
                info_hash: json_str(t, &["info_hash"]).unwrap_or_default(),
                name: json_str(t, &["name"]).unwrap_or_default(),
                size: json_i64(t, &["size"]).unwrap_or(0),
                url: json_str(t, &["url"]).unwrap_or_default(),
                status: json_i64(t, &["status"]).unwrap_or(0) as i32,
                percent_done: t.get("percentDone").and_then(Value::as_f64).unwrap_or(0.0),
                file_id: json_str(t, &["file_id"]).unwrap_or_default(),
                dir_id: json_str(t, &["wp_path_id"]).unwrap_or_default(),
                add_time: json_i64(t, &["add_time"]).unwrap_or(0),
            })
            .collect();

        let count = json_i64(&json, &["count"]).unwrap_or(tasks.len() as i64);
        let page_num = json_i64(&json, &["page"]).unwrap_or(page as i64);
        let page_row = json_i64(&json, &["page_row"]).unwrap_or(0);
        let page_count = json_i64(&json, &["page_count"]).unwrap_or_else(|| {
            if page_row > 0 && count > 0 {
                (count + page_row - 1) / page_row
            } else if count > 0 {
                1
            } else {
                0
            }
        });
        let total = json_i64(&json, &["total"]).unwrap_or(0);
        let quota_total = json_i64(&json, &["quota_total", "total"]).unwrap_or(total);
        let quota_remain = json_i64(&json, &["quota_remain", "quota", "left"]).unwrap_or(0);

        Ok(OfflineTaskListResponse {
            page: page_num,
            page_count,
            page_row,
            count,
            total,
            quota_total,
            quota_remain,
            tasks,
        })
    }

    pub async fn list_offline_tasks(&self, page: u64) -> Result<Vec<OfflineTaskItem>> {
        self.offline_list(page).await.map(|r| r.tasks)
    }

    /// Delete one or more offline tasks by `info_hash` (`POST lixian/?ct=lixian&ac=task_del`).
    pub async fn offline_delete(&self, hashes: &[String], delete_files: bool) -> Result<()> {
        let clean: Vec<&str> = hashes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if clean.is_empty() {
            return Ok(());
        }
        let mut form = Vec::with_capacity(clean.len() + 1);
        for (i, h) in clean.into_iter().enumerate() {
            form.push((format!("hash[{i}]"), h.to_owned()));
        }
        form.push((
            "flag".to_owned(),
            if delete_files { "1" } else { "0" }.to_owned(),
        ));
        let url = self.endpoints.read().offline_del.clone();
        self.post_basic_form(&url, &form).await
    }

    /// Clear offline tasks by status flag (`POST lixian/?ct=lixian&ac=task_clear`).
    /// 115 flags: 0=completed, 1=all, 2=failed, 3=downloading, 4=completed+files, 5=all+files.
    pub async fn offline_clear(&self, clear_flag: i64) -> Result<()> {
        let form = vec![("flag".to_owned(), clear_flag.to_string())];
        let url = self.endpoints.read().offline_clear.clone();
        self.post_basic_form(&url, &form).await
    }

    /// Fetch offline `(sign, time)` token from `GET /?ct=offline&ac=space`.
    pub async fn fetch_offline_space(&self) -> Result<(String, String)> {
        let url = self.endpoints.read().offline_space.clone();
        let mut space_headers = self.auth_headers(None)?;
        space_headers.insert(REFERER, HeaderValue::from_static("https://115.com/"));
        let req = self
            .http
            .get(&url)
            .headers(space_headers)
            .query(&[("_", now_millis().to_string())]);
        let (space_status, space_body) = self.send_traced("GET", &url, req).await?;
        let space_json = self.parse_checked_json_for_client(space_status, &space_body)?;

        let sign = json_str(&space_json, &["sign"]).unwrap_or_default();
        let time_val = json_str(&space_json, &["time"]).unwrap_or_default();
        if sign.is_empty() || time_val.is_empty() {
            return Err(HexError::Upstream {
                code: 0,
                message: "115 offline space response missing sign/time".into(),
            });
        }
        Ok((sign, time_val))
    }

    /// Submit single or batched offline URIs using an already-fetched `(user_id, sign, time)`.
    pub async fn submit_offline_uris_with_sign(
        &self,
        user_id: i64,
        sign: &str,
        time_val: &str,
        uris: &[String],
        save_dir_id: &str,
    ) -> Result<Vec<String>> {
        if uris.is_empty() {
            return Ok(Vec::new());
        }
        let wp_path_id = if save_dir_id.trim().is_empty() {
            "0"
        } else {
            save_dir_id.trim()
        };
        let mut form = vec![
            ("wp_path_id".to_owned(), wp_path_id.to_owned()),
            ("uid".to_owned(), user_id.to_string()),
            ("sign".to_owned(), sign.to_owned()),
            ("time".to_owned(), time_val.to_owned()),
            ("savepath".to_owned(), String::new()),
        ];
        let endpoint = if uris.len() == 1 {
            form.push(("url".to_owned(), uris[0].clone()));
            self.endpoints.read().offline_add_single.clone()
        } else {
            for (i, u) in uris.iter().enumerate() {
                form.push((format!("url[{i}]"), u.clone()));
            }
            self.endpoints.read().offline_add_batch.clone()
        };

        let mut headers = self.auth_headers(None)?;
        headers.insert(REFERER, HeaderValue::from_static("https://115.com/"));
        let req = self.http.post(&endpoint).headers(headers).form(&form);
        let (status, body) = self.send_traced("POST", &endpoint, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let mut hashes = Vec::new();
        if let Some(h) = json_str(&json, &["info_hash"]) {
            hashes.push(h);
        }
        if let Some(arr) = json.get("result").and_then(Value::as_array) {
            let mut failed_msgs = Vec::new();
            let mut failed_code: i64 = 0;
            let mut positional = Vec::with_capacity(arr.len());
            let mut ok_count = 0usize;
            for item in arr {
                let item_ok = item
                    .get("state")
                    .map(|v| match v {
                        Value::Bool(b) => *b,
                        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                        _ => true,
                    })
                    .unwrap_or(true);
                if let Some(h) = json_str(item, &["info_hash"]) {
                    positional.push(h);
                    ok_count += 1;
                } else if !item_ok {
                    let item_code =
                        json_i64(item, &["errcode", "errno", "errNo", "code"]).unwrap_or(0);
                    if item_code != 0 && failed_code == 0 {
                        failed_code = item_code;
                    }
                    let msg = json_str(item, &["error_msg", "msg", "error"])
                        .unwrap_or_else(|| "offline item rejected".into());
                    failed_msgs.push(msg);
                    // Preserve positional alignment with input `uris` so later indices never shift.
                    positional.push(String::new());
                } else {
                    positional.push(String::new());
                    ok_count += 1;
                }
            }
            if ok_count == 0 && !failed_msgs.is_empty() {
                return Err(HexError::Upstream {
                    code: failed_code,
                    message: failed_msgs.join("; "),
                });
            }
            if !failed_msgs.is_empty() && uris.len() > 1 {
                return Err(HexError::Upstream {
                    code: failed_code,
                    message: failed_msgs.join("; "),
                });
            }
            if hashes.is_empty() {
                hashes = positional;
            }
        }
        Ok(hashes)
    }

    pub async fn add_offline_uris(
        &self,
        uris: &[String],
        save_dir_id: &str,
    ) -> Result<Vec<String>> {
        if uris.is_empty() {
            return Ok(Vec::new());
        }
        let user_id = self.ensure_user_id().await?;
        let (sign, time_val) = self.fetch_offline_space().await?;
        self.submit_offline_uris_with_sign(user_id, &sign, &time_val, uris, save_dir_id)
            .await
    }

    // ---- 302 Direct Download URL Resolution (m115 encrypted) ----

    /// Resolve direct CDN download URL via Chrome API (`proapi.115.com/app/chrome/downurl`)
    /// bound to the exact client `user_agent`.
    pub async fn download_with_ua(
        &self,
        pick_code: &str,
        user_agent: &str,
    ) -> Result<DownloadInfo> {
        let key = m115::generate_key();
        let payload = serde_json::to_vec(&serde_json::json!({ "pickcode": pick_code }))
            .map_err(|e| HexError::Serialization(e.to_string()))?;
        let encoded = m115::encode(&payload, key);

        let trimmed_ua = user_agent.trim();
        let ua = if trimmed_ua.is_empty() {
            UA_DEFAULT
        } else {
            trimmed_ua
        };
        let url = self.endpoints.read().download_get_url.clone();
        let headers = self.auth_headers(Some(ua))?;
        let req = self
            .http
            .post(&url)
            .query(&[("t", now_secs().to_string())])
            .headers(headers)
            .form(&[("data", encoded)]);
        let (status, body) = self.send_traced("POST", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let encoded_data =
            json.get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| HexError::Upstream {
                    code: 0,
                    message: "115 download response missing encrypted data".into(),
                })?;
        let decoded = m115::decode(encoded_data, key)?;
        Self::parse_chrome_download_payload(pick_code, user_agent, &decoded)
    }

    pub(crate) fn parse_chrome_download_payload(
        pick_code: &str,
        user_agent: &str,
        decoded: &[u8],
    ) -> Result<DownloadInfo> {
        let map: HashMap<String, Value> =
            serde_json::from_slice(decoded).map_err(|e| HexError::Serialization(e.to_string()))?;
        let trimmed_ua = user_agent.trim();

        for (_fid, info) in map {
            let file_size = json_i64(&info, &["file_size"]).unwrap_or(0);
            if file_size < 0 {
                return Err(HexError::NotFound("115 download target is empty".into()));
            }
            let url = info
                .get("url")
                .and_then(|u| u.get("url").and_then(Value::as_str).or_else(|| u.as_str()))
                .unwrap_or_default()
                .to_owned();
            if url.is_empty() {
                continue;
            }
            let file_name = json_str(&info, &["file_name"])
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| extract_file_name_from_download_url(&url));
            // 115 proapi CDN links are UA-signed and do NOT require Cookie on the CDN request.
            // Never attach `Cookie` to DownloadInfo.headers, and keep User-Agent matching the
            // caller's requested UA so genuine 302 redirects are served without forcing proxy mode.
            let mut out_headers = HashMap::new();
            if !trimmed_ua.is_empty() {
                out_headers.insert("User-Agent".to_owned(), trimmed_ua.to_owned());
            }
            return Ok(DownloadInfo {
                url,
                file_name,
                file_size,
                pick_code: pick_code.to_owned(),
                headers: out_headers,
            });
        }
        Err(HexError::NotFound(format!(
            "115 download URL not returned for pick_code {pick_code}"
        )))
    }

    /// Fallback download URL resolver via Android API (`proapi.115.com/android/2.0/ufile/download`).
    pub async fn download_with_ua_android(
        &self,
        pick_code: &str,
        user_agent: &str,
    ) -> Result<DownloadInfo> {
        let key = m115::generate_key();
        let payload = serde_json::to_vec(&serde_json::json!({ "pick_code": pick_code }))
            .map_err(|e| HexError::Serialization(e.to_string()))?;
        let encoded = m115::encode(&payload, key);

        let trimmed_ua = user_agent.trim();
        let ua = if trimmed_ua.is_empty() {
            UA_DEFAULT
        } else {
            trimmed_ua
        };
        let url = self.endpoints.read().download_android_url.clone();
        let headers = self.auth_headers(Some(ua))?;
        let req = self
            .http
            .post(&url)
            .query(&[("t", now_secs().to_string())])
            .headers(headers)
            .form(&[("data", encoded)]);
        let (status, body) = self.send_traced("POST", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        let encoded_data =
            json.get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| HexError::Upstream {
                    code: 0,
                    message: "115 android download missing encrypted data".into(),
                })?;
        let decoded = m115::decode(encoded_data, key)?;
        Self::parse_android_download_payload(pick_code, user_agent, &decoded)
    }

    pub(crate) fn parse_android_download_payload(
        pick_code: &str,
        user_agent: &str,
        decoded: &[u8],
    ) -> Result<DownloadInfo> {
        let info: Value =
            serde_json::from_slice(decoded).map_err(|e| HexError::Serialization(e.to_string()))?;
        let trimmed_ua = user_agent.trim();
        let url = json_str(&info, &["url"]).unwrap_or_default();
        if url.is_empty() {
            return Err(HexError::NotFound("android download URL empty".into()));
        }
        let file_name = json_str(&info, &["file_name", "fn"])
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| extract_file_name_from_download_url(&url));
        // 115 Android CDN links are UA-signed and do NOT require Cookie; keep headers 302-clean.
        let mut out_headers = HashMap::new();
        if !trimmed_ua.is_empty() {
            out_headers.insert("User-Agent".to_owned(), trimmed_ua.to_owned());
        }
        Ok(DownloadInfo {
            url,
            file_name,
            file_size: 0,
            pick_code: pick_code.to_owned(),
            headers: out_headers,
        })
    }

    /// Compute 115 Android daily points sign-in token: `SHA1("<uid>-Points_Sign@#115-<ts>")`.
    pub fn build_points_sign_token(user_id: i64, ts: i64) -> String {
        let raw = format!("{user_id}-Points_Sign@#115-{ts}");
        hex::encode(Sha1::digest(raw.as_bytes()))
    }

    /// Return the uppercased terminal/device SSOEnt tag (e.g. `A1`, `R1`, `F1`) of the current cookie.
    pub fn cookie_sso_ent(&self) -> String {
        self.cred
            .read()
            .as_ref()
            .and_then(|c| parse_sso_ent_from_uid(&c.uid))
            .unwrap_or_default()
    }

    /// Perform real 115 daily points check-in (`POST proapi.115.com/android/2.0/user/points_sign`).
    ///
    /// Note: 115's Android `proapi` sign-in endpoint rejects Web (`A1`) cookies with
    /// `errno=99 ("请重新登录")` even when the Cookie session itself is completely valid.
    /// Therefore, auth errors from `points_sign` are ALWAYS cross-checked via `cookie_check()`
    /// before triggering protective cookie auto-disable:
    /// - `cookie_check() == Ok(())`: cookie is healthy; withhold `notify_cookie_failure` and
    ///   return `ERRNO_POINTS_SIGN_UNSUPPORTED_TERMINAL`.
    /// - `cookie_check() == Err(HexError::Auth(_))`: cookie is genuinely invalid (`cookie_check()`
    ///   already fired `notify_cookie_failure`); propagate the auth error.
    /// - `cookie_check()` hits a transient network/rate/risk error: withhold `notify_cookie_failure`
    ///   to avoid disabling a healthy account on transient failures.
    pub async fn points_sign_in(&self) -> Result<Value> {
        let user_id = self.ensure_user_id().await?;
        if user_id <= 0 {
            return Err(HexError::Auth(
                "115 points sign-in requires valid numeric UID".into(),
            ));
        }
        let ts = now_secs();
        let token = Self::build_points_sign_token(user_id, ts);
        let ts_str = ts.to_string();
        let mut headers = self.auth_headers(Some(UA_115_DISK))?;
        headers.insert(ORIGIN, HeaderValue::from_static("https://proapi.115.com"));
        headers.insert(REFERER, HeaderValue::from_static("https://proapi.115.com/"));
        let url = self.endpoints.read().points_sign_in.clone();
        let req = self
            .http
            .post(&url)
            .headers(headers)
            .form(&[("token", token.as_str()), ("token_time", ts_str.as_str())]);
        let (status, body) = self.send_traced("POST", &url, req).await?;

        if body.iter().all(|b| b.is_ascii_whitespace()) {
            let err = HexError::Upstream {
                code: status as i64,
                message: format!("115 points sign-in returned empty response body (HTTP {status})"),
            };
            self.observe_client_error(&err);
            return Err(err);
        }

        // Go parity: treat `state=false, errno=0, data.is_sign=1` ("今日已签到") as success.
        if status < 400
            && let Ok(raw_json) = serde_json::from_slice::<Value>(&body)
        {
            let errno = json_i64(&raw_json, &["errno", "errNo", "errcode", "code"]).unwrap_or(0);
            let is_sign = raw_json
                .pointer("/data/is_sign")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                })
                .unwrap_or(0);
            if errno == 0 && is_sign == 1 {
                return Ok(raw_json);
            }
        }

        match Self::parse_checked_json(status, &body) {
            Ok(json) => Ok(json),
            Err(err) if matches!(err, HexError::Auth(_)) => match self.cookie_check().await {
                Ok(()) => {
                    let ssoent = self.cookie_sso_ent();
                    let terminal_desc = if ssoent.is_empty() {
                        "当前登录端".to_owned()
                    } else {
                        format!("登录端 {ssoent}")
                    };
                    Err(HexError::Upstream {
                        code: ERRNO_POINTS_SIGN_UNSUPPORTED_TERMINAL,
                        message: format!(
                            "115 签到接口不支持{terminal_desc}（Cookie 仍有效，未停用）；如需自动签到请改用小程序/Android/TV 端 Cookie（上游返回: {err}）"
                        ),
                    })
                }
                Err(HexError::Auth(_)) => {
                    // `cookie_check()` already observed the auth error and fired
                    // `notify_cookie_failure`; return the original points_sign auth error.
                    Err(err)
                }
                Err(transient_err) => Err(HexError::Upstream {
                    code: 0,
                    message: format!(
                        "115 签到返回鉴权异常但二次校验遇到临时错误，已暂缓停用 Cookie（签到错误: {err}；二次校验: {transient_err}）"
                    ),
                }),
            },
            Err(err) => {
                self.observe_client_error(&err);
                Err(err)
            }
        }
    }

    // ---- Upload (Rapid SHA-1 + Range Challenge + Aliyun OSS PutObject / Multipart) ----

    pub async fn ensure_upload_meta(&self) -> Result<(i64, String, u64)> {
        {
            let meta = self.upload_meta.read();
            if meta.user_id > 0 && !meta.user_key.is_empty() {
                return Ok((meta.user_id, meta.user_key.clone(), meta.size_limit));
            }
        }
        let url = self.endpoints.read().upload_info.clone();
        let headers = self.auth_headers(None)?;
        let req = self.http.post(&url).headers(headers);
        let (status, body) = self.send_traced("POST", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;

        if let Some(ep) = parse_upload_endpoint_json(&json, self.use_internal_oss) {
            self.oss_endpoint_cache.set(ep);
        }

        let user_id = json_i64(&json, &["user_id"]).unwrap_or(0);
        let user_key = json_str(&json, &["userkey"]).unwrap_or_default();
        let size_limit =
            json_i64(&json, &["size_limit"]).unwrap_or(115 * 1024 * 1024 * 1024) as u64;
        if user_id <= 0 || user_key.is_empty() {
            return Err(HexError::Auth("failed to fetch 115 upload userkey".into()));
        }
        {
            let mut meta = self.upload_meta.write();
            meta.user_id = user_id;
            meta.user_key = user_key.clone();
            meta.size_limit = size_limit;
        }
        Ok((user_id, user_key, size_limit))
    }

    pub async fn ensure_user_id(&self) -> Result<i64> {
        let existing = self.upload_meta.read().user_id;
        if existing > 0 {
            return Ok(existing);
        }
        if let Some(uid) = self
            .cred
            .read()
            .as_ref()
            .and_then(Credential::numeric_user_id)
        {
            self.upload_meta.write().user_id = uid;
            return Ok(uid);
        }
        let info = self.get_user().await?;
        Ok(info.user_id)
    }

    pub async fn get_oss_token(&self) -> Result<OssCredentials> {
        let configured_url = self.endpoints.read().upload_oss_token.clone();
        let url = if configured_url == API_UPLOAD_OSS_TOKEN {
            self.oss_endpoint_cache
                .get()
                .and_then(|ep| ep.get_token_url)
                .filter(|u| !u.trim().is_empty())
                .unwrap_or(configured_url)
        } else {
            configured_url
        };
        let headers = self.auth_headers(None)?;
        let req = self.http.get(&url).headers(headers);
        let (status, body) = self.send_traced("GET", &url, req).await?;
        let json = self.parse_checked_json_for_client(status, &body)?;
        let access_key_id = json_str(&json, &["AccessKeyId", "AccessKeyID"]).unwrap_or_default();
        let access_key_secret = json_str(&json, &["AccessKeySecret"]).unwrap_or_default();
        let security_token = json_str(&json, &["SecurityToken"]).unwrap_or_default();
        if access_key_id.is_empty() || access_key_secret.is_empty() {
            return Err(HexError::Upstream {
                code: 0,
                message: "115 OSS token missing credentials".into(),
            });
        }
        Ok(OssCredentials {
            access_key_id,
            access_key_secret,
            security_token,
        })
    }

    /// Exact match of Go `Pan115Client.GenerateSignature`.
    pub fn generate_upload_signature(
        user_id: i64,
        user_key: &str,
        file_id: &str,
        target: &str,
    ) -> String {
        let inner = Sha1::digest(format!("{user_id}{file_id}{target}0").as_bytes());
        let inner_hex = hex::encode(inner);
        let outer = Sha1::digest(format!("{user_key}{inner_hex}000000").as_bytes());
        hex::encode_upper(outer)
    }

    /// Exact match of Go `Pan115Client.GenerateToken`.
    pub fn generate_upload_token(
        user_id: i64,
        file_id: &str,
        timestamp: &str,
        file_size: &str,
        sign_key: &str,
        sign_val: &str,
        app_ver: &str,
    ) -> String {
        let uid_str = user_id.to_string();
        let uid_md5 = hex::encode(Md5::digest(uid_str.as_bytes()));
        let raw = format!(
            "{MD5_SALT}{file_id}{file_size}{sign_key}{sign_val}{uid_str}{timestamp}{uid_md5}{app_ver}"
        );
        hex::encode(Md5::digest(raw.as_bytes()))
    }

    /// Encode `initupload.php` form body with strictly sorted keys (matching Go `url.Values.Encode()`).
    ///
    /// 115's `uplb.115.com/4.0/initupload.php` rejects unsorted form payloads with
    /// `status=4, statuscode=400, statusmsg="token invalid"`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_upload_init_form(
        user_id: i64,
        app_ver: &str,
        file_name: &str,
        file_size_str: &str,
        sha1_hex: &str,
        target: &str,
        sig: &str,
        t_str: &str,
        token: &str,
        sign_key: &str,
        sign_val: &str,
    ) -> String {
        let user_id_str = user_id.to_string();
        let mut pairs: Vec<(&str, &str)> = vec![
            ("appid", "0"),
            ("appversion", app_ver),
            ("fileid", sha1_hex),
            ("filename", file_name),
            ("filesize", file_size_str),
            ("sig", sig),
            ("t", t_str),
            ("target", target),
            ("token", token),
            ("topupload", "true"),
            ("userid", &user_id_str),
        ];
        if !sign_key.is_empty() && !sign_val.is_empty() {
            pairs.push(("sign_key", sign_key));
            pairs.push(("sign_val", sign_val));
        }
        pairs.sort_by_key(|(k, _)| *k);
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish()
    }

    /// Execute a single-shot 115 v4.0 ECDH-encrypted `initupload.php` call with explicit
    /// `(sign_key, sign_val)` (used by cross-account InstantTransfer `status=7` handshake).
    pub async fn rapid_upload_init_single(
        &self,
        file_size: u64,
        file_name: &str,
        dir_id: &str,
        sha1_hex: &str,
        sign_key: &str,
        sign_val: &str,
    ) -> Result<UploadInitResult> {
        let (user_id, user_key, size_limit) = self.ensure_upload_meta().await?;
        if size_limit > 0 && file_size > size_limit {
            return Err(HexError::InvalidInput(format!(
                "file size {file_size} exceeds 115 upload limit {size_limit}"
            )));
        }

        let cipher = EcdhCipher::new()?;
        let target = format!("U_1_{dir_id}");
        let file_size_str = file_size.to_string();
        let mut app_ver = self.ensure_latest_app_ver(false).await;
        let sig = Self::generate_upload_signature(user_id, &user_key, sha1_hex, &target);

        let mut app_ver_refreshed = false;
        for _ in 0..2 {
            let t = now_millis();
            let t_str = t.to_string();
            let k_ec = cipher.encode_token(t);
            let token = Self::generate_upload_token(
                user_id,
                sha1_hex,
                &t_str,
                &file_size_str,
                sign_key,
                sign_val,
                &app_ver,
            );

            let form_encoded = Self::encode_upload_init_form(
                user_id,
                &app_ver,
                file_name,
                &file_size_str,
                sha1_hex,
                &target,
                &sig,
                &t_str,
                &token,
                sign_key,
                sign_val,
            );
            let encrypted_body = cipher.encrypt(form_encoded.as_bytes())?;

            let disk_ua = format!("Mozilla/5.0 115disk/{app_ver}");
            let mut headers = self.auth_headers(Some(&disk_ua))?;
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-www-form-urlencoded"),
            );

            let init_url = self.endpoints.read().upload_init.clone();
            let req = self
                .http
                .post(&init_url)
                .query(&[("k_ec", k_ec)])
                .headers(headers)
                .body(encrypted_body);
            let (status, raw_bytes) = self.send_traced("POST", &init_url, req).await?;
            self.check_raw_http_status_for_client(status, &raw_bytes)?;

            let decrypted = cipher.decrypt(&raw_bytes)?;
            let json: Value = serde_json::from_slice(&decrypted)
                .map_err(|e| HexError::Serialization(e.to_string()))?;
            self.check_upload_init_status_for_client(&json)?;

            let init_status = json_status_i32(&json);
            if init_status == 4 {
                if !app_ver_refreshed {
                    app_ver_refreshed = true;
                    let refreshed = self.ensure_latest_app_ver(true).await;
                    if refreshed != app_ver {
                        app_ver = refreshed;
                        continue;
                    }
                }
                let sc = json_i64(&json, &["statuscode", "errno", "errcode"]).unwrap_or(4);
                let sm = json_str(&json, &["statusmsg", "message", "msg"])
                    .unwrap_or_else(|| "client appversion rejected (status=4)".into());
                return Err(HexError::Upstream {
                    code: sc,
                    message: format!(
                        "115 initupload rejected appversion={app_ver} (status=4): {sm}"
                    ),
                });
            }
            let resp_sign_key = json_str(&json, &["sign_key"]).unwrap_or_default();
            let resp_sign_check = json_str(&json, &["sign_check"]).unwrap_or_default();

            return Ok(UploadInitResult {
                status: init_status,
                pick_code: json_str(&json, &["pickcode", "pick_code"]).unwrap_or_default(),
                sign_key: resp_sign_key,
                sign_check: resp_sign_check,
                oss_params: None,
            });
        }

        Err(HexError::Other("rapid upload single loop exhausted".into()))
    }

    /// Execute 115 v4.0 ECDH-encrypted rapid upload (`initupload.php`), handling status=7 range SHA1 challenges.
    pub async fn rapid_upload_init<R: Read + Seek>(
        &self,
        file_size: u64,
        file_name: &str,
        dir_id: &str,
        sha1_hex: &str,
        mut reader: Option<&mut R>,
    ) -> Result<UploadInitResult> {
        self.rapid_upload_init_inner(
            file_size,
            file_name,
            dir_id,
            sha1_hex,
            reader.is_some(),
            |sign_check| {
                let res = match reader.as_deref_mut() {
                    Some(r) => digest::compute_range_sha1(r, &sign_check),
                    None => Err(HexError::Other("missing rapid upload reader".into())),
                };
                async move { res }
            },
        )
        .await
    }

    /// Execute 115 v4.0 ECDH-encrypted rapid upload (`initupload.php`) for a local file path,
    /// offloading `File::open` + `digest::compute_range_sha1` onto `tokio::task::spawn_blocking`
    /// so status=7 range challenges never stall Tokio core workers.
    pub async fn rapid_upload_init_for_path(
        &self,
        file_size: u64,
        file_name: &str,
        dir_id: &str,
        sha1_hex: &str,
        local_path: &Path,
    ) -> Result<UploadInitResult> {
        let path_owned = local_path.to_path_buf();
        self.rapid_upload_init_inner(
            file_size,
            file_name,
            dir_id,
            sha1_hex,
            true,
            move |sign_check| {
                let p = path_owned.clone();
                async move {
                    tokio::task::spawn_blocking(move || {
                        let mut file = std::fs::File::open(&p)?;
                        digest::compute_range_sha1(&mut file, &sign_check)
                    })
                    .await
                    .map_err(|e| HexError::Other(format!("range sha1 task join error: {e}")))?
                }
            },
        )
        .await
    }

    async fn rapid_upload_init_inner<F, Fut>(
        &self,
        file_size: u64,
        file_name: &str,
        dir_id: &str,
        sha1_hex: &str,
        has_challenge_source: bool,
        mut compute_challenge: F,
    ) -> Result<UploadInitResult>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<String>>,
    {
        let (user_id, user_key, size_limit) = self.ensure_upload_meta().await?;
        if size_limit > 0 && file_size > size_limit {
            return Err(HexError::InvalidInput(format!(
                "file size {file_size} exceeds 115 upload limit {size_limit}"
            )));
        }

        let cipher = EcdhCipher::new()?;
        let target = format!("U_1_{dir_id}");
        let file_size_str = file_size.to_string();
        let mut app_ver = self.ensure_latest_app_ver(false).await;
        let sig = Self::generate_upload_signature(user_id, &user_key, sha1_hex, &target);

        let mut sign_key = String::new();
        let mut sign_val = String::new();
        let mut app_ver_refreshed = false;

        for attempt in 0..6 {
            let t = now_millis();
            let t_str = t.to_string();
            let k_ec = cipher.encode_token(t);
            let token = Self::generate_upload_token(
                user_id,
                sha1_hex,
                &t_str,
                &file_size_str,
                &sign_key,
                &sign_val,
                &app_ver,
            );

            let form_encoded = Self::encode_upload_init_form(
                user_id,
                &app_ver,
                file_name,
                &file_size_str,
                sha1_hex,
                &target,
                &sig,
                &t_str,
                &token,
                &sign_key,
                &sign_val,
            );
            let encrypted_body = cipher.encrypt(form_encoded.as_bytes())?;

            let disk_ua = format!("Mozilla/5.0 115disk/{app_ver}");
            let mut headers = self.auth_headers(Some(&disk_ua))?;
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-www-form-urlencoded"),
            );

            let init_url = self.endpoints.read().upload_init.clone();
            let req = self
                .http
                .post(&init_url)
                .query(&[("k_ec", k_ec)])
                .headers(headers)
                .body(encrypted_body);
            let (status, raw_bytes) = self.send_traced("POST", &init_url, req).await?;
            self.check_raw_http_status_for_client(status, &raw_bytes)?;

            let decrypted = cipher.decrypt(&raw_bytes)?;
            let json: Value = serde_json::from_slice(&decrypted)
                .map_err(|e| HexError::Serialization(e.to_string()))?;
            self.check_upload_init_status_for_client(&json)?;

            let init_status = json_status_i32(&json);
            let resp_sign_key = json_str(&json, &["sign_key"]).unwrap_or_default();
            let resp_sign_check = json_str(&json, &["sign_check"]).unwrap_or_default();

            if init_status == 4 {
                if !app_ver_refreshed {
                    app_ver_refreshed = true;
                    let refreshed = self.ensure_latest_app_ver(true).await;
                    if refreshed != app_ver {
                        app_ver = refreshed;
                        continue;
                    }
                }
                let sc = json_i64(&json, &["statuscode", "errno", "errcode"]).unwrap_or(4);
                let sm = json_str(&json, &["statusmsg", "message", "msg"])
                    .unwrap_or_else(|| "client appversion rejected (status=4)".into());
                return Err(HexError::Upstream {
                    code: sc,
                    message: format!(
                        "115 initupload rejected appversion={app_ver} (status=4): {sm}"
                    ),
                });
            }

            if init_status == 7 {
                if !has_challenge_source {
                    return Ok(UploadInitResult {
                        status: 7,
                        pick_code: String::new(),
                        sign_key: resp_sign_key,
                        sign_check: resp_sign_check,
                        oss_params: None,
                    });
                }
                if attempt == 5 {
                    return Err(HexError::Upstream {
                        code: 7,
                        message: "rapid upload exceeded max signature challenge retries".into(),
                    });
                }
                sign_key = resp_sign_key;
                sign_val = compute_challenge(resp_sign_check).await?;
                continue;
            }

            let oss_params = if init_status == 1 {
                let bucket = json_str(&json, &["bucket"]).unwrap_or_default();
                let object = json_str(&json, &["object"]).unwrap_or_default();
                let cb = json
                    .get("callback")
                    .and_then(|c| c.get("callback").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_owned();
                let cb_var = json
                    .get("callback")
                    .and_then(|c| c.get("callback_var").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_owned();
                if !bucket.is_empty() && !object.is_empty() {
                    Some(OssUploadParams {
                        bucket,
                        object,
                        callback: cb,
                        callback_var: cb_var,
                    })
                } else {
                    None
                }
            } else {
                None
            };

            return Ok(UploadInitResult {
                status: init_status,
                pick_code: json_str(&json, &["pickcode", "pick_code"]).unwrap_or_default(),
                sign_key: resp_sign_key,
                sign_check: resp_sign_check,
                oss_params,
            });
        }

        Err(HexError::Other("rapid upload loop exhausted".into()))
    }

    /// Complete upload flow: compute SHA-1 -> attempt rapid upload (with range challenge)
    /// -> fallback to Aliyun OSS PutObject (<= 4 GiB) or Sequential Multipart (> 4 GiB).
    pub async fn upload_local_file(
        &self,
        local_path: &Path,
        dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        // Compute full-file SHA-1 digest on a blocking thread so large media files never stall Tokio workers.
        let path_for_hash = local_path.to_path_buf();
        let dig = tokio::task::spawn_blocking(move || {
            let mut file = std::fs::File::open(&path_for_hash)?;
            digest::compute_digest(&mut file)
        })
        .await
        .map_err(|e| HexError::Other(format!("digest task join error: {e}")))??;

        let init = self
            .rapid_upload_init_for_path(dig.size, remote_name, dir_id, &dig.quick_id, local_path)
            .await?;

        if init.status == 2 {
            return Ok(UploadOutcome {
                rapid: true,
                file_name: remote_name.to_owned(),
                file_size: dig.size as i64,
                sha1: dig.quick_id,
                remote_dir_id: dir_id.to_owned(),
                pick_code: if init.pick_code.is_empty() {
                    None
                } else {
                    Some(init.pick_code)
                },
            });
        }

        let oss_params = init.oss_params.ok_or_else(|| HexError::Upstream {
            code: init.status as i64,
            message: format!("115 initupload status={} without OSS params", init.status),
        })?;

        let creds = self.get_oss_token().await?;
        let resolved_ep = self.resolve_oss_endpoint().await?;
        let uploader = OssUploader::new(self.oss_http.clone(), &resolved_ep.endpoint);

        let verify_client = self.clone();
        let verify_dir_id = dir_id.to_owned();
        let simple_put_limit = OSS_MULTIPART_THRESHOLD.min(128 * 1024 * 1024);
        let oss_res = if dig.size <= simple_put_limit {
            let path_for_read = local_path.to_path_buf();
            let body = tokio::task::spawn_blocking(move || std::fs::read(&path_for_read))
                .await
                .map_err(|e| HexError::Other(format!("file read task join error: {e}")))??;
            uploader
                .put_object_with_recovery(
                    &creds,
                    &oss_params,
                    body,
                    &dig.quick_id,
                    remote_name,
                    dig.size as i64,
                    CALLBACK_203_RETRY_DELAYS,
                    move || {
                        let c = verify_client.clone();
                        let did = verify_dir_id.clone();
                        async move {
                            c.list_page_raw(&did, 0, MAX_DIR_PAGE_LIMIT, true, None)
                                .await
                                .map(|(items, _, _)| items)
                        }
                    },
                )
                .await?
        } else {
            let path_for_open = local_path.to_path_buf();
            let mut file = tokio::task::spawn_blocking(move || std::fs::File::open(&path_for_open))
                .await
                .map_err(|e| HexError::Other(format!("file open task join error: {e}")))??;
            let client_ref = self.clone();
            uploader
                .upload_file_multipart_with_recovery(
                    creds,
                    &oss_params,
                    &mut file,
                    dig.size,
                    &dig.quick_id,
                    remote_name,
                    CALLBACK_203_RETRY_DELAYS,
                    move || {
                        let c = client_ref.clone();
                        async move { c.get_oss_token().await }
                    },
                    move || {
                        let c = verify_client.clone();
                        let did = verify_dir_id.clone();
                        async move {
                            c.list_page_raw(&did, 0, MAX_DIR_PAGE_LIMIT, true, None)
                                .await
                                .map(|(items, _, _)| items)
                        }
                    },
                )
                .await?
        };

        Ok(UploadOutcome {
            rapid: false,
            file_name: remote_name.to_owned(),
            file_size: dig.size as i64,
            sha1: dig.quick_id,
            remote_dir_id: dir_id.to_owned(),
            pick_code: (!oss_res.pick_code.is_empty()).then_some(oss_res.pick_code),
        })
    }

    fn check_upload_init_status(json: &Value) -> Result<()> {
        let code = json_i64(json, &["statuscode", "errno", "errcode"]).unwrap_or(0);
        let msg = json_str(json, &["statusmsg", "message", "msg"]).unwrap_or_default();
        if !msg.is_empty() {
            if Self::is_rate_limit_message(&msg) {
                return Err(HexError::RateLimited(format!(
                    "115 initupload rate limited ({code}): {msg}"
                )));
            }
            if Self::is_risk_message(&msg) {
                return Err(HexError::RiskBlocked(format!(
                    "115 initupload risk blocked ({code}): {msg}"
                )));
            }
        }
        if matches!(code, 405 | 429 | 911) {
            return Err(HexError::RiskBlocked(format!(
                "115 initupload risk/rate error ({code}): {msg}"
            )));
        }
        if matches!(
            code,
            99 | 990001 | 40101017 | 40101030 | 40101032 | 40101035 | 40101037 | 40101038
        ) {
            return Err(HexError::Auth(format!(
                "115 initupload auth error ({code}): {msg}"
            )));
        }
        let init_status = json_status_i32(json);
        if init_status != 4 && code != 0 && code != 701 {
            return Err(HexError::Upstream {
                code,
                message: if msg.is_empty() {
                    format!("115 initupload failed (statuscode={code})")
                } else {
                    format!("115 initupload failed ({code}): {msg}")
                },
            });
        }
        Ok(())
    }
}

pub(crate) fn append_share_snap_items(
    items: Vec<ShareSnapItem>,
    prefix: &str,
    depth: usize,
    max_depth: usize,
    seen: &mut HashSet<String>,
    queue: &mut VecDeque<(String, String, usize)>,
    out: &mut Vec<VfsFile>,
) {
    for item in items {
        let name = item.name.trim();
        let id = item.file_id.trim();
        if name.is_empty() || id.is_empty() {
            continue;
        }
        let full_path = if prefix.is_empty() {
            format!("/{name}")
        } else {
            format!("{prefix}/{name}")
        };
        let dedupe_key = format!("{id}:{full_path}");
        if !seen.insert(dedupe_key) {
            continue;
        }
        if item.is_dir && depth < max_depth {
            queue.push_back((id.to_owned(), full_path.clone(), depth + 1));
        }
        out.push(VfsFile {
            id: id.to_owned(),
            parent_id: item.parent_id,
            name: name.to_owned(),
            path: full_path,
            size: item.size,
            is_dir: item.is_dir,
            sha1: item.sha1,
            ..Default::default()
        });
    }
}

fn unescape_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn extract_file_name_from_download_url(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return String::new();
    };
    let path = parsed.path();
    if path.is_empty() || path.ends_with('/') {
        return String::new();
    }
    let base = path.rsplit('/').next().unwrap_or("").trim();
    if base.is_empty() || base == "." || base == ".." {
        return String::new();
    }
    let decoded = urlencoding::decode(base)
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| base.to_owned());
    let Some((_, ext)) = decoded.rsplit_once('.') else {
        return String::new();
    };
    if ext.is_empty() || ext.len() > 9 || decoded.len() <= ext.len() + 1 {
        return String::new();
    }
    decoded
}

fn json_bool(v: &Value, keys: &[&str]) -> bool {
    for &k in keys {
        if let Some(val) = v.get(k) {
            match val {
                Value::Bool(b) => return *b,
                Value::Number(n) => return n.as_i64().unwrap_or(0) != 0,
                Value::String(s) => {
                    let t = s.trim();
                    return t.eq_ignore_ascii_case("true") || t == "1";
                }
                _ => {}
            }
        }
    }
    false
}

fn parse_file_item(v: &Value) -> Option<VfsFile> {
    let fid = json_str(v, &["fid"]).unwrap_or_default();
    let cid = json_str(v, &["cid"]).unwrap_or_default();
    let pid = json_str(v, &["pid"]).unwrap_or_default();
    let is_dir = fid.is_empty();
    let id = if is_dir { cid.clone() } else { fid };
    if id.is_empty() {
        return None;
    }
    let parent_id = if is_dir { pid } else { cid };
    let name = json_str(v, &["n", "fn"]).unwrap_or_default();
    let size = json_i64(v, &["s", "fs"]).unwrap_or(0);
    let pick_code = json_str(v, &["pc", "pick_code"]).unwrap_or_default();
    let sha1 = json_str(v, &["sha", "sha1"]).unwrap_or_default();
    let thumb_url = json_str(v, &["u"]).unwrap_or_default();
    let ts = json_i64(v, &["te", "tp", "t"]);
    let modified_at = ts.and_then(|secs| DateTime::<Utc>::from_timestamp(secs, 0));

    Some(VfsFile {
        id,
        parent_id,
        name,
        path: String::new(),
        size,
        is_dir,
        pick_code,
        sha1,
        thumb_url,
        modified_at,
    })
}

fn json_str(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(val) = v.get(k) {
            match val {
                Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_owned()),
                Value::Number(n) => return Some(n.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn normalize_face_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

fn extract_user_face_url(data: &Value) -> String {
    if let Some(direct) = json_str(
        data,
        &[
            "face",
            "face_l",
            "face_m",
            "face_s",
            "user_face_l",
            "user_face_m",
            "user_face_s",
        ],
    ) {
        return normalize_face_url(&direct);
    }
    if let Some(face_obj) = data.get("face").filter(|v| v.is_object())
        && let Some(nested) = json_str(
            face_obj,
            &[
                "face_l",
                "face_m",
                "face_s",
                "user_face_l",
                "user_face_m",
                "user_face_s",
                "url",
            ],
        )
    {
        return normalize_face_url(&nested);
    }
    String::new()
}

fn json_status_i32(v: &Value) -> i32 {
    if let Some(val) = v.get("status") {
        match val {
            Value::Bool(b) => return if *b { 1 } else { 0 },
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    return i as i32;
                }
                if let Some(f) = n.as_f64() {
                    return f as i32;
                }
            }
            Value::String(s) => {
                let t = s.trim();
                if t.eq_ignore_ascii_case("true") {
                    return 1;
                }
                if t.eq_ignore_ascii_case("false") {
                    return 0;
                }
                if let Ok(i) = t.parse::<i32>() {
                    return i;
                }
            }
            _ => {}
        }
    }
    0
}

fn json_i64(v: &Value, keys: &[&str]) -> Option<i64> {
    for &k in keys {
        if let Some(val) = v.get(k) {
            match val {
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        return Some(i);
                    }
                    if let Some(f) = n.as_f64() {
                        return Some(f as i64);
                    }
                }
                Value::String(s) => {
                    if let Ok(i) = s.trim().parse::<i64>() {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_upload_signature_and_token_deterministically() {
        let sig = Pan115Client::generate_upload_signature(12345, "mykey", "ABCDEF", "U_1_0");
        assert_eq!(sig.len(), 40);
        assert!(sig.chars().all(|c| !c.is_ascii_lowercase()));

        let tok = Pan115Client::generate_upload_token(
            12345,
            "ABCDEF",
            "1700000000000",
            "1024",
            "",
            "",
            "30.5.1",
        );
        assert_eq!(tok.len(), 32);
    }

    #[test]
    fn html_405_429_and_waf_pages_are_classified_before_json_parsing() {
        let waf_html =
            b"<!DOCTYPE html><html><title>405</title><body>errors.aliyun.com</body></html>";
        assert!(matches!(
            Pan115Client::parse_checked_json(405, waf_html),
            Err(HexError::RateLimited(_))
        ));
        assert!(matches!(
            Pan115Client::parse_checked_json(429, b"<html>too many requests</html>"),
            Err(HexError::RateLimited(_))
        ));
        assert!(matches!(
            Pan115Client::parse_checked_json(200, waf_html),
            Err(HexError::RiskBlocked(_))
        ));
        let chinese_rate = br#"{"state":false,"errno":0,"error":"\u8bf7\u6c42\u8fc7\u4e8e\u9891\u7e41\uff0c\u8bf7\u7a0d\u540e\u518d\u8bd5"}"#;
        assert!(matches!(
            Pan115Client::parse_checked_json(200, chinese_rate),
            Err(HexError::RateLimited(_))
        ));
        // 990002 is parameter error, NOT RiskBlocked
        let param_err = br#"{"state":false,"errno":990002,"error":"invalid param"}"#;
        assert!(matches!(
            Pan115Client::parse_checked_json(200, param_err),
            Err(HexError::Upstream { code: 990002, .. })
        ));
        // 40101035 is kickout Auth error
        let kickout = br#"{"state":false,"errno":40101035,"error":"kicked"}"#;
        assert!(matches!(
            Pan115Client::parse_checked_json(200, kickout),
            Err(HexError::Auth(_))
        ));
    }

    #[test]
    fn points_sign_token_matches_go_sha1_format_and_html_unescape_works() {
        let tok = Pan115Client::build_points_sign_token(123456, 1700000000);
        let expected = hex::encode(Sha1::digest(b"123456-Points_Sign@#115-1700000000"));
        assert_eq!(tok, expected);
        assert_eq!(tok.len(), 40);
        assert_eq!(
            unescape_html_entities("Tom &amp; Jerry &#39;2025&#39;.mkv"),
            "Tom & Jerry '2025'.mkv"
        );
    }

    #[tokio::test]
    async fn mock_http_recycle_offline_share_dynamic_oss_and_cookie_hook() {
        use axum::Router;
        use axum::extract::Query;
        use axum::routing::{get, post};
        use parking_lot::Mutex;
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let upload_info_hits = Arc::new(AtomicUsize::new(0));
        let last_share_send_body = Arc::new(Mutex::new(String::new()));
        let last_rb_clean_body = Arc::new(Mutex::new(String::new()));
        let last_rb_revert_body = Arc::new(Mutex::new(String::new()));
        let last_offline_del_body = Arc::new(Mutex::new(String::new()));
        let last_offline_clear_body = Arc::new(Mutex::new(String::new()));

        let ui_hits = upload_info_hits.clone();
        let lss = last_share_send_body.clone();
        let lrc = last_rb_clean_body.clone();
        let lrr = last_rb_revert_body.clone();
        let lod = last_offline_del_body.clone();
        let loc = last_offline_clear_body.clone();

        let app = Router::new()
            .route(
                "/rb",
                get(|| async {
                    r#"{"state":true,"data":[{"id":"r1","file_name":"old.mkv","file_size":"2048","cid":"100","parent_name":"Movies","dtime":"1700000100"}]}"#
                }),
            )
            .route(
                "/rb/clean",
                post(move |body: String| {
                    let lrc = lrc.clone();
                    async move {
                        *lrc.lock() = body;
                        r#"{"state":true}"#
                    }
                }),
            )
            .route(
                "/rb/revert",
                post(move |body: String| {
                    let lrr = lrr.clone();
                    async move {
                        *lrr.lock() = body;
                        r#"{"state":true}"#
                    }
                }),
            )
            .route(
                "/offline/list",
                post(|| async {
                    r#"{"state":true,"page":2,"page_count":5,"page_row":30,"count":132,"total":5000,"quota":4880,"tasks":[{"info_hash":"h1","name":"Ubuntu.iso","size":1024,"url":"magnet:?xt=1","status":2,"percentDone":100.0,"file_id":"f1","wp_path_id":"dir1","add_time":1767060000}]}"#
                }),
            )
            .route(
                "/offline/del",
                post(move |body: String| {
                    let lod = lod.clone();
                    async move {
                        *lod.lock() = body;
                        r#"{"state":true}"#
                    }
                }),
            )
            .route(
                "/offline/clear",
                post(move |body: String| {
                    let loc = loc.clone();
                    async move {
                        *loc.lock() = body;
                        r#"{"state":true}"#
                    }
                }),
            )
            .route(
                "/share/send",
                post(move |body: String| {
                    let lss = lss.clone();
                    async move {
                        *lss.lock() = body;
                        r#"{"state":true,"data":{"share_code":"sw1234","receive_code":"ab12","share_url":"https://115cdn.com/s/sw1234?password=ab12","share_id":"sid99"}}"#
                    }
                }),
            )
            .route(
                "/share/snap",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    match params.get("cid").map(String::as_str).unwrap_or("0") {
                        "0" => {
                            r#"{"state":true,"data":{"shareinfo":{"share_title":"Series"},"count":2,"list":[{"cid":"sub1","n":"Season 1","fc":0},{"fid":"froot","cid":"0","n":"Readme.txt","s":10,"sha":"AA"}]}}"#
                        }
                        "sub1" => {
                            r#"{"state":true,"data":{"count":2,"list":[{"cid":"sub2","n":"Extras","fc":0},{"fid":"ep1","cid":"sub1","n":"E01.mkv","s":1000,"sha":"BB"}]}}"#
                        }
                        "sub2" => {
                            r#"{"state":true,"data":{"count":1,"list":[{"fid":"ex1","cid":"sub2","n":"Trailer.mkv","s":500,"sha":"CC"}]}}"#
                        }
                        _ => r#"{"state":true,"data":{"count":0,"list":[]}}"#,
                    }
                }),
            )
            .route(
                "/uploadinfo_v2",
                get(move || {
                    let ui_hits = ui_hits.clone();
                    async move {
                        ui_hits.fetch_add(1, Ordering::SeqCst);
                        r#"{"state":true,"endpoint":"https://oss-cn-guangzhou.aliyuncs.com","gettokenurl":"https://uplb.115.com/3.0/gettoken.php"}"#
                    }
                }),
            )
            .route(
                "/user_kickout",
                get(|| async { r#"{"state":false,"errno":990001,"error":"请重新登录"}"# }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Pan115Client::from_cookie("UID=10086_A1_1; CID=c1; SEID=s1", None).unwrap();
        client.set_account_name("main-test");
        let eps = ApiEndpoints {
            recycle_list: format!("{base}/rb"),
            recycle_clean: format!("{base}/rb/clean"),
            recycle_revert: format!("{base}/rb/revert"),
            offline_list: format!("{base}/offline/list"),
            offline_del: format!("{base}/offline/del"),
            offline_clear: format!("{base}/offline/clear"),
            share_send: format!("{base}/share/send"),
            share_snap: format!("{base}/share/snap"),
            upload_info_v2: format!("{base}/uploadinfo_v2"),
            user_info: format!("{base}/user_kickout"),
            ..Default::default()
        };
        client.set_api_endpoints(eps);

        // 1. Recycle bin
        let rb = client.rb_list(0, 50).await.unwrap();
        assert_eq!(rb.len(), 1);
        assert_eq!(rb[0].file_id, "r1");
        assert_eq!(rb[0].file_size, 2048);
        client.rb_revert(&["r1".into()]).await.unwrap();
        assert!(last_rb_revert_body.lock().contains("rid%5B0%5D=r1"));
        client.rb_clean("pass123", &["r1".into()]).await.unwrap();
        assert!(last_rb_clean_body.lock().contains("password=pass123"));

        // 2. Offline list / delete / clear
        let off = client.offline_list(2).await.unwrap();
        assert_eq!(off.page, 2);
        assert_eq!(off.page_count, 5);
        assert_eq!(off.count, 132);
        assert_eq!(off.quota_total, 5000);
        assert_eq!(off.quota_remain, 4880);
        assert_eq!(off.tasks.len(), 1);
        assert_eq!(off.tasks[0].info_hash, "h1");
        assert_eq!(off.tasks[0].dir_id, "dir1");
        assert_eq!(off.tasks[0].add_time, 1767060000);
        client.offline_delete(&["h1".into()], true).await.unwrap();
        assert!(last_offline_del_body.lock().contains("flag=1"));
        client.offline_clear(4).await.unwrap();
        assert_eq!(*last_offline_clear_body.lock(), "flag=4");

        // 3. Share send + recursive share browse (respecting max_depth)
        let send_info = client
            .share_send(
                &["f1".into(), "f2".into()],
                Some(&ShareSendOptions {
                    user_id: None,
                    receive_code: Some("ab12".into()),
                    share_duration_days: Some(7),
                }),
            )
            .await
            .unwrap();
        assert_eq!(send_info.share_code, "sw1234");
        assert_eq!(send_info.receive_code, "ab12");
        let send_body = last_share_send_body.lock().clone();
        assert!(send_body.contains("receive_code=ab12"));
        assert!(send_body.contains("share_duration=7"));
        assert!(send_body.contains("user_id=10086"));

        let depth1 = client
            .list_share_files_recursive("sw1234", "ab12", 1)
            .await
            .unwrap();
        let depth1_paths: Vec<&str> = depth1.iter().map(|f| f.path.as_str()).collect();
        assert!(depth1_paths.contains(&"/Season 1/E01.mkv"));
        assert!(!depth1_paths.contains(&"/Season 1/Extras/Trailer.mkv"));

        let depth3 = client
            .list_share_files_recursive("sw1234", "ab12", 3)
            .await
            .unwrap();
        let depth3_paths: Vec<&str> = depth3.iter().map(|f| f.path.as_str()).collect();
        assert!(depth3_paths.contains(&"/Season 1/Extras/Trailer.mkv"));

        // 4. Dynamic OSS endpoint resolution + caching
        let ep1 = client.resolve_oss_endpoint().await.unwrap();
        let ep2 = client.resolve_oss_endpoint().await.unwrap();
        assert_eq!(ep1.endpoint, "oss-cn-guangzhou.aliyuncs.com");
        assert_eq!(ep2.endpoint, "oss-cn-guangzhou.aliyuncs.com");
        assert_eq!(upload_info_hits.load(Ordering::SeqCst), 1);

        // 5. Instance + Global CookieFailureHook on deterministic errno 990001
        let inst_events = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let glob_events = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let ie = inst_events.clone();
        let ge = glob_events.clone();
        client.set_cookie_failure_hook(Some(Arc::new(move |acct, reason| {
            ie.lock().push((acct.to_owned(), reason.to_owned()));
        })));
        set_global_cookie_failure_hook(Some(Arc::new(move |acct, reason| {
            ge.lock().push((acct.to_owned(), reason.to_owned()));
        })));

        let err = client.get_user().await.unwrap_err();
        clear_global_cookie_failure_hook();
        assert!(err.is_auth());
        assert_eq!(inst_events.lock().len(), 1);
        assert_eq!(inst_events.lock()[0].0, "main-test");
        assert!(inst_events.lock()[0].1.contains("990001"));
        assert_eq!(glob_events.lock().len(), 1);

        // 6. Debug snapshot
        let snap = client.debug_snapshot();
        assert_eq!(snap["account_name"], "main-test");
        assert_eq!(snap["uid"], 10086);
        assert_eq!(snap["oss_endpoint"], "oss-cn-guangzhou.aliyuncs.com");
        assert_eq!(snap["oss_endpoint_dynamic"], true);
        assert_eq!(snap["auth_failures"], 1);
        assert_eq!(snap["cookie_failure_hooks_fired"], 1);
    }

    #[test]
    fn download_info_does_not_attach_cookie_or_force_proxy_for_same_ua() {
        let chrome_payload = br#"{"12345":{"file_name":"Movie.mkv","file_size":"4096","pick_code":"pc99","url":{"url":"https://cdnfhnfile.115cdn.com/Movie.mkv?t=1999999999"}}}"#;
        let dl =
            Pan115Client::parse_chrome_download_payload("pc99", "  Infuse/8.0  ", chrome_payload)
                .unwrap();
        assert_eq!(dl.file_name, "Movie.mkv");
        assert_eq!(dl.file_size, 4096);
        assert!(!dl.headers.contains_key("Cookie"));
        assert_eq!(
            dl.headers.get("User-Agent").map(String::as_str),
            Some("Infuse/8.0")
        );
        assert!(!dl.requires_proxy_headers());
        assert!(!dl.requires_proxy_for_client_ua("Infuse/8.0"));
        assert!(dl.requires_proxy_for_client_ua("VLC/3.0"));

        // Empty UA keeps headers empty so empty-UA clients don't get forced into proxy mode.
        let dl_empty_ua =
            Pan115Client::parse_chrome_download_payload("pc99", "", chrome_payload).unwrap();
        assert!(dl_empty_ua.headers.is_empty());
        assert!(!dl_empty_ua.requires_proxy_for_client_ua(""));

        // Android payload also stays Cookie-free and falls back to filename from URL.
        let android_payload =
            br#"{"url":"https://cdnfhnfile.115cdn.com/path/Demo%20Clip.mkv?t=1999999999"}"#;
        let dl_and =
            Pan115Client::parse_android_download_payload("pc99", "Infuse/8.0", android_payload)
                .unwrap();
        assert_eq!(dl_and.file_name, "Demo Clip.mkv");
        assert!(!dl_and.headers.contains_key("Cookie"));
        assert!(!dl_and.requires_proxy_headers());
        assert!(!dl_and.requires_proxy_for_client_ua("Infuse/8.0"));
    }

    #[tokio::test]
    async fn get_account_info_parses_vip_levels_space_ssoent_and_login_devices() {
        use axum::Router;
        use axum::routing::get;
        use tokio::net::TcpListener;

        let app = Router::new()
            .route(
                "/nav_super_vip",
                get(|| async {
                    r#"{"state":true,"data":{"user_id":10086,"user_name":"HexMaster","face":"https://face/1.png","vip":1,"expire":1800000000,"forever":0,"is_privilege":true,"privilege":{"state":true,"expire":1900000000}}}"#
                }),
            )
            .route(
                "/nav_free",
                get(|| async {
                    r#"{"state":true,"data":{"user_id":10087,"user_name":"FreeUser","vip":0,"expire":0,"forever":0,"is_privilege":false,"privilege":[]}}"#
                }),
            )
            .route(
                "/index_info",
                get(|| async {
                    r#"{"state":true,"data":{"space_info":{"all_total":{"size":1099511627776.0},"all_use":{"size":21474836480.0},"all_remain":{"size":1078036791296.0}},"login_devices_info":{"list":[{"is_current":0,"ssoent":"a1","device":"android","name":"Phone","ip":"1.1.1.1","city":"SH","utime":1700000000,"is_unusual":0},{"is_current":1,"ssoent":"r1","device":"web","name":"Chrome","ip":"2.2.2.2","city":"BJ","utime":1700000100,"is_unusual":0}]}}}"#
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client =
            Pan115Client::from_cookie("UID=10086_A1_1700000000; CID=c1; SEID=s1", None).unwrap();
        client.set_api_endpoints(ApiEndpoints {
            user_info: format!("{base}/nav_super_vip"),
            file_index_info: format!("{base}/index_info"),
            ..Default::default()
        });

        let acct = client.get_account_info().await.unwrap();
        assert_eq!(acct.user_id, "10086");
        assert_eq!(acct.user_name, "HexMaster");
        assert_eq!(acct.face, "https://face/1.png");
        assert_eq!(acct.level_name, "超级 VIP");
        assert!(acct.is_vip);
        assert!(!acct.forever);
        assert_eq!(acct.expire, 1_900_000_000);
        assert_eq!(acct.total_size, 1_099_511_627_776);
        assert_eq!(acct.used_size, 21_474_836_480);
        assert_eq!(acct.free_size, 1_078_036_791_296);
        assert_eq!(acct.ssoent, "R1"); // overridden by current device's ssoent
        assert_eq!(acct.login_devices.len(), 2);
        assert_eq!(acct.login_devices[0].ssoent, "A1");
        assert_eq!(acct.effective_vip_expire_at(), Some(1_900_000_000));

        // Free user with PHP empty array `privilege: []`
        client.set_api_endpoints(ApiEndpoints {
            user_info: format!("{base}/nav_free"),
            file_index_info: format!("{base}/index_info"),
            ..Default::default()
        });
        let free_user = client.get_user().await.unwrap();
        assert_eq!(free_user.level_name, "普通用户");
        assert!(!free_user.is_vip);
        assert_eq!(free_user.vip_expire, 0);
        assert_eq!(free_user.effective_vip_expire_at(), Some(0));
        assert_eq!(
            parse_sso_ent_from_cookie("UID=10086_d1_123; CID=c; SEID=s"),
            "D1"
        );
    }

    #[test]
    fn extract_user_face_url_normalizes_protocol_relative_and_fallback_shapes() {
        let direct = serde_json::json!({ "face": "  //photo.115.com/avatar/1.jpg  " });
        assert_eq!(
            extract_user_face_url(&direct),
            "https://photo.115.com/avatar/1.jpg"
        );

        let open_style = serde_json::json!({ "user_face_m": "http://thirdwx.qlogo.cn/mmopen/abc" });
        assert_eq!(
            extract_user_face_url(&open_style),
            "http://thirdwx.qlogo.cn/mmopen/abc"
        );

        let nested = serde_json::json!({
            "face": {
                "face_s": "//face.115.com/s.png",
                "face_l": "//face.115.com/l.png"
            }
        });
        assert_eq!(extract_user_face_url(&nested), "https://face.115.com/l.png");

        let empty = serde_json::json!({ "face": "   " });
        assert_eq!(extract_user_face_url(&empty), "");
    }

    #[tokio::test]
    async fn rapid_upload_init_uses_dynamic_endpoint_and_for_client_hooks() {
        use axum::Router;
        use axum::http::StatusCode;
        use axum::routing::post;
        use parking_lot::Mutex;
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let init_hits = Arc::new(AtomicUsize::new(0));
        let ih = init_hits.clone();
        let app = Router::new()
            .route(
                "/upload_info",
                post(|| async {
                    r#"{"user_id":10086,"userkey":"uk_test_key","size_limit":1073741824}"#
                }),
            )
            .route(
                "/custom_initupload",
                post(move || {
                    let ih = ih.clone();
                    async move {
                        ih.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::UNAUTHORIZED, "unauthorized")
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client =
            Pan115Client::from_cookie("UID=10086_A1_1700000000; CID=c1; SEID=s1", None).unwrap();
        client.set_account_name("upload-hook-test");
        client.set_api_endpoints(ApiEndpoints {
            upload_info: format!("{base}/upload_info"),
            upload_init: format!("{base}/custom_initupload"),
            ..Default::default()
        });

        let hook_events: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let he = hook_events.clone();
        client.set_cookie_failure_hook(Some(Arc::new(move |acct, reason| {
            he.lock().push((acct.to_owned(), reason.to_owned()));
        })));

        let err = client
            .rapid_upload_init::<std::io::Cursor<Vec<u8>>>(
                1024,
                "demo.mkv",
                "0",
                "AABBCCDDEEFF00112233445566778899AABBCCDD",
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, HexError::Auth(_)));
        assert_eq!(init_hits.load(Ordering::SeqCst), 1);

        let snap = client.debug_snapshot();
        assert!(snap["total_requests"].as_u64().unwrap_or(0) >= 2);
        assert_eq!(snap["auth_failures"].as_u64(), Some(1));
        assert_eq!(snap["cookie_failure_hooks_fired"].as_u64(), Some(1));

        let fired = hook_events.lock();
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].0, "upload-hook-test");
        assert!(fired[0].1.contains("401"));
    }

    #[tokio::test]
    async fn qrcode_login_detached_does_not_mutate_shared_credential_or_upload_meta() {
        use axum::{Form, Router, routing::post};
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/qr_login",
            post(|Form(form): Form<HashMap<String, String>>| async move {
                let acct = form.get("account").cloned().unwrap_or_default();
                format!(
                    r#"{{"state":true,"data":{{"cookie":{{"UID":"{acct}_A1_1700000000","CID":"cid_{acct}","SEID":"seid_{acct}"}}}}}}"#
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/qr_login");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let shared = Pan115Client::new(None).unwrap();
        assert!(shared.credential().is_none());
        assert_eq!(shared.upload_meta.read().user_id, 0);

        let (c1, c2) = tokio::join!(
            shared.qrcode_login_with_app_at_url(&url, "10001", "android"),
            shared.qrcode_login_with_app_at_url(&url, "20002", "ios"),
        );
        let c1 = c1.unwrap();
        let c2 = c2.unwrap();
        assert_eq!(c1.numeric_user_id(), Some(10001));
        assert_eq!(c1.cid, "cid_10001");
        assert_eq!(c2.numeric_user_id(), Some(20002));
        assert_eq!(c2.cid, "cid_20002");

        // Shared client credential & upload_meta remain completely untouched
        assert!(shared.credential().is_none());
        assert_eq!(shared.upload_meta.read().user_id, 0);
    }

    #[test]
    fn pan115_client_accepts_direct_none_off_proxy_sentinels_and_rejects_invalid() {
        for sentinel in [
            "direct", "none", "off", " DIRECT ", "\tNone\n", "  OFF  ", "", "   ",
        ] {
            assert!(
                Pan115Client::new(Some(sentinel)).is_ok(),
                "expected Pan115Client::new(Some({sentinel:?})) to succeed"
            );
        }
        let err = Pan115Client::new(Some("://not-a-valid-proxy"))
            .err()
            .expect("invalid proxy must fail");
        assert!(
            matches!(err, HexError::Config(_)),
            "expected HexError::Config, got {err:?}"
        );
    }

    #[tokio::test]
    async fn dynamic_app_ver_refresh_empty_body_and_offline_existed_helpers() {
        use axum::Router;
        use axum::http::HeaderMap;
        use axum::routing::{get, post};
        use parking_lot::Mutex;
        use tokio::net::TcpListener;

        // 1. Offline task existed detection parity with Go
        assert!(is_offline_task_existed_error_msg(
            "upstream error (code=0): 任务已存在，请勿输入重复的链接地址"
        ));
        assert!(is_offline_task_existed_error_msg(
            r#"{"state":false,"errcode":10008,"error_msg":"任务已经存在"}"#
        ));
        assert!(is_offline_task_existed_error(&HexError::Upstream {
            code: 10008,
            message: "duplicate".into(),
        }));
        assert!(!is_offline_task_existed_error_msg("offline item rejected"));

        // 2. Empty JSON body produces clear Upstream error rather than raw serde EOF
        let cli = Pan115Client::new(None).unwrap();
        let empty_err = cli
            .parse_checked_json_for_client(200, b"   \n ")
            .unwrap_err();
        assert!(
            matches!(empty_err, HexError::Upstream { code: 200, ref message } if message.contains("empty response body")),
            "unexpected empty body err: {empty_err:?}"
        );

        // 3. Dynamic app version fetch + User-Agent sync + offline errcode preservation
        let captured_init_ua = Arc::new(Mutex::new(String::new()));
        let ua_slot = captured_init_ua.clone();
        let app = Router::new()
            .route(
                "/api/chrome",
                get(|| async {
                    r#"{"state":true,"data":{"android":{"version_code":"36.1.0"},"win":{"version_code":"35.9.0"}}}"#
                }),
            )
            .route(
                "/app/uploadinfo",
                post(|| async {
                    r#"{"state":true,"user_id":12345,"userkey":"deadbeefuserkey","size_limit":1073741824}"#
                }),
            )
            .route(
                "/4.0/initupload.php",
                post(move |headers: HeaderMap| {
                    let ua_slot = ua_slot.clone();
                    async move {
                        if let Some(ua) = headers.get(USER_AGENT).and_then(|v| v.to_str().ok()) {
                            *ua_slot.lock() = ua.to_owned();
                        }
                        // Return 403/405-free status so we just verify UA + app_ver wiring cleanly
                        (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "mock stop")
                    }
                }),
            )
            .route(
                "/offline/add_batch",
                post(|| async {
                    r#"{"state":true,"result":[{"state":false,"errcode":10008,"error_msg":"任务已存在，请勿输入重复的链接地址"}]}"#
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let eps = ApiEndpoints {
            app_version: format!("{base}/api/chrome"),
            upload_info: format!("{base}/app/uploadinfo"),
            upload_init: format!("{base}/4.0/initupload.php"),
            offline_add_batch: format!("{base}/offline/add_batch"),
            ..Default::default()
        };
        cli.set_api_endpoints(eps);
        cli.set_credential(Credential {
            uid: "12345_A1_1".into(),
            cid: "c".into(),
            seid: "s".into(),
            kid: String::new(),
        });

        // Calling rapid_upload_init_single must auto-refresh app_ver to 36.1.0 and send matching 115disk UA
        let _ = cli
            .rapid_upload_init_single(1024, "demo.mkv", "0", "ABCDEF1234567890", "", "")
            .await;
        assert_eq!(cli.app_ver(), "36.1.0");
        assert_eq!(*captured_init_ua.lock(), "Mozilla/5.0 115disk/36.1.0");

        // Batch offline rejection preserves errcode=10008
        let batch_err = cli
            .submit_offline_uris_with_sign(
                12345,
                "sig",
                "1700000000",
                &[
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                    "magnet:?xt=urn:btih:fedcba9876543210fedcba9876543210fedcba98".into(),
                ],
                "0",
            )
            .await
            .unwrap_err();
        assert!(
            is_offline_task_existed_error(&batch_err),
            "expected existed error, got {batch_err:?}"
        );
        assert!(matches!(batch_err, HexError::Upstream { code: 10008, .. }));

        srv.abort();
    }

    #[tokio::test]
    async fn points_sign_in_cross_checks_cookie_and_avoids_false_disable() {
        use axum::Router;
        use axum::http::StatusCode;
        use axum::routing::{get, post};
        use parking_lot::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let sign_mode = Arc::new(Mutex::new("errno99"));
        let status_mode = Arc::new(Mutex::new("ok"));

        let sm = sign_mode.clone();
        let stm = status_mode.clone();

        let app = Router::new()
            .route(
                "/android/2.0/user/points_sign",
                post(move || {
                    let sm = sm.clone();
                    async move {
                        let mode = *sm.lock();
                        match mode {
                            "errno99" => (
                                StatusCode::OK,
                                r#"{"state":false,"error":"请重新登录","errno":99,"request":"/android/2.0/user/points_sign","data":[]}"#,
                            ),
                            "already_signed" => (
                                StatusCode::OK,
                                r#"{"state":false,"errno":0,"error":"今日已签到","data":{"is_sign":1,"points_num":0}}"#,
                            ),
                            _ => (
                                StatusCode::OK,
                                r#"{"state":true,"code":0,"data":{"points_num":1,"continuous_day":1}}"#,
                            ),
                        }
                    }
                }),
            )
            .route(
                "/status_check",
                get(move || {
                    let stm = stm.clone();
                    async move {
                        let mode = *stm.lock();
                        match mode {
                            "ok" => (StatusCode::OK, r#"{"state":true}"#),
                            "expired" => (
                                StatusCode::OK,
                                r#"{"state":false,"errno":99,"error":"请重新登录"}"#,
                            ),
                            _ => (StatusCode::INTERNAL_SERVER_ERROR, "upstream temporary 500"),
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let hook_hits = Arc::new(AtomicUsize::new(0));
        let hh = hook_hits.clone();

        let cli = Pan115Client::from_cookie(
            "UID=1182480_A1_1797901524; CID=cid_a1; SEID=seid_a1; KID=kid_a1",
            None,
        )
        .unwrap();
        cli.set_account_name("Qoo小号");
        cli.set_api_endpoints(ApiEndpoints {
            points_sign_in: format!("{base}/android/2.0/user/points_sign"),
            status_check: format!("{base}/status_check"),
            ..Default::default()
        });
        cli.set_cookie_failure_hook(Some(Arc::new(move |_acct, _reason| {
            hh.fetch_add(1, Ordering::SeqCst);
        })));

        // 1. Healthy Web A1 cookie rejected by proapi points_sign with errno=99 ->
        //    secondary cookie_check succeeds -> NO cookie failure hook, non-Auth unsupported-terminal error.
        let err_a1 = cli.points_sign_in().await.unwrap_err();
        assert!(
            is_points_sign_unsupported_terminal_error(&err_a1),
            "expected unsupported-terminal error, got {err_a1:?}"
        );
        assert!(!err_a1.is_auth(), "must not be classified as Auth error");
        assert!(err_a1.to_string().contains("A1"));
        assert_eq!(
            hook_hits.load(Ordering::SeqCst),
            0,
            "healthy A1 cookie must NOT trigger cookie failure hook"
        );
        assert_eq!(cli.debug_snapshot()["auth_failures"], 0);

        // 2. Transient HTTP 500 on secondary cookie_check -> still withhold protective disable.
        *status_mode.lock() = "transient_500";
        let err_transient = cli.points_sign_in().await.unwrap_err();
        assert!(
            !err_transient.is_auth(),
            "transient secondary check failure must not return Auth: {err_transient:?}"
        );
        assert!(!is_points_sign_unsupported_terminal_error(&err_transient));
        assert_eq!(
            hook_hits.load(Ordering::SeqCst),
            0,
            "transient check error must NOT trigger cookie failure hook"
        );

        // 3. Already signed in (`state=false, errno=0, data.is_sign=1`) treated as success.
        *sign_mode.lock() = "already_signed";
        let already = cli.points_sign_in().await.unwrap();
        assert_eq!(
            already.pointer("/data/is_sign").and_then(Value::as_i64),
            Some(1)
        );
        assert_eq!(hook_hits.load(Ordering::SeqCst), 0);

        // 4. Normal sign-in success.
        *sign_mode.lock() = "ok";
        let ok_val = cli.points_sign_in().await.unwrap();
        assert_eq!(
            ok_val.pointer("/data/points_num").and_then(Value::as_i64),
            Some(1)
        );
        assert_eq!(hook_hits.load(Ordering::SeqCst), 0);

        // 5. Genuinely expired cookie: points_sign returns errno=99 AND cookie_check fails ->
        //    MUST still fire cookie failure hook and return Auth error.
        *sign_mode.lock() = "errno99";
        *status_mode.lock() = "expired";
        let err_expired = cli.points_sign_in().await.unwrap_err();
        assert!(
            err_expired.is_auth(),
            "genuinely expired cookie must return Auth error, got {err_expired:?}"
        );
        assert!(!is_points_sign_unsupported_terminal_error(&err_expired));
        assert_eq!(
            hook_hits.load(Ordering::SeqCst),
            1,
            "genuinely expired cookie MUST trigger cookie failure hook"
        );

        srv.abort();
    }

    #[test]
    fn upload_init_form_keys_are_sorted_alphabetically_with_and_without_challenge() {
        let encoded_no_challenge = Pan115Client::encode_upload_init_form(
            123456,
            "39.1.1",
            "My Movie 2025.mkv",
            "1048576",
            "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
            "U_1_0",
            "SIGHEX",
            "1770000000000",
            "tokenhex",
            "",
            "",
        );
        let keys_no_challenge: Vec<&str> = encoded_no_challenge
            .split('&')
            .map(|kv| kv.split_once('=').unwrap().0)
            .collect();
        assert_eq!(
            keys_no_challenge,
            vec![
                "appid",
                "appversion",
                "fileid",
                "filename",
                "filesize",
                "sig",
                "t",
                "target",
                "token",
                "topupload",
                "userid",
            ]
        );
        assert!(encoded_no_challenge.contains("filename=My+Movie+2025.mkv"));

        let encoded_with_challenge = Pan115Client::encode_upload_init_form(
            123456,
            "39.1.1",
            "demo.mkv",
            "1048576",
            "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
            "U_1_0",
            "SIGHEX",
            "1770000000000",
            "tokenhex",
            "sk_123",
            "SV_456",
        );
        let keys_with_challenge: Vec<&str> = encoded_with_challenge
            .split('&')
            .map(|kv| kv.split_once('=').unwrap().0)
            .collect();
        assert_eq!(
            keys_with_challenge,
            vec![
                "appid",
                "appversion",
                "fileid",
                "filename",
                "filesize",
                "sig",
                "sign_key",
                "sign_val",
                "t",
                "target",
                "token",
                "topupload",
                "userid",
            ]
        );
    }

    #[tokio::test]
    async fn app_ver_cache_enforces_force_refresh_cooldown_and_failure_backoff() {
        use axum::Router;
        use axum::http::StatusCode;
        use axum::routing::get;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        // 1. Unit-test AppVerCacheState TTL, forced-refresh cooldown, and failure backoff.
        let t0 = std::time::Instant::now();
        let state = AppVerCacheState {
            ver: Some("39.1.1".into()),
            fetched_at: Some(t0),
            failed_at: None,
        };
        assert_eq!(
            state.cached_if_fresh(t0 + Duration::from_secs(60), false),
            Some("39.1.1")
        );
        assert_eq!(
            state.cached_if_fresh(t0 + Duration::from_secs(60), true),
            Some("39.1.1"),
            "force refresh within 15m cooldown must reuse cached version"
        );
        assert_eq!(
            state.cached_if_fresh(
                t0 + APP_VER_FORCE_REFRESH_COOLDOWN + Duration::from_secs(1),
                true
            ),
            None,
            "force refresh after 15m cooldown should allow refetch"
        );
        assert_eq!(
            state.cached_if_fresh(
                t0 + APP_VER_FORCE_REFRESH_COOLDOWN + Duration::from_secs(1),
                false
            ),
            Some("39.1.1"),
            "non-forced lookup stays valid for 24h"
        );
        assert_eq!(
            state.cached_if_fresh(t0 + APP_VER_CACHE_TTL + Duration::from_secs(1), false),
            None
        );

        let failed_state = AppVerCacheState {
            ver: None,
            fetched_at: None,
            failed_at: Some(t0),
        };
        assert!(failed_state.is_in_failure_backoff(t0 + Duration::from_secs(60)));
        assert!(
            !failed_state
                .is_in_failure_backoff(t0 + APP_VER_FAILURE_BACKOFF + Duration::from_secs(1))
        );

        // 2. End-to-end client test: repeated ensure_latest_app_ver(true) within cooldown makes only 1 HTTP request.
        let hits = Arc::new(AtomicUsize::new(0));
        let fail_mode = Arc::new(AtomicBool::new(false));
        let h = hits.clone();
        let fm = fail_mode.clone();

        let app = Router::new().route(
            "/api/chrome",
            get(move || {
                let h = h.clone();
                let fm = fm.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    if fm.load(Ordering::SeqCst) {
                        (StatusCode::INTERNAL_SERVER_ERROR, "temporary error")
                    } else {
                        (
                            StatusCode::OK,
                            r#"{"state":true,"data":{"android":{"version_code":"39.1.1"}}}"#,
                        )
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cli = Pan115Client::new(None).unwrap();
        cli.set_api_endpoints(ApiEndpoints {
            app_version: format!("{base}/api/chrome"),
            upload_init: format!("{base}/4.0/initupload.php"),
            ..Default::default()
        });

        assert_eq!(cli.ensure_latest_app_ver(false).await, "39.1.1");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Forced refresh immediately after (e.g. on status=4) must NOT spam /api/chrome.
        assert_eq!(cli.ensure_latest_app_ver(true).await, "39.1.1");
        assert_eq!(cli.ensure_latest_app_ver(true).await, "39.1.1");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "forced app_ver refresh within cooldown must not re-request /api/chrome"
        );

        // Failure backoff on a fresh client: 2nd attempt within 5m does not re-hit failing endpoint.
        fail_mode.store(true, Ordering::SeqCst);
        let cli_fail = Pan115Client::new(None).unwrap();
        cli_fail.set_api_endpoints(ApiEndpoints {
            app_version: format!("{base}/api/chrome"),
            upload_init: format!("{base}/4.0/initupload.php"),
            ..Default::default()
        });
        assert_eq!(cli_fail.ensure_latest_app_ver(false).await, DEFAULT_APP_VER);
        assert_eq!(cli_fail.ensure_latest_app_ver(false).await, DEFAULT_APP_VER);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "failing appversion endpoint must back off for 5 minutes"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn m22_download_dir_folders_aborts_on_zero_progress_pagination_loop() {
        use axum::{Json, Router, routing::get};
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let app = Router::new().route(
            "/downfolders",
            get(move || {
                let h = hits_srv.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "state": true,
                        "data": {
                            "has_next_page": true,
                            "list": [
                                { "fid": "101", "pid": "0", "fn": "Movies" }
                            ]
                        }
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cli = Pan115Client::from_cookie("UID=1_A1_1; CID=2; SEID=3", None).unwrap();
        cli.set_api_endpoints(ApiEndpoints {
            downfolders: format!("http://{addr}/downfolders"),
            ..Default::default()
        });

        let err = cli.download_dir_folders("rootpc").await.unwrap_err();
        assert!(matches!(err, HexError::Upstream { .. }), "got: {err:?}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "should abort on second page when 0 new folder IDs are added"
        );
        srv.abort();
    }
}
