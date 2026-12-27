//! HexPool P2P rapid-upload pool service, federation gateway client & WebSocket reverse tunnel.
//!
//! Security redlines (**P0-07**):
//! - `ChallengeResponse` NEVER contains `pick_code` (completely removed from struct & JSON wire).
//! - Range challenge hard cap tightened to `MAX_RANGE_BYTES = 256 * 1024` (256 KiB), enforcing
//!   40-hex-char SHA-1 and `end < file_size` when `file_size > 0`.
//! - Webhook HMAC authentication strictly uses `hexpool.callback_secret` (NEVER `webhook_api_key`).
//! - 0.2 QPS fast-fail `AssistLimiter` (concurrency=2, 0.2 QPS, 60/hour, 300/day) returns
//!   `HexError::RateLimited` immediately without sleeping when saturated.
//! - Target 115 driver routing by `published.driver_name` + short-lived `DownloadURLCache`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use hexgate_core::budget::RequestPriority;
use hexgate_core::config::HexPoolConfig;
use hexgate_core::{DownloadInfo, HexError, Result, StorageDriver, StreamRequest, VfsFile};
use hexgate_db::{
    HexPoolPublishedFileRow, HexPoolTransferLogRow as DbHexPoolTransferLogRow, Store,
};
use hexgate_p115::Pool115;
use hmac::{Hmac, Mac};
use reqwest::header::RANGE;
use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use sqlx::FromRow;
use tokio::sync::{watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsFrame;
use tracing::{debug, warn};
use uuid::Uuid;

pub const PROTOCOL_VERSION: &str = "v1";
pub const MAX_RANGE_BYTES: u64 = 256 * 1024; // 256 KiB hard upper bound (P0-07)
pub const MAX_BATCH_SIZE: usize = 200;
pub const DEFAULT_WS_PING_SECS: u64 = 25;
pub const DEFAULT_WS_READ_IDLE_TIMEOUT_SECS: u64 = 90;
pub const DEFAULT_WS_MAX_CHALLENGE_CONCURRENCY: usize = 6;
pub const DEFAULT_WEBHOOK_SKEW_SECS: i64 = 300;
const BATCH_CHALLENGE_PACING_MS: u64 = 400;
const RATE_LIMIT_BACKOFF_MS: [u64; 3] = [500, 1500, 3000];
pub const DEFAULT_MIN_MEDIA_SIZE_BYTES: i64 = 50 * 1024 * 1024; // 50 MiB
pub const HEXPOOL_VIDEO_EXTENSIONS: &[&str] = &[
    ".mkv", ".mp4", ".ts", ".m2ts", ".iso", ".avi", ".mov", ".wmv", ".flv", ".webm", ".rmvb",
];
const HEXPOOL_SCAN_MAX_DEPTH: usize = 16;

pub const HEXPOOL_HEADER_TIMESTAMP: &str = "X-HexPool-Timestamp";
pub const HEXPOOL_HEADER_SIGNATURE: &str = "X-HexPool-Signature";

pub const ERR_CODE_NO_ONLINE_HOLDER: &str = "NO_ONLINE_HOLDER";
pub const ERR_CODE_CHALLENGE_TIMEOUT: &str = "CHALLENGE_TIMEOUT";
pub const ERR_CODE_RATE_LIMITED: &str = "RATE_LIMITED";
pub const ERR_CODE_NOT_SHARED: &str = "NOT_SHARED";
pub const ERR_CODE_INVALID_RANGE: &str = "INVALID_RANGE";
pub const ERR_CODE_HOLDER_FILE_MISSING: &str = "HOLDER_FILE_MISSING";
pub const ERR_CODE_DEADLINE_EXCEEDED: &str = "DEADLINE_EXCEEDED";
pub const ERR_CODE_ASSIST_DISABLED: &str = "ASSIST_DISABLED";
pub const ERR_CODE_DUPLICATE_REQUEST: &str = "DUPLICATE_REQUEST";
pub const ERR_CODE_INTERNAL: &str = "INTERNAL_ERROR";

pub const WS_TYPE_PING: &str = "ping";
pub const WS_TYPE_PONG: &str = "pong";
pub const WS_TYPE_CHALLENGE_REQ: &str = "challenge_req";
pub const WS_TYPE_CHALLENGE_RESP: &str = "challenge_resp";

const ASSIST_MAX_CONCURRENCY: usize = 2;
const ASSIST_DEFAULT_QPS: f64 = 0.2; // 1 req / 5s (Go parity)
const ASSIST_HOURLY_CAP: usize = 60;
const ASSIST_DAILY_CAP: usize = 300;
const MAX_DOWNLOAD_URL_CACHE_ENTRIES: usize = 1024;
const DEFAULT_DOWNLOAD_URL_CACHE_TTL: Duration = Duration::from_secs(120);
const MAX_DYNAMIC_DOWNLOAD_URL_TTL: Duration = Duration::from_secs(45 * 60);
const DOWNLOAD_URL_SAFETY_GAP: Duration = Duration::from_secs(5 * 60);
const ASSIST_UA: &str = "Mozilla/5.0 115disk/30.5.1";

type HmacSha256 = Hmac<Sha256>;

// =============================================================================
// Fast-Fail 0.2 QPS Assist Limiter & Short-Lived Download URL Cache
// =============================================================================

struct AssistRateState {
    min_interval: Duration,
    hourly_cap: usize,
    daily_cap: usize,
    max_concurrency: usize,
    in_flight: usize,
    next_allowed_at: Option<Instant>,
    hour_timestamps: VecDeque<Instant>,
    day_timestamps: VecDeque<Instant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistQuotaSnapshot {
    pub in_flight: usize,
    pub max_concurrency: usize,
    pub hourly_used: usize,
    pub hourly_limit: usize,
    pub hourly_remaining: usize,
    pub daily_used: usize,
    pub daily_limit: usize,
    pub daily_remaining: usize,
}

/// RAII permit decrementing `in_flight` on drop.
pub struct AssistPermit {
    _sem_permit: OwnedSemaphorePermit,
    state: Arc<Mutex<AssistRateState>>,
}

impl std::fmt::Debug for AssistPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssistPermit").finish_non_exhaustive()
    }
}

impl Drop for AssistPermit {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.try_lock() {
            st.in_flight = st.in_flight.saturating_sub(1);
        } else {
            let state = self.state.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let mut st = state.lock().await;
                    st.in_flight = st.in_flight.saturating_sub(1);
                });
            }
        }
    }
}

/// Fast-fail rate/concurrency/quota limiter protecting 115 accounts from HexPool assist storms
/// (Go parity: concurrency <= 2, <= 0.2 QPS, <= 60/hour, <= 300/day; never blocks/sleeps).
#[derive(Clone)]
pub struct AssistLimiter {
    semaphore: Arc<Semaphore>,
    state: Arc<Mutex<AssistRateState>>,
}

impl AssistLimiter {
    pub fn default_limits() -> Self {
        Self::new_from_qps(
            ASSIST_DEFAULT_QPS,
            ASSIST_HOURLY_CAP,
            ASSIST_DAILY_CAP,
            ASSIST_MAX_CONCURRENCY,
        )
    }

    pub fn new_from_qps(
        max_qps: f64,
        hourly_cap: usize,
        daily_cap: usize,
        max_concurrency: usize,
    ) -> Self {
        let qps = if max_qps > 0.0 {
            max_qps
        } else {
            ASSIST_DEFAULT_QPS
        };
        let min_interval = Duration::from_secs_f64(1.0 / qps);
        Self::new(max_concurrency, min_interval, hourly_cap, daily_cap)
    }

    pub fn new(
        max_concurrency: usize,
        min_interval: Duration,
        hourly_cap: usize,
        daily_cap: usize,
    ) -> Self {
        let conc = max_concurrency.max(1);
        Self {
            semaphore: Arc::new(Semaphore::new(conc)),
            state: Arc::new(Mutex::new(AssistRateState {
                min_interval,
                hourly_cap: hourly_cap.max(1),
                daily_cap: daily_cap.max(1),
                max_concurrency: conc,
                in_flight: 0,
                next_allowed_at: None,
                hour_timestamps: VecDeque::new(),
                day_timestamps: VecDeque::new(),
            })),
        }
    }

    pub async fn reconfigure(
        &self,
        max_qps: f64,
        hourly_cap: usize,
        daily_cap: usize,
        max_concurrency: usize,
    ) {
        let qps = if max_qps > 0.0 {
            max_qps
        } else {
            ASSIST_DEFAULT_QPS
        };
        let mut st = self.state.lock().await;
        st.min_interval = Duration::from_secs_f64(1.0 / qps);
        st.hourly_cap = hourly_cap.max(1);
        st.daily_cap = daily_cap.max(1);
        st.max_concurrency = max_concurrency.max(1);
    }

    /// Fast-fail acquire: returns `Err(HexError::RateLimited)` immediately when concurrency,
    /// QPS interval (0.2 QPS = 5s), hourly cap, or daily cap is saturated (zero sleeping).
    pub async fn acquire(&self) -> Result<AssistPermit> {
        let permit = self
            .semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| HexError::RateLimited("hexpool assist concurrency limit reached".into()))?;

        let mut st = self.state.lock().await;
        let now = Instant::now();
        if st.in_flight >= st.max_concurrency {
            return Err(HexError::RateLimited(
                "hexpool assist concurrency limit reached".into(),
            ));
        }
        Self::prune_locked(&mut st, now);
        if st.hour_timestamps.len() >= st.hourly_cap {
            return Err(HexError::RateLimited(format!(
                "hexpool assist hourly cap reached ({}/{})",
                st.hour_timestamps.len(),
                st.hourly_cap
            )));
        }
        if st.day_timestamps.len() >= st.daily_cap {
            return Err(HexError::RateLimited(format!(
                "hexpool assist daily cap reached ({}/{})",
                st.day_timestamps.len(),
                st.daily_cap
            )));
        }
        if !st.min_interval.is_zero()
            && let Some(next_at) = st.next_allowed_at
            && now < next_at
        {
            return Err(HexError::RateLimited(
                "hexpool assist qps limit reached".into(),
            ));
        }
        st.in_flight += 1;
        if !st.min_interval.is_zero() {
            st.next_allowed_at = Some(now + st.min_interval);
        }
        st.hour_timestamps.push_back(now);
        st.day_timestamps.push_back(now);

        Ok(AssistPermit {
            _sem_permit: permit,
            state: self.state.clone(),
        })
    }

    pub async fn snapshot(&self) -> AssistQuotaSnapshot {
        let mut st = self.state.lock().await;
        Self::prune_locked(&mut st, Instant::now());
        let hourly_used = st.hour_timestamps.len();
        let daily_used = st.day_timestamps.len();
        AssistQuotaSnapshot {
            in_flight: st.in_flight,
            max_concurrency: st.max_concurrency,
            hourly_used,
            hourly_limit: st.hourly_cap,
            hourly_remaining: st.hourly_cap.saturating_sub(hourly_used),
            daily_used,
            daily_limit: st.daily_cap,
            daily_remaining: st.daily_cap.saturating_sub(daily_used),
        }
    }

    fn prune_locked(st: &mut AssistRateState, now: Instant) {
        if let Some(cutoff) = now.checked_sub(Duration::from_secs(3600)) {
            while st.hour_timestamps.front().is_some_and(|t| *t < cutoff) {
                st.hour_timestamps.pop_front();
            }
        }
        if let Some(cutoff) = now.checked_sub(Duration::from_secs(86400)) {
            while st.day_timestamps.front().is_some_and(|t| *t < cutoff) {
                st.day_timestamps.pop_front();
            }
        }
    }
}

#[derive(Clone)]
struct CachedDownloadUrl {
    info: DownloadInfo,
    expires_at: Instant,
}

#[derive(Clone)]
struct DownloadUrlCache {
    ttl: Duration,
    entries: Arc<dashmap::DashMap<String, CachedDownloadUrl>>,
}

impl DownloadUrlCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl: if ttl.is_zero() {
                DEFAULT_DOWNLOAD_URL_CACHE_TTL
            } else {
                ttl
            },
            entries: Arc::new(dashmap::DashMap::new()),
        }
    }

    fn key(driver_name: &str, pick_code: &str, ua: &str) -> String {
        format!("{driver_name}\0{pick_code}\0{ua}")
    }

    fn get(&self, driver_name: &str, pick_code: &str, ua: &str) -> Option<DownloadInfo> {
        let k = Self::key(driver_name, pick_code, ua);
        let now = Instant::now();
        if let Some(entry) = self.entries.get(&k) {
            if now < entry.expires_at {
                return Some(entry.info.clone());
            }
            drop(entry);
            self.entries.remove(&k);
        }
        None
    }

    fn set(&self, driver_name: &str, pick_code: &str, ua: &str, info: DownloadInfo) {
        if info.url.trim().is_empty() {
            return;
        }
        let now = Instant::now();
        if self.entries.len() >= MAX_DOWNLOAD_URL_CACHE_ENTRIES {
            self.entries.retain(|_, v| now < v.expires_at);
            if self.entries.len() >= MAX_DOWNLOAD_URL_CACHE_ENTRIES {
                let to_drop: Vec<String> = self
                    .entries
                    .iter()
                    .take(MAX_DOWNLOAD_URL_CACHE_ENTRIES / 10)
                    .map(|e| e.key().clone())
                    .collect();
                for k in to_drop {
                    self.entries.remove(&k);
                }
            }
        }
        let exp = compute_download_url_expiry(&info.url, now, self.ttl);
        self.entries.insert(
            Self::key(driver_name, pick_code, ua),
            CachedDownloadUrl {
                info,
                expires_at: exp,
            },
        );
    }

    fn delete(&self, driver_name: &str, pick_code: &str, ua: &str) {
        self.entries.remove(&Self::key(driver_name, pick_code, ua));
    }
}

fn compute_download_url_expiry(raw_url: &str, now: Instant, fallback: Duration) -> Instant {
    if let Ok(parsed) = reqwest::Url::parse(raw_url.trim()) {
        for (k, v) in parsed.query_pairs() {
            if k == "t"
                && let Ok(unix_sec) = v.trim().parse::<i64>()
                && unix_sec > 0
            {
                let rem_secs = unix_sec - Utc::now().timestamp();
                if rem_secs > 15 {
                    let rem = Duration::from_secs(rem_secs as u64);
                    let mut ttl = rem
                        .checked_sub(DOWNLOAD_URL_SAFETY_GAP)
                        .unwrap_or(rem / 2);
                    if ttl < Duration::from_secs(15) {
                        ttl = rem / 2;
                    }
                    if ttl > MAX_DYNAMIC_DOWNLOAD_URL_TTL {
                        ttl = MAX_DYNAMIC_DOWNLOAD_URL_TTL;
                    }
                    return now + ttl;
                }
            }
        }
    }
    now + fallback
}

// =============================================================================
// Protocol Wire Models (P0-07 Compliant: NO `pick_code` in ChallengeResponse or ResourceMetadata!)
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChallengeRequest {
    #[serde(default)]
    pub request_id: String,
    pub sha1: String,
    pub sign_check: String,
    #[serde(default)]
    pub deadline_unix: i64,
    /// Deprecated legacy input field (ignored by server; allowlist lookup always uses local DB).
    #[serde(default)]
    pub pick_code: String,
    #[serde(default)]
    pub requester: String,
}

/// P0-07: Deliberately omits `pick_code` so local 115 pick_codes are NEVER leaked over wire.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChallengeResponse {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub request_id: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha1: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sign_check: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sign_val: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub holder_node_alias: String,
    #[serde(default)]
    pub bytes_read: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_msg: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HexPoolStats {
    pub published_total: i64,
    pub published_enabled: i64,
    pub assist_logs: i64,
    pub receive_logs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct HexPoolTransferLogRow {
    pub id: i64,
    pub direction: String,
    pub sha1: String,
    pub file_name: String,
    pub peer_node_id: String,
    pub status: String,
    pub fallback_used: String,
    pub latency_ms: i64,
    pub error_message: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApplyNodeRequest {
    pub node_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub callback_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub callback_secret: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApplyNodeResponse {
    pub node_id: String,
    pub status: String,
    pub apply_secret: String,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApplyStatusRequest {
    pub node_id: String,
    pub apply_secret: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApplyStatusResponse {
    pub node_id: String,
    pub status: String,
    #[serde(default)]
    pub node_token: String,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegisterNodeRequest {
    pub invite_code: String,
    pub node_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub callback_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub callback_secret: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegisterNodeResponse {
    pub node_id: String,
    pub node_token: String,
    pub status: String,
}

/// Share-safe metadata published to a remote HexPool gateway (NEVER contains PickCode, Cookie, or IP).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceMetadata {
    pub sha1: String,
    pub file_size: i64,
    pub file_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub media_type: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub tmdb_id: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tmdb_title: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub tmdb_year: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub season: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub episode: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub quality: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub video_codec: String,
}

impl From<&HexPoolPublishedFileRow> for ResourceMetadata {
    fn from(r: &HexPoolPublishedFileRow) -> Self {
        Self {
            sha1: r.sha1.trim().to_ascii_uppercase(),
            file_size: r.file_size,
            file_name: r.file_name.clone(),
            media_type: r.media_type.clone(),
            tmdb_id: r.tmdb_id,
            tmdb_title: r.tmdb_title.clone(),
            tmdb_year: r.tmdb_year,
            season: r.season,
            episode: r.episode,
            quality: r.quality.clone(),
            source: r.source.clone(),
            video_codec: r.video_codec.clone(),
        }
    }
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchUpsertRequest {
    pub items: Vec<ResourceMetadata>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchUpsertResponse {
    #[serde(default)]
    pub upserted: usize,
    #[serde(default)]
    pub skipped: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchDeleteRequest {
    pub sha1s: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchDeleteResponse {
    #[serde(default)]
    pub deleted: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceItem {
    pub sha1: String,
    pub file_size: i64,
    pub file_name: String,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub tmdb_title: String,
    #[serde(default)]
    pub tmdb_year: i64,
    #[serde(default)]
    pub season: i64,
    #[serde(default)]
    pub episode: i64,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub video_codec: String,
    #[serde(default)]
    pub online_holders_count: i64,
    #[serde(default)]
    pub total_holders_count: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceListResponse {
    #[serde(default)]
    pub items: Vec<ResourceItem>,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub page: i64,
    #[serde(default)]
    pub page_size: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrowseQuery {
    pub q: String,
    pub tmdb_id: i64,
    pub media_type: String,
    pub online_only: bool,
    pub page: i64,
    pub page_size: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WsMessage {
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ts: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub request_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha1: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sign_check: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub deadline_unix: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sign_val: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_msg: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiveItemInput {
    pub sha1: String,
    pub file_size: i64,
    pub file_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReceiveItemOutcome {
    pub sha1: String,
    pub file_name: String,
    pub status: String,
    pub existed: bool,
    pub pick_code: String,
    pub error_message: String,
    pub latency_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReceiveBatchResult {
    pub total: usize,
    pub succeeded: usize,
    pub existed: usize,
    pub failed: usize,
    pub outcomes: Vec<ReceiveItemOutcome>,
}

// =============================================================================
// Validation & Webhook HMAC Signing (P0-07 Strict Callback Secret Only)
// =============================================================================

/// Validate and uppercase a strict 40-character hexadecimal SHA-1 digest.
pub fn validate_sha1(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HexError::InvalidInput(
            "invalid sha1: must be 40 hex chars".into(),
        ));
    }
    Ok(trimmed.to_ascii_uppercase())
}

/// Strictly validate a 115 status=7 `sign_check` ("start-end" inclusive):
/// - Digits only (`^\d+-\d+$`), `end >= start`
/// - `span = end - start + 1 <= MAX_RANGE_BYTES` (256 KiB)
/// - When `file_size > 0`, enforces `end < file_size`
pub fn validate_sign_check(raw: &str, file_size: i64) -> Result<(u64, u64)> {
    let spec = raw.trim();
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return Err(HexError::InvalidInput(format!("invalid sign_check: {raw}")));
    };
    if start_s.is_empty()
        || end_s.is_empty()
        || !start_s.bytes().all(|b| b.is_ascii_digit())
        || !end_s.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(HexError::InvalidInput(format!(
            "invalid sign_check format: {raw}"
        )));
    }
    let start: u64 = start_s
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("invalid sign_check start: {raw}")))?;
    let end: u64 = end_s
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("invalid sign_check end: {raw}")))?;
    if end < start {
        return Err(HexError::InvalidInput(format!(
            "sign_check end < start: {raw}"
        )));
    }
    let span = end.saturating_sub(start).saturating_add(1);
    if span == 0 || span > MAX_RANGE_BYTES {
        return Err(HexError::InvalidInput(format!(
            "sign_check span {span} exceeds limit {MAX_RANGE_BYTES}"
        )));
    }
    if file_size > 0 && end >= file_size as u64 {
        return Err(HexError::InvalidInput(format!(
            "sign_check end {end} out of file size {file_size}"
        )));
    }
    Ok((start, end))
}

/// Backward-compatible wrapper validating `sign_check` against `MAX_RANGE_BYTES` (256 KiB).
pub fn parse_sign_check(raw: &str) -> Result<(u64, u64)> {
    validate_sign_check(raw, 0)
}

pub fn sha1_upper_hex(data: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(data);
    hex::encode_upper(h.finalize())
}

/// Compute Go-compatible HexPool webhook signature: `"sha256=" + hex(HMAC-SHA256(secret, "{ts}\n{body}"))`.
pub fn compute_webhook_signature(secret: &str, ts: i64, body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC-SHA256 accepts any key length");
    mac.update(ts.to_string().as_bytes());
    mac.update(b"\n");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// Verify HexPool webhook HMAC signature strictly against `cfg.callback_secret`
/// (NEVER falls back to `system.webhook_api_key`!).
pub fn verify_webhook_signature(
    cfg: &HexPoolConfig,
    ts_header: &str,
    sig_header: &str,
    body: &[u8],
) -> Result<()> {
    verify_webhook_signature_at(cfg, ts_header, sig_header, body, Utc::now().timestamp())
}

pub fn verify_webhook_signature_at(
    cfg: &HexPoolConfig,
    ts_header: &str,
    sig_header: &str,
    body: &[u8],
    now_unix: i64,
) -> Result<()> {
    let secret = cfg.callback_secret.trim();
    if secret.is_empty() {
        return Err(HexError::Auth(
            "hexpool callback_secret not configured".into(),
        ));
    }
    let ts: i64 = ts_header
        .trim()
        .parse()
        .map_err(|_| HexError::Auth("invalid X-HexPool-Timestamp header".into()))?;
    if (now_unix - ts).abs() > DEFAULT_WEBHOOK_SKEW_SECS {
        return Err(HexError::Auth(
            "webhook timestamp outside allowed replay window".into(),
        ));
    }
    let expected = compute_webhook_signature(secret, ts, body);
    let provided = sig_header.trim();
    if !constant_time_eq(expected.as_bytes(), provided.as_bytes()) {
        return Err(HexError::Auth("invalid hexpool hmac signature".into()));
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// =============================================================================
// Federation Gateway HTTP Client
// =============================================================================

#[derive(Clone)]
pub struct HexPoolGatewayClient {
    base_url: String,
    node_token: String,
    http: reqwest::Client,
}

impl HexPoolGatewayClient {
    pub fn new(base_url: impl Into<String>, node_token: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_default();
        Self {
            base_url: base_url.into().trim().trim_end_matches('/').to_owned(),
            node_token: node_token.into().trim().to_owned(),
            http,
        }
    }

    pub fn from_config(cfg: &HexPoolConfig) -> Self {
        Self::new(&cfg.pool_url, &cfg.node_token)
    }

    async fn do_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Req>,
        with_auth: bool,
    ) -> Result<Resp> {
        if self.base_url.is_empty() {
            return Err(HexError::Config("hexpool pool_url not configured".into()));
        }
        let url = format!("{}{path}", self.base_url);
        let mut req = self.http.request(method, &url);
        if with_auth {
            if self.node_token.is_empty() {
                return Err(HexError::Config("hexpool node_token not configured".into()));
            }
            req = req.header("Authorization", format!("Bearer {}", self.node_token));
        }
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("hexpool gateway request failed: {e}")))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("hexpool gateway read failed: {e}")))?;
        if status >= 400 {
            let mut msg = String::from_utf8_lossy(&bytes).trim().to_owned();
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(m) = v
                    .get("error")
                    .or_else(|| v.get("error_msg"))
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                msg = m.to_owned();
            }
            return Err(HexError::Upstream {
                code: status as i64,
                message: format!("hexpool gateway HTTP {status}: {msg}"),
            });
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| HexError::Parse(format!("decode {path} response failed: {e}")))
    }

    pub async fn apply(&self, req: &ApplyNodeRequest) -> Result<ApplyNodeResponse> {
        self.do_json(
            reqwest::Method::POST,
            "/hexpool/v1/nodes/apply",
            Some(req),
            false,
        )
        .await
    }

    pub async fn check_apply_status(
        &self,
        req: &ApplyStatusRequest,
    ) -> Result<ApplyStatusResponse> {
        self.do_json(
            reqwest::Method::POST,
            "/hexpool/v1/nodes/apply-status",
            Some(req),
            false,
        )
        .await
    }

    pub async fn register(&self, req: &RegisterNodeRequest) -> Result<RegisterNodeResponse> {
        self.do_json(
            reqwest::Method::POST,
            "/hexpool/v1/nodes/register",
            Some(req),
            false,
        )
        .await
    }

    pub async fn browse_remote(&self, q: &BrowseQuery) -> Result<ResourceListResponse> {
        let mut pairs: Vec<String> = Vec::new();
        if !q.q.trim().is_empty() {
            pairs.push(format!("q={}", urlencoding::encode(q.q.trim())));
        }
        if q.tmdb_id > 0 {
            pairs.push(format!("tmdb_id={}", q.tmdb_id));
        }
        if !q.media_type.trim().is_empty() {
            pairs.push(format!(
                "media_type={}",
                urlencoding::encode(q.media_type.trim())
            ));
        }
        if q.online_only {
            pairs.push("online_only=true".into());
        }
        if q.page > 0 {
            pairs.push(format!("page={}", q.page));
        }
        if q.page_size > 0 {
            pairs.push(format!("page_size={}", q.page_size));
        }
        let path = if pairs.is_empty() {
            "/hexpool/v1/resources".to_owned()
        } else {
            format!("/hexpool/v1/resources?{}", pairs.join("&"))
        };
        self.do_json::<(), _>(reqwest::Method::GET, &path, None, true)
            .await
    }

    /// Batch-upsert share-safe `ResourceMetadata` (automatically chunked by `MAX_BATCH_SIZE = 200`;
    /// NEVER transmits `pick_code`).
    pub async fn publish_batch(&self, items: &[ResourceMetadata]) -> Result<BatchUpsertResponse> {
        let mut total = BatchUpsertResponse::default();
        for chunk in items.chunks(MAX_BATCH_SIZE) {
            let body = BatchUpsertRequest {
                items: chunk.to_vec(),
            };
            let part: BatchUpsertResponse = self
                .do_json(
                    reqwest::Method::POST,
                    "/hexpool/v1/resources/batch-upsert",
                    Some(&body),
                    true,
                )
                .await?;
            total.upserted += part.upserted;
            total.skipped += part.skipped;
        }
        Ok(total)
    }

    pub async fn unpublish_batch(&self, sha1s: &[String]) -> Result<BatchDeleteResponse> {
        let mut total = BatchDeleteResponse::default();
        for chunk in sha1s.chunks(MAX_BATCH_SIZE) {
            let body = BatchDeleteRequest {
                sha1s: chunk.to_vec(),
            };
            let part: BatchDeleteResponse = self
                .do_json(
                    reqwest::Method::POST,
                    "/hexpool/v1/resources/batch-delete",
                    Some(&body),
                    true,
                )
                .await?;
            total.deleted += part.deleted;
        }
        Ok(total)
    }

    pub async fn request_challenge(&self, req: &ChallengeRequest) -> Result<ChallengeResponse> {
        self.do_json(
            reqwest::Method::POST,
            "/hexpool/v1/challenge",
            Some(req),
            true,
        )
        .await
    }
}

// =============================================================================
// HexPool Purity Filter, Metadata Extraction & Publish Scan / STRM Ingest Types
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtractedMediaMeta {
    pub title: String,
    pub year: i64,
    pub media_type: String,
    pub season: i64,
    pub episode: i64,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub video_codec: String,
}

/// Filters candidate cloud video files for HexPool publishing:
/// - Strict video extension allowlist (`.mkv`, `.mp4`, `.ts`, `.m2ts`, `.iso`, `.avi`, `.mov`,
///   `.wmv`, `.flv`, `.webm`, `.rmvb`)
/// - Configurable minimum file size threshold (default 50 MiB)
/// - Rejects sample/trailer/preview/ncop/nced/extras/hidden/temp clutter patterns
/// - Extracts clean media metadata (`title`, `year`, `media_type`, `season`, `episode`, quality/codec)
#[derive(Debug, Clone)]
pub struct HexPoolPurityFilter {
    pub min_size_bytes: i64,
    pub exclude_dirs: Vec<String>,
    pub exclude_samples: bool,
    pub only_recognized_media: bool,
    pub allowed_extensions: Vec<String>,
}

impl Default for HexPoolPurityFilter {
    fn default() -> Self {
        Self {
            min_size_bytes: DEFAULT_MIN_MEDIA_SIZE_BYTES,
            exclude_dirs: Vec::new(),
            exclude_samples: true,
            only_recognized_media: false,
            allowed_extensions: HEXPOOL_VIDEO_EXTENSIONS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

impl HexPoolPurityFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a purity filter from [`HexPoolConfig`].
    /// Preserves an explicit `min_file_size_mb == 0` as unlimited (`min_size_bytes = 0`)
    /// rather than silently overwriting it with 50 MiB (P1-37).
    pub fn from_config(cfg: &HexPoolConfig) -> Self {
        let min_size_bytes = (cfg.min_file_size_mb as i64).saturating_mul(1024 * 1024);
        Self {
            min_size_bytes,
            exclude_dirs: cfg.exclude_dirs.clone(),
            exclude_samples: cfg.exclude_samples,
            only_recognized_media: cfg.only_recognized_media,
            ..Self::default()
        }
    }

    pub fn with_min_size_bytes(mut self, min_size_bytes: i64) -> Self {
        self.min_size_bytes = min_size_bytes.max(0);
        self
    }

    pub fn with_exclude_dirs(mut self, exclude_dirs: Vec<String>) -> Self {
        self.exclude_dirs = exclude_dirs;
        self
    }

    pub fn with_exclude_samples(mut self, exclude_samples: bool) -> Self {
        self.exclude_samples = exclude_samples;
        self
    }

    pub fn with_only_recognized_media(mut self, only_recognized_media: bool) -> Self {
        self.only_recognized_media = only_recognized_media;
        self
    }

    pub fn is_excluded_dir(&self, dir_path: &str) -> bool {
        let clean = normalize_hexpool_path(dir_path).to_ascii_lowercase();
        if clean.is_empty() {
            return false;
        }
        for raw in &self.exclude_dirs {
            let norm = raw.trim().replace('\\', "/").to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            if norm.contains('/') {
                let prefix = normalize_hexpool_path(&norm).to_ascii_lowercase();
                if prefix == "/" || clean == prefix || clean.starts_with(&format!("{prefix}/")) {
                    return true;
                }
            } else {
                let seg_match = norm.trim_matches('/');
                if clean.split('/').any(|seg| seg == seg_match) {
                    return true;
                }
            }
        }
        for seg in clean.split('/').filter(|s| !s.is_empty()) {
            if is_hidden_or_system_segment(seg) {
                return true;
            }
            if self.exclude_samples && is_sample_or_extras_dir(seg) {
                return true;
            }
        }
        false
    }

    /// Evaluate whether a file passes all HexPool purity rules.
    /// Returns `Ok(())` for clean publishable media or `Err(reason_code)` describing why it was rejected.
    pub fn is_pure_media_file(
        &self,
        name: &str,
        path: &str,
        size: i64,
    ) -> std::result::Result<(), &'static str> {
        self.is_pure_media_file_with_tmdb(name, path, size, 0)
    }

    /// Evaluate whether a file passes all HexPool purity rules, accepting an optional verified
    /// `tmdb_id` (when `tmdb_id > 0`, satisfies `only_recognized_media` directly).
    pub fn is_pure_media_file_with_tmdb(
        &self,
        name: &str,
        path: &str,
        size: i64,
        tmdb_id: i64,
    ) -> std::result::Result<(), &'static str> {
        let clean_path = normalize_hexpool_path(path);
        let eff_name = if !name.trim().is_empty() {
            name.trim()
        } else {
            clean_path.rsplit('/').next().unwrap_or("").trim()
        };
        if eff_name.is_empty() {
            return Err("empty_name");
        }
        if is_hidden_or_system_segment(eff_name) {
            return Err("hidden_file");
        }
        let lower_name = eff_name.to_ascii_lowercase();
        if is_temp_filename(&lower_name) {
            return Err("temp_file");
        }

        // Check parent path segments for hidden/system, configured excluded dirs, or sample/extras dirs
        if let Some((parent, _)) = clean_path.rsplit_once('/')
            && !parent.is_empty()
        {
            for seg in parent.split('/').filter(|s| !s.is_empty()) {
                if is_hidden_or_system_segment(seg) {
                    return Err("hidden_dir");
                }
                if self.exclude_samples && is_sample_or_extras_dir(&seg.to_ascii_lowercase()) {
                    return Err("extras_or_sample_dir");
                }
            }
            if self.is_excluded_dir(parent) {
                return Err("excluded_dir");
            }
        }

        // Video extension allowlist
        let ext = match lower_name.rfind('.') {
            Some(pos) if pos > 0 => &lower_name[pos..],
            _ => "",
        };
        if !self
            .allowed_extensions
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(ext))
        {
            return Err("unsupported_extension");
        }

        // Sample / trailer / teaser / preview filename patterns (Go `filter.go:304-311` size-capped)
        let stem = &lower_name[..lower_name.len() - ext.len()];
        if self.exclude_samples && has_sample_or_extra_pattern(stem, size) {
            return Err("sample_or_extra");
        }

        // Minimum file size threshold (`min_size_bytes == 0` disables minimum size cutoff)
        if size <= 0 || (self.min_size_bytes > 0 && size < self.min_size_bytes) {
            return Err("below_min_size");
        }

        // Recognized movie/TV media purity gate (Go `filter.go:332-395` parity)
        if self.only_recognized_media {
            let meta = extract_media_metadata(eff_name, &clean_path);
            if !is_recognized_media_file(eff_name, &clean_path, &meta, tmdb_id) {
                return Err("unrecognized_media");
            }
        }

        Ok(())
    }

    /// Extract clean media metadata (`title`, `year`, `media_type`, `season`, `episode`,
    /// `quality`, `source`, `video_codec`) from filename and cloud path.
    pub fn extract_metadata(&self, name: &str, path: &str) -> ExtractedMediaMeta {
        extract_media_metadata(name, path)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HexPoolScanReport {
    pub driver_name: String,
    pub scanned: usize,
    pub pure_matched: usize,
    pub upserted: usize,
    pub skipped: usize,
    pub stale_pruned: usize,
    pub gateway_upserted: usize,
    pub gateway_revoked: usize,
    #[serde(default)]
    pub skipped_reasons: HashMap<String, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Candidate file emitted by a STRM generation or incremental life-event run for HexPool ingestion.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HexPoolStmCandidate {
    #[serde(default)]
    pub driver_name: String,
    pub file_path: String,
    #[serde(default)]
    pub file_name: String,
    pub file_size: i64,
    pub pick_code: String,
    pub sha1: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub tmdb_title: String,
    #[serde(default)]
    pub tmdb_year: i64,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub season: i64,
    #[serde(default)]
    pub episode: i64,
    #[serde(default)]
    pub publish_origin: String,
}

pub type HexPoolStrmCandidate = HexPoolStmCandidate;

fn normalize_hexpool_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    if replaced.is_empty() {
        return String::new();
    }
    hexgate_core::normalize_cloud_path(&replaced)
}

fn is_hidden_or_system_segment(seg: &str) -> bool {
    let t = seg.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    t.starts_with('.')
        || lower == "@eadir"
        || lower == "#recycle"
        || lower == "$recycle.bin"
        || lower == "thumbs.db"
}

fn is_temp_filename(lower_name: &str) -> bool {
    [
        ".part",
        ".tmp",
        ".temp",
        ".crdownload",
        ".!qb",
        ".downloading",
        ".aria2",
        ".bc!",
        ".ut",
        ".partial",
        ".hgpart",
    ]
    .iter()
    .any(|suf| lower_name.ends_with(suf))
        || lower_name.contains(".hgpart-")
        || lower_name.starts_with("~$")
}

fn is_sample_or_extras_dir(lower_seg: &str) -> bool {
    matches!(
        lower_seg,
        "sample"
            | "samples"
            | "trailer"
            | "trailers"
            | "preview"
            | "previews"
            | "teaser"
            | "teasers"
            | "featurettes"
            | "featurette"
            | "behind the scenes"
            | "deleted scenes"
            | "interviews"
            | "bdmv"
            | "certificate"
            | "extras"
            | "extra"
            | "bonus"
            | "menus"
            | "menu"
            | "theme-music"
            | "backdrops"
            | "ncop"
            | "nced"
            | "pv"
            | "cm"
            | "sp"
            | "scans"
    )
}

const SAMPLE_MAX_SIZE_BYTES: i64 = 300 * 1024 * 1024; // 300 MiB for inline sample/trailer token check
const SAMPLE_SUFFIX_MAX_SIZE: i64 = 2048 * 1024 * 1024; // 2 GiB safety cap for trailing -sample/-trailer

fn matches_sample_suffix_token(lower_stem: &str) -> bool {
    let trimmed_digits = lower_stem.trim_end_matches(|c: char| c.is_ascii_digit());
    for kw in ["sample", "trailer", "teaser", "preview"] {
        if let Some(prefix) = trimmed_digits.strip_suffix(kw)
            && let Some(last_ch) = prefix.chars().next_back()
            && (last_ch.is_ascii_whitespace() || matches!(last_ch, '.' | '_' | '-'))
        {
            return true;
        }
    }
    false
}

fn matches_sample_word_token(lower_stem: &str) -> bool {
    for kw in ["sample", "trailer", "teaser", "preview"] {
        for (start, _) in lower_stem.match_indices(kw) {
            let end = start + kw.len();
            let before_ok = start == 0
                || lower_stem[..start].chars().next_back().is_some_and(|c| {
                    c.is_ascii_whitespace() || matches!(c, '.' | '_' | '-' | '[' | '(')
                });
            let after_ok = end == lower_stem.len()
                || lower_stem[end..].chars().next().is_some_and(|c| {
                    c.is_ascii_whitespace() || matches!(c, '.' | '_' | '-' | ']' | ')')
                });
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// Match Go `internal/hexpool/filter.go:304-311` (`IsSampleOrClutterFile` filename checks):
/// restrict filename clutter matching to `sample|trailer|teaser|preview` under Go's size caps
/// (`SAMPLE_SUFFIX_MAX_SIZE` / `SAMPLE_MAX_SIZE_BYTES`), keeping `menu`/`extra`/`extras`/
/// `bonus`/`pv`/`cm` strictly directory-only via `is_sample_or_extras_dir`.
fn has_sample_or_extra_pattern(lower_stem: &str, file_size: i64) -> bool {
    if matches_sample_suffix_token(lower_stem)
        && (file_size <= 0 || file_size < SAMPLE_SUFFIX_MAX_SIZE)
    {
        return true;
    }
    if matches_sample_word_token(lower_stem)
        && (file_size <= 0 || file_size < SAMPLE_MAX_SIZE_BYTES)
    {
        return true;
    }
    false
}

fn tokenize_media_words(s: &str) -> Vec<&str> {
    s.split(|c: char| {
        matches!(
            c,
            ' ' | '.' | '_' | '-' | '[' | ']' | '(' | ')' | '{' | '}' | '/' | '\\' | '【' | '】' | '（' | '）'
        )
    })
    .filter(|t| !t.is_empty())
    .collect()
}

/// Evaluate whether a video file looks like recognizable movie/TV content rather than personal
/// camera/phone recordings, screen captures, courses, or untitled random clips (Go
/// `internal/hexpool/filter.go:332-395` 1:1 parity).
pub fn is_recognized_media_file(
    name: &str,
    path: &str,
    meta: &ExtractedMediaMeta,
    tmdb_id: i64,
) -> bool {
    if tmdb_id > 0 {
        return true;
    }
    let clean_path = normalize_hexpool_path(path);
    let eff_name = if !name.trim().is_empty() {
        name.trim()
    } else {
        clean_path.rsplit('/').next().unwrap_or("").trim()
    };
    let base = match eff_name.rfind('.') {
        Some(pos) if pos > 0 => &eff_name[..pos],
        _ => eff_name,
    }
    .trim();
    if base.is_empty() {
        return false;
    }

    let (parent_name, grand_parent_name) = split_parent_dirs(&clean_path);

    // Explicit TMDB / IMDb ID tag in filename or parent directory.
    if has_media_id_tag(base) || has_media_id_tag(&parent_name) {
        return true;
    }

    // Reject obvious camera / phone / screen-recording / course patterns.
    if has_personal_media_prefix(base) {
        return false;
    }
    if has_course_keyword(base) || has_course_keyword(&parent_name) {
        return false;
    }

    // TV episodes with explicit episode/season numbering.
    if meta.media_type == "tv" && meta.episode > 0 {
        return true;
    }

    // Movie with valid release year plus structural or release metadata signal.
    if (1900..=2099).contains(&meta.year) {
        if !meta.quality.is_empty() || !meta.source.is_empty() || !meta.video_codec.is_empty() {
            return true;
        }
        if !meta.title.trim().is_empty()
            && (has_paren_year(base)
                || has_paren_year(&parent_name)
                || has_paren_year(&grand_parent_name))
        {
            return true;
        }
    }

    false
}

fn has_paren_year(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() < 6 {
        return false;
    }
    for i in 0..=chars.len() - 6 {
        if matches!(chars[i], '(' | '[' | '（')
            && matches!(chars[i + 5], ')' | ']' | '）')
            && chars[i + 1..i + 5].iter().all(|c| c.is_ascii_digit())
        {
            let year_str: String = chars[i + 1..i + 5].iter().collect();
            if let Ok(y) = year_str.parse::<i64>()
                && (1900..=2099).contains(&y)
            {
                return true;
            }
        }
    }
    false
}

fn has_media_id_tag(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for i in 0..bytes.len() {
        let boundary_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary_before && bytes[i..].starts_with(b"tmdb") {
            let mut j = i + 4;
            if bytes[j..].starts_with(b"id") {
                j += 2;
            }
            if j < bytes.len()
                && matches!(bytes[j], b' ' | b'.' | b'_' | b':' | b'=' | b'-')
            {
                j += 1;
            }
            if j < bytes.len() && bytes[j].is_ascii_digit() {
                return true;
            }
        }
        if boundary_before && bytes[i..].starts_with(b"imdb") {
            let mut j = i + 4;
            if j < bytes.len()
                && matches!(bytes[j], b' ' | b'.' | b'_' | b':' | b'=' | b'-')
            {
                j += 1;
            }
            if bytes[j..].starts_with(b"tt") {
                let d_start = j + 2;
                let d_len = bytes[d_start..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                if (6..=9).contains(&d_len) {
                    return true;
                }
            }
        }
        if boundary_before && bytes[i..].starts_with(b"tt") {
            let d_start = i + 2;
            let d_len = bytes[d_start..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            let end = d_start + d_len;
            if (7..=9).contains(&d_len)
                && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
            {
                return true;
            }
        }
    }
    false
}

fn has_personal_media_prefix(base: &str) -> bool {
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("screen") {
        let rest = rest.trim_start_matches([' ', '.', '_', '-']);
        if let Some(after) = rest.strip_prefix("recording")
            && (after.is_empty()
                || after.starts_with(|c: char| matches!(c, '_' | '-' | ' ') || c.is_ascii_digit()))
        {
            return true;
        }
    }
    if lower.starts_with("wx_") || lower.starts_with("lv_0_") {
        return true;
    }
    for prefix in ["rpreplay", "mmexport"] {
        if let Some(rest) = lower.strip_prefix(prefix)
            && (rest.is_empty()
                || rest.starts_with(|c: char| matches!(c, '_' | '-' | ' ') || c.is_ascii_digit()))
        {
            return true;
        }
    }
    for prefix in [
        "dscn", "gopr", "img", "vid", "mov", "mvi", "dsc", "dji", "pxl", "gx0", "gh0",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix)
            && rest.starts_with(|c: char| matches!(c, '_' | '-' | ' ') || c.is_ascii_digit())
        {
            return true;
        }
    }
    for zh_prefix in ["录屏", "屏幕录制", "微信视频", "拍摄", "录像"] {
        if trimmed.starts_with(zh_prefix) {
            return true;
        }
    }
    false
}

fn has_course_keyword(s: &str) -> bool {
    for kw in [
        "公开课",
        "网课",
        "教程",
        "培训",
        "课件",
        "讲座",
        "实战课",
        "零基础",
        "入门到精通",
        "课时",
    ] {
        if s.contains(kw) {
            return true;
        }
    }
    for (pos, _) in s.match_indices('第') {
        let after = s[pos + '第'.len_utf8()..].trim_start();
        let digits_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 {
            let rest = after[digits_len..].trim_start();
            if rest.starts_with(['讲', '講', '课', '課', '节', '節', '章']) {
                return true;
            }
        }
    }
    let lower = s.to_ascii_lowercase();
    for tok in tokenize_media_words(&lower) {
        let alpha = tok.trim_end_matches(|c: char| c.is_ascii_digit());
        if matches!(
            alpha,
            "lecture" | "lesson" | "tutorial" | "course" | "chapter"
        ) {
            return true;
        }
    }
    false
}

/// Extract clean media metadata (`title`, `year`, `media_type`, `season`, `episode`,
/// `quality`, `source`, `video_codec`) from filename and cloud path (Go `inferVideoMetaFromPath` parity).
pub fn extract_media_metadata(name: &str, path: &str) -> ExtractedMediaMeta {
    let clean_path = normalize_hexpool_path(path);
    let eff_name = if !name.trim().is_empty() {
        name.trim()
    } else {
        clean_path.rsplit('/').next().unwrap_or("").trim()
    };
    let stem = match eff_name.rfind('.') {
        Some(pos) if pos > 0 => &eff_name[..pos],
        _ => eff_name,
    }
    .trim();

    let (parent_name, grand_parent_name) = split_parent_dirs(&clean_path);
    let mut meta = ExtractedMediaMeta {
        media_type: "movie".to_owned(),
        ..Default::default()
    };

    let mut episode_only = false;
    if let Some((s, e)) = parse_season_episode(stem) {
        meta.media_type = "tv".to_owned();
        meta.season = s;
        meta.episode = e;
    } else if let Some(e) = parse_episode_only(stem) {
        meta.media_type = "tv".to_owned();
        meta.episode = e;
        episode_only = true;
    }

    if let Some(dir_season) = parse_season_dir(&parent_name) {
        meta.media_type = "tv".to_owned();
        if meta.season == 0 {
            meta.season = dir_season;
        }
    }
    if episode_only && meta.season == 0 {
        meta.season = 1;
    }

    let lower_stem = stem.to_ascii_lowercase();
    for tok in tokenize_media_words(&lower_stem) {
        if meta.quality.is_empty() {
            meta.quality = match tok {
                "2160p" => "2160P".to_owned(),
                "4k" | "uhd" => "4K".to_owned(),
                "1080p" => "1080P".to_owned(),
                "1080i" => "1080I".to_owned(),
                "720p" => "720P".to_owned(),
                "480p" => "480P".to_owned(),
                _ => String::new(),
            };
        }
        if meta.source.is_empty() {
            meta.source = match tok {
                "remux" => "REMUX".to_owned(),
                "bluray" | "blu" => "BLURAY".to_owned(),
                "bdrip" => "BDRIP".to_owned(),
                "webdl" | "web" => "WEB-DL".to_owned(),
                "webrip" => "WEBRIP".to_owned(),
                "hdtv" => "HDTV".to_owned(),
                "dvdrip" => "DVDRIP".to_owned(),
                _ => String::new(),
            };
        }
        if meta.video_codec.is_empty() {
            meta.video_codec = match tok {
                "hevc" | "h265" | "x265" => "HEVC".to_owned(),
                "h264" | "x264" | "avc" => "H264".to_owned(),
                "av1" => "AV1".to_owned(),
                _ => String::new(),
            };
        }
    }
    if meta.source.is_empty() && lower_stem.contains("web-dl") {
        meta.source = "WEB-DL".to_owned();
    } else if meta.source.is_empty() && lower_stem.contains("blu-ray") {
        meta.source = "BLURAY".to_owned();
    }
    if meta.video_codec.is_empty() && lower_stem.contains("h.265") {
        meta.video_codec = "HEVC".to_owned();
    } else if meta.video_codec.is_empty() && lower_stem.contains("h.264") {
        meta.video_codec = "H264".to_owned();
    }

    for cand in [stem, parent_name.as_str(), grand_parent_name.as_str()] {
        if let Some(y) = find_release_year(cand) {
            meta.year = y;
            break;
        }
    }

    let mut title = clean_media_title(stem);
    if title.chars().count() < 2 {
        if parse_season_dir(&parent_name).is_some()
            && !grand_parent_name.is_empty()
            && grand_parent_name != "/"
        {
            title = clean_media_title(&grand_parent_name);
        } else if !parent_name.is_empty() && parent_name != "/" {
            title = clean_media_title(&parent_name);
        }
    }
    if title.is_empty() {
        title = stem.to_owned();
    }
    meta.title = title;
    meta
}

fn split_parent_dirs(clean_path: &str) -> (String, String) {
    let Some((dir, _)) = clean_path.rsplit_once('/') else {
        return (String::new(), String::new());
    };
    if dir.is_empty() {
        return (String::new(), String::new());
    }
    let parts: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    let parent = parts.last().copied().unwrap_or("").to_owned();
    let grandparent = if parts.len() >= 2 {
        parts[parts.len() - 2].to_owned()
    } else {
        String::new()
    };
    (parent, grandparent)
}

fn parse_season_episode(stem: &str) -> Option<(i64, i64)> {
    let bytes = stem.as_bytes();
    for i in 0..bytes.len() {
        let ch = bytes[i];
        if !ch.eq_ignore_ascii_case(&b's') {
            continue;
        }
        if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut j = i + 1;
        let s_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() && (j - s_start) < 2 {
            j += 1;
        }
        if j == s_start {
            continue;
        }
        let s_num: i64 = stem[s_start..j].parse().ok()?;
        let mut k = j;
        if k < bytes.len() && matches!(bytes[k], b'.' | b'-' | b'_' | b' ') {
            k += 1;
        }
        if k < bytes.len() && bytes[k].eq_ignore_ascii_case(&b'e') {
            k += 1;
            let e_start = k;
            while k < bytes.len() && bytes[k].is_ascii_digit() && (k - e_start) < 4 {
                k += 1;
            }
            if k > e_start && (k == bytes.len() || !bytes[k].is_ascii_alphanumeric()) {
                let e_num: i64 = stem[e_start..k].parse().ok()?;
                return Some((s_num, e_num));
            }
        }
    }
    None
}

fn parse_episode_only(stem: &str) -> Option<i64> {
    let lower = stem.to_ascii_lowercase();
    for tok in tokenize_media_words(&lower) {
        let rest = tok
            .strip_prefix("ep")
            .or_else(|| tok.strip_prefix('e'));
        if let Some(digits) = rest
            && !digits.is_empty()
            && digits.len() <= 3
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(ep) = digits.parse::<i64>()
            && ep > 0
        {
            return Some(ep);
        }
    }
    // Chinese pattern: 第05集 / 第5话
    if let Some(pos) = stem.find('第') {
        let after = &stem[pos + '第'.len_utf8()..];
        let trimmed = after.trim_start();
        let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let rest = trimmed[digits.len()..].trim_start();
            if (rest.starts_with('集') || rest.starts_with('话') || rest.starts_with('話'))
                && let Ok(ep) = digits.parse::<i64>()
                && ep > 0
            {
                return Some(ep);
            }
        }
    }
    None
}

fn parse_season_dir(dir_name: &str) -> Option<i64> {
    let lower = dir_name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let tokens = tokenize_media_words(&lower);
    for (idx, tok) in tokens.iter().enumerate() {
        if *tok == "season"
            && let Some(next) = tokens.get(idx + 1)
            && let Ok(n) = next.parse::<i64>()
            && (1..=99).contains(&n)
        {
            return Some(n);
        }
        if let Some(rest) = tok.strip_prefix("season")
            && !rest.is_empty()
            && let Ok(n) = rest.parse::<i64>()
            && (1..=99).contains(&n)
        {
            return Some(n);
        }
        if let Some(rest) = tok.strip_prefix('s')
            && !rest.is_empty()
            && rest.len() <= 2
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = rest.parse::<i64>()
            && (1..=99).contains(&n)
        {
            return Some(n);
        }
    }
    if let Some(pos) = dir_name.find('第') {
        let after = &dir_name[pos + '第'.len_utf8()..];
        let trimmed = after.trim_start();
        let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let rest = trimmed[digits.len()..].trim_start();
            if rest.starts_with('季')
                && let Ok(n) = digits.parse::<i64>()
                && (1..=99).contains(&n)
            {
                return Some(n);
            }
        }
    }
    None
}

fn find_release_year(raw: &str) -> Option<i64> {
    let mut found = None;
    for tok in tokenize_media_words(raw) {
        if tok.len() == 4
            && tok.bytes().all(|b| b.is_ascii_digit())
            && let Ok(y) = tok.parse::<i64>()
            && (1900..=2099).contains(&y)
        {
            found = Some(y);
            break;
        }
    }
    found
}

fn clean_media_title(raw: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for tok in tokenize_media_words(raw) {
        let lower = tok.to_ascii_lowercase();
        let is_stop = is_season_ep_token(&lower)
            || (tok.len() == 4
                && tok.bytes().all(|b| b.is_ascii_digit())
                && tok
                    .parse::<i64>()
                    .is_ok_and(|y| (1900..=2099).contains(&y))
                && !kept.is_empty())
            || matches!(
                lower.as_str(),
                "2160p"
                    | "4k"
                    | "uhd"
                    | "1080p"
                    | "1080i"
                    | "720p"
                    | "480p"
                    | "remux"
                    | "bluray"
                    | "blu"
                    | "bdrip"
                    | "web"
                    | "webdl"
                    | "webrip"
                    | "hdtv"
                    | "dvdrip"
                    | "hevc"
                    | "x265"
                    | "h265"
                    | "x264"
                    | "h264"
                    | "avc"
                    | "av1"
                    | "hdr"
                    | "hdr10"
                    | "dv"
                    | "atmos"
                    | "aac"
                    | "dts"
                    | "ddp"
                    | "ddp5"
                    | "truehd"
            );
        if is_stop {
            break;
        }
        kept.push(tok);
    }
    kept.join(" ").trim_matches(|c| c == '-' || c == ' ').to_owned()
}

fn is_season_ep_token(lower_tok: &str) -> bool {
    parse_season_episode(lower_tok).is_some()
        || lower_tok
            .strip_prefix("ep")
            .or_else(|| lower_tok.strip_prefix('e'))
            .is_some_and(|d| !d.is_empty() && d.len() <= 3 && d.bytes().all(|b| b.is_ascii_digit()))
}

// =============================================================================
// Core HexPool Service
// =============================================================================

#[derive(Clone)]
pub struct HexPoolService {
    store: Store,
    pool115: Pool115,
    http: reqwest::Client,
    assist_limiter: AssistLimiter,
    dl_cache: DownloadUrlCache,
    config: Arc<RwLock<Option<HexPoolConfig>>>,
    purity_filter_override: Arc<RwLock<Option<HexPoolPurityFilter>>>,
    assist_driver_override: Arc<RwLock<Option<Arc<dyn StorageDriver>>>>,
    ws_connected: Arc<AtomicBool>,
}

impl HexPoolService {
    pub fn new(store: Store, pool115: Pool115) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default();
        Self {
            store,
            pool115,
            http,
            assist_limiter: AssistLimiter::default_limits(),
            dl_cache: DownloadUrlCache::new(DEFAULT_DOWNLOAD_URL_CACHE_TTL),
            config: Arc::new(RwLock::new(None)),
            purity_filter_override: Arc::new(RwLock::new(None)),
            assist_driver_override: Arc::new(RwLock::new(None)),
            ws_connected: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_config(self, cfg: HexPoolConfig) -> Self {
        let limiter = AssistLimiter::new_from_qps(
            cfg.assist_max_qps,
            cfg.assist_max_per_hour as usize,
            cfg.assist_max_per_day as usize,
            cfg.assist_max_concurrency,
        );
        Self {
            assist_limiter: limiter,
            config: Arc::new(RwLock::new(Some(cfg))),
            ..self
        }
    }

    /// Override the purity filter used by `scan_and_sync_driver` and `ingest_strm_changes`.
    pub fn with_purity_filter(self, filter: HexPoolPurityFilter) -> Self {
        if let Ok(mut g) = self.purity_filter_override.write() {
            *g = Some(filter);
        }
        self
    }

    /// Attach a custom `StorageDriver` fallback for assist download resolution (useful in tests
    /// or non-Pool115 driver setups).
    pub fn with_assist_driver(self, driver: Arc<dyn StorageDriver>) -> Self {
        if let Ok(mut g) = self.assist_driver_override.write() {
            *g = Some(driver);
        }
        self
    }

    pub fn purity_filter(&self) -> HexPoolPurityFilter {
        if let Ok(g) = self.purity_filter_override.read()
            && let Some(ref custom) = *g
        {
            return custom.clone();
        }
        if let Some(cfg) = self.config() {
            HexPoolPurityFilter::from_config(&cfg)
        } else {
            HexPoolPurityFilter::default()
        }
    }

    /// Live WebSocket reverse-tunnel connectivity flag toggled by `HexPoolTunnelClient`.
    pub fn ws_connected(&self) -> bool {
        self.ws_connected.load(Ordering::Relaxed)
    }

    pub fn set_ws_connected(&self, connected: bool) {
        self.ws_connected.store(connected, Ordering::SeqCst);
    }

    pub fn ws_connected_flag(&self) -> Arc<AtomicBool> {
        self.ws_connected.clone()
    }

    pub async fn update_config(&self, cfg: HexPoolConfig) {
        self.assist_limiter
            .reconfigure(
                cfg.assist_max_qps,
                cfg.assist_max_per_hour as usize,
                cfg.assist_max_per_day as usize,
                cfg.assist_max_concurrency,
            )
            .await;
        if let Ok(mut g) = self.config.write() {
            *g = Some(cfg);
        }
    }

    pub fn config(&self) -> Option<HexPoolConfig> {
        self.config.read().ok().and_then(|g| g.clone())
    }

    pub fn assist_limiter(&self) -> &AssistLimiter {
        &self.assist_limiter
    }

    pub async fn assist_quota_snapshot(&self) -> AssistQuotaSnapshot {
        self.assist_limiter.snapshot().await
    }

    pub fn gateway_client(&self) -> Result<HexPoolGatewayClient> {
        let cfg = self
            .config()
            .ok_or_else(|| HexError::Config("hexpool config not set".into()))?;
        Ok(HexPoolGatewayClient::from_config(&cfg))
    }

    pub async fn publish_files(&self, files: &[HexPoolPublishedFileRow]) -> Result<usize> {
        self.store.upsert_hexpool_published_batch(files).await
    }

    pub async fn list_published(&self, limit: i64) -> Result<Vec<HexPoolPublishedFileRow>> {
        self.store.list_hexpool_published(limit).await
    }

    pub async fn browse_published(
        &self,
        keyword: &str,
        limit: i64,
    ) -> Result<Vec<HexPoolPublishedFileRow>> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return sqlx::query_as(
                "SELECT * FROM hexpool_published_files WHERE enabled = 1 AND user_disabled = 0 ORDER BY id DESC LIMIT ?",
            )
            .bind(limit.clamp(1, 500))
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()));
        }
        let pattern = format!("%{kw}%");
        sqlx::query_as(
            "SELECT * FROM hexpool_published_files WHERE enabled = 1 AND user_disabled = 0 AND (file_name LIKE ? OR tmdb_title LIKE ? OR sha1 LIKE ?) ORDER BY id DESC LIMIT ?",
        )
        .bind(&pattern)
        .bind(&pattern)
        .bind(&pattern)
        .bind(limit.clamp(1, 500))
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn set_published_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.store.toggle_hexpool_published(id, enabled).await
    }

    pub async fn delete_published(&self, id: i64) -> Result<u64> {
        self.store.delete_hexpool_published(id).await
    }

    pub async fn list_transfer_logs(&self, limit: i64) -> Result<Vec<HexPoolTransferLogRow>> {
        sqlx::query_as("SELECT * FROM hexpool_transfer_logs ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_transfer_log(
        &self,
        direction: &str,
        sha1: &str,
        file_name: &str,
        peer_node_id: &str,
        status: &str,
        latency_ms: i64,
        error_message: &str,
    ) -> Result<()> {
        let row = DbHexPoolTransferLogRow {
            id: 0,
            direction: direction.to_owned(),
            sha1: sha1.to_owned(),
            file_name: file_name.to_owned(),
            peer_node_id: peer_node_id.to_owned(),
            status: status.to_owned(),
            fallback_used: String::new(),
            latency_ms,
            error_message: error_message.to_owned(),
            created_at: Utc::now().to_rfc3339(),
        };
        let _ = self.store.insert_hexpool_transfer_log(&row).await?;
        Ok(())
    }

    pub async fn stats(&self) -> Result<HexPoolStats> {
        let (published_total,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM hexpool_published_files")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let (published_enabled,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM hexpool_published_files WHERE enabled = 1 AND user_disabled = 0",
        )
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let (assist_logs,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM hexpool_transfer_logs WHERE direction = 'assist'",
        )
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let (receive_logs,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM hexpool_transfer_logs WHERE direction = 'receive'",
        )
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(HexPoolStats {
            published_total,
            published_enabled,
            assist_logs,
            receive_logs,
        })
    }

    /// Answer a 115 status=7 `sign_check` ("start-end" inclusive) challenge using a single
    /// bounded HTTP Range GET (<= 256 KiB). NEVER includes `pick_code` in `ChallengeResponse`.
    pub async fn answer_challenge(&self, req: &ChallengeRequest) -> Result<ChallengeResponse> {
        let started = Instant::now();

        if let Some(cfg) = self.config()
            && (!cfg.enabled || !cfg.assist_enabled)
        {
            return Err(HexError::Auth("hexpool assist is disabled on this node".into()));
        }

        if req.deadline_unix > 0 && Utc::now().timestamp() >= req.deadline_unix {
            return Err(HexError::InvalidInput("challenge deadline exceeded".into()));
        }

        let norm_sha1 = validate_sha1(&req.sha1)?;
        // First pass syntax & 256 KiB cap check before hitting SQLite
        let _ = validate_sign_check(&req.sign_check, 0)?;

        let published = self
            .store
            .find_hexpool_published_by_sha1(&norm_sha1)
            .await?
            .ok_or_else(|| HexError::NotFound(format!("sha1 not in allowlist: {norm_sha1}")))?;

        // Second pass enforcing `end < published.file_size`
        let (start, end) = validate_sign_check(&req.sign_check, published.file_size)?;
        let span = end.saturating_sub(start).saturating_add(1);

        let pick_code = published.pick_code.trim().to_owned();
        if pick_code.is_empty() {
            return Err(HexError::NotFound(
                "published item missing trusted pick_code".into(),
            ));
        }

        let _assist_permit = self.assist_limiter.acquire().await?;

        let driver_name = published.driver_name.trim();
        let dl_info = match self
            .resolve_download_for_assist(driver_name, &published.file_path, &pick_code)
            .await
        {
            Ok(info) => info,
            Err(err) => {
                if is_missing_source_error(&err) {
                    self.auto_disable_missing_source(driver_name, &pick_code)
                        .await;
                    let _ = self
                        .record_transfer_log(
                            "assist",
                            &published.sha1,
                            &published.file_name,
                            &req.requester,
                            "failed",
                            started.elapsed().as_millis() as i64,
                            &err.to_string(),
                        )
                        .await;
                    return Err(HexError::NotFound(format!(
                        "assist source missing and auto-disabled: {err}"
                    )));
                }
                return Err(err);
            }
        };

        let range_res = self
            .fetch_range_bytes(&dl_info, start, end, span)
            .await;

        let body = match range_res {
            Ok(b) => b,
            Err(first_err) => {
                // Evict possibly stale cached URL and retry once with fresh URL.
                self.dl_cache.delete(driver_name, &pick_code, ASSIST_UA);
                let fresh_dl = match self
                    .resolve_download_for_assist(driver_name, &published.file_path, &pick_code)
                    .await
                {
                    Ok(info) => info,
                    Err(refresh_err) => {
                        if is_missing_source_error(&refresh_err) || is_missing_source_error(&first_err) {
                            self.auto_disable_missing_source(driver_name, &pick_code)
                                .await;
                            return Err(HexError::NotFound(format!(
                                "assist source missing and auto-disabled: {refresh_err}"
                            )));
                        }
                        return Err(first_err);
                    }
                };
                match self.fetch_range_bytes(&fresh_dl, start, end, span).await {
                    Ok(b) => b,
                    Err(retry_err) => {
                        if is_missing_source_error(&retry_err) {
                            self.auto_disable_missing_source(driver_name, &pick_code)
                                .await;
                            let _ = self
                                .record_transfer_log(
                                    "assist",
                                    &published.sha1,
                                    &published.file_name,
                                    &req.requester,
                                    "failed",
                                    started.elapsed().as_millis() as i64,
                                    &retry_err.to_string(),
                                )
                                .await;
                            return Err(HexError::NotFound(format!(
                                "assist source returned 404 and auto-disabled: {retry_err}"
                            )));
                        }
                        return Err(retry_err);
                    }
                }
            }
        };

        let sign_val = sha1_upper_hex(&body);
        let holder_alias = self
            .config()
            .map(|c| c.node_name)
            .unwrap_or_default();

        let _ = self
            .record_transfer_log(
                "assist",
                &published.sha1,
                &published.file_name,
                &req.requester,
                "success",
                started.elapsed().as_millis() as i64,
                "",
            )
            .await;

        Ok(ChallengeResponse {
            request_id: req.request_id.clone(),
            ok: true,
            sha1: published.sha1,
            sign_check: req.sign_check.clone(),
            sign_val,
            holder_node_alias: holder_alias,
            bytes_read: body.len(),
            error_code: String::new(),
            error_msg: String::new(),
        })
    }

    /// Protocol-level handler converting errors into structured `ChallengeResponse` error codes
    /// (used by both HTTP webhook handler and WebSocket reverse tunnel).
    pub async fn handle_challenge_protocol(&self, req: &ChallengeRequest) -> ChallengeResponse {
        match self.answer_challenge(req).await {
            Ok(resp) => resp,
            Err(err) => {
                let msg = err.to_string();
                let code = if msg.contains("assist is disabled") {
                    ERR_CODE_ASSIST_DISABLED
                } else if msg.contains("deadline exceeded") {
                    ERR_CODE_DEADLINE_EXCEEDED
                } else if matches!(err, HexError::RateLimited(_)) {
                    ERR_CODE_RATE_LIMITED
                } else if matches!(err, HexError::NotFound(_)) && msg.contains("allowlist") {
                    ERR_CODE_NOT_SHARED
                } else if matches!(err, HexError::NotFound(_)) {
                    ERR_CODE_HOLDER_FILE_MISSING
                } else if matches!(err, HexError::InvalidInput(_)) {
                    ERR_CODE_INVALID_RANGE
                } else {
                    ERR_CODE_INTERNAL
                };
                ChallengeResponse {
                    request_id: req.request_id.clone(),
                    ok: false,
                    sha1: req.sha1.trim().to_ascii_uppercase(),
                    sign_check: req.sign_check.clone(),
                    sign_val: String::new(),
                    holder_node_alias: String::new(),
                    bytes_read: 0,
                    error_code: code.to_owned(),
                    error_msg: msg,
                }
            }
        }
    }

    async fn auto_disable_missing_source(&self, driver_name: &str, pick_code: &str) {
        self.dl_cache.delete(driver_name, pick_code, ASSIST_UA);
        match self
            .store
            .mark_hexpool_published_disabled_by_pick_code(driver_name, pick_code)
            .await
        {
            Ok(affected) => {
                warn!(
                    driver = %driver_name,
                    pick_code = %pick_code,
                    disabled_rows = affected,
                    "hexpool assist source missing/404; auto-disabled published entries"
                );
            }
            Err(e) => {
                warn!(
                    driver = %driver_name,
                    pick_code = %pick_code,
                    error = %e,
                    "failed to auto-disable missing hexpool published entry"
                );
            }
        }
    }

    async fn resolve_download_for_assist(
        &self,
        driver_name: &str,
        file_path: &str,
        pick_code: &str,
    ) -> Result<DownloadInfo> {
        if let Some(cached) = self.dl_cache.get(driver_name, pick_code, ASSIST_UA) {
            return Ok(cached);
        }

        if let Some(override_drv) = self
            .assist_driver_override
            .read()
            .ok()
            .and_then(|g| g.clone())
        {
            let info = override_drv.resolve_download(pick_code, ASSIST_UA).await?;
            self.dl_cache
                .set(driver_name, pick_code, ASSIST_UA, info.clone());
            return Ok(info);
        }

        // Route directly to target 115 account by `published.driver_name` when available.
        let target_driver = if !driver_name.is_empty() && driver_name != "115" {
            self.pool115.driver_by_name(driver_name)
        } else {
            self.pool115.primary_driver()
        };

        let info = if let Some(drv) = target_driver {
            drv.resolve_download(pick_code, ASSIST_UA).await?
        } else {
            let stream = self
                .pool115
                .resolve_stream_with_options(
                    &StreamRequest {
                        path: file_path.to_owned(),
                        pick_code: Some(pick_code.to_owned()),
                        user_agent: ASSIST_UA.to_owned(),
                        client_ip: String::new(),
                        force_refresh: false,
                    },
                    RequestPriority::Background,
                    false,
                )
                .await?;
            DownloadInfo {
                url: stream.url,
                headers: stream.headers,
                file_name: String::new(),
                file_size: 0,
                pick_code: pick_code.to_owned(),
            }
        };

        self.dl_cache
            .set(driver_name, pick_code, ASSIST_UA, info.clone());
        Ok(info)
    }

    /// Scan target cloud directories on `driver`, filter through [`HexPoolPurityFilter`], upsert
    /// pure items into SQLite in chunked batches via `Store::upsert_hexpool_published_files_batch`,
    /// optionally prune stale rows, and push batch upsert/revoke updates to the configured HexPool
    /// gateway if enabled.
    pub async fn scan_and_sync_driver(
        &self,
        driver_name: &str,
        driver: Arc<dyn StorageDriver>,
        root_paths: &[String],
        delete_stale: bool,
    ) -> Result<HexPoolScanReport> {
        const UPSERT_BATCH_SIZE: usize = 500;
        let eff_driver = if driver_name.trim().is_empty() {
            driver.account_name().trim().to_owned()
        } else {
            driver_name.trim().to_owned()
        };
        let filter = self.purity_filter();
        let mut report = HexPoolScanReport {
            driver_name: eff_driver.clone(),
            ..Default::default()
        };

        let mut keep_sha1_set: HashSet<String> = HashSet::new();
        let mut gateway_upsert_map: HashMap<String, ResourceMetadata> = HashMap::new();
        let mut pending_batch: Vec<HexPoolPublishedFileRow> = Vec::with_capacity(UPSERT_BATCH_SIZE);

        for raw_root in root_paths {
            let norm_root = normalize_hexpool_path(raw_root);
            if norm_root.is_empty() || filter.is_excluded_dir(&norm_root) {
                continue;
            }
            let root_entry = match driver.get_dir_by_path(&norm_root).await {
                Ok(e) => e,
                Err(e) => {
                    report.errors.push(format!("{norm_root}: {e}"));
                    continue;
                }
            };

            let files: Vec<VfsFile> = if !root_entry.is_dir {
                vec![root_entry]
            } else {
                self.collect_driver_files_for_scan(&driver, &root_entry.id, &norm_root, &filter)
                    .await
                    .unwrap_or_else(|e| {
                        report.errors.push(format!("{norm_root}: {e}"));
                        Vec::new()
                    })
            };

            for file in files {
                if file.is_dir {
                    continue;
                }
                report.scanned += 1;
                let file_path = if !file.path.trim().is_empty() {
                    normalize_hexpool_path(&file.path)
                } else {
                    format!("{}/{}", norm_root.trim_end_matches('/'), file.name.trim())
                };
                let file_name = if !file.name.trim().is_empty() {
                    file.name.trim().to_owned()
                } else {
                    file_path.rsplit('/').next().unwrap_or("").to_owned()
                };

                if let Err(reason) = filter.is_pure_media_file(&file_name, &file_path, file.size) {
                    report.skipped += 1;
                    *report.skipped_reasons.entry(reason.to_owned()).or_default() += 1;
                    continue;
                }
                let sha1 = match validate_sha1(&file.sha1) {
                    Ok(s) => s,
                    Err(_) => {
                        report.skipped += 1;
                        *report
                            .skipped_reasons
                            .entry("invalid_sha1".to_owned())
                            .or_default() += 1;
                        continue;
                    }
                };
                if file.pick_code.trim().is_empty() {
                    report.skipped += 1;
                    *report
                        .skipped_reasons
                        .entry("missing_pick_code".to_owned())
                        .or_default() += 1;
                    continue;
                }

                let meta = filter.extract_metadata(&file_name, &file_path);
                let row = HexPoolPublishedFileRow {
                    id: 0,
                    driver_name: eff_driver.clone(),
                    sha1,
                    file_size: file.size,
                    file_name,
                    file_path,
                    pick_code: file.pick_code.trim().to_owned(),
                    media_type: meta.media_type,
                    tmdb_id: 0,
                    tmdb_title: meta.title,
                    tmdb_year: meta.year,
                    season: meta.season,
                    episode: meta.episode,
                    quality: meta.quality,
                    source: meta.source,
                    video_codec: meta.video_codec,
                    publish_origin: "scan".into(),
                    enabled: true,
                    user_disabled: false,
                    updated_at: String::new(),
                };
                report.pure_matched += 1;
                pending_batch.push(row);
                if pending_batch.len() >= UPSERT_BATCH_SIZE {
                    self.flush_hexpool_upsert_batch(
                        &mut pending_batch,
                        Some(&mut keep_sha1_set),
                        &mut gateway_upsert_map,
                        &mut report,
                    )
                    .await;
                }
            }
        }
        if !pending_batch.is_empty() {
            self.flush_hexpool_upsert_batch(
                &mut pending_batch,
                Some(&mut keep_sha1_set),
                &mut gateway_upsert_map,
                &mut report,
            )
            .await;
        }

        // Optionally prune stale published rows for this driver not observed in the scan
        // (P1-39: load ALL key projections without 1000-row truncation or full-table sort!)
        let mut revoke_sha1s: Vec<String> = Vec::new();
        if delete_stale && report.errors.is_empty() {
            let existing = self
                .store
                .list_hexpool_published_keys(&eff_driver, false)
                .await?;
            let mut stale_ids: Vec<i64> = Vec::new();
            let mut deletable_stale_ids: Vec<i64> = Vec::new();
            let mut stale_shas: Vec<String> = Vec::new();
            for r in &existing {
                let sha = r.sha1.trim().to_ascii_uppercase();
                if !keep_sha1_set.contains(&sha) {
                    stale_ids.push(r.id);
                    if !r.user_disabled {
                        deletable_stale_ids.push(r.id);
                    }
                    stale_shas.push(sha);
                }
            }
            let still_held = if stale_shas.is_empty() {
                HashSet::new()
            } else {
                self.store
                    .find_other_enabled_hexpool_sha1s(&stale_shas, &stale_ids)
                    .await
                    .unwrap_or_default()
            };
            let pruned = if deletable_stale_ids.is_empty() {
                0
            } else {
                self.store
                    .delete_hexpool_published_files_by_ids(&deletable_stale_ids, true)
                    .await?
            };
            report.stale_pruned = pruned as usize;
            let mut seen_revoke = HashSet::new();
            for sha in stale_shas {
                if !still_held.contains(&sha) && seen_revoke.insert(sha.clone()) {
                    revoke_sha1s.push(sha);
                }
            }
        }

        let upsert_items: Vec<ResourceMetadata> = gateway_upsert_map.into_values().collect();
        self.push_scan_deltas_to_gateway(&upsert_items, &revoke_sha1s, &mut report)
            .await;

        Ok(report)
    }

    async fn flush_hexpool_upsert_batch(
        &self,
        batch: &mut Vec<HexPoolPublishedFileRow>,
        mut keep_sha1_set: Option<&mut HashSet<String>>,
        gateway_upsert_map: &mut HashMap<String, ResourceMetadata>,
        report: &mut HexPoolScanReport,
    ) {
        if batch.is_empty() {
            return;
        }
        match self.store.upsert_hexpool_published_files_batch(batch).await {
            Ok(saved_rows) => {
                for saved in saved_rows {
                    if let Some(ref mut keep) = keep_sha1_set {
                        keep.insert(saved.sha1.clone());
                    }
                    if saved.enabled && !saved.user_disabled {
                        report.upserted += 1;
                        gateway_upsert_map
                            .entry(saved.sha1.clone())
                            .or_insert_with(|| ResourceMetadata::from(&saved));
                    } else {
                        report.skipped += 1;
                        *report
                            .skipped_reasons
                            .entry("user_disabled".to_owned())
                            .or_default() += 1;
                    }
                }
            }
            Err(_) => {
                // Fall back to per-row upsert on batch error so valid rows still succeed and
                // individual errors are attributed to the exact offending SHA1.
                for row in batch.iter() {
                    match self.store.upsert_hexpool_published_file(row).await {
                        Ok(saved) => {
                            if let Some(ref mut keep) = keep_sha1_set {
                                keep.insert(saved.sha1.clone());
                            }
                            if saved.enabled && !saved.user_disabled {
                                report.upserted += 1;
                                gateway_upsert_map
                                    .entry(saved.sha1.clone())
                                    .or_insert_with(|| ResourceMetadata::from(&saved));
                            } else {
                                report.skipped += 1;
                                *report
                                    .skipped_reasons
                                    .entry("user_disabled".to_owned())
                                    .or_default() += 1;
                            }
                        }
                        Err(e) => {
                            report.skipped += 1;
                            report.errors.push(format!("{}: {e}", row.sha1));
                        }
                    }
                }
            }
        }
        batch.clear();
    }

    async fn collect_driver_files_for_scan(
        &self,
        driver: &Arc<dyn StorageDriver>,
        root_dir_id: &str,
        root_path: &str,
        filter: &HexPoolPurityFilter,
    ) -> Result<Vec<VfsFile>> {
        match driver.list_flat_tree(root_dir_id, root_path, Some(4)).await {
            Ok(flat) if !flat.is_empty() => return Ok(flat),
            Ok(_) | Err(HexError::Unsupported(_)) => {}
            Err(e) => return Err(e),
        }

        // Bounded BFS fallback via `list_dir`
        let mut out = Vec::new();
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(root_dir_id.to_owned());
        let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();
        queue.push_back((root_dir_id.to_owned(), root_path.to_owned(), 0));

        while let Some((cur_id, cur_path, depth)) = queue.pop_front() {
            let children = driver.list_dir(&cur_id).await?;
            for mut child in children {
                let child_path = if !child.path.trim().is_empty() {
                    normalize_hexpool_path(&child.path)
                } else {
                    format!("{}/{}", cur_path.trim_end_matches('/'), child.name.trim())
                };
                child.path = child_path.clone();
                if child.is_dir {
                    if depth < HEXPOOL_SCAN_MAX_DEPTH
                        && !filter.is_excluded_dir(&child_path)
                        && !child.id.trim().is_empty()
                        && visited.insert(child.id.clone())
                    {
                        queue.push_back((child.id.clone(), child_path, depth + 1));
                    }
                } else {
                    out.push(child);
                }
            }
        }
        Ok(out)
    }

    /// Incrementally ingest added/updated STRM candidates and remove deleted paths triggered
    /// after STRM generation or 115 life-event runs.
    pub async fn ingest_strm_changes(
        &self,
        added_entries: &[HexPoolStmCandidate],
        removed_paths: &[String],
    ) -> Result<HexPoolScanReport> {
        let filter = self.purity_filter();
        let default_driver = self
            .config()
            .map(|c| c.publish_driver)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "115".to_owned());
        let mut report = HexPoolScanReport {
            driver_name: default_driver.clone(),
            ..Default::default()
        };

        const UPSERT_BATCH_SIZE: usize = 500;
        let mut gateway_upsert_map: HashMap<String, ResourceMetadata> = HashMap::new();
        let mut pending_batch: Vec<HexPoolPublishedFileRow> = Vec::with_capacity(UPSERT_BATCH_SIZE);
        for cand in added_entries {
            report.scanned += 1;
            let file_path = normalize_hexpool_path(&cand.file_path);
            let file_name = if !cand.file_name.trim().is_empty() {
                cand.file_name.trim().to_owned()
            } else {
                file_path.rsplit('/').next().unwrap_or("").to_owned()
            };
            if let Err(reason) =
                filter.is_pure_media_file_with_tmdb(&file_name, &file_path, cand.file_size, cand.tmdb_id)
            {
                report.skipped += 1;
                *report.skipped_reasons.entry(reason.to_owned()).or_default() += 1;
                continue;
            }
            let sha1 = match validate_sha1(&cand.sha1) {
                Ok(s) => s,
                Err(_) => {
                    report.skipped += 1;
                    *report
                        .skipped_reasons
                        .entry("invalid_sha1".to_owned())
                        .or_default() += 1;
                    continue;
                }
            };
            if cand.pick_code.trim().is_empty() {
                report.skipped += 1;
                *report
                    .skipped_reasons
                    .entry("missing_pick_code".to_owned())
                    .or_default() += 1;
                continue;
            }

            let extracted = filter.extract_metadata(&file_name, &file_path);
            let driver_name = if !cand.driver_name.trim().is_empty() {
                cand.driver_name.trim().to_owned()
            } else {
                default_driver.clone()
            };
            let publish_origin = if !cand.publish_origin.trim().is_empty() {
                cand.publish_origin.trim().to_owned()
            } else {
                "strm".to_owned()
            };
            let row = HexPoolPublishedFileRow {
                id: 0,
                driver_name,
                sha1: sha1.clone(),
                file_size: cand.file_size,
                file_name,
                file_path,
                pick_code: cand.pick_code.trim().to_owned(),
                media_type: if !cand.media_type.trim().is_empty() {
                    cand.media_type.trim().to_owned()
                } else {
                    extracted.media_type
                },
                tmdb_id: cand.tmdb_id,
                tmdb_title: if !cand.tmdb_title.trim().is_empty() {
                    cand.tmdb_title.trim().to_owned()
                } else {
                    extracted.title
                },
                tmdb_year: if cand.tmdb_year > 0 {
                    cand.tmdb_year
                } else {
                    extracted.year
                },
                season: if cand.season > 0 {
                    cand.season
                } else {
                    extracted.season
                },
                episode: if cand.episode > 0 {
                    cand.episode
                } else {
                    extracted.episode
                },
                quality: extracted.quality,
                source: extracted.source,
                video_codec: extracted.video_codec,
                publish_origin,
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            };
            report.pure_matched += 1;
            pending_batch.push(row);
            if pending_batch.len() >= UPSERT_BATCH_SIZE {
                self.flush_hexpool_upsert_batch(
                    &mut pending_batch,
                    None,
                    &mut gateway_upsert_map,
                    &mut report,
                )
                .await;
            }
        }
        if !pending_batch.is_empty() {
            self.flush_hexpool_upsert_batch(
                &mut pending_batch,
                None,
                &mut gateway_upsert_map,
                &mut report,
            )
            .await;
        }

        let mut revoke_sha1s: Vec<String> = Vec::new();
        if !removed_paths.is_empty() {
            let norm_removed: Vec<String> = removed_paths
                .iter()
                .map(|p| normalize_hexpool_path(p))
                .filter(|p| !p.is_empty())
                .collect();
            let matched = self
                .store
                .list_hexpool_enabled_by_paths_or_sha1s(None, &norm_removed, &[])
                .await?;
            let matched_ids: Vec<i64> = matched.iter().map(|r| r.id).collect();
            let matched_shas: Vec<String> = matched
                .iter()
                .map(|r| r.sha1.trim().to_ascii_uppercase())
                .collect();
            let still_held = if matched_shas.is_empty() {
                HashSet::new()
            } else {
                self.store
                    .find_other_enabled_hexpool_sha1s(&matched_shas, &matched_ids)
                    .await
                    .unwrap_or_default()
            };
            let deleted = self
                .store
                .delete_hexpool_published_files_by_ids(&matched_ids, false)
                .await?;
            report.stale_pruned += deleted as usize;
            let mut seen_revoke = HashSet::new();
            for sha in matched_shas {
                if !still_held.contains(&sha)
                    && !gateway_upsert_map.contains_key(&sha)
                    && seen_revoke.insert(sha.clone())
                {
                    revoke_sha1s.push(sha);
                }
            }
        }

        let upsert_items: Vec<ResourceMetadata> = gateway_upsert_map.into_values().collect();
        self.push_scan_deltas_to_gateway(&upsert_items, &revoke_sha1s, &mut report)
            .await;

        Ok(report)
    }

    async fn push_scan_deltas_to_gateway(
        &self,
        upsert_items: &[ResourceMetadata],
        revoke_sha1s: &[String],
        report: &mut HexPoolScanReport,
    ) {
        let Some(cfg) = self.config() else {
            return;
        };
        if !cfg.enabled || cfg.pool_url.trim().is_empty() || cfg.node_token.trim().is_empty() {
            return;
        }
        let gw = HexPoolGatewayClient::from_config(&cfg);
        if !upsert_items.is_empty() {
            match gw.publish_batch(upsert_items).await {
                Ok(resp) => {
                    report.gateway_upserted += resp.upserted;
                }
                Err(e) => {
                    warn!(error = %e, "hexpool gateway batch publish failed");
                    report.errors.push(format!("gateway publish: {e}"));
                }
            }
        }
        if !revoke_sha1s.is_empty() {
            match gw.unpublish_batch(revoke_sha1s).await {
                Ok(resp) => {
                    report.gateway_revoked += resp.deleted;
                }
                Err(e) => {
                    warn!(error = %e, "hexpool gateway batch revoke failed");
                    report.errors.push(format!("gateway revoke: {e}"));
                }
            }
        }
    }

    async fn fetch_range_bytes(
        &self,
        dl: &DownloadInfo,
        start: u64,
        end: u64,
        span: u64,
    ) -> Result<Vec<u8>> {
        let mut builder = self
            .http
            .get(&dl.url)
            .header(RANGE, format!("bytes={start}-{end}"))
            .header("User-Agent", ASSIST_UA);
        for (k, v) in &dl.headers {
            if !k.eq_ignore_ascii_case("range") {
                builder = builder.header(k, v);
            }
        }
        let mut resp = builder
            .send()
            .await
            .map_err(|e| HexError::Network(format!("hexpool range fetch failed: {e}")))?;
        if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!(
                    "expected HTTP 206 Partial Content for range fetch, got {}",
                    resp.status()
                ),
            });
        }
        let max_bytes = span as usize;
        if let Some(cl) = resp.content_length()
            && cl > span
        {
            return Err(HexError::Upstream {
                code: 206,
                message: format!("range response Content-Length {cl} exceeds requested span {span}"),
            });
        }
        let mut body = Vec::with_capacity(max_bytes);
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| HexError::Network(format!("hexpool range read failed: {e}")))?
        {
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return Err(HexError::Upstream {
                    code: 206,
                    message: format!("range response exceeded requested span ({max_bytes} bytes)"),
                });
            }
            body.extend_from_slice(&chunk);
        }
        if body.len() != max_bytes {
            return Err(HexError::Upstream {
                code: 206,
                message: format!(
                    "range response short read: expected {max_bytes} bytes, got {}",
                    body.len()
                ),
            });
        }
        Ok(body)
    }

    /// Receive a batch of remote HexPool resources into a local 115 account via rapid upload,
    /// handling 115 `status == 7` secondary Range SHA-1 challenges via `HexPoolGatewayClient`
    /// and recording every item in Stage 1B `hexpool_transfer_logs`.
    pub async fn receive_batch_instant_transfer(
        &self,
        gateway: &HexPoolGatewayClient,
        items: &[ReceiveItemInput],
        receive_driver_name: Option<&str>,
        receive_dir_path: Option<&str>,
    ) -> Result<ReceiveBatchResult> {
        let cfg = self.config().unwrap_or_default();
        let target_driver_name = receive_driver_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| cfg.receive_driver.trim());
        let target_dir_path = receive_dir_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if cfg.receive_dir.trim().is_empty() {
                    cfg.effective_receive_dir()
                } else {
                    cfg.receive_dir.trim()
                }
            });

        let driver = if !target_driver_name.is_empty() && target_driver_name != "115" {
            self.pool115.driver_by_name(target_driver_name)
        } else {
            self.pool115.primary_driver()
        }
        .ok_or_else(|| {
            HexError::NotFound(format!(
                "115 receive driver not available: {target_driver_name}"
            ))
        })?;

        let dir_id = driver.ensure_dir_path(target_dir_path).await?;
        let existing_children = driver.list_dir(&dir_id).await.unwrap_or_default();
        let mut existing_by_sha1: HashMap<String, String> = HashMap::new();
        for f in existing_children {
            if !f.is_dir && !f.sha1.trim().is_empty() {
                existing_by_sha1.insert(f.sha1.trim().to_ascii_uppercase(), f.pick_code);
            }
        }

        let mut result = ReceiveBatchResult {
            total: items.len(),
            ..Default::default()
        };
        let mut challenges_sent = 0usize;

        for item in items {
            let started = Instant::now();
            let norm_sha1 = match validate_sha1(&item.sha1) {
                Ok(s) => s,
                Err(e) => {
                    result.failed += 1;
                    result.outcomes.push(ReceiveItemOutcome {
                        sha1: item.sha1.clone(),
                        file_name: item.file_name.clone(),
                        status: "failed".into(),
                        error_message: e.to_string(),
                        latency_ms: started.elapsed().as_millis() as i64,
                        ..Default::default()
                    });
                    continue;
                }
            };

            if let Some(pc) = existing_by_sha1.get(&norm_sha1) {
                result.existed += 1;
                result.succeeded += 1;
                let latency_ms = started.elapsed().as_millis() as i64;
                let _ = self
                    .record_transfer_log(
                        "receive",
                        &norm_sha1,
                        &item.file_name,
                        "local_cache",
                        "existed",
                        latency_ms,
                        "",
                    )
                    .await;
                result.outcomes.push(ReceiveItemOutcome {
                    sha1: norm_sha1,
                    file_name: item.file_name.clone(),
                    status: "existed".into(),
                    existed: true,
                    pick_code: pc.clone(),
                    error_message: String::new(),
                    latency_ms,
                });
                continue;
            }

            let init_res = driver
                .rapid_upload_single(
                    item.file_size.max(0) as u64,
                    &item.file_name,
                    &dir_id,
                    &norm_sha1,
                    "",
                    "",
                )
                .await;

            let final_res = match init_res {
                Ok(init) if init.status == 2 => Ok((init.pick_code, String::new())),
                Ok(init) if init.status == 7 => {
                    // Request secondary Range SHA-1 verification from a federation holder node
                    // with gentle batch pacing and exponential backoff on RATE_LIMITED (P1-40).
                    let pace = if items.len() > 1 && challenges_sent > 0 {
                        Duration::from_millis(BATCH_CHALLENGE_PACING_MS)
                    } else {
                        Duration::ZERO
                    };
                    challenges_sent += 1;
                    match self
                        .request_challenge_with_backoff(
                            gateway,
                            &norm_sha1,
                            &init.sign_check,
                            &cfg.node_id,
                            pace,
                        )
                        .await
                    {
                        Ok(chal_resp) if chal_resp.ok && !chal_resp.sign_val.trim().is_empty() => {
                            let peer = chal_resp.holder_node_alias.clone();
                            match driver
                                .rapid_upload_single(
                                    item.file_size.max(0) as u64,
                                    &item.file_name,
                                    &dir_id,
                                    &norm_sha1,
                                    &init.sign_key,
                                    chal_resp.sign_val.trim(),
                                )
                                .await
                            {
                                Ok(r2) if r2.status == 2 => Ok((r2.pick_code, peer)),
                                Ok(r2) => Err(HexError::Upstream {
                                    code: r2.status as i64,
                                    message: format!(
                                        "115 rapid upload after challenge returned status={}",
                                        r2.status
                                    ),
                                }),
                                Err(e) => Err(e),
                            }
                        }
                        Ok(chal_resp) => Err(HexError::Upstream {
                            code: 7,
                            message: format!(
                                "challenge rejected ({}): {}",
                                chal_resp.error_code, chal_resp.error_msg
                            ),
                        }),
                        Err(e) => Err(e),
                    }
                }
                Ok(init) => Err(HexError::Upstream {
                    code: init.status as i64,
                    message: format!("115 rapid upload miss (status={})", init.status),
                }),
                Err(e) => Err(e),
            };

            let latency_ms = started.elapsed().as_millis() as i64;
            match final_res {
                Ok((pick_code, peer)) => {
                    result.succeeded += 1;
                    existing_by_sha1.insert(norm_sha1.clone(), pick_code.clone());
                    let _ = self
                        .record_transfer_log(
                            "receive",
                            &norm_sha1,
                            &item.file_name,
                            &peer,
                            "success",
                            latency_ms,
                            "",
                        )
                        .await;
                    result.outcomes.push(ReceiveItemOutcome {
                        sha1: norm_sha1,
                        file_name: item.file_name.clone(),
                        status: "success".into(),
                        existed: false,
                        pick_code,
                        error_message: String::new(),
                        latency_ms,
                    });
                }
                Err(err) => {
                    result.failed += 1;
                    let msg = err.to_string();
                    let _ = self
                        .record_transfer_log(
                            "receive",
                            &norm_sha1,
                            &item.file_name,
                            "",
                            "failed",
                            latency_ms,
                            &msg,
                        )
                        .await;
                    result.outcomes.push(ReceiveItemOutcome {
                        sha1: norm_sha1,
                        file_name: item.file_name.clone(),
                        status: "failed".into(),
                        existed: false,
                        pick_code: String::new(),
                        error_message: msg,
                        latency_ms,
                    });
                }
            }
        }

        Ok(result)
    }

    async fn request_challenge_with_backoff(
        &self,
        gateway: &HexPoolGatewayClient,
        sha1: &str,
        sign_check: &str,
        requester: &str,
        pace_before_first: Duration,
    ) -> Result<ChallengeResponse> {
        if !pace_before_first.is_zero() {
            tokio::time::sleep(pace_before_first).await;
        }
        let max_attempts = RATE_LIMIT_BACKOFF_MS.len() + 1;
        for attempt in 0..max_attempts {
            if attempt > 0 {
                let wait_ms = RATE_LIMIT_BACKOFF_MS[attempt - 1];
                warn!(
                    sha1 = %sha1,
                    attempt,
                    max_retries = RATE_LIMIT_BACKOFF_MS.len(),
                    backoff_ms = wait_ms,
                    "hexpool challenge rate limited; backing off before retry"
                );
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            let chal_req = ChallengeRequest {
                request_id: format!("req_{}", Uuid::now_v7().simple()),
                sha1: sha1.to_owned(),
                sign_check: sign_check.to_owned(),
                deadline_unix: Utc::now().timestamp() + 45,
                pick_code: String::new(),
                requester: requester.to_owned(),
            };
            match gateway.request_challenge(&chal_req).await {
                Ok(resp) => {
                    let rate_limited = !resp.ok
                        && (resp.error_code.eq_ignore_ascii_case(ERR_CODE_RATE_LIMITED)
                            || resp
                                .error_msg
                                .to_ascii_uppercase()
                                .contains(ERR_CODE_RATE_LIMITED));
                    if rate_limited && attempt + 1 < max_attempts {
                        continue;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    if is_gateway_rate_limited_error(&err) && attempt + 1 < max_attempts {
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        Err(HexError::RateLimited(
            "hexpool challenge rate limited after retries".into(),
        ))
    }
}

fn is_gateway_rate_limited_error(err: &HexError) -> bool {
    match err {
        HexError::RateLimited(_) => true,
        HexError::Upstream { code: 429, .. } => true,
        HexError::Upstream { message, .. } | HexError::Other(message) => {
            message.to_ascii_uppercase().contains(ERR_CODE_RATE_LIMITED)
        }
        _ => false,
    }
}

// =============================================================================
// WebSocket Reverse Tunnel Client (`tokio-tungstenite`)
// =============================================================================

/// Build a `wss://` or `ws://` HexPool tunnel URL from an `https://`/`http://` `pool_url`.
pub fn build_ws_url(pool_url: &str) -> Result<String> {
    let trimmed = pool_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(HexError::Config("hexpool pool_url is empty".into()));
    }
    let base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("wss://") || trimmed.starts_with("ws://") {
        trimmed.to_owned()
    } else {
        return Err(HexError::Config(format!(
            "unsupported hexpool pool_url scheme: {pool_url}"
        )));
    };
    if base.ends_with("/hexpool/v1/ws") {
        Ok(base)
    } else {
        Ok(format!("{base}/hexpool/v1/ws"))
    }
}

pub type HexPoolTunnelStatusHook = Arc<dyn Fn(bool, Option<String>) + Send + Sync>;
pub type HexPoolTunnelEventHook = Arc<dyn Fn() + Send + Sync>;

/// Persistent `wss://` reverse tunnel client for NAT-traversed HexPool nodes:
/// - Connects with `Authorization: Bearer {node_token}`
/// - Sends periodic JSON `ping` heartbeats (default 25s) and replies to server `ping` with `pong`
/// - Detects half-open dead connections via 90s read idle timeout and triggers reconnect
/// - Routes inbound `challenge_req` messages to `HexPoolService::handle_challenge_protocol`
///   bounded by a `Semaphore(6)` concurrency cap and writes `challenge_resp` frames back over
///   the tunnel (strictly without `pick_code`)
/// - Invokes optional telemetry hooks (`on_status`, `on_event`) for live health dashboards
/// - Exponential backoff reconnect (`1s..=30s`) until shutdown signal triggers
#[derive(Clone)]
pub struct HexPoolTunnelClient {
    service: HexPoolService,
    ws_url: String,
    node_token: String,
    ping_interval: Duration,
    read_idle_timeout: Duration,
    max_challenge_concurrency: usize,
    initial_backoff: Duration,
    max_backoff: Duration,
    on_status: Option<HexPoolTunnelStatusHook>,
    on_event: Option<HexPoolTunnelEventHook>,
}

impl HexPoolTunnelClient {
    pub fn new(
        service: HexPoolService,
        pool_url: &str,
        node_token: impl Into<String>,
    ) -> Result<Self> {
        let ws_url = build_ws_url(pool_url)?;
        Ok(Self {
            service,
            ws_url,
            node_token: node_token.into().trim().to_owned(),
            ping_interval: Duration::from_secs(DEFAULT_WS_PING_SECS),
            read_idle_timeout: Duration::from_secs(DEFAULT_WS_READ_IDLE_TIMEOUT_SECS),
            max_challenge_concurrency: DEFAULT_WS_MAX_CHALLENGE_CONCURRENCY,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            on_status: None,
            on_event: None,
        })
    }

    pub fn with_timings(
        mut self,
        ping_interval: Duration,
        initial_backoff: Duration,
        max_backoff: Duration,
    ) -> Self {
        self.ping_interval = ping_interval.max(Duration::from_millis(50));
        self.initial_backoff = initial_backoff.max(Duration::from_millis(10));
        self.max_backoff = max_backoff.max(self.initial_backoff);
        self
    }

    pub fn with_read_idle_timeout(mut self, timeout: Duration) -> Self {
        self.read_idle_timeout = timeout.max(Duration::from_millis(50));
        self
    }

    pub fn with_max_challenge_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_challenge_concurrency = max_concurrency.max(1);
        self
    }

    pub fn with_telemetry_hooks(
        mut self,
        on_status: Option<HexPoolTunnelStatusHook>,
        on_event: Option<HexPoolTunnelEventHook>,
    ) -> Self {
        self.on_status = on_status;
        self.on_event = on_event;
        self
    }

    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    pub fn ws_connected(&self) -> bool {
        self.service.ws_connected()
    }

    /// Connect once and process messages until disconnection, 90s read idle timeout, or shutdown.
    /// Toggles `HexPoolService::ws_connected()` and telemetry status hooks via an RAII guard so
    /// every disconnect/error/abort accurately updates connectivity, and caps concurrent inbound
    /// `challenge_req` spawns via `Semaphore(max_challenge_concurrency)` (default 6).
    pub async fn run_once(&self, shutdown: &mut watch::Receiver<bool>) -> Result<()> {
        struct WsConnectedGuard {
            flag: Arc<AtomicBool>,
            on_status: Option<HexPoolTunnelStatusHook>,
            disconnect_reason: Arc<std::sync::Mutex<Option<String>>>,
        }
        impl Drop for WsConnectedGuard {
            fn drop(&mut self) {
                self.flag.store(false, Ordering::SeqCst);
                if let Some(ref cb) = self.on_status {
                    let reason = self
                        .disconnect_reason
                        .lock()
                        .ok()
                        .and_then(|g| g.clone());
                    cb(false, reason);
                }
            }
        }

        let mut req = self
            .ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| HexError::Config(format!("invalid ws request: {e}")))?;
        if !self.node_token.is_empty() {
            let val = HeaderValue::from_str(&format!("Bearer {}", self.node_token))
                .map_err(|e| HexError::Config(format!("invalid node_token header: {e}")))?;
            req.headers_mut().insert("Authorization", val);
        }

        let (ws_stream, _) = match tokio_tungstenite::connect_async(req).await {
            Ok(pair) => pair,
            Err(e) => {
                let err_msg = format!("hexpool ws connect failed: {e}");
                if let Some(ref cb) = self.on_status {
                    cb(false, Some(err_msg.clone()));
                }
                return Err(HexError::Network(err_msg));
            }
        };
        self.service.set_ws_connected(true);
        if let Some(ref cb) = self.on_status {
            cb(true, None);
        }
        let disconnect_reason = Arc::new(std::sync::Mutex::new(None::<String>));
        let _connected_guard = WsConnectedGuard {
            flag: self.service.ws_connected_flag(),
            on_status: self.on_status.clone(),
            disconnect_reason: disconnect_reason.clone(),
        };
        let fail_with = |msg: String| -> Result<()> {
            if let Ok(mut g) = disconnect_reason.lock() {
                *g = Some(msg.clone());
            }
            Err(HexError::Network(msg))
        };

        let (mut write, mut read) = ws_stream.split();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<WsFrame>(64);
        let challenge_sem = Arc::new(Semaphore::new(self.max_challenge_concurrency));
        let mut ping_ticker = tokio::time::interval(self.ping_interval);
        ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume immediate first tick so first ping fires after `ping_interval`.
        ping_ticker.tick().await;

        let read_idle = tokio::time::sleep(self.read_idle_timeout);
        tokio::pin!(read_idle);

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        let _ = write.send(WsFrame::Close(None)).await;
                        return Ok(());
                    }
                }
                _ = &mut read_idle => {
                    let _ = write.send(WsFrame::Close(None)).await;
                    return fail_with(format!(
                        "hexpool ws read idle timeout after {}ms",
                        self.read_idle_timeout.as_millis()
                    ));
                }
                _ = ping_ticker.tick() => {
                    let ping_msg = WsMessage {
                        msg_type: WS_TYPE_PING.to_owned(),
                        ts: Utc::now().timestamp(),
                        ..Default::default()
                    };
                    if let Ok(txt) = serde_json::to_string(&ping_msg)
                        && let Err(e) = write.send(WsFrame::Text(txt.into())).await
                    {
                        return fail_with(format!("hexpool ws ping failed: {e}"));
                    }
                }
                Some(outbound) = out_rx.recv() => {
                    if let Err(e) = write.send(outbound).await {
                        return fail_with(format!("hexpool ws send resp failed: {e}"));
                    }
                }
                incoming = read.next() => {
                    match incoming {
                        Some(Ok(WsFrame::Text(txt))) => {
                            read_idle
                                .as_mut()
                                .reset(tokio::time::Instant::now() + self.read_idle_timeout);
                            if let Some(ref cb) = self.on_event {
                                cb();
                            }
                            let Ok(msg) = serde_json::from_str::<WsMessage>(&txt) else {
                                debug!("ignoring malformed hexpool ws text frame");
                                continue;
                            };
                            match msg.msg_type.as_str() {
                                WS_TYPE_PING => {
                                    let pong = WsMessage {
                                        msg_type: WS_TYPE_PONG.to_owned(),
                                        ts: Utc::now().timestamp(),
                                        ..Default::default()
                                    };
                                    if let Ok(out) = serde_json::to_string(&pong) {
                                        let _ = write.send(WsFrame::Text(out.into())).await;
                                    }
                                }
                                WS_TYPE_PONG => {}
                                WS_TYPE_CHALLENGE_REQ => {
                                    let chal_req = ChallengeRequest {
                                        request_id: msg.request_id.clone(),
                                        sha1: msg.sha1.clone(),
                                        sign_check: msg.sign_check.clone(),
                                        deadline_unix: msg.deadline_unix,
                                        pick_code: String::new(),
                                        requester: "ws_tunnel".into(),
                                    };
                                    match challenge_sem.clone().try_acquire_owned() {
                                        Ok(permit) => {
                                            let service = self.service.clone();
                                            let reply_tx = out_tx.clone();
                                            tokio::spawn(async move {
                                                let _permit = permit;
                                                let resp = service.handle_challenge_protocol(&chal_req).await;
                                                let reply = WsMessage {
                                                    msg_type: WS_TYPE_CHALLENGE_RESP.to_owned(),
                                                    ts: Utc::now().timestamp(),
                                                    request_id: resp.request_id,
                                                    sha1: resp.sha1,
                                                    sign_check: resp.sign_check,
                                                    deadline_unix: 0,
                                                    ok: resp.ok,
                                                    sign_val: resp.sign_val,
                                                    error_code: resp.error_code,
                                                    error_msg: resp.error_msg,
                                                };
                                                if let Ok(out) = serde_json::to_string(&reply) {
                                                    let _ = reply_tx.send(WsFrame::Text(out.into())).await;
                                                }
                                            });
                                        }
                                        Err(_) => {
                                            let reply = WsMessage {
                                                msg_type: WS_TYPE_CHALLENGE_RESP.to_owned(),
                                                ts: Utc::now().timestamp(),
                                                request_id: chal_req.request_id,
                                                sha1: chal_req.sha1,
                                                sign_check: chal_req.sign_check,
                                                deadline_unix: 0,
                                                ok: false,
                                                sign_val: String::new(),
                                                error_code: ERR_CODE_RATE_LIMITED.to_owned(),
                                                error_msg: "tunnel challenge concurrency limit reached".to_owned(),
                                            };
                                            if let Ok(out) = serde_json::to_string(&reply) {
                                                let _ = out_tx.try_send(WsFrame::Text(out.into()));
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(WsFrame::Ping(payload))) => {
                            read_idle
                                .as_mut()
                                .reset(tokio::time::Instant::now() + self.read_idle_timeout);
                            if let Some(ref cb) = self.on_event {
                                cb();
                            }
                            let _ = write.send(WsFrame::Pong(payload)).await;
                        }
                        Some(Ok(WsFrame::Pong(_))) | Some(Ok(WsFrame::Binary(_))) => {
                            read_idle
                                .as_mut()
                                .reset(tokio::time::Instant::now() + self.read_idle_timeout);
                            if let Some(ref cb) = self.on_event {
                                cb();
                            }
                        }
                        Some(Ok(WsFrame::Close(_))) | None => {
                            return fail_with("hexpool ws closed by remote".into());
                        }
                        Some(Err(e)) => {
                            return fail_with(format!("hexpool ws read error: {e}"));
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Run persistently with exponential backoff reconnection until `*shutdown.borrow() == true`.
    pub async fn run_with_reconnect(&self, mut shutdown: watch::Receiver<bool>) {
        let mut backoff = self.initial_backoff;
        while !*shutdown.borrow() {
            let connected_at = Instant::now();
            match self.run_once(&mut shutdown).await {
                Ok(()) => break,
                Err(err) => {
                    if *shutdown.borrow() {
                        break;
                    }
                    if connected_at.elapsed() >= Duration::from_secs(30) {
                        backoff = self.initial_backoff;
                    }
                    warn!(ws_url = %self.ws_url, error = %err, retry_ms = backoff.as_millis() as u64, "hexpool ws tunnel disconnected; scheduling reconnect");
                    tokio::select! {
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(self.max_backoff);
                }
            }
        }
    }
}

fn is_missing_source_error(err: &HexError) -> bool {
    match err {
        HexError::NotFound(_) => true,
        HexError::Upstream { code: 404, .. } => true,
        HexError::Upstream { message, .. } | HexError::Other(message) => {
            let lower = message.to_ascii_lowercase();
            lower.contains("404")
                || lower.contains("not found")
                || lower.contains("文件不存在")
                || lower.contains("已删除")
                || lower.contains("pick_code")
        }
        _ => false,
    }
}

pub type SharedHexPoolService = Arc<HexPoolService>;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn assist_limiter_enforces_fast_fail_qps_hourly_and_daily_caps() {
        let limiter = AssistLimiter::new(2, Duration::ZERO, 2, 5);
        let p1 = limiter.acquire().await.unwrap();
        drop(p1);
        let p2 = limiter.acquire().await.unwrap();
        drop(p2);
        let err = limiter.acquire().await.unwrap_err();
        assert!(matches!(err, HexError::RateLimited(_)));
        assert!(err.to_string().contains("hourly cap"));

        let daily_limiter = AssistLimiter::new(2, Duration::ZERO, 10, 1);
        let _p = daily_limiter.acquire().await.unwrap();
        let err2 = daily_limiter.acquire().await.unwrap_err();
        assert!(matches!(err2, HexError::RateLimited(_)));
        assert!(err2.to_string().contains("daily cap"));

        // 0.2 QPS fast-fail must reject immediately without sleeping
        let qps_limiter = AssistLimiter::new_from_qps(0.2, 60, 300, 2);
        let t0 = Instant::now();
        let p = qps_limiter.acquire().await.unwrap();
        drop(p);
        let fast_err = qps_limiter.acquire().await.unwrap_err();
        assert!(matches!(fast_err, HexError::RateLimited(_)));
        assert!(t0.elapsed() < Duration::from_millis(500), "must fast-fail without sleeping 5s");
    }

    #[test]
    fn p0_07_challenge_response_omits_pick_code_and_enforces_256k_and_hmac() {
        let resp = ChallengeResponse {
            request_id: "req-1".into(),
            ok: true,
            sha1: "A".repeat(40),
            sign_check: "0-1023".into(),
            sign_val: "B".repeat(40),
            holder_node_alias: "node-a".into(),
            bytes_read: 1024,
            error_code: String::new(),
            error_msg: String::new(),
        };
        let serialized = serde_json::to_string(&resp).unwrap();
        assert!(!serialized.contains("pick_code"));

        // 256 KiB exact ok; 256 KiB + 1 rejected; end >= file_size rejected
        assert!(validate_sign_check("0-262143", 500_000).is_ok());
        assert!(validate_sign_check("0-262144", 500_000).is_err());
        assert!(validate_sign_check("0-1023", 1023).is_err());
        assert!(validate_sha1("a".repeat(40).as_str()).is_ok());
        assert!(validate_sha1("short").is_err());

        // Strict callback_secret HMAC verification
        let mut cfg = HexPoolConfig::default();
        assert!(verify_webhook_signature_at(&cfg, "1700000000", "sha256=dead", b"{}", 1700000000).is_err());
        cfg.callback_secret = "cb-secret-123".into();
        let sig = compute_webhook_signature("cb-secret-123", 1700000000, b"{\"a\":1}");
        assert!(verify_webhook_signature_at(&cfg, "1700000000", &sig, b"{\"a\":1}", 1700000010).is_ok());
        assert!(verify_webhook_signature_at(&cfg, "1700000000", &sig, b"{\"a\":1}", 1700000500).is_err());
        assert_eq!(build_ws_url("https://pool.example.com/").unwrap(), "wss://pool.example.com/hexpool/v1/ws");
    }

    #[test]
    fn p1_37_only_recognized_media_filter_and_zero_min_size_preservation() {
        // Explicit `min_file_size_mb = 0` must NOT be overwritten to 50 MiB
        let cfg_zero = HexPoolConfig {
            min_file_size_mb: 0,
            exclude_samples: true,
            only_recognized_media: true,
            ..Default::default()
        };
        let filter = HexPoolPurityFilter::from_config(&cfg_zero);
        assert_eq!(filter.min_size_bytes, 0);
        assert!(filter.only_recognized_media);

        let small_valid = 5 * 1024 * 1024_i64; // 5 MiB (< 50 MiB, allowed when min_file_size_mb=0)

        // Recognizable movie/TV structures MUST pass even at 5 MiB
        assert!(filter
            .is_pure_media_file(
                "Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv",
                "/Movies/Dune.Part.Two.2024.2160p.WEB-DL.HEVC.mkv",
                small_valid,
            )
            .is_ok());
        assert!(filter
            .is_pure_media_file(
                "Severance.S02E03.mkv",
                "/TV/Severance (2022)/Season 2/Severance.S02E03.mkv",
                small_valid,
            )
            .is_ok());
        assert!(filter
            .is_pure_media_file(
                "Inception.mkv",
                "/Movies/Inception (2010)/Inception.mkv",
                small_valid,
            )
            .is_ok());
        assert!(filter
            .is_pure_media_file(
                "UnknownClip.mkv",
                "/Movies/Movie {tmdb-27205}/UnknownClip.mkv",
                small_valid,
            )
            .is_ok());
        assert!(filter
            .is_pure_media_file_with_tmdb("custom.mkv", "/Misc/custom.mkv", small_valid, 27205)
            .is_ok());

        // Personal recordings, screen captures, courses, and pure-numeric/unstructured clips MUST be rejected
        for (name, path) in [
            ("IMG_20240501.mp4", "/Camera/IMG_20240501.mp4"),
            ("VID_20240501_143022.mp4", "/Camera/VID_20240501_143022.mp4"),
            ("Screen Recording 2024-05-01.mov", "/Desktop/Screen Recording 2024-05-01.mov"),
            ("屏幕录制2024-05-01.mp4", "/Desktop/屏幕录制2024-05-01.mp4"),
            ("wx_camera_1700000.mp4", "/WeChat/wx_camera_1700000.mp4"),
            ("第01讲 Rust入门教程.mp4", "/Courses/第01讲 Rust入门教程.mp4"),
            ("Lecture 03 Concurrency.mp4", "/Study/Lecture 03 Concurrency.mp4"),
            ("170000123456.mp4", "/Downloads/170000123456.mp4"),
            ("random_vacation_clip.mp4", "/Misc/random_vacation_clip.mp4"),
        ] {
            assert_eq!(
                filter.is_pure_media_file(name, path, 200 * 1024 * 1024),
                Err("unrecognized_media"),
                "expected unrecognized_media for {path}"
            );
        }

        // Non-zero configured min_file_size_mb is still enforced
        let cfg_100 = HexPoolConfig {
            min_file_size_mb: 100,
            exclude_samples: true,
            only_recognized_media: false,
            ..Default::default()
        };
        let filter_100 = HexPoolPurityFilter::from_config(&cfg_100);
        assert_eq!(filter_100.min_size_bytes, 100 * 1024 * 1024);
        assert_eq!(
            filter_100.is_pure_media_file("Dune.2024.1080p.mkv", "/Movies/Dune.2024.1080p.mkv", small_valid),
            Err("below_min_size")
        );
    }

    #[tokio::test]
    async fn d5_p1_3_disabled_hexpool_rejects_challenge_with_assist_disabled() {
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let pool = Pool115::new(hexgate_core::budget::AccountBudgetRegistry::new());
        let svc = HexPoolService::new(db.store(), pool).with_config(HexPoolConfig {
            enabled: false,
            assist_enabled: true,
            ..Default::default()
        });
        let req = ChallengeRequest {
            request_id: "req-disabled".into(),
            sha1: "A".repeat(40),
            sign_check: "0-1023".into(),
            ..Default::default()
        };
        let err = svc.answer_challenge(&req).await.unwrap_err();
        assert!(matches!(err, HexError::Auth(_)));
        let proto = svc.handle_challenge_protocol(&req).await;
        assert!(!proto.ok);
        assert_eq!(proto.error_code, ERR_CODE_ASSIST_DISABLED);
    }

    #[test]
    fn d5_p2_5_feature_films_with_menu_or_extra_in_title_are_accepted() {
        let filter = HexPoolPurityFilter::default();
        let ten_gb = 10 * 1024 * 1024 * 1024_i64;
        let eight_gb = 8 * 1024 * 1024 * 1024_i64;
        let fifty_mb = 50 * 1024 * 1024_i64;

        // Feature films whose titles contain "Menu" or "Extra" MUST be accepted
        assert!(filter
            .is_pure_media_file(
                "The.Menu.2022.2160p.WEB-DL.mkv",
                "/Movies/The.Menu.2022.2160p.WEB-DL.mkv",
                ten_gb,
            )
            .is_ok());
        assert!(filter
            .is_pure_media_file(
                "Extra.Ordinary.2019.mkv",
                "/Movies/Extra Ordinary (2019)/Extra.Ordinary.2019.mkv",
                eight_gb,
            )
            .is_ok());

        // Directory-level extras/menu clutter MUST still be rejected
        assert_eq!(
            filter.is_pure_media_file(
                "Behind.the.Scenes.mkv",
                "/Movies/The Menu (2022)/Extras/Behind.the.Scenes.mkv",
                eight_gb,
            ),
            Err("extras_or_sample_dir")
        );

        // Actual small sample file MUST still be rejected
        assert_eq!(
            filter.is_pure_media_file(
                "Movie.Sample.mkv",
                "/Movies/Movie.Sample.mkv",
                fifty_mb,
            ),
            Err("sample_or_extra")
        );
    }
}
