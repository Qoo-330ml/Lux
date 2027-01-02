//! SQLite persistence layer for Hexgate (WAL mode + batch transactions + async log batcher).

pub mod models;
pub mod repos;
pub mod repos_emby;
pub mod repos_logs;
pub mod repos_media_requests;
pub mod repos_organizer;
pub mod repos_subscription;
pub mod schema;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, Utc};
use hexgate_core::{HexError, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

pub use models::*;
pub use repos::{INTERNAL_STATE_SCOPE, Store};
pub use repos_emby::{PurgeDeletedHostUserOutcome, build_playback_stat_dedupe_keys};
pub use repos_logs::{build_log_anomaly_fingerprint, normalize_log_anomaly_message};
pub use repos_media_requests::{
    NewMediaRequestInput, ResolvedUserMediaRequestPolicy, USER_MEDIA_REQUEST_POLICY_PREFIX,
    UpsertMediaRequestOutcome, VIRTUAL_CATALOG_PREF_USER_KEY, VIRTUAL_CATALOG_SETTINGS_PREF_KEY,
    WithdrawMediaRequestOutcome, merge_seasons_json, parse_seasons_json,
    user_media_request_policy_key,
};
pub use repos_organizer::{
    BINDING_GENERATION_GLOBAL_SCOPE, OrganizerResultCommitItem, binding_scope_for_account,
    binding_scope_for_strm_task, normalize_organizer_correction_title,
};
pub use repos_subscription::{
    SMART_MEMORY_CONFLICT_MSG, ShareListCacheStatusRow, build_compact_search_text,
    compact_candidate_keyword, is_generic_season_keyword, is_smart_memory_conflict,
};

// =============================================================================
// Timestamp Compatibility Parsing (RFC3339, Go mattn/go-sqlite3, pure-Go modernc)
// =============================================================================

/// Parse timestamps across RFC3339 (`2026-12-25T15:59:59+00:00`), legacy Go SQLite format
/// (`2026-12-25 23:59:59+08:00`), pure-Go `modernc` format (`2026-01-01 12:00:00 +0800 CST`,
/// with optional fractional seconds or Go monotonic `m=+...` suffix), SQLite `CURRENT_TIMESTAMP`
/// (`2026-12-25 15:59:59`), and bare date strings (`2026-12-31`, parsed as inclusive end-of-day
/// `23:59:59` UTC to match Go's Emby user expiry semantics). Always returns UTC.
pub fn parse_compat_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Strip optional Go monotonic clock suffix (" m=+0.123456").
    let s = s.split(" m=").next().unwrap_or(s).trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    // Go `time.Time` serialized to SQLite:
    // "2006-01-02 15:04:05.999999999-07:00", "...+08:00", or "... +0800"
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%.f%#z",
        "%Y-%m-%d %H:%M:%S%#z",
        "%Y-%m-%d %H:%M:%S%.f %#z",
        "%Y-%m-%d %H:%M:%S %#z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M:%S%.f%#z",
        "%Y-%m-%dT%H:%M:%S%#z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    // Pure-Go modernc `time.Time.String()` with trailing timezone abbreviation:
    // e.g. "2026-01-01 12:00:00 +0800 CST", "2026-01-01 12:00:00.123456789 +0000 UTC",
    //      "2026-01-01 12:00:00 -0700 PDT", "2026-01-01 12:00:00 +0800 +08"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() >= 3 {
        let candidate_with_offset = format!("{} {} {}", parts[0], parts[1], parts[2]);
        for fmt in [
            "%Y-%m-%d %H:%M:%S%.f %#z",
            "%Y-%m-%d %H:%M:%S %#z",
            "%Y-%m-%d %H:%M:%S%.f %:z",
            "%Y-%m-%d %H:%M:%S %:z",
        ] {
            if let Ok(dt) = DateTime::parse_from_str(&candidate_with_offset, fmt) {
                return Some(dt.with_timezone(&Utc));
            }
        }
        if parts[2].eq_ignore_ascii_case("UTC") || parts[2].eq_ignore_ascii_case("GMT") {
            let naive_str = format!("{} {}", parts[0], parts[1]);
            for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
                if let Ok(naive) = NaiveDateTime::parse_from_str(&naive_str, fmt) {
                    return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
                }
            }
        }
    }
    // Naive UTC timestamps (SQLite CURRENT_TIMESTAMP / date strings)
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
        }
    }
    // Bare ISO date strings ("YYYY-MM-DD", e.g. Emby user expiry) -> inclusive end-of-day 23:59:59 UTC.
    if s.len() == 10
        && s.as_bytes()[4] == b'-'
        && s.as_bytes()[7] == b'-'
        && let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        && let Some(naive) = date.and_hms_opt(23, 59, 59)
    {
        return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
    }
    None
}

/// Returns `true` if `raw_ts` parses cleanly and is `<= now`.
pub fn is_timestamp_due(raw_ts: &str, now: DateTime<Utc>) -> bool {
    parse_compat_timestamp(raw_ts).is_some_and(|dt| dt <= now)
}

/// Resolve an Emby account's expiry date as a calendar `NaiveDate` in timezone `tz`.
/// Bare `YYYY-MM-DD` dates are interpreted directly as calendar dates in `tz` (matching Go
/// `time.ParseInLocation("2006-01-02", raw, time.Local)`) rather than UTC `23:59:59Z`, avoiding
/// a +1 day drift on UTC+ hosts (e.g. `Asia/Shanghai`).
pub fn emby_account_expiry_date_in_tz<Tz: chrono::TimeZone>(
    expires_at: Option<&str>,
    tz: &Tz,
) -> Option<NaiveDate> {
    let raw = expires_at.map(str::trim).filter(|s| !s.is_empty())?;
    if raw.len() == 10
        && raw.as_bytes()[4] == b'-'
        && raw.as_bytes()[7] == b'-'
        && let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
    {
        return Some(date);
    }
    parse_compat_timestamp(raw).map(|dt| dt.with_timezone(tz).date_naive())
}

/// Timezone-parameterized Emby account expiry check matching Go `EmbyUserAccountExpired`:
/// an account expiring today remains valid for the full calendar day; it expires only once
/// `expiry_date < today` in `now.timezone()`.
pub fn is_emby_account_expired_in_tz<Tz: chrono::TimeZone>(
    expires_at: Option<&str>,
    never_expires: bool,
    now: DateTime<Tz>,
) -> bool {
    if never_expires {
        return false;
    }
    let Some(exp_date) = emby_account_expiry_date_in_tz(expires_at, &now.timezone()) else {
        return false;
    };
    exp_date < now.date_naive()
}

/// Local-timezone Emby account expiry check shared across 302 auth, Admin UI, `/api/my/me`,
/// and `GraceWorker`.
pub fn is_emby_account_expired(
    expires_at: Option<&str>,
    never_expires: bool,
    now_local: DateTime<chrono::Local>,
) -> bool {
    is_emby_account_expired_in_tz(expires_at, never_expires, now_local)
}

/// Inclusive calendar days remaining in `now.timezone()` (today = 1, tomorrow = 2, expired/never = 0).
pub fn emby_account_days_left_in_tz<Tz: chrono::TimeZone>(
    expires_at: Option<&str>,
    never_expires: bool,
    now: DateTime<Tz>,
) -> i64 {
    if never_expires {
        return 0;
    }
    let Some(exp_date) = emby_account_expiry_date_in_tz(expires_at, &now.timezone()) else {
        return 0;
    };
    let today = now.date_naive();
    if exp_date < today {
        return 0;
    }
    (exp_date - today).num_days() + 1
}

/// Local-timezone inclusive calendar days remaining for `/api/my/me`.
pub fn emby_account_days_left(
    expires_at: Option<&str>,
    never_expires: bool,
    now_local: DateTime<chrono::Local>,
) -> i64 {
    emby_account_days_left_in_tz(expires_at, never_expires, now_local)
}

/// Parse an Emby account `expires_at` timestamp into its inclusive UTC instant using timezone `tz`
/// for bare `YYYY-MM-DD` calendar dates (interpreting `"YYYY-MM-DD"` as `23:59:59` in `tz` rather
/// than UTC `23:59:59Z`). This prevents a +1 calendar day drift when extending or revoking bare
/// dates on UTC+ hosts (e.g. `Asia/Shanghai`).
pub fn parse_emby_account_expiry_end_in_tz<Tz: chrono::TimeZone>(
    raw: &str,
    tz: &Tz,
) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.len() == 10
        && s.as_bytes()[4] == b'-'
        && s.as_bytes()[7] == b'-'
        && let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        && let Some(naive) = date.and_hms_opt(23, 59, 59)
    {
        if let Some(dt) = tz
            .from_local_datetime(&naive)
            .latest()
            .or_else(|| tz.from_local_datetime(&naive).earliest())
        {
            return Some(dt.with_timezone(&Utc));
        }
        // Fallback if a pathological DST gap ever fell exactly on 23:59:59.
        if let Some(next_midnight) = date.succ_opt().and_then(|d| d.and_hms_opt(0, 0, 0))
            && let Some(dt) = tz
                .from_local_datetime(&next_midnight)
                .earliest()
                .or_else(|| tz.from_local_datetime(&next_midnight).latest())
        {
            return Some(dt.with_timezone(&Utc) - chrono::Duration::seconds(1));
        }
    }
    parse_compat_timestamp(s)
}

/// Local-timezone wrapper for `parse_emby_account_expiry_end_in_tz` used by expiry extension,
/// unban renewal, and refund entitlement rollback paths.
pub fn parse_emby_account_expiry_end(raw: &str) -> Option<DateTime<Utc>> {
    parse_emby_account_expiry_end_in_tz(raw, &Local)
}

// =============================================================================
// SQLite Busy Retry with Equal-Jitter Exponential Backoff (Go busy_retry.go)
// =============================================================================

#[derive(Debug, Clone, Copy)]
pub struct BusyRetryPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub max_backoff: Duration,
}

impl Default for BusyRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_millis(50),
            max_delay: Duration::from_secs(1),
            max_backoff: Duration::from_secs(3),
        }
    }
}

impl BusyRetryPolicy {
    /// Conservative retry policy for interactive HTTP paths (at most 1 retry).
    pub fn interactive() -> Self {
        Self {
            max_attempts: 2,
            ..Self::default()
        }
    }

    fn normalized(self) -> Self {
        let max_attempts = self.max_attempts.max(1);
        let base_delay = if self.base_delay.is_zero() {
            Duration::from_millis(50)
        } else {
            self.base_delay
        };
        let max_delay = self.max_delay.max(base_delay);
        let max_backoff = if self.max_backoff.is_zero() {
            Duration::from_secs(3)
        } else {
            self.max_backoff
        };
        Self {
            max_attempts,
            base_delay,
            max_delay,
            max_backoff,
        }
    }

    fn backoff_delay(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(10);
        let factor = 1_u32 << shift;
        let capped = self.base_delay.saturating_mul(factor).min(self.max_delay);
        let half = capped / 2;
        if half.is_zero() {
            return capped;
        }
        // Lightweight equal jitter in [d/2, d] using uuid entropy.
        let jitter_frac = (uuid::Uuid::new_v4().as_u128() % 1000) as f64 / 1000.0;
        let jitter_ns = (half.as_nanos() as f64 * jitter_frac) as u64;
        half + Duration::from_nanos(jitter_ns)
    }
}

fn is_sqlite_busy_or_locked_code(code: u32) -> bool {
    let primary = code & 0xff;
    primary == 5 || primary == 6
}

fn has_sqlite_busy_or_locked_numeric_code(msg: &str) -> bool {
    let bytes = msg.as_bytes();
    for needle in ["(code: ", "code: ", "code=", "code ", "error "] {
        let mut start = 0;
        while let Some(rel) = msg[start..].find(needle) {
            let num_start = start + rel + needle.len();
            let mut num_end = num_start;
            while num_end < bytes.len() && bytes[num_end].is_ascii_digit() {
                num_end += 1;
            }
            if num_end > num_start
                && (num_end == bytes.len() || !bytes[num_end].is_ascii_alphanumeric())
                && let Ok(code) = msg[num_start..num_end].parse::<u32>()
                && is_sqlite_busy_or_locked_code(code)
            {
                return true;
            }
            start = num_start;
        }
    }
    false
}

pub(crate) fn is_sqlite_busy_message(raw: &str) -> bool {
    let msg = raw.to_ascii_lowercase();
    if msg.contains("sqlite_busy")
        || msg.contains("sqlite_locked")
        || msg.contains("database is locked")
        || msg.contains("database is busy")
        || msg.contains("database table is locked")
        || msg.contains("database schema is locked")
    {
        return true;
    }
    if (msg.contains("sqlite") || msg.contains("database"))
        && has_sqlite_busy_or_locked_numeric_code(&msg)
    {
        return true;
    }
    false
}

pub(crate) fn is_sqlx_busy_error(err: &sqlx::Error) -> bool {
    if let sqlx::Error::Database(db_err) = err
        && let Some(code_str) = db_err.code()
        && let Ok(code) = code_str.parse::<u32>()
        && is_sqlite_busy_or_locked_code(code)
    {
        return true;
    }
    is_sqlite_busy_message(&err.to_string())
}

pub fn is_sqlite_busy_error(err: &HexError) -> bool {
    is_sqlite_busy_message(&err.to_string())
}

/// Execute an idempotent async SQLite operation with bounded exponential-jitter retry on SQLITE_BUSY/LOCKED.
pub async fn with_busy_retry<T, F, Fut>(f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    with_busy_retry_policy(BusyRetryPolicy::default(), f).await
}

/// Execute an idempotent async SQLite operation with a custom `BusyRetryPolicy`.
pub async fn with_busy_retry_policy<T, F, Fut>(policy: BusyRetryPolicy, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let policy = policy.normalized();
    let mut backoff_spent = Duration::ZERO;
    let mut attempt = 0_u32;

    loop {
        attempt += 1;
        match f().await {
            Ok(v) => return Ok(v),
            Err(err) => {
                if !is_sqlite_busy_error(&err) || attempt >= policy.max_attempts {
                    return Err(err);
                }
                let delay = policy.backoff_delay(attempt);
                if backoff_spent + delay > policy.max_backoff {
                    return Err(err);
                }
                backoff_spent += delay;
                tokio::time::sleep(delay).await;
            }
        }
    }
}

// =============================================================================
// Async LogBatcher (Original Timestamps, 2s Dedupe, Async Hook, Flush)
// =============================================================================

/// Optional async callback invoked after each accepted system log batch commits to SQLite
/// (e.g., to push SSE `"logs"` notifications and trigger anomaly alerts).
pub type SystemLogHook = Arc<
    dyn Fn(SystemLogEntry, String) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync
        + 'static,
>;

enum SysLogMsg {
    Entry(SystemLogEntry, String),
    Flush(oneshot::Sender<()>),
}

enum ApiLogMsg {
    Entry(Box<ApiRequestLogEntry>, String),
    Flush(oneshot::Sender<()>),
}

#[derive(Clone)]
pub(crate) struct LogFlusher {
    sys_tx: mpsc::WeakSender<SysLogMsg>,
    api_tx: mpsc::WeakSender<ApiLogMsg>,
}

impl LogFlusher {
    pub(crate) async fn flush(&self) {
        let mut rxs = Vec::with_capacity(2);
        if let Some(tx) = self.sys_tx.upgrade() {
            let (ack_tx, ack_rx) = oneshot::channel();
            if tx.send(SysLogMsg::Flush(ack_tx)).await.is_ok() {
                rxs.push(ack_rx);
            }
        }
        if let Some(tx) = self.api_tx.upgrade() {
            let (ack_tx, ack_rx) = oneshot::channel();
            if tx.send(ApiLogMsg::Flush(ack_tx)).await.is_ok() {
                rxs.push(ack_rx);
            }
        }
        if !rxs.is_empty() {
            let _ = tokio::time::timeout(Duration::from_secs(3), async move {
                for rx in rxs {
                    let _ = rx.await;
                }
            })
            .await;
        }
    }
}

const SYSTEM_LOG_DEDUPE_WINDOW: Duration = Duration::from_secs(2);
const LOG_BATCH_FLUSH_SIZE: usize = 64;
const LOG_BATCH_FLUSH_INTERVAL: Duration = Duration::from_millis(250);

fn normalize_system_log_level(level: &str) -> String {
    match level.trim().to_ascii_lowercase().as_str() {
        "warning" | "warn" => "warn".to_string(),
        "error" | "err" => "error".to_string(),
        "success" | "ok" => "success".to_string(),
        "debug" => "debug".to_string(),
        _ => "info".to_string(),
    }
}

fn normalize_system_log_message(message: &str) -> String {
    message
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_string()
}

/// Async log batcher that aggregates `system_logs` & `api_request_logs` into
/// single SQLite transactions every 250ms or 64 entries, preserving each log's original
/// `created_at` timestamp, deduplicating burst identical messages over a 2-second window,
/// and invoking an optional async hook for SSE / anomaly notifications.
#[derive(Clone)]
pub struct LogBatcher {
    sys_tx: mpsc::Sender<SysLogMsg>,
    api_tx: mpsc::Sender<ApiLogMsg>,
    dedupe: Arc<Mutex<HashMap<String, Instant>>>,
    hook: Arc<RwLock<Option<SystemLogHook>>>,
}

impl LogBatcher {
    pub fn spawn(store: Store) -> Self {
        Self::spawn_with_hook(store, None)
    }

    pub fn spawn_with_hook(store: Store, initial_hook: Option<SystemLogHook>) -> Self {
        let (sys_tx, mut sys_rx) = mpsc::channel::<SysLogMsg>(2048);
        let (api_tx, mut api_rx) = mpsc::channel::<ApiLogMsg>(2048);
        let hook = Arc::new(RwLock::new(initial_hook));

        // Attach a weak flusher to Store so query/export/cleanup auto-flush before reading SQLite.
        store.attach_log_flusher(LogFlusher {
            sys_tx: sys_tx.downgrade(),
            api_tx: api_tx.downgrade(),
        });

        let store_sys = store.clone();
        let hook_sys = Arc::clone(&hook);
        tokio::spawn(async move {
            let mut buf: Vec<(SystemLogEntry, String)> = Vec::with_capacity(128);
            let mut interval = tokio::time::interval(LOG_BATCH_FLUSH_INTERVAL);
            loop {
                tokio::select! {
                    maybe = sys_rx.recv() => {
                        match maybe {
                            Some(SysLogMsg::Entry(item, created_at)) => {
                                buf.push((item, created_at));
                                if buf.len() >= LOG_BATCH_FLUSH_SIZE {
                                    Self::commit_sys_batch(&store_sys, &hook_sys, &mut buf).await;
                                }
                            }
                            Some(SysLogMsg::Flush(ack)) => {
                                Self::commit_sys_batch(&store_sys, &hook_sys, &mut buf).await;
                                let _ = ack.send(());
                            }
                            None => {
                                Self::commit_sys_batch(&store_sys, &hook_sys, &mut buf).await;
                                break;
                            }
                        }
                    }
                    _ = interval.tick() => {
                        Self::commit_sys_batch(&store_sys, &hook_sys, &mut buf).await;
                    }
                }
            }
        });

        tokio::spawn(async move {
            let mut buf: Vec<(ApiRequestLogEntry, String)> = Vec::with_capacity(128);
            let mut interval = tokio::time::interval(LOG_BATCH_FLUSH_INTERVAL);
            loop {
                tokio::select! {
                    maybe = api_rx.recv() => {
                        match maybe {
                            Some(ApiLogMsg::Entry(item, created_at)) => {
                                buf.push((*item, created_at));
                                if buf.len() >= LOG_BATCH_FLUSH_SIZE {
                                    let _ = store.insert_api_logs_batch_timed(&buf).await;
                                    buf.clear();
                                }
                            }
                            Some(ApiLogMsg::Flush(ack)) => {
                                if !buf.is_empty() {
                                    let _ = store.insert_api_logs_batch_timed(&buf).await;
                                    buf.clear();
                                }
                                let _ = ack.send(());
                            }
                            None => {
                                if !buf.is_empty() {
                                    let _ = store.insert_api_logs_batch_timed(&buf).await;
                                }
                                break;
                            }
                        }
                    }
                    _ = interval.tick() => {
                        if !buf.is_empty() {
                            let _ = store.insert_api_logs_batch_timed(&buf).await;
                            buf.clear();
                        }
                    }
                }
            }
        });

        Self {
            sys_tx,
            api_tx,
            dedupe: Arc::new(Mutex::new(HashMap::with_capacity(64))),
            hook,
        }
    }

    async fn commit_sys_batch(
        store: &Store,
        hook_lock: &Arc<RwLock<Option<SystemLogHook>>>,
        buf: &mut Vec<(SystemLogEntry, String)>,
    ) {
        if buf.is_empty() {
            return;
        }
        let batch = std::mem::take(buf);
        if let Err(err) = store.insert_system_logs_batch_timed(&batch).await {
            warn!(count = batch.len(), error = %err, "batch system log write failed");
            return;
        }
        let hook_opt = hook_lock.read().ok().and_then(|g| g.clone());
        if let Some(hook) = hook_opt {
            tokio::spawn(async move {
                for (entry, created_at) in batch {
                    hook(entry, created_at).await;
                }
            });
        }
    }

    /// Install or replace the async system-log callback hook (for SSE `"logs"` / anomaly notifications).
    pub fn set_system_log_hook(&self, hook: Option<SystemLogHook>) {
        if let Ok(mut guard) = self.hook.write() {
            *guard = hook;
        }
    }

    fn should_skip_duplicate(
        &self,
        level: &str,
        category: &str,
        message: &str,
        has_meta: bool,
    ) -> bool {
        if has_meta {
            return false;
        }
        let now = Instant::now();
        let key = format!("{level}\0{category}\0{message}");
        let Ok(mut map) = self.dedupe.lock() else {
            return false;
        };
        if let Some(&prev) = map.get(&key)
            && now.saturating_duration_since(prev) < SYSTEM_LOG_DEDUPE_WINDOW
        {
            return true;
        }
        map.insert(key, now);
        if map.len() > 256 {
            map.retain(|_, ts| now.saturating_duration_since(*ts) < SYSTEM_LOG_DEDUPE_WINDOW * 2);
        }
        false
    }

    pub fn push_system_log(&self, entry: SystemLogEntry) {
        self.push_system_log_at(entry, Utc::now().to_rfc3339());
    }

    /// Push a system log entry with an explicit RFC3339 `created_at` timestamp.
    pub fn push_system_log_at(&self, mut entry: SystemLogEntry, created_at: String) {
        entry.level = normalize_system_log_level(&entry.level);
        entry.category = entry.category.trim().to_ascii_lowercase();
        if entry.category.is_empty() {
            entry.category = "system".to_string();
        }
        entry.message = normalize_system_log_message(&entry.message);
        if entry.message.is_empty() {
            return;
        }
        let has_meta = !entry.metadata.trim().is_empty();
        if self.should_skip_duplicate(&entry.level, &entry.category, &entry.message, has_meta) {
            return;
        }
        let ts = if created_at.trim().is_empty() {
            Utc::now().to_rfc3339()
        } else {
            created_at
        };
        let _ = self.sys_tx.try_send(SysLogMsg::Entry(entry, ts));
    }

    pub fn push_api_log(&self, entry: ApiRequestLogEntry) {
        self.push_api_log_at(entry, Utc::now().to_rfc3339());
    }

    /// Push an API request log entry with an explicit RFC3339 `created_at` timestamp.
    pub fn push_api_log_at(&self, entry: ApiRequestLogEntry, created_at: String) {
        let ts = if created_at.trim().is_empty() {
            Utc::now().to_rfc3339()
        } else {
            created_at
        };
        let _ = self.api_tx.try_send(ApiLogMsg::Entry(Box::new(entry), ts));
    }

    pub fn log_system(&self, entry: SystemLogEntry) {
        self.push_system_log(entry);
    }

    pub fn log_api(&self, entry: ApiRequestLogEntry) {
        self.push_api_log(entry);
    }

    /// Flush all buffered log entries to SQLite (used before queries and during graceful shutdown).
    pub async fn flush(&self) {
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        let _ = self.sys_tx.send(SysLogMsg::Flush(tx1)).await;
        let _ = self.api_tx.send(ApiLogMsg::Flush(tx2)).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), async move {
            let _ = rx1.await;
            let _ = rx2.await;
        })
        .await;
    }
}

// =============================================================================
// Database Handle, Legacy Go SQLite Migration & Startup Backfills
// =============================================================================

/// Columns that legitimately allow `NULL` in Go/Rust business semantics and must NEVER
/// be forcibly overwritten with `''` or `0` during legacy NULL scrubbing.
/// Strictly `(table_name, col_name)`-aware so `NOT NULL` columns with shared names
/// (e.g. `expires_at` in `emby_invites` / `ip_location_cache`,
/// `purge_after` in `pending_deletions`, `next_retry_at` in `segment_backfill_queue`,
/// `cooldown_until` in `log_anomaly_throttle`) are ALWAYS scrubbed during migration.
fn is_nullable_business_column(table: &str, col: &str) -> bool {
    matches!(
        (table, col),
        // STRM & life-event tables
        ("strm_task_records", "started_at")
            | ("strm_task_records", "completed_at")
            | ("strm_life_event_state", "last_poll_at")
            | ("strm_life_event_state", "last_event_at")
            | ("strm_incremental_baselines", "snapshot_gzip")
            // Media pipeline & organizer
            | ("media_pipeline_jobs", "season_number")
            | ("media_pipeline_jobs", "last_attempt_at")
            // Subscriptions, media items, candidates, attempts, schedules, claims, plans
            | ("media_items", "identity_twins_json")
            | ("media_items", "metadata_refreshed_at")
            | ("media_items", "next_refresh_at")
            | ("subscriptions", "rule_set_id")
            | ("subscriptions", "organizer_task_index")
            | ("subscription_wanted_items", "next_search_at")
            | ("subscription_wanted_items", "current_quality_json")
            | ("subscription_wanted_items", "active_attempt_id")
            | ("subscription_wanted_items", "pipeline_job_id")
            | ("subscription_wanted_items", "grabbed_at")
            | ("subscription_wanted_items", "fulfilled_at")
            | ("resource_candidates", "seeders")
            | ("resource_candidates", "leechers")
            | ("resource_candidates", "download_factor")
            | ("resource_candidates", "hit_and_run")
            | ("resource_candidates", "published_at")
            | ("resource_candidates", "expires_at")
            | ("subscription_attempts", "candidate_id")
            | ("subscription_attempts", "pipeline_job_id")
            | ("subscription_attempts", "replaced_attempt_id")
            | ("subscription_attempts", "stalled_since")
            | ("subscription_attempts", "next_upload_retry")
            | ("subscription_activities", "wanted_item_id")
            | ("subscription_schedule_obligations", "air_at")
            | ("subscription_schedule_obligations", "previous_air_at")
            | ("subscription_schedule_obligations", "last_rescheduled_at")
            | ("movie_search_schedules", "next_search_at")
            | ("movie_search_schedules", "last_searched_at")
            | ("movie_search_schedules", "last_rescheduled_at")
            | ("download_episode_claims", "wanted_item_id")
            | ("download_episode_claims", "attempt_id")
            | ("download_episode_claims", "expires_at")
            | ("download_episode_plans", "subscription_id")
            | ("download_episode_plans", "attempt_id")
            | ("download_episode_plans", "pipeline_job_id")
            | ("download_episode_plans", "organizer_record_id")
            | ("subscription_share_list_cache", "entries_gzip")
            // Emby shadow, playback, accounts, bans, invites, segments & IP cache
            | ("emby_shadow_episodes", "emby_date_created")
            | ("emby_shadow_episodes", "emby_date_last_saved")
            | ("emby_shadow_sync_state", "last_synced")
            | ("emby_playback_sessions", "ended_at")
            | ("emby_user_accounts", "expires_at")
            | ("emby_user_accounts", "bound_at")
            | ("emby_user_accounts", "last_login_at")
            | ("emby_user_ban_states", "cleared_at")
            | ("emby_invites", "account_expiry_date")
            | ("emby_invites", "used_at")
            | ("segment_source_circuit_state", "open_until")
            | ("segment_source_circuit_state", "last_failure_at")
            | ("segment_source_circuit_state", "last_success_at")
            | ("ip_location_cache", "latitude")
            | ("ip_location_cache", "longitude")
            | ("ip_location_cache", "uploaded_at")
            // Media requests (ADR-058)
            | ("media_requests", "subscription_id")
            | ("media_requests", "reviewed_at")
            | ("media_requests", "fulfilled_at")
            | ("media_request_votes", "notified_fulfilled_at")
            | ("media_request_group_policies", "default_rule_set_id")
    )
}

fn is_non_null_timestamp_column(table: &str, col: &str) -> bool {
    matches!(
        col,
        "created_at"
            | "updated_at"
            | "checked_at"
            | "seen_at"
            | "observed_at"
            | "last_seen_at"
            | "last_activity_at"
            | "processed_at"
            | "last_full_sync_at"
            | "first_seen_at"
            | "last_notified_at"
            | "applied_at"
    ) || matches!(
        (table, col),
        ("emby_playback_sessions", "started_at")
            | ("hexpool_published_files", "published_at")
            | ("segment_backfill_queue", "next_retry_at")
            | ("log_anomaly_throttle", "cooldown_until")
    )
}

/// Build a SQLite `CASE` expression that normalizes common legacy Go / SQLite / pure-Go `modernc`
/// space-formatted timestamps to UTC RFC3339 (`YYYY-MM-DDTHH:MM:SS[.fff]+00:00`) in a single
/// set-based `UPDATE` pass. Any exotic format (e.g. fractional `modernc` with non-UTC offset,
/// leading/trailing whitespace, or unparseable text) is left unchanged so the `rowid`-indexed
/// Rust fallback can parse it via [`parse_compat_timestamp`].
fn build_sql_normalize_timestamp_expr(col: &str) -> String {
    let q = format!("\"{col}\"");
    const DT: &str = "[0-9][0-9][0-9][0-9]-[0-1][0-9]-[0-3][0-9] [0-2][0-9]:[0-5][0-9]:[0-5][0-9]";
    format!(
        r#"CASE
            WHEN typeof({q}) != 'text' OR {q} NOT LIKE '% %' THEN {q}
            WHEN {q} GLOB '{DT}+00:00'
              THEN substr({q}, 1, 10) || 'T' || substr({q}, 12)
            WHEN {q} GLOB '{DT}.*+00:00'
                 AND length({q}) > 26 AND length({q}) <= 35
                 AND substr({q}, 21, length({q}) - 26) NOT GLOB '*[^0-9]*'
              THEN substr({q}, 1, 10) || 'T' || substr({q}, 12)
            WHEN {q} GLOB '{DT}'
              THEN substr({q}, 1, 10) || 'T' || substr({q}, 12) || '+00:00'
            WHEN {q} GLOB '{DT}.*'
                 AND length({q}) > 20 AND length({q}) <= 29
                 AND substr({q}, 21) NOT GLOB '*[^0-9]*'
              THEN substr({q}, 1, 10) || 'T' || substr({q}, 12) || '+00:00'
            WHEN {q} GLOB '{DT}Z'
              THEN substr({q}, 1, 10) || 'T' || substr({q}, 12, 8) || '+00:00'
            WHEN {q} GLOB '{DT}.*Z'
                 AND length({q}) > 21 AND length({q}) <= 30
                 AND substr({q}, 21, length({q}) - 21) NOT GLOB '*[^0-9]*'
              THEN substr({q}, 1, 10) || 'T' || substr({q}, 12, length({q}) - 12) || '+00:00'
            WHEN {q} GLOB '{DT} +0000 UTC'
              THEN substr({q}, 1, 10) || 'T' || substr({q}, 12, 8) || '+00:00'
            WHEN {q} GLOB '{DT}.* +0000 UTC'
                 AND length({q}) > 30 AND length({q}) <= 39
                 AND substr({q}, 21, length({q}) - 30) NOT GLOB '*[^0-9]*'
              THEN substr({q}, 1, 10) || 'T' || substr({q}, 12, length({q}) - 21) || '+00:00'
            WHEN {q} GLOB '{DT}[+-][0-2][0-9]:[0-5][0-9]'
              THEN COALESCE(strftime('%Y-%m-%dT%H:%M:%S+00:00', {q}), {q})
            WHEN {q} GLOB '{DT}.*[+-][0-2][0-9]:[0-5][0-9]'
                 AND length({q}) > 26 AND length({q}) <= 35
                 AND substr({q}, 21, length({q}) - 26) NOT GLOB '*[^0-9]*'
              THEN COALESCE(
                strftime('%Y-%m-%dT%H:%M:%S', substr({q}, 1, 19) || substr({q}, length({q}) - 5))
                  || substr({q}, 20, length({q}) - 25)
                  || '+00:00',
                {q}
              )
            WHEN {q} GLOB '{DT} [+-][0-2][0-9][0-5][0-9]*'
                 AND (length({q}) = 25 OR substr({q}, 26, 1) = ' ')
              THEN COALESCE(
                strftime('%Y-%m-%dT%H:%M:%S+00:00', substr({q}, 1, 19) || substr({q}, 21, 3) || ':' || substr({q}, 24, 2)),
                {q}
              )
            ELSE {q}
        END"#
    )
}

/// Top-level database handle managing the SQLite pool, schema migration, and log batcher.
#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
    store: Store,
}

impl Database {
    /// Open or create a SQLite database at `path` with WAL tuning and automatic Go-compatible migration.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_internal(path, false).await
    }

    /// Open or create a SQLite database at `path` for Lux embedded mode.
    ///
    /// Skips creating the legacy `emby_user_ban_states` table and its indexes because Lux `users`
    /// (`is_disabled`, `disabled_reason`, `disabled_message`, `disabled_at`) is the sole source of
    /// truth in embedded mode.
    pub async fn open_embedded(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_internal(path, true).await
    }

    async fn open_internal(path: impl AsRef<Path>, embedded_in_lux: bool) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let dsn = format!("sqlite://{}", path.display());
        let opts = SqliteConnectOptions::from_str(&dsn)
            .map_err(|e| HexError::Config(format!("invalid sqlite dsn: {e}")))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_millis(15_000))
            .foreign_keys(false)
            .pragma("cache_size", "-8000")
            .pragma("temp_store", "MEMORY")
            .pragma("mmap_size", "134217728")
            .pragma("wal_autocheckpoint", "2000")
            .pragma("journal_size_limit", "16777216");

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await
            .map_err(|e| HexError::Other(format!("open sqlite failed: {e}")))?;

        let db = Self {
            store: Store::new(pool.clone()),
            pool,
        };
        db.migrate_with_options(embedded_in_lux).await?;
        Ok(db)
    }

    /// Alias for [`Database::open`].
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self> {
        Self::open(path).await
    }

    pub async fn open_in_memory() -> Result<Self> {
        Self::open_in_memory_internal(false).await
    }

    pub async fn open_in_memory_embedded() -> Result<Self> {
        Self::open_in_memory_internal(true).await
    }

    async fn open_in_memory_internal(embedded_in_lux: bool) -> Result<Self> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|e| HexError::Config(format!("invalid memory sqlite dsn: {e}")))?
            .busy_timeout(Duration::from_millis(15_000))
            .foreign_keys(false);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .map_err(|e| HexError::Other(format!("open memory sqlite failed: {e}")))?;
        let db = Self {
            store: Store::new(pool.clone()),
            pool,
        };
        db.migrate_with_options(embedded_in_lux).await?;
        Ok(db)
    }

    pub async fn migrate(&self) -> Result<()> {
        self.migrate_with_options(false).await
    }

    pub async fn migrate_with_options(&self, embedded_in_lux: bool) -> Result<()> {
        // Phase 1: Create any missing tables first (defer CREATE INDEX until after column migrations).
        for stmt in schema::SCHEMA_STATEMENTS {
            if embedded_in_lux && stmt.contains("emby_user_ban_states") {
                continue;
            }
            let trimmed = stmt.trim_start();
            if !trimmed.starts_with("CREATE INDEX") && !trimmed.starts_with("CREATE UNIQUE INDEX") {
                sqlx::query(*stmt).execute(&self.pool).await.map_err(|e| {
                    HexError::Other(format!("schema table migration failed: {e}\nSQL: {stmt}"))
                })?;
            }
        }

        // Seed baseline schema_migrations row (aligned with Go migration/types.go).
        let now = Utc::now().to_rfc3339();
        let _ = sqlx::query(
            "INSERT OR IGNORE INTO schema_migrations (version, name, batch, applied_at) VALUES (1, 'baseline_schema', 1, ?)",
        )
        .bind(&now)
        .execute(&self.pool)
        .await;

        // Phase 2: Upgrade legacy Go SQLite schemas (rename GORM columns, add missing columns,
        // downgrade unique shadow index, scrub legacy NULLs across ALL tables, normalize timestamps).
        self.migrate_legacy_go_schema().await?;

        // Phase 3: Create all 140+ schema indexes (including partial & unique indexes).
        for stmt in schema::SCHEMA_STATEMENTS {
            if embedded_in_lux && stmt.contains("emby_user_ban_states") {
                continue;
            }
            let trimmed = stmt.trim_start();
            if (trimmed.starts_with("CREATE INDEX") || trimmed.starts_with("CREATE UNIQUE INDEX"))
                && let Err(err) = sqlx::query(*stmt).execute(&self.pool).await
            {
                warn!(sql = *stmt, error = %err, "migration index skipped");
            }
        }

        // Phase 4: Idempotent startup backfills (compact_search_text, FTS5 trigram index,
        // normalized lowercase enum columns, playback_daily_stats, and legacy Go subscription prefs).
        self.backfill_candidate_compact_search_text().await?;
        self.ensure_resource_candidates_fts().await;
        self.normalize_lowercase_indexed_columns().await;
        self.backfill_playback_daily_stats().await?;
        self.migrate_legacy_go_subscription_prefs().await?;

        Ok(())
    }

    async fn table_columns(&self, table: &str) -> Result<HashSet<String>> {
        let sql = sqlx::AssertSqlSafe(format!(
            "SELECT cid, name FROM pragma_table_info('{table}')"
        ));
        let rows: Vec<(i64, String)> = sqlx::query_as(sql)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| HexError::Other(format!("pragma_table_info({table}) failed: {e}")))?;
        Ok(rows.into_iter().map(|(_, n)| n).collect())
    }

    async fn list_all_tables(&self) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '%_fts' AND name NOT LIKE '%_fts_%' ORDER BY name ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| HexError::Other(format!("list tables failed: {e}")))?;
        Ok(rows.into_iter().map(|(n,)| n).collect())
    }

    async fn rename_column_if_needed(
        &self,
        table: &str,
        old_col: &str,
        new_col: &str,
    ) -> Result<()> {
        let cols = self.table_columns(table).await?;
        if cols.contains(old_col) && !cols.contains(new_col) {
            let sql = sqlx::AssertSqlSafe(format!(
                "ALTER TABLE {table} RENAME COLUMN {old_col} TO {new_col}"
            ));
            sqlx::query(sql).execute(&self.pool).await.map_err(|e| {
                HexError::Other(format!(
                    "rename column {table}.{old_col} -> {new_col} failed: {e}"
                ))
            })?;
        }
        Ok(())
    }

    async fn ensure_column(
        &self,
        table: &str,
        col: &str,
        ddl_type: &str,
        cache: &mut HashMap<String, HashSet<String>>,
    ) -> Result<()> {
        if !cache.contains_key(table) {
            let cols = self.table_columns(table).await?;
            cache.insert(table.to_string(), cols);
        }
        let cols = cache.get_mut(table).expect("table cached");
        if !cols.is_empty() && !cols.contains(col) {
            let sql =
                sqlx::AssertSqlSafe(format!("ALTER TABLE {table} ADD COLUMN {col} {ddl_type}"));
            sqlx::query(sql)
                .execute(&self.pool)
                .await
                .map_err(|e| HexError::Other(format!("add column {table}.{col} failed: {e}")))?;
            cols.insert(col.to_string());
        }
        Ok(())
    }

    async fn migrate_legacy_go_schema(&self) -> Result<()> {
        // 1. Rename GORM snake_case edge-case columns (`IMDbID` -> `im_db_id`, `ED2K` -> `ed2_k`).
        self.rename_column_if_needed("media_items", "im_db_id", "imdb_id")
            .await?;
        self.rename_column_if_needed("resource_candidates", "im_db_id", "imdb_id")
            .await?;
        self.rename_column_if_needed("resource_candidates", "ed2_k", "ed2k")
            .await?;

        // 2. Add ALL missing late-added columns across Go & Rust schema iterations.
        // Note: SQLite ALTER TABLE ADD COLUMN requires constant defaults (no CURRENT_TIMESTAMP).
        const REQUIRED_COLUMNS: &[(&str, &str, &str)] = &[
            // path_pickcode & strm_*
            (
                "path_pickcode",
                "binding_generation",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "strm_task_records",
                "binding_generation",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "strm_life_event_state",
                "binding_generation",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "strm_life_event_state",
                "init_mode",
                "TEXT NOT NULL DEFAULT 'latest'",
            ),
            ("strm_life_event_state", "last_poll_at", "TEXT"),
            ("strm_life_event_state", "last_event_at", "TEXT"),
            (
                "strm_life_event_state",
                "last_error",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "strm_life_event_state",
                "consecutive_failures",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "strm_life_event_state",
                "events_processed_total",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "strm_incremental_baselines",
                "account_key",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "strm_incremental_baselines",
                "root_path",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "strm_incremental_baselines",
                "output_dir",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "strm_incremental_baselines",
                "binding_generation",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "strm_incremental_baselines",
                "cursor",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "strm_incremental_baselines",
                "root_cid",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "strm_incremental_baselines",
                "last_full_sync_at",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("strm_incremental_baselines", "snapshot_gzip", "BLOB"),
            // upload_records
            (
                "upload_records",
                "binding_generation",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("upload_records", "driver_name", "TEXT NOT NULL DEFAULT ''"),
            ("upload_records", "ed2k", "TEXT NOT NULL DEFAULT ''"),
            // organizer_records & organizer_record_metas & share_transfer_snapshots
            (
                "organizer_records",
                "pipeline_job_id",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "organizer_records",
                "current_path",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "organizer_records",
                "remote_file_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("organizer_records", "pick_code", "TEXT NOT NULL DEFAULT ''"),
            ("organizer_records", "sha1", "TEXT NOT NULL DEFAULT ''"),
            (
                "organizer_records",
                "file_size",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("organizer_records", "quality", "TEXT NOT NULL DEFAULT ''"),
            ("organizer_records", "source", "TEXT NOT NULL DEFAULT ''"),
            (
                "organizer_records",
                "video_codec",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "organizer_records",
                "manual_override",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "organizer_record_metas",
                "identity_confidence",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "organizer_record_metas",
                "review_reason",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "organizer_record_metas",
                "ambiguous_count",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "share_transfer_snapshots",
                "pipeline_job_id",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "share_transfer_snapshots",
                "receive_code",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "share_transfer_snapshots",
                "task_index",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "share_transfer_snapshots",
                "top_level_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "share_transfer_snapshots",
                "files_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "share_transfer_snapshots",
                "status",
                "TEXT NOT NULL DEFAULT 'pending'",
            ),
            (
                "share_transfer_snapshots",
                "skipped_count",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "share_transfer_snapshots",
                "pending_count",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            // media_pipeline_jobs
            (
                "media_pipeline_jobs",
                "identity_mode",
                "TEXT NOT NULL DEFAULT 'auto'",
            ),
            ("media_pipeline_jobs", "origin", "TEXT NOT NULL DEFAULT ''"),
            (
                "media_pipeline_jobs",
                "subscription_id",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "media_pipeline_jobs",
                "media_request_id",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "media_pipeline_jobs",
                "original_title",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "media_pipeline_jobs",
                "media_year",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("media_pipeline_jobs", "season_number", "INTEGER"),
            (
                "media_pipeline_jobs",
                "start_episode_number",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "media_pipeline_jobs",
                "total_episode_count",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "media_pipeline_jobs",
                "organizer_task_index",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "media_pipeline_jobs",
                "strm_task_indexes_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "media_pipeline_jobs",
                "auto_organize",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "media_pipeline_jobs",
                "auto_generate_strm",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "media_pipeline_jobs",
                "overwrite_existing",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "media_pipeline_jobs",
                "snapshot_id",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "media_pipeline_jobs",
                "error_code",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "media_pipeline_jobs",
                "error_message",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "media_pipeline_jobs",
                "attempts",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("media_pipeline_jobs", "last_attempt_at", "TEXT"),
            // media_items
            ("media_items", "imdb_id", "TEXT NOT NULL DEFAULT ''"),
            ("media_items", "douban_id", "TEXT NOT NULL DEFAULT ''"),
            (
                "media_items",
                "original_language",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "media_items",
                "origin_countries_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "media_items",
                "genre_ids_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            ("media_items", "studios_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("media_items", "aliases_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("media_items", "identity_twins_json", "TEXT"),
            ("media_items", "metadata_refreshed_at", "TEXT"),
            ("media_items", "next_refresh_at", "TEXT"),
            // subscriptions
            (
                "subscriptions",
                "selection_mode",
                "TEXT NOT NULL DEFAULT 'smart'",
            ),
            ("subscriptions", "rule_set_id", "INTEGER"),
            (
                "subscriptions",
                "smart_policy_json",
                "TEXT NOT NULL DEFAULT '{}'",
            ),
            (
                "subscriptions",
                "seasons_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "subscriptions",
                "follow_future",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "subscriptions",
                "episode_caps_json",
                "TEXT NOT NULL DEFAULT '{}'",
            ),
            (
                "subscriptions",
                "episode_floors_json",
                "TEXT NOT NULL DEFAULT '{}'",
            ),
            (
                "subscriptions",
                "episode_evidence_json",
                "TEXT NOT NULL DEFAULT '{}'",
            ),
            (
                "subscriptions",
                "target_storage_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscriptions",
                "playback_storage_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("subscriptions", "organizer_task_index", "INTEGER"),
            (
                "subscriptions",
                "strm_task_indexes_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "subscriptions",
                "delivery_order_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "subscriptions",
                "upgrade_enabled",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "subscriptions",
                "pinned_shares_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "subscriptions",
                "source_ids_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            ("subscriptions", "downloader_id", "TEXT NOT NULL DEFAULT ''"),
            (
                "subscriptions",
                "last_activity_at",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("subscriptions", "created_by", "TEXT NOT NULL DEFAULT ''"),
            ("subscriptions", "origin", "TEXT NOT NULL DEFAULT ''"),
            // subscription_wanted_items
            (
                "subscription_wanted_items",
                "in_scope",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "subscription_wanted_items",
                "air_date",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_wanted_items",
                "selection_state_json",
                "TEXT NOT NULL DEFAULT '{}'",
            ),
            ("subscription_wanted_items", "next_search_at", "TEXT"),
            (
                "subscription_wanted_items",
                "search_attempts",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("subscription_wanted_items", "current_quality_json", "TEXT"),
            (
                "subscription_wanted_items",
                "current_file_path",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_wanted_items",
                "current_storage_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_wanted_items",
                "locked_series_key",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("subscription_wanted_items", "active_attempt_id", "INTEGER"),
            (
                "subscription_wanted_items",
                "active_info_hash",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("subscription_wanted_items", "pipeline_job_id", "INTEGER"),
            (
                "subscription_wanted_items",
                "emby_synced",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("subscription_wanted_items", "grabbed_at", "TEXT"),
            ("subscription_wanted_items", "fulfilled_at", "TEXT"),
            // resource_candidates
            (
                "resource_candidates",
                "source_instance_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "source_kind",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "provider",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "category",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "external_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "subtitle",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "compact_search_text",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "detail_url",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "download_url",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "receive_code",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("resource_candidates", "sha1", "TEXT NOT NULL DEFAULT ''"),
            ("resource_candidates", "ed2k", "TEXT NOT NULL DEFAULT ''"),
            (
                "resource_candidates",
                "info_hash",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("resource_candidates", "imdb_id", "TEXT NOT NULL DEFAULT ''"),
            (
                "resource_candidates",
                "douban_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "tmdb_id",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "resource_candidates",
                "size_bytes",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("resource_candidates", "seeders", "INTEGER"),
            ("resource_candidates", "leechers", "INTEGER"),
            ("resource_candidates", "download_factor", "REAL"),
            ("resource_candidates", "hit_and_run", "INTEGER"),
            (
                "resource_candidates",
                "requires_unlock",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "resource_candidates",
                "unlock_cost",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("resource_candidates", "published_at", "TEXT"),
            (
                "resource_candidates",
                "observed_at",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "resource_candidates",
                "parsed_json",
                "TEXT NOT NULL DEFAULT '{}'",
            ),
            (
                "resource_candidates",
                "parse_version",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "resource_candidates",
                "last_seen_at",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("resource_candidates", "expires_at", "TEXT"),
            // subscription_attempts
            ("subscription_attempts", "candidate_id", "INTEGER"),
            (
                "subscription_attempts",
                "candidate_fingerprint",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "units_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "subscription_attempts",
                "delivery_method",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "owned_by_hexgate",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "subscription_attempts",
                "target_storage_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "downloader_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "info_hash",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "offline_task_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "save_path",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "selected_files_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "subscription_attempts",
                "stage_local_path",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "remote_path",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("subscription_attempts", "pipeline_job_id", "INTEGER"),
            ("subscription_attempts", "replaced_attempt_id", "INTEGER"),
            (
                "subscription_attempts",
                "last_downloaded_bytes",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("subscription_attempts", "stalled_since", "TEXT"),
            (
                "subscription_attempts",
                "upload_retry_count",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("subscription_attempts", "next_upload_retry", "TEXT"),
            (
                "subscription_attempts",
                "quality_json",
                "TEXT NOT NULL DEFAULT '{}'",
            ),
            (
                "subscription_attempts",
                "failure_reason",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "subscription_attempts",
                "blacklisted",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            // download_episode_plans & custom_pt_site_adapters
            ("download_episode_plans", "subscription_id", "INTEGER"),
            ("download_episode_plans", "attempt_id", "INTEGER"),
            ("download_episode_plans", "pipeline_job_id", "INTEGER"),
            ("download_episode_plans", "organizer_record_id", "INTEGER"),
            (
                "download_episode_plans",
                "canonical_season",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "download_episode_plans",
                "canonical_episode",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "download_episode_plans",
                "split_package_detected",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "download_episode_plans",
                "split_package_reason",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("download_episode_plans", "note", "TEXT NOT NULL DEFAULT ''"),
            (
                "custom_pt_site_adapters",
                "previous_package_json",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "custom_pt_site_adapters",
                "previous_version",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "custom_pt_site_adapters",
                "settings_json",
                "TEXT NOT NULL DEFAULT '{}'",
            ),
            // hexpool_published_files
            (
                "hexpool_published_files",
                "media_type",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "hexpool_published_files",
                "tmdb_id",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "hexpool_published_files",
                "tmdb_title",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "hexpool_published_files",
                "tmdb_year",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "hexpool_published_files",
                "season",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "hexpool_published_files",
                "episode",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "hexpool_published_files",
                "quality",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "hexpool_published_files",
                "source",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "hexpool_published_files",
                "video_codec",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "hexpool_published_files",
                "publish_origin",
                "TEXT NOT NULL DEFAULT 'strm'",
            ),
            (
                "hexpool_published_files",
                "published_at",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "hexpool_published_files",
                "enabled",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "hexpool_published_files",
                "user_disabled",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            // media_segments
            ("media_segments", "series_id", "TEXT NOT NULL DEFAULT ''"),
            ("media_segments", "series_key", "TEXT NOT NULL DEFAULT ''"),
            ("media_segments", "series_name", "TEXT NOT NULL DEFAULT ''"),
            ("media_segments", "episode_name", "TEXT NOT NULL DEFAULT ''"),
            ("media_segments", "imdb_id", "TEXT NOT NULL DEFAULT ''"),
            ("media_segments", "tmdb_id", "INTEGER NOT NULL DEFAULT 0"),
            (
                "media_segments",
                "season_number",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "media_segments",
                "episode_number",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("media_segments", "confidence", "REAL NOT NULL DEFAULT 0"),
            ("media_segments", "status", "TEXT NOT NULL DEFAULT 'ok'"),
            (
                "media_segments",
                "anomaly_reason",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("media_segments", "checked_at", "TEXT NOT NULL DEFAULT ''"),
            // emby_shadow_episodes & emby_playback_sessions
            (
                "emby_shadow_episodes",
                "series_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_shadow_episodes",
                "series_name",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("emby_shadow_episodes", "path", "TEXT NOT NULL DEFAULT ''"),
            ("emby_shadow_episodes", "emby_date_created", "TEXT"),
            ("emby_shadow_episodes", "emby_date_last_saved", "TEXT"),
            (
                "emby_shadow_episodes",
                "seen_at",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_playback_sessions",
                "emby_user_name",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_playback_sessions",
                "source",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_playback_sessions",
                "driver",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("emby_playback_sessions", "ip", "TEXT NOT NULL DEFAULT ''"),
            (
                "emby_playback_sessions",
                "network",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_playback_sessions",
                "location",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_playback_sessions",
                "client",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_playback_sessions",
                "device",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_playback_sessions",
                "started_at",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("emby_playback_sessions", "ended_at", "TEXT"),
            (
                "emby_playback_sessions",
                "duration_seconds",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "emby_playback_sessions",
                "last_progress_percent",
                "REAL NOT NULL DEFAULT 0",
            ),
            // emby_user_accounts
            (
                "emby_user_accounts",
                "display_name",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("emby_user_accounts", "email", "TEXT NOT NULL DEFAULT ''"),
            (
                "emby_user_accounts",
                "avatar_url",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("emby_user_accounts", "theme", "TEXT NOT NULL DEFAULT ''"),
            ("emby_user_accounts", "ui_theme", "TEXT NOT NULL DEFAULT ''"),
            ("emby_user_accounts", "role", "TEXT NOT NULL DEFAULT 'user'"),
            (
                "emby_user_accounts",
                "enabled",
                "INTEGER NOT NULL DEFAULT 1",
            ),
            ("emby_user_accounts", "expires_at", "TEXT"),
            (
                "emby_user_accounts",
                "never_expires",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "emby_user_accounts",
                "ip_threshold",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "emby_user_accounts",
                "inviter_emby_user_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("emby_user_accounts", "cookie", "TEXT NOT NULL DEFAULT ''"),
            (
                "emby_user_accounts",
                "account_name",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_user_accounts",
                "account_user_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_user_accounts",
                "account_user_name",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("emby_user_accounts", "bound_at", "TEXT"),
            ("emby_user_accounts", "last_login_at", "TEXT"),
            // emby_invites
            ("emby_invites", "token_hash", "TEXT NOT NULL DEFAULT ''"),
            ("emby_invites", "token_prefix", "TEXT NOT NULL DEFAULT ''"),
            ("emby_invites", "group_id", "TEXT NOT NULL DEFAULT ''"),
            (
                "emby_invites",
                "library_scope",
                "TEXT NOT NULL DEFAULT 'all'",
            ),
            (
                "emby_invites",
                "allowed_library_ids_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "emby_invites",
                "allowed_library_names_json",
                "TEXT NOT NULL DEFAULT '[]'",
            ),
            (
                "emby_invites",
                "account_valid_days",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("emby_invites", "account_expiry_date", "TEXT"),
            (
                "emby_invites",
                "inviter_emby_user_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_invites",
                "invitee_emby_user_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "emby_invites",
                "invitee_emby_user_name",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("emby_invites", "note", "TEXT NOT NULL DEFAULT ''"),
            ("emby_invites", "is_active", "INTEGER NOT NULL DEFAULT 1"),
            ("emby_invites", "created_by", "TEXT NOT NULL DEFAULT ''"),
            ("emby_invites", "used_at", "TEXT"),
            // media_request_votes (ADR-059 pluggable quota charge receipts)
            (
                "media_request_votes",
                "charge_receipt_id",
                "TEXT NOT NULL DEFAULT ''",
            ),
            (
                "media_request_votes",
                "charge_status",
                "TEXT NOT NULL DEFAULT ''",
            ),
            // ip_location_cache & system_logs
            ("ip_location_cache", "provider", "TEXT NOT NULL DEFAULT ''"),
            ("ip_location_cache", "location", "TEXT NOT NULL DEFAULT ''"),
            ("ip_location_cache", "district", "TEXT NOT NULL DEFAULT ''"),
            ("ip_location_cache", "street", "TEXT NOT NULL DEFAULT ''"),
            ("ip_location_cache", "isp", "TEXT NOT NULL DEFAULT ''"),
            ("ip_location_cache", "latitude", "REAL"),
            ("ip_location_cache", "longitude", "REAL"),
            ("ip_location_cache", "formatted", "TEXT NOT NULL DEFAULT ''"),
            ("ip_location_cache", "uploaded_at", "TEXT"),
            (
                "ip_location_cache",
                "expires_at",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("system_logs", "metadata", "TEXT NOT NULL DEFAULT ''"),
        ];
        let mut col_cache: HashMap<String, HashSet<String>> = HashMap::new();
        for (table, col, ddl) in REQUIRED_COLUMNS {
            self.ensure_column(table, col, ddl, &mut col_cache).await?;
        }

        // 3. Downgrade legacy unique idx_emby_shadow_episode_item so non-unique index can be created.
        let is_unique: Option<(i64,)> = sqlx::query_as(
            "SELECT \"unique\" FROM pragma_index_list('emby_shadow_episodes') WHERE name = 'idx_emby_shadow_episode_item'",
        )
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        if matches!(is_unique, Some((1,))) {
            let _ = sqlx::query("DROP INDEX IF EXISTS idx_emby_shadow_episode_item")
                .execute(&self.pool)
                .await;
        }

        // 4. Scrub legacy NULL values across ALL 73+ tables (even when Go GORM declared `notnull = 0`!),
        // while preserving NULL in legitimately nullable business time/pointer columns and BLOBs.
        let all_tables = self.list_all_tables().await?;
        let mut table_col_map: HashMap<String, HashSet<String>> =
            HashMap::with_capacity(all_tables.len());
        for table in &all_tables {
            let pragma_sql = sqlx::AssertSqlSafe(format!(
                "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('{table}')"
            ));
            let info: Vec<(String, String, i64, Option<String>, i64)> = sqlx::query_as(pragma_sql)
                .fetch_all(&self.pool)
                .await
                .unwrap_or_default();

            let mut existing_cols = HashSet::with_capacity(info.len());
            let mut scrub_cols: Vec<(String, &'static str)> = Vec::new();
            for (col, col_type, notnull, dflt, pk) in info {
                existing_cols.insert(col.clone());
                if pk > 0 {
                    continue;
                }
                let ty = col_type.to_ascii_uppercase();
                if ty.contains("BLOB") {
                    continue;
                }
                if notnull == 0 && is_nullable_business_column(table, &col) {
                    continue;
                }
                let fallback: &'static str = if ty.contains("INT")
                    || ty.contains("REAL")
                    || ty.contains("NUM")
                    || ty.contains("FLOAT")
                    || ty.contains("DOUBLE")
                    || ty.contains("BOOL")
                    || ty.contains("DECIMAL")
                {
                    if dflt.as_deref().is_some_and(|d| {
                        let t = d.trim();
                        t == "1" || t.eq_ignore_ascii_case("true")
                    }) {
                        "1"
                    } else {
                        "0"
                    }
                } else if is_non_null_timestamp_column(table, &col)
                    || dflt
                        .as_deref()
                        .is_some_and(|d| d.to_ascii_uppercase().contains("CURRENT_TIMESTAMP"))
                {
                    "strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now')"
                } else {
                    "''"
                };
                scrub_cols.push((col, fallback));
            }
            table_col_map.insert(table.clone(), existing_cols);

            if scrub_cols.is_empty() {
                continue;
            }

            // Single-pass UPDATE per table touching only rows with at least one NULL column.
            let set_clause = scrub_cols
                .iter()
                .map(|(c, fb)| format!("\"{c}\" = COALESCE(\"{c}\", {fb})"))
                .collect::<Vec<_>>()
                .join(", ");
            let where_clause = scrub_cols
                .iter()
                .map(|(c, _)| format!("\"{c}\" IS NULL"))
                .collect::<Vec<_>>()
                .join(" OR ");
            let batch_sql = sqlx::AssertSqlSafe(format!(
                "UPDATE \"{table}\" SET {set_clause} WHERE {where_clause}"
            ));
            if sqlx::query(batch_sql).execute(&self.pool).await.is_err() {
                // Fallback to per-column scrubbing if a UNIQUE constraint rejected one column.
                for (col, fb) in scrub_cols {
                    let single_sql = sqlx::AssertSqlSafe(format!(
                        "UPDATE \"{table}\" SET \"{col}\" = {fb} WHERE \"{col}\" IS NULL"
                    ));
                    let _ = sqlx::query(single_sql).execute(&self.pool).await;
                }
            }
        }

        // 5. Normalize legacy Go & pure-Go modernc space-formatted timestamps
        // (e.g. "2026-12-20 07:45:13.158525836+00:00", "2026-01-01 12:00:00 +0800 CST",
        // or "2026-12-25 23:59:59+08:00") to UTC RFC3339 across all time-compared columns.
        // Groups all timestamp columns per table into ONE set-based SQL UPDATE (O(N)), with a
        // `rowid`-indexed (O(log N) B-Tree lookup) Rust fallback for exotic formats.
        const TIMESTAMP_TABLE_COLS: &[(&str, &[&str])] = &[
            ("remote_dir_cache", &["updated_at"]),
            ("remote_folder_cache", &["updated_at"]),
            ("remote_file_dir_cache", &["updated_at"]),
            ("remote_file_cache", &["updated_at"]),
            ("binding_generation_states", &["updated_at"]),
            (
                "pending_deletions",
                &["purge_after", "created_at", "updated_at"],
            ),
            (
                "emby_invites",
                &["expires_at", "used_at", "created_at", "updated_at"],
            ),
            (
                "emby_user_accounts",
                &[
                    "expires_at",
                    "bound_at",
                    "last_login_at",
                    "created_at",
                    "updated_at",
                ],
            ),
            ("emby_user_ban_states", &["cleared_at", "updated_at"]),
            ("pending_deletions", &["purge_after"]),
            ("playback_stat_dedupes", &["expires_at"]),
            ("download_episode_claims", &["expires_at"]),
            ("ip_location_cache", &["expires_at", "uploaded_at"]),
            ("media_items", &["metadata_refreshed_at", "next_refresh_at"]),
            ("subscriptions", &["last_activity_at"]),
            (
                "subscription_wanted_items",
                &["next_search_at", "grabbed_at", "fulfilled_at"],
            ),
            (
                "subscription_attempts",
                &["stalled_since", "next_upload_retry"],
            ),
            (
                "resource_candidates",
                &[
                    "published_at",
                    "observed_at",
                    "expires_at",
                    "last_seen_at",
                    "created_at",
                    "updated_at",
                ],
            ),
            ("subscription_share_list_cache", &["expires_at"]),
            ("subscription_share_skips", &["expires_at"]),
            ("share_transfer_snapshots", &["created_at", "updated_at"]),
            (
                "media_pipeline_jobs",
                &["last_attempt_at", "created_at", "updated_at"],
            ),
            ("media_segments", &["checked_at", "updated_at"]),
            ("segment_backfill_queue", &["next_retry_at", "updated_at"]),
            (
                "segment_source_circuit_state",
                &[
                    "open_until",
                    "last_failure_at",
                    "last_success_at",
                    "updated_at",
                ],
            ),
            (
                "log_anomaly_throttle",
                &[
                    "first_seen_at",
                    "last_seen_at",
                    "last_notified_at",
                    "cooldown_until",
                    "updated_at",
                ],
            ),
            ("emby_playback_sessions", &["started_at", "ended_at"]),
            ("system_logs", &["created_at"]),
            ("api_request_logs", &["created_at"]),
            ("transfer_logs", &["created_at"]),
            ("upload_records", &["created_at"]),
            (
                "strm_task_records",
                &["started_at", "completed_at", "created_at"],
            ),
            ("strm_life_event_state", &["last_poll_at", "last_event_at"]),
            ("strm_life_event_processed", &["processed_at"]),
            (
                "strm_incremental_baselines",
                &["last_full_sync_at", "updated_at"],
            ),
            ("path_pickcode", &["updated_at"]),
            ("emby_path_cache", &["updated_at"]),
            ("subscription_activities", &["created_at", "updated_at"]),
            (
                "hexpool_published_files",
                &["published_at", "created_at", "updated_at"],
            ),
            ("hexpool_transfer_logs", &["created_at"]),
            ("emby_risk_events", &["created_at"]),
            (
                "emby_shadow_episodes",
                &[
                    "seen_at",
                    "emby_date_created",
                    "emby_date_last_saved",
                    "created_at",
                    "updated_at",
                ],
            ),
            ("emby_shadow_sync_state", &["last_synced"]),
            (
                "movie_search_schedules",
                &["next_search_at", "last_searched_at", "last_rescheduled_at"],
            ),
            (
                "subscription_schedule_obligations",
                &["air_at", "previous_air_at", "last_rescheduled_at"],
            ),
        ];

        let ts_norm_start = Instant::now();
        let mut normalized_tables = 0usize;
        let mut normalized_rows = 0u64;

        for (table, cols) in TIMESTAMP_TABLE_COLS {
            let Some(existing_cols) = table_col_map.get(*table) else {
                continue;
            };
            let active_cols: Vec<&str> = cols
                .iter()
                .copied()
                .filter(|c| existing_cols.contains(*c))
                .collect();
            if active_cols.is_empty() {
                continue;
            }

            let space_where = active_cols
                .iter()
                .map(|c| {
                    format!(
                        "(\"{c}\" IS NOT NULL AND typeof(\"{c}\") = 'text' AND \"{c}\" LIKE '% %')"
                    )
                })
                .collect::<Vec<_>>()
                .join(" OR ");
            let probe_sql = format!("SELECT 1 FROM \"{table}\" WHERE {space_where} LIMIT 1");
            let has_space: Option<(i64,)> = sqlx::query_as(sqlx::AssertSqlSafe(probe_sql.as_str()))
                .fetch_optional(&self.pool)
                .await
                .ok()
                .flatten();
            if has_space.is_none() {
                continue;
            }

            let mut table_touched = false;

            // Step 5.1: Single-pass set-based SQL UPDATE covering all timestamp columns of `table`.
            let set_clause = active_cols
                .iter()
                .map(|c| format!("\"{c}\" = {}", build_sql_normalize_timestamp_expr(c)))
                .collect::<Vec<_>>()
                .join(", ");
            let set_update_sql = sqlx::AssertSqlSafe(format!(
                "UPDATE \"{table}\" SET {set_clause} WHERE {space_where}"
            ));
            match sqlx::query(set_update_sql).execute(&self.pool).await {
                Ok(res) if res.rows_affected() > 0 => {
                    table_touched = true;
                    normalized_rows += res.rows_affected();
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(table = *table, error = %err, "set-based timestamp normalization failed; falling back to rowid pass");
                }
            }

            // Step 5.2: Re-probe whether any exotic space-formatted timestamps remain (e.g.
            // fractional pure-Go modernc with non-UTC offset or leading/trailing whitespace).
            let remaining: Option<(i64,)> = sqlx::query_as(sqlx::AssertSqlSafe(probe_sql.as_str()))
                .fetch_optional(&self.pool)
                .await
                .ok()
                .flatten();
            if remaining.is_some() {
                let select_cols = active_cols
                    .iter()
                    .map(|c| {
                        format!(
                            "CASE WHEN typeof(\"{c}\") = 'text' AND \"{c}\" LIKE '% %' THEN \"{c}\" ELSE NULL END"
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let select_sql = sqlx::AssertSqlSafe(format!(
                    "SELECT rowid, {select_cols} FROM \"{table}\" WHERE {space_where}"
                ));
                if let Ok(rows) = sqlx::query(select_sql).fetch_all(&self.pool).await
                    && !rows.is_empty()
                {
                    let mut pending_updates: Vec<(i64, Vec<Option<String>>)> = Vec::new();
                    for row in rows {
                        let Ok(rowid) = row.try_get::<i64, _>(0) else {
                            continue;
                        };
                        let mut col_updates: Vec<Option<String>> =
                            Vec::with_capacity(active_cols.len());
                        let mut changed = false;
                        for idx in 0..active_cols.len() {
                            let raw: Option<String> = row.try_get(idx + 1).ok().flatten();
                            if let Some(raw_ts) = raw
                                && let Some(dt) = parse_compat_timestamp(&raw_ts)
                            {
                                col_updates.push(Some(dt.to_rfc3339()));
                                changed = true;
                            } else {
                                col_updates.push(None);
                            }
                        }
                        if changed {
                            pending_updates.push((rowid, col_updates));
                        }
                    }

                    if !pending_updates.is_empty()
                        && let Ok(mut tx) = self.store.begin_immediate().await
                    {
                        let update_set = active_cols
                            .iter()
                            .map(|c| format!("\"{c}\" = COALESCE(?, \"{c}\")"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let update_sql_str =
                            format!("UPDATE \"{table}\" SET {update_set} WHERE rowid = ?");
                        let mut fallback_rows = 0u64;
                        for (rowid, col_updates) in pending_updates {
                            let mut q = sqlx::query(sqlx::AssertSqlSafe(update_sql_str.as_str()));
                            for val in col_updates {
                                q = q.bind(val);
                            }
                            q = q.bind(rowid);
                            if let Ok(res) = q.execute(&mut *tx).await {
                                fallback_rows += res.rows_affected();
                            }
                        }
                        let _ = tx.commit().await;
                        if fallback_rows > 0 {
                            table_touched = true;
                            normalized_rows += fallback_rows;
                        }
                    }
                }
            }

            if table_touched {
                normalized_tables += 1;
            }
        }

        if normalized_tables > 0 {
            info!(
                tables = normalized_tables,
                rows = normalized_rows,
                elapsed_ms = ts_norm_start.elapsed().as_millis() as u64,
                "normalized legacy space-formatted timestamps to UTC RFC3339"
            );
        }

        Ok(())
    }

    /// Idempotently backfill `resource_candidates.compact_search_text` for legacy rows on startup.
    async fn backfill_candidate_compact_search_text(&self) -> Result<()> {
        let probe: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM resource_candidates WHERE compact_search_text = '' AND (TRIM(title) <> '' OR TRIM(subtitle) <> '') LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        if probe.is_none() {
            return Ok(());
        }
        const COMPACT_TITLE: &str = "REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(LOWER(TRIM(title)), '.', ''), '_', ''), '-', ''), ':', ''), '：', ''), '/', ''), ' ', ''), CHAR(9), '')";
        const COMPACT_SUB: &str = "REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(LOWER(TRIM(subtitle)), '.', ''), '_', ''), '-', ''), ':', ''), '：', ''), '/', ''), ' ', ''), CHAR(9), '')";
        let sql = sqlx::AssertSqlSafe(format!(
            r#"UPDATE resource_candidates
               SET compact_search_text = CASE
                 WHEN {COMPACT_TITLE} <> '' AND {COMPACT_SUB} <> '' THEN {COMPACT_TITLE} || CHAR(10) || {COMPACT_SUB}
                 WHEN {COMPACT_TITLE} <> '' THEN {COMPACT_TITLE}
                 ELSE {COMPACT_SUB}
               END
               WHERE compact_search_text = ''
                 AND ({COMPACT_TITLE} <> '' OR {COMPACT_SUB} <> '')"#
        ));
        sqlx::query(sql)
            .execute(&self.pool)
            .await
            .map_err(|e| HexError::Other(format!("backfill compact_search_text failed: {e}")))?;
        Ok(())
    }

    /// Create and synchronize the FTS5 trigram virtual table for `resource_candidates(compact_search_text)`.
    /// Falls back cleanly to `LIKE` if SQLite was compiled without FTS5.
    async fn ensure_resource_candidates_fts(&self) {
        let existed: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'resource_candidates_fts' LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();

        let fts_stmts = [
            "CREATE VIRTUAL TABLE IF NOT EXISTS resource_candidates_fts USING fts5(
                compact_search_text,
                content='resource_candidates',
                content_rowid='id',
                tokenize='trigram'
            )",
            "CREATE TRIGGER IF NOT EXISTS resource_candidates_fts_ai AFTER INSERT ON resource_candidates BEGIN
                INSERT INTO resource_candidates_fts(rowid, compact_search_text) VALUES (new.id, new.compact_search_text);
            END",
            "CREATE TRIGGER IF NOT EXISTS resource_candidates_fts_ad AFTER DELETE ON resource_candidates BEGIN
                INSERT INTO resource_candidates_fts(resource_candidates_fts, rowid, compact_search_text) VALUES ('delete', old.id, old.compact_search_text);
            END",
            "CREATE TRIGGER IF NOT EXISTS resource_candidates_fts_au AFTER UPDATE OF compact_search_text ON resource_candidates BEGIN
                INSERT INTO resource_candidates_fts(resource_candidates_fts, rowid, compact_search_text) VALUES ('delete', old.id, old.compact_search_text);
                INSERT INTO resource_candidates_fts(rowid, compact_search_text) VALUES (new.id, new.compact_search_text);
            END",
        ];

        let mut fts_ok = true;
        for stmt in fts_stmts {
            if let Err(err) = sqlx::query(stmt).execute(&self.pool).await {
                warn!(error = %err, "resource_candidates FTS5 trigram setup skipped; falling back to LIKE");
                fts_ok = false;
                break;
            }
        }

        if fts_ok && existed.is_none() {
            let has_rows: Option<(i64,)> =
                sqlx::query_as("SELECT 1 FROM resource_candidates LIMIT 1")
                    .fetch_optional(&self.pool)
                    .await
                    .ok()
                    .flatten();
            if has_rows.is_some()
                && let Err(err) = sqlx::query(
                    "INSERT INTO resource_candidates_fts(resource_candidates_fts) VALUES('rebuild')",
                )
                .execute(&self.pool)
                .await
            {
                warn!(error = %err, "resource_candidates FTS5 initial rebuild failed; falling back to LIKE");
                fts_ok = false;
            }
        }

        self.store.set_candidates_fts_enabled(fts_ok);
    }

    /// Idempotently lowercase any legacy mixed-case `system_logs.category` or `media_requests.kind`
    /// rows so queries can compare directly against indexed columns without `LOWER(...)` wrappers.
    async fn normalize_lowercase_indexed_columns(&self) {
        if let Ok(Some(_)) = sqlx::query_as::<_, (i64,)>(
            "SELECT 1 FROM system_logs WHERE category <> LOWER(TRIM(category)) LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
            && let Err(err) = sqlx::query(
                "UPDATE system_logs SET category = LOWER(TRIM(category)) WHERE category <> LOWER(TRIM(category))",
            )
            .execute(&self.pool)
            .await
        {
            warn!(error = %err, "failed to normalize legacy system_logs.category casing");
        }

        if let Ok(Some(_)) = sqlx::query_as::<_, (i64,)>(
            "SELECT 1 FROM media_requests WHERE kind <> LOWER(TRIM(kind)) LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
            && let Err(err) = sqlx::query(
                "UPDATE media_requests SET kind = LOWER(TRIM(kind)) WHERE kind <> LOWER(TRIM(kind))",
            )
            .execute(&self.pool)
            .await
        {
            warn!(error = %err, "failed to normalize legacy media_requests.kind casing");
        }
    }

    /// Idempotently backfill `playback_daily_stats` from historical `emby_playback_sessions`
    /// and `system_logs` when `playback_daily_stats` is currently empty.
    async fn backfill_playback_daily_stats(&self) -> Result<()> {
        let probe: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM playback_daily_stats LIMIT 1")
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten();
        if probe.is_some() {
            return Ok(());
        }

        let mut session_counts: HashMap<String, i64> = HashMap::new();
        let sess_rows: Vec<(String,)> =
            sqlx::query_as("SELECT started_at FROM emby_playback_sessions WHERE started_at <> ''")
                .fetch_all(&self.pool)
                .await
                .unwrap_or_default();
        for (raw_ts,) in sess_rows {
            if let Some(dt) = parse_compat_timestamp(&raw_ts) {
                let d = dt.with_timezone(&Local).format("%Y-%m-%d").to_string();
                *session_counts.entry(d).or_insert(0) += 1;
            }
        }

        let mut log_counts: HashMap<String, i64> = HashMap::new();
        let log_rows: Vec<(String,)> = sqlx::query_as(
            r#"SELECT created_at FROM system_logs
               WHERE category = 'playback'
                 AND (message LIKE '播放 (开始)%' OR metadata LIKE '%"action":"playback.start"%')"#,
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for (raw_ts,) in log_rows {
            if let Some(dt) = parse_compat_timestamp(&raw_ts) {
                let d = dt.with_timezone(&Local).format("%Y-%m-%d").to_string();
                *log_counts.entry(d).or_insert(0) += 1;
            }
        }

        let mut merged = session_counts;
        for (d, c) in log_counts {
            let entry = merged.entry(d).or_insert(0);
            if c > *entry {
                *entry = c;
            }
        }
        if merged.is_empty() {
            return Ok(());
        }

        let now = Utc::now().to_rfc3339();
        let mut pairs: Vec<(String, i64)> = merged.into_iter().filter(|(_, c)| *c > 0).collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut tx = self.store.begin_immediate().await?;
        for (date, count) in pairs {
            sqlx::query(
                "INSERT OR IGNORE INTO playback_daily_stats (date, count, updated_at) VALUES (?, ?, ?)",
            )
            .bind(&date)
            .bind(count)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(format!("backfill playback_daily_stats failed: {e}")))?;
        }
        tx.commit().await.map_err(|e| {
            HexError::Other(format!("commit playback_daily_stats backfill failed: {e}"))
        })?;
        Ok(())
    }

    /// Idempotently migrate legacy Go subscription & wanted JSON columns (when present on a
    /// Go-originated SQLite DB) into Rust `user_preferences` via `INSERT OR IGNORE` so existing
    /// Rust preferences are never overwritten.
    async fn migrate_legacy_go_subscription_prefs(&self) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let sub_cols = self
            .table_columns("subscriptions")
            .await
            .unwrap_or_default();
        let has_sub_legacy = [
            "smart_policy_json",
            "delivery_order_json",
            "pinned_shares_json",
            "episode_caps_json",
            "episode_floors_json",
            "episode_evidence_json",
        ]
        .iter()
        .any(|c| sub_cols.contains(*c));

        if has_sub_legacy {
            let sel = |c: &str| {
                if sub_cols.contains(c) {
                    format!("COALESCE(\"{c}\", '')")
                } else {
                    "''".to_owned()
                }
            };
            let sql = sqlx::AssertSqlSafe(format!(
                "SELECT id, {}, {}, {}, {}, {}, {} FROM subscriptions",
                sel("smart_policy_json"),
                sel("delivery_order_json"),
                sel("pinned_shares_json"),
                sel("episode_caps_json"),
                sel("episode_floors_json"),
                sel("episode_evidence_json"),
            ));
            if let Ok(rows) = sqlx::query(sql).fetch_all(&self.pool).await {
                for row in rows {
                    let Ok(sub_id) = row.try_get::<i64, _>(0) else {
                        continue;
                    };
                    let smart_json: String = row.try_get(1).unwrap_or_default();
                    let order_json: String = row.try_get(2).unwrap_or_default();
                    let pinned_json: String = row.try_get(3).unwrap_or_default();
                    let caps_json: String = row.try_get(4).unwrap_or_default();
                    let floors_json: String = row.try_get(5).unwrap_or_default();
                    let evidence_json: String = row.try_get(6).unwrap_or_default();

                    let non_empty_obj = |s: &str| {
                        let t = s.trim();
                        !t.is_empty() && t != "{}" && t != "null"
                    };
                    let non_empty_arr = |s: &str| {
                        let t = s.trim();
                        !t.is_empty() && t != "[]" && t != "null"
                    };

                    if non_empty_obj(&smart_json) {
                        let _ = sqlx::query(
                            "INSERT OR IGNORE INTO user_preferences (user_key, pref_key, value_json, updated_at) VALUES ('sub_smart_memory', ?, ?, ?)",
                        )
                        .bind(sub_id.to_string())
                        .bind(smart_json.trim())
                        .bind(&now)
                        .execute(&self.pool)
                        .await;
                    }
                    if non_empty_arr(&order_json) {
                        let _ = sqlx::query(
                            "INSERT OR IGNORE INTO user_preferences (user_key, pref_key, value_json, updated_at) VALUES ('sub_delivery_order', ?, ?, ?)",
                        )
                        .bind(sub_id.to_string())
                        .bind(order_json.trim())
                        .bind(&now)
                        .execute(&self.pool)
                        .await;
                    }
                    if non_empty_arr(&pinned_json) {
                        let _ = sqlx::query(
                            "INSERT OR IGNORE INTO user_preferences (user_key, pref_key, value_json, updated_at) VALUES ('__subscription_meta__', ?, ?, ?)",
                        )
                        .bind(format!("sub:{sub_id}:pinned_shares"))
                        .bind(pinned_json.trim())
                        .bind(&now)
                        .execute(&self.pool)
                        .await;
                    }
                    if non_empty_obj(&caps_json)
                        || non_empty_obj(&floors_json)
                        || non_empty_obj(&evidence_json)
                    {
                        let mut meta = serde_json::Map::new();
                        if non_empty_obj(&floors_json)
                            && let Ok(v) =
                                serde_json::from_str::<serde_json::Value>(floors_json.trim())
                        {
                            meta.insert("episode_floors".into(), v);
                        }
                        if non_empty_obj(&caps_json)
                            && let Ok(v) =
                                serde_json::from_str::<serde_json::Value>(caps_json.trim())
                        {
                            meta.insert("episode_caps".into(), v);
                        }
                        if non_empty_obj(&evidence_json)
                            && let Ok(v) =
                                serde_json::from_str::<serde_json::Value>(evidence_json.trim())
                        {
                            meta.insert("episode_evidence".into(), v);
                        }
                        if !meta.is_empty()
                            && let Ok(encoded) =
                                serde_json::to_string(&serde_json::Value::Object(meta))
                        {
                            let _ = sqlx::query(
                                "INSERT OR IGNORE INTO user_preferences (user_key, pref_key, value_json, updated_at) VALUES ('__subscription_meta__', ?, ?, ?)",
                            )
                            .bind(format!("sub:{sub_id}:gap_meta"))
                            .bind(&encoded)
                            .bind(&now)
                            .execute(&self.pool)
                            .await;
                        }
                    }
                }
            }
        }

        let wanted_cols = self
            .table_columns("subscription_wanted_items")
            .await
            .unwrap_or_default();
        let has_wanted_legacy = [
            "selection_state_json",
            "current_quality_json",
            "locked_series_key",
            "active_attempt_id",
            "pipeline_job_id",
        ]
        .iter()
        .any(|c| wanted_cols.contains(*c));

        if has_wanted_legacy {
            let sel_text = |c: &str| {
                if wanted_cols.contains(c) {
                    format!("COALESCE(\"{c}\", '')")
                } else {
                    "''".to_owned()
                }
            };
            let sel_int = |c: &str| {
                if wanted_cols.contains(c) {
                    format!("COALESCE(\"{c}\", 0)")
                } else {
                    "0".to_owned()
                }
            };
            let sql = sqlx::AssertSqlSafe(format!(
                "SELECT id, {}, {}, {}, {}, {} FROM subscription_wanted_items",
                sel_text("selection_state_json"),
                sel_text("current_quality_json"),
                sel_text("locked_series_key"),
                sel_int("active_attempt_id"),
                sel_int("pipeline_job_id"),
            ));
            if let Ok(rows) = sqlx::query(sql).fetch_all(&self.pool).await {
                for row in rows {
                    let Ok(wid) = row.try_get::<i64, _>(0) else {
                        continue;
                    };
                    let state_json: String = row.try_get(1).unwrap_or_default();
                    let quality_json: String = row.try_get(2).unwrap_or_default();
                    let locked_sk: String = row.try_get(3).unwrap_or_default();
                    let active_att_id: i64 = row.try_get(4).unwrap_or(0);
                    let pipe_job_id: i64 = row.try_get(5).unwrap_or(0);

                    let mut obj = match serde_json::from_str::<serde_json::Value>(state_json.trim())
                    {
                        Ok(serde_json::Value::Object(m)) => m,
                        _ => serde_json::Map::new(),
                    };
                    if !quality_json.trim().is_empty()
                        && quality_json.trim() != "{}"
                        && quality_json.trim() != "null"
                        && !obj.contains_key("current_quality")
                        && let Ok(qv) =
                            serde_json::from_str::<serde_json::Value>(quality_json.trim())
                    {
                        obj.insert("current_quality".into(), qv);
                    }
                    if !locked_sk.trim().is_empty() && !obj.contains_key("locked_series_key") {
                        obj.insert(
                            "locked_series_key".into(),
                            serde_json::Value::String(locked_sk.trim().to_owned()),
                        );
                    }
                    if active_att_id > 0 && !obj.contains_key("active_attempt_id") {
                        obj.insert(
                            "active_attempt_id".into(),
                            serde_json::Value::Number(active_att_id.into()),
                        );
                    }
                    if pipe_job_id > 0 && !obj.contains_key("pipeline_job_id") {
                        obj.insert(
                            "pipeline_job_id".into(),
                            serde_json::Value::Number(pipe_job_id.into()),
                        );
                    }
                    if !obj.is_empty()
                        && let Ok(encoded) = serde_json::to_string(&serde_json::Value::Object(obj))
                    {
                        let _ = sqlx::query(
                            "INSERT OR IGNORE INTO user_preferences (user_key, pref_key, value_json, updated_at) VALUES ('__subscription_meta__', ?, ?, ?)",
                        )
                        .bind(format!("wanted:{wid}:state"))
                        .bind(&encoded)
                        .bind(&now)
                        .execute(&self.pool)
                        .await;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub fn store(&self) -> Store {
        self.store.clone()
    }

    pub fn spawn_log_batcher(&self) -> LogBatcher {
        LogBatcher::spawn(self.store.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn full_schema_migrates_and_crud_works() {
        let db = Database::open_in_memory().await.expect("open in-memory db");
        let store = db.store();

        // 1. Binding generation & PathPickCode batch upsert
        let gen1 = store
            .bump_binding_generation("115:primary", "uid-123", "/Media", "initial bind")
            .await
            .unwrap();
        assert_eq!(gen1, 1);
        store
            .upsert_path_pickcodes_batch(
                &[
                    ("/Media/Movies/Test.mkv".into(), "pc_abc123".into()),
                    ("/Media/TV/S01E01.mkv".into(), "pc_def456".into()),
                ],
                gen1,
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .get_pickcode_by_path("/Media/Movies/Test.mkv", gen1)
                .await
                .unwrap(),
            Some("pc_abc123".into())
        );
        assert_eq!(
            store.get_path_by_pickcode("pc_def456").await.unwrap(),
            Some("/Media/TV/S01E01.mkv".into())
        );

        // Legacy binding_generation=0 row and `files` table fallback both work
        sqlx::query("INSERT INTO path_pickcode (path, pick_code, binding_generation) VALUES ('/Legacy/a.mkv', 'pc_legacy', 0)")
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(
            store
                .get_pickcode_by_path("/Legacy/a.mkv", 5)
                .await
                .unwrap(),
            Some("pc_legacy".into())
        );
        store
            .upsert_file(&FileRow {
                fid: "fid_99".into(),
                path: "/FilesTable/b.mkv".into(),
                pick_code: "pc_from_files".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .get_pickcode_by_path("/FilesTable/b.mkv", 5)
                .await
                .unwrap(),
            Some("pc_from_files".into())
        );

        // 2. Life-event idempotent dedupe + reset clears baselines too
        assert!(
            store
                .mark_life_event_processed("115:primary", "ev-1", "upload", "fid-1", "a.mkv")
                .await
                .unwrap()
        );
        assert!(
            !store
                .mark_life_event_processed("115:primary", "ev-1", "upload", "fid-1", "a.mkv")
                .await
                .unwrap()
        );
        store
            .save_strm_baseline(&StrmIncrementalBaselineRow {
                task_key: "task-1".into(),
                account_key: "115:primary".into(),
                root_path: "/Media".into(),
                output_dir: "/strm".into(),
                binding_generation: 1,
                cursor: "cur-1".into(),
                root_cid: "0".into(),
                last_full_sync_at: Utc::now().to_rfc3339(),
                snapshot_gzip: None,
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store.reset_life_event_state("115:primary").await.unwrap();
        assert!(store.get_strm_baseline("task-1").await.unwrap().is_none());

        // 3. Atomic episode claim lock (single + batch all_or_nothing + bind_attempt + release)
        assert!(
            store
                .try_claim_episode("tmdb:1399:s1", 1, 1, "t1", "pt", "sub", None)
                .await
                .unwrap()
        );
        assert!(
            !store
                .try_claim_episode("tmdb:1399:s1", 1, 1, "t2", "tg", "sub", None)
                .await
                .unwrap()
        );
        let (acq, conflicts) = store
            .acquire_episode_claims_batch(
                &[
                    DownloadEpisodeClaimInput {
                        scope_key: "tmdb:1399:s1".into(),
                        episode: 1,
                        subscription_id: 1,
                        source_type: "pt".into(),
                        ..Default::default()
                    },
                    DownloadEpisodeClaimInput {
                        scope_key: "tmdb:1399:s1".into(),
                        episode: 2,
                        subscription_id: 1,
                        source_type: "pt".into(),
                        ..Default::default()
                    },
                ],
                true,
            )
            .await
            .unwrap();
        assert!(acq.is_empty());
        assert_eq!(conflicts.len(), 1);
        // Episode 2 must have rolled back cleanly!
        store
            .release_episode_claim("tmdb:1399:s1", 1)
            .await
            .unwrap();
        let (acq2, conflicts2) = store
            .acquire_episode_claims_batch(
                &[
                    DownloadEpisodeClaimInput {
                        scope_key: "tmdb:1399:s1".into(),
                        episode: 1,
                        subscription_id: 1,
                        source_type: "pt".into(),
                        ..Default::default()
                    },
                    DownloadEpisodeClaimInput {
                        scope_key: "tmdb:1399:s1".into(),
                        episode: 2,
                        subscription_id: 1,
                        source_type: "pt".into(),
                        ..Default::default()
                    },
                ],
                true,
            )
            .await
            .unwrap();
        assert_eq!(acq2.len(), 2);
        assert!(conflicts2.is_empty());
        let claim_ids: Vec<i64> = acq2.iter().map(|c| c.id).collect();
        store
            .bind_episode_claims_attempt(&claim_ids, 42, "task-42")
            .await
            .unwrap();
        assert_eq!(
            store.release_episode_claims_by_attempt(42).await.unwrap(),
            2
        );

        // 4. HexPool batch upsert preserves user_disabled & updates all metadata cols
        let row = HexPoolPublishedFileRow {
            id: 0,
            driver_name: "115-main".into(),
            sha1: "aabbcc".into(),
            file_size: 1024,
            file_name: "movie.mkv".into(),
            file_path: "/Movies/movie.mkv".into(),
            pick_code: "pc1".into(),
            media_type: "movie".into(),
            tmdb_id: 550,
            tmdb_title: "Fight Club".into(),
            tmdb_year: 1999,
            season: 0,
            episode: 0,
            quality: "1080p".into(),
            source: "BluRay".into(),
            video_codec: "x265".into(),
            publish_origin: "strm".into(),
            enabled: true,
            user_disabled: false,
            updated_at: String::new(),
        };
        store
            .upsert_hexpool_published_batch(std::slice::from_ref(&row))
            .await
            .unwrap();
        let found = store
            .find_hexpool_published_by_sha1("AABBCC")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.quality, "1080p");
        store
            .toggle_hexpool_published(found.id, false)
            .await
            .unwrap();
        let mut updated = row;
        updated.quality = "2160p".into();
        updated.video_codec = "HEVC".into();
        store
            .upsert_hexpool_published_batch(&[updated])
            .await
            .unwrap();
        // user_disabled=1 must stay disabled while metadata is refreshed
        assert!(
            store
                .find_hexpool_published_by_sha1("AABBCC")
                .await
                .unwrap()
                .is_none()
        );
        let (disabled_rows, total) = store
            .query_hexpool_published(Some("Fight"), Some("disabled"), 1, 20)
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(disabled_rows[0].quality, "2160p");
        assert_eq!(disabled_rows[0].video_codec, "HEVC");
    }

    #[tokio::test]
    async fn migrates_real_legacy_go_gorm_db_with_nulls_missing_cols_and_modernc_timestamps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("legacy_go_hexgate.db");
        let dsn = format!("sqlite://{}", db_path.display());

        // Create a realistic legacy Go GORM SQLite DB where almost every column has `notnull = 0`
        // (no NOT NULL constraints), contains NULL values in business columns, misses late-added
        // columns, uses GORM `im_db_id`/`ed2_k` names, and stores pure-Go modernc `+0800 CST` timestamps.
        {
            let opts = SqliteConnectOptions::from_str(&dsn)
                .unwrap()
                .create_if_missing(true);
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .unwrap();

            sqlx::query(
                r#"CREATE TABLE path_pickcode (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    path TEXT UNIQUE,
                    pick_code TEXT,
                    updated_at TEXT
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                r#"CREATE TABLE media_items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    kind TEXT,
                    tmdb_id INTEGER,
                    im_db_id TEXT,
                    douban_id TEXT,
                    title TEXT,
                    original_title TEXT,
                    year INTEGER,
                    status TEXT,
                    release_date TEXT,
                    poster_path TEXT,
                    backdrop_path TEXT,
                    created_at TEXT,
                    updated_at TEXT,
                    UNIQUE(kind, tmdb_id)
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                r#"CREATE TABLE resource_candidates (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    fingerprint TEXT UNIQUE,
                    title TEXT,
                    subtitle TEXT,
                    im_db_id TEXT,
                    ed2_k TEXT,
                    created_at TEXT,
                    updated_at TEXT
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                r#"CREATE TABLE emby_user_accounts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    emby_user_id TEXT UNIQUE,
                    emby_user_name TEXT,
                    expires_at TEXT,
                    created_at TEXT,
                    updated_at TEXT
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                r#"CREATE TABLE hexpool_published_files (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    driver_name TEXT,
                    sha1 TEXT,
                    file_size INTEGER,
                    file_name TEXT,
                    file_path TEXT,
                    pick_code TEXT,
                    enabled INTEGER,
                    created_at TEXT,
                    updated_at TEXT,
                    UNIQUE(driver_name, sha1)
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                r#"CREATE TABLE emby_playback_sessions (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT,
                    emby_user_id TEXT,
                    item_id TEXT,
                    media TEXT,
                    started_at TEXT,
                    ended_at TEXT,
                    created_at TEXT,
                    updated_at TEXT
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                r#"CREATE TABLE pending_deletions (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source TEXT,
                    driver_name TEXT,
                    remote_file_id TEXT,
                    remote_path TEXT,
                    local_path TEXT,
                    size_bytes INTEGER,
                    reason TEXT,
                    status TEXT,
                    purge_after TEXT,
                    error_message TEXT,
                    created_at TEXT,
                    updated_at TEXT
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();

            // Insert Go rows with NULLs everywhere + pure-Go modernc `+0800 CST` timestamps.
            sqlx::query(
                "INSERT INTO media_items (kind, tmdb_id, im_db_id, title, original_title, year, poster_path) VALUES ('movie', 603, 'tt0133093', 'The Matrix', NULL, NULL, NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                "INSERT INTO resource_candidates (fingerprint, title, subtitle, im_db_id, ed2_k, created_at) VALUES ('fp-legacy-1', 'The.Matrix.1999.2160p', '黑客帝国', 'tt0133093', 'ed2k://|file|a|1|2|/', '2026-01-01 12:00:00 +0800 CST')",
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, expires_at, created_at, updated_at) VALUES ('u-legacy', NULL, NULL, NULL, NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                "INSERT INTO hexpool_published_files (driver_name, sha1, file_size, file_name, file_path, pick_code, enabled) VALUES ('115', 'DEADBEEF', NULL, NULL, '/m.mkv', NULL, 1)",
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query(
                "INSERT INTO emby_playback_sessions (session_id, emby_user_id, item_id, media, started_at, ended_at) VALUES ('sess-legacy', 'u-legacy', 'item-1', NULL, '2026-01-01 12:00:00 +0800 CST', NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();

            let future_modernc = (Utc::now() + chrono::Duration::hours(24))
                .format("%Y-%m-%d %H:%M:%S +0000 UTC")
                .to_string();
            sqlx::query(
                "INSERT INTO pending_deletions (source, driver_name, remote_path, local_path, size_bytes, status, purge_after, error_message) VALUES ('test', '115', '/a.mkv', NULL, NULL, 'pending', ?, NULL)",
            )
            .bind(&future_modernc)
            .execute(&pool)
            .await
            .unwrap();

            pool.close().await;
        }

        // Now connect via Database::connect — must migrate cleanly with ZERO errors!
        let db = Database::connect(&db_path)
            .await
            .expect("Database::connect must migrate legacy Go GORM db cleanly");
        let store = db.store();

        // Verify PRAGMA settings
        let (fk,): (i64,) = sqlx::query_as("PRAGMA foreign_keys")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(
            fk, 0,
            "foreign_keys must be OFF for legacy Go compatibility"
        );

        // Verify schema_migrations exists and is seeded
        let migs: Vec<SchemaMigrationRow> = sqlx::query_as("SELECT * FROM schema_migrations")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert!(!migs.is_empty());

        // Verify GORM columns renamed & late columns added
        let media: MediaItemRow = sqlx::query_as("SELECT * FROM media_items WHERE tmdb_id = 603")
            .fetch_one(db.pool())
            .await
            .expect("query_as MediaItemRow must succeed without UnexpectedNullError");
        assert_eq!(media.imdb_id, "tt0133093");
        assert_eq!(media.original_title, "");
        assert_eq!(media.year, 0);

        // Verify resource_candidates compact_search_text startup backfill & modernc timestamp normalization
        let cand: ResourceCandidateRow =
            sqlx::query_as("SELECT * FROM resource_candidates WHERE fingerprint = 'fp-legacy-1'")
                .fetch_one(db.pool())
                .await
                .expect("query_as ResourceCandidateRow must succeed without UnexpectedNullError");
        assert_eq!(cand.imdb_id, "tt0133093");
        assert!(cand.compact_search_text.contains("thematrix19992160p"));
        assert!(cand.compact_search_text.contains("黑客帝国"));
        assert_eq!(cand.created_at, "2026-01-01T04:00:00+00:00");

        // Verify nullable whitelist preserved NULL in expires_at / ended_at while scrubbing non-null columns
        let user: EmbyUserAccountRow =
            sqlx::query_as("SELECT * FROM emby_user_accounts WHERE emby_user_id = 'u-legacy'")
                .fetch_one(db.pool())
                .await
                .expect("query_as EmbyUserAccountRow must succeed without UnexpectedNullError");
        assert!(
            user.expires_at.is_none(),
            "nullable expires_at must remain NULL"
        );
        assert_eq!(user.emby_user_name, "");
        assert!(!user.created_at.is_empty());

        let pub_row: HexPoolPublishedFileRow =
            sqlx::query_as("SELECT * FROM hexpool_published_files WHERE sha1 = 'DEADBEEF'")
                .fetch_one(db.pool())
                .await
                .expect("query_as HexPoolPublishedFileRow must succeed");
        assert_eq!(pub_row.file_size, 0);
        assert!(!pub_row.user_disabled);
        assert_eq!(pub_row.publish_origin, "strm");

        let sess: EmbyPlaybackSessionRow =
            sqlx::query_as("SELECT * FROM emby_playback_sessions WHERE session_id = 'sess-legacy'")
                .fetch_one(db.pool())
                .await
                .expect("query_as EmbyPlaybackSessionRow must succeed");
        assert!(
            sess.ended_at.is_none(),
            "nullable ended_at must remain NULL"
        );
        assert_eq!(sess.started_at, "2026-01-01T04:00:00+00:00");
        assert_eq!(sess.media, "");

        // Verify playback_daily_stats was backfilled from historical emby_playback_sessions
        let stats = store
            .list_playback_daily_stats_range("2025-12-31", "2026-01-02")
            .await
            .unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].count, 1);

        // Verify future pending deletion is not prematurely due and NULL fields scrubbed
        let pds = store.list_pending_deletions(10).await.unwrap();
        assert_eq!(pds.len(), 1);
        assert_eq!(pds[0].local_path, "");
        assert_eq!(pds[0].size_bytes, 0);
        assert!(
            store
                .list_due_pending_deletions(10)
                .await
                .unwrap()
                .is_empty()
        );

        // Verify pure-Go modernc timestamp parsing variants
        assert_eq!(
            parse_compat_timestamp("2026-01-01 12:00:00 +0800 CST")
                .unwrap()
                .to_rfc3339(),
            "2026-01-01T04:00:00+00:00"
        );
        assert_eq!(
            parse_compat_timestamp("2026-01-01 12:00:00.123456 +0800 CST m=+0.042")
                .unwrap()
                .to_rfc3339(),
            "2026-01-01T04:00:00.123456+00:00"
        );
        assert_eq!(
            parse_compat_timestamp("2026-12-25 23:59:59+08:00")
                .unwrap()
                .to_rfc3339(),
            "2026-12-25T15:59:59+00:00"
        );
    }

    #[tokio::test]
    async fn log_batcher_preserves_timestamps_dedupes_hooks_and_queries() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let hook_hits = Arc::new(AtomicUsize::new(0));
        let hook_hits_clone = Arc::clone(&hook_hits);
        let hook: SystemLogHook = Arc::new(move |_entry, _ts| {
            let counter = Arc::clone(&hook_hits_clone);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        });
        let batcher = LogBatcher::spawn_with_hook(store.clone(), Some(hook));

        let t1 = "2026-12-20T10:00:00+00:00".to_string();
        let t2 = "2026-12-20T10:05:00+00:00".to_string();
        let t3 = "2026-12-20T10:10:00+00:00".to_string();

        batcher.push_system_log_at(
            SystemLogEntry {
                level: "warning".into(),
                category: "STRM".into(),
                message: "strm warning alpha".into(),
                metadata: String::new(),
            },
            t1.clone(),
        );
        // Immediate duplicate without metadata must be deduplicated within 2s!
        batcher.push_system_log_at(
            SystemLogEntry {
                level: "warn".into(),
                category: "strm".into(),
                message: "strm warning alpha".into(),
                metadata: String::new(),
            },
            t2.clone(),
        );
        // Playback route entry must be hidden from default queries & categories
        batcher.push_system_log_at(
            SystemLogEntry {
                level: "info".into(),
                category: "playback_route".into(),
                message: "hidden route noise".into(),
                metadata: String::new(),
            },
            t2.clone(),
        );
        // Error entry with distinct timestamp
        batcher.push_system_log_at(
            SystemLogEntry {
                level: "error".into(),
                category: "Organizer".into(),
                message: "tmdb lookup failed".into(),
                metadata: r#"{"tmdb_id":550}"#.into(),
            },
            t3.clone(),
        );

        // Querying automatically flushes the attached LogBatcher!
        let page = store
            .query_system_logs(SystemLogQuery::default())
            .await
            .unwrap();
        assert_eq!(
            page.total, 2,
            "duplicate and playback_route must be excluded"
        );
        assert_eq!(page.entries.len(), 2);
        // Ordered DESC by created_at: t3 first, then t1 (original timestamps preserved!)
        assert_eq!(page.entries[0].time, t3);
        assert_eq!(page.entries[0].level, "error");
        assert_eq!(page.entries[1].time, t1);
        assert_eq!(page.entries[1].level, "warn");
        let lc = page.level_counts.unwrap();
        assert_eq!(lc.get("warn").copied().unwrap_or(0), 1);
        assert_eq!(lc.get("error").copied().unwrap_or(0), 1);

        // Explicit category=playback_route reveals hidden route logs
        let route_page = store
            .query_system_logs(SystemLogQuery {
                category: Some("playback_route".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(route_page.total, 1);

        // list_log_categories excludes playback_route and lowercases
        let cats = store.list_log_categories().await.unwrap();
        assert_eq!(cats, vec!["organizer".to_string(), "strm".to_string()]);

        // export_system_logs respects filters & limit
        let exported = store
            .export_system_logs(&SystemLogQuery {
                level: Some("error".into()),
                limit: Some(10),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].message, "tmdb lookup failed");

        // Give spawned async hook task a moment to finish
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(hook_hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn run_cleanup_prunes_all_14_historical_tables_and_keeps_recent() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let old_100d = (Utc::now() - chrono::Duration::days(100)).to_rfc3339();
        let old_35d = (Utc::now() - chrono::Duration::days(35)).to_rfc3339();
        let old_15d = (Utc::now() - chrono::Duration::days(15)).to_rfc3339();
        let old_10d = (Utc::now() - chrono::Duration::days(10)).to_rfc3339();
        let recent = Utc::now().to_rfc3339();

        // Seed 1 expired + 1 recent row in each of the 14 cleaned tables
        sqlx::query("INSERT INTO system_logs (level, category, message, created_at) VALUES ('info','sys','old',?),('info','sys','new',?)")
            .bind(&old_35d).bind(&recent).execute(store.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO api_request_logs (event_type, created_at) VALUES ('old',?),('new',?)",
        )
        .bind(&old_35d)
        .bind(&recent)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO transfer_logs (path, created_at) VALUES ('/old',?),('/new',?)")
            .bind(&old_100d)
            .bind(&recent)
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO upload_records (task_name, created_at) VALUES ('old',?),('new',?)",
        )
        .bind(&old_100d)
        .bind(&recent)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO strm_task_records (task_name, created_at) VALUES ('old',?),('new',?)",
        )
        .bind(&old_100d)
        .bind(&recent)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO strm_life_event_processed (account_key, event_id, processed_at) VALUES ('a','e1',?),('a','e2',?)")
            .bind(&old_15d).bind(&recent).execute(store.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO ip_location_cache (ip, expires_at) VALUES ('1.1.1.1',?),('2.2.2.2',?)",
        )
        .bind(&old_10d)
        .bind(&recent)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO path_pickcode (path, pick_code, updated_at) VALUES ('/old','p1',?),('/new','p2',?)")
            .bind(&old_35d).bind(&recent).execute(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO emby_path_cache (item_id, path_115, updated_at) VALUES ('i1','/old',?),('i2','/new',?)")
            .bind(&old_35d).bind(&recent).execute(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO resource_candidates (fingerprint, title, created_at) VALUES ('fp1','old',?),('fp2','new',?)")
            .bind(&old_35d).bind(&recent).execute(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO subscription_activities (subscription_id, event_type, summary, created_at) VALUES (1,'a','old',?),(1,'a','new',?)")
            .bind(&old_100d).bind(&recent).execute(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO hexpool_transfer_logs (direction, created_at) VALUES ('assist',?),('assist',?)")
            .bind(&old_100d).bind(&recent).execute(store.pool()).await.unwrap();
        // Active playback session (ended_at IS NULL) must NOT be deleted even if old!
        sqlx::query("INSERT INTO emby_playback_sessions (session_id, started_at, ended_at) VALUES ('s-old',?,?),('s-active',?,NULL),('s-new',?,?)")
            .bind(&old_100d).bind(&old_100d).bind(&old_100d).bind(&recent).bind(&recent)
            .execute(store.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO emby_risk_events (rule_type, created_at) VALUES ('ip',?),('ip',?)",
        )
        .bind(&old_100d)
        .bind(&recent)
        .execute(store.pool())
        .await
        .unwrap();

        let report = store.run_cleanup().await.unwrap();
        assert_eq!(report.system_logs, 1);
        assert_eq!(report.api_request_logs, 1);
        assert_eq!(report.transfer_logs, 1);
        assert_eq!(report.upload_records, 1);
        assert_eq!(report.strm_task_records, 1);
        assert_eq!(report.strm_life_event_processed, 1);
        assert_eq!(report.ip_location_cache, 1);
        assert_eq!(report.path_pickcode, 1);
        assert_eq!(report.emby_path_cache, 1);
        assert_eq!(report.resource_candidates, 1);
        assert_eq!(report.subscription_activities, 1);
        assert_eq!(report.hexpool_transfer_logs, 1);
        assert_eq!(report.emby_playback_sessions, 1);
        assert_eq!(report.emby_risk_events, 1);
        assert_eq!(report.total_deleted, 14);

        let (sessions, total) = store
            .query_playback_sessions(&EmbyPlaybackSessionQuery::default())
            .await
            .unwrap();
        assert_eq!(total, 2, "active + recent playback sessions must remain");
        assert!(sessions.iter().any(|s| s.session_id == "s-active"));
    }

    #[tokio::test]
    async fn emby_playback_sessions_updates_in_place_and_5dim_stats_dedupe() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let mut sess = EmbyPlaybackSessionRow {
            session_id: "sess-1".into(),
            emby_user_id: "u1".into(),
            emby_user_name: "Alice".into(),
            item_id: "item-100".into(),
            media: "Inception".into(),
            ip: "10.0.0.1".into(),
            client: "Infuse".into(),
            last_progress_percent: 10.0,
            ..Default::default()
        };
        let id1 = store.start_or_update_playback_session(&sess).await.unwrap();
        sess.last_progress_percent = 45.5;
        let id2 = store.start_or_update_playback_session(&sess).await.unwrap();
        assert_eq!(
            id1, id2,
            "polling active session must UPDATE instead of duplicate INSERT"
        );

        let (rows, total) = store
            .query_playback_sessions(&EmbyPlaybackSessionQuery {
                user: Some("Alice".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert!((rows[0].last_progress_percent - 45.5).abs() < 0.01);

        let ended = store
            .end_playback_session("sess-1", None, 1200, 99.0)
            .await
            .unwrap();
        assert_eq!(ended, 1);
        assert!(
            store
                .get_active_playback_session("sess-1")
                .await
                .unwrap()
                .is_none()
        );

        // 5-dimension playback stat dedupe across monitor & 302 sources
        let now = Utc::now().to_rfc3339();
        let counted1 = store
            .record_playback_stat(&PlaybackStatEvent {
                at: Some(now.clone()),
                source: "emby_monitor".into(),
                session_id: "sess-1".into(),
                user_id: "u1".into(),
                item_id: "item-100".into(),
                media_key: "/Movies/Inception.mkv".into(),
                client_ip: "::ffff:10.0.0.1".into(),
                ttl_seconds: Some(900),
            })
            .await
            .unwrap();
        assert!(counted1);
        // Same IP + media from 302 redirect (no session_id/user_id) must be deduplicated!
        let counted2 = store
            .record_playback_stat(&PlaybackStatEvent {
                at: Some(now),
                source: "redir302".into(),
                session_id: String::new(),
                user_id: String::new(),
                item_id: String::new(),
                media_key: "路径=/Movies/Inception.mkv".into(),
                client_ip: "10.0.0.1".into(),
                ttl_seconds: Some(900),
            })
            .await
            .unwrap();
        assert!(
            !counted2,
            "cross-source ipmedia dedupe must prevent double counting"
        );
    }

    #[tokio::test]
    async fn rule_sets_single_default_and_smart_memory_optimistic_lock_and_pt_adapter_semantics() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // Single default rule set enforcement in one transaction
        let r1 = SubscriptionRuleSetRow {
            id: 0,
            name: "Default A".into(),
            is_default: true,
            priority: 10,
            match_rules_json: "{}".into(),
            spec_json: "{}".into(),
            upgrade_enabled: false,
            upgrade_ladder_json: "[]".into(),
            cutoff_json: "{}".into(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let id1 = store.save_subscription_rule_set(&r1).await.unwrap();
        let r2 = SubscriptionRuleSetRow {
            name: "Default B".into(),
            is_default: true,
            ..r1.clone()
        };
        let id2 = store.save_subscription_rule_set(&r2).await.unwrap();
        let all = store.list_subscription_rule_sets().await.unwrap();
        let defaults: Vec<i64> = all.iter().filter(|r| r.is_default).map(|r| r.id).collect();
        assert_eq!(defaults, vec![id2]);
        assert_ne!(id1, id2);

        // Smart subscription memory optimistic locking
        let mem = store.get_smart_memory().await.unwrap();
        assert_eq!(mem.revision, 1);
        let mem2 = store
            .update_smart_memory_optimistic(1, r#"["zh","en","ja"]"#, "{}", "{}")
            .await
            .unwrap();
        assert_eq!(mem2.revision, 2);
        let err = store
            .update_smart_memory_optimistic(1, r#"["en"]"#, "{}", "{}")
            .await
            .unwrap_err();
        assert!(is_smart_memory_conflict(&err));

        // Custom PT adapter: lowercase ID, preserve settings_json, force enabled=0, rollback swaps
        store
            .upsert_custom_pt_adapter(&CustomPtAdapterRow {
                id: "MySite".into(),
                name: "MySite".into(),
                version: "1.0.0".into(),
                description: "v1".into(),
                enabled: true, // must be forced false on import!
                package_json: r#"{"v":1}"#.into(),
                previous_package_json: String::new(),
                previous_version: String::new(),
                settings_json: r#"{"cookie":"secret-1"}"#.into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let a1 = store
            .get_custom_pt_adapter("mysite")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a1.id, "mysite");
        assert!(!a1.enabled);
        store
            .set_custom_pt_adapter_enabled("MYSITE", true)
            .await
            .unwrap();
        store
            .upsert_custom_pt_adapter(&CustomPtAdapterRow {
                id: "MYSITE".into(),
                name: "MySite".into(),
                version: "2.0.0".into(),
                description: "v2".into(),
                enabled: true,
                package_json: r#"{"v":2}"#.into(),
                previous_package_json: String::new(),
                previous_version: String::new(),
                settings_json: "{}".into(), // must NOT overwrite existing settings_json!
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let a2 = store
            .get_custom_pt_adapter("mysite")
            .await
            .unwrap()
            .unwrap();
        assert!(!a2.enabled);
        assert_eq!(a2.version, "2.0.0");
        assert_eq!(a2.previous_version, "1.0.0");
        assert_eq!(a2.settings_json, r#"{"cookie":"secret-1"}"#);

        store
            .set_custom_pt_adapter_enabled("mysite", true)
            .await
            .unwrap();
        assert!(store.rollback_custom_pt_adapter("MYSITE").await.unwrap());
        let a3 = store
            .get_custom_pt_adapter("mysite")
            .await
            .unwrap()
            .unwrap();
        assert!(!a3.enabled, "rollback must force enabled=0");
        assert_eq!(a3.version, "1.0.0");
        assert_eq!(a3.package_json, r#"{"v":1}"#);
        assert_eq!(a3.previous_version, "2.0.0");
        assert_eq!(a3.previous_package_json, r#"{"v":2}"#);
    }

    #[tokio::test]
    async fn organizer_corrections_4col_and_new_domain_repos_work() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // Organizer corrections keep distinct bad_tmdb_id rows & match Go normalized keys
        store
            .upsert_organizer_correction(
                "Spider-Man: No Way Home",
                2021,
                "movie",
                111,
                634649,
                "Spider-Man: No Way Home",
            )
            .await
            .unwrap();
        store
            .upsert_organizer_correction(
                "Spider-Man: No Way Home",
                2021,
                "movie",
                222,
                634649,
                "Spider-Man: No Way Home",
            )
            .await
            .unwrap();
        let corrs = store
            .find_organizer_corrections("Spider Man No Way Home", 2021, "movie")
            .await
            .unwrap();
        assert_eq!(corrs.len(), 2);

        // Organizer record meta + status IN ('success', 'succeeded') compat
        let rec_id = store
            .insert_organizer_record(&OrganizerRecordRow {
                id: 0,
                pipeline_job_id: 7,
                task_index: 0,
                task_name: "Movies".into(),
                media_type: "movie".into(),
                status: "success".into(),
                original_name: "a.mkv".into(),
                original_path: "/in/a.mkv".into(),
                current_path: "/out/a.mkv".into(),
                remote_file_id: "rf1".into(),
                pick_code: "pc1".into(),
                sha1: "aa".into(),
                file_size: 100,
                target_name: "A.mkv".into(),
                target_path: "/out/A.mkv".into(),
                tmdb_id: 550,
                tmdb_title: "Fight Club".into(),
                tmdb_year: 1999,
                season: 0,
                episode: 0,
                quality: "1080p".into(),
                source: "BluRay".into(),
                video_codec: "x264".into(),
                message: String::new(),
                manual_override: false,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_organizer_record_meta(rec_id, "low", "ambiguous match", 3)
            .await
            .unwrap();
        assert_eq!(
            store
                .list_succeeded_organizer_paths_by_pipeline(7)
                .await
                .unwrap(),
            vec!["/out/a.mkv".to_string()]
        );
        let (hydrated, total) = store
            .query_organizer_records_with_meta(&OrganizerRecordQuery {
                status: Some("succeeded".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(hydrated[0].identity_confidence, "low");
        assert_eq!(hydrated[0].ambiguous_count, 3);

        // Upload status compat ('uploaded' + 'completed' + 'skipped')
        store
            .insert_upload_record(&UploadRecordRow {
                id: 0,
                task_name: "t1".into(),
                driver_name: "115".into(),
                binding_generation: 1,
                file_name: "a.mkv".into(),
                file_path: "/local/a.mkv".into(),
                remote_path: "/remote/a.mkv".into(),
                file_size: 999,
                sha1: "SHA1GO".into(),
                ed2k: String::new(),
                status: "uploaded".into(),
                upload_type: "rapid".into(),
                message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .find_completed_upload_sha1("115", "/remote/a.mkv", 999)
                .await
                .unwrap(),
            Some("SHA1GO".into())
        );

        // Emby shadow episodes + sync state
        store
            .upsert_emby_shadow_episodes_batch(&[EmbyShadowEpisodeRow {
                item_id: "emby-ep-1".into(),
                series_id: "emby-s-1".into(),
                series_name: "Breaking Bad".into(),
                tmdb_id: 1396,
                season_number: 1,
                episode_number: 1,
                path: "/TV/BB/S01E01.strm".into(),
                ..Default::default()
            }])
            .await
            .unwrap();
        assert!(store.has_emby_shadow_episode(1396, 1, 1).await.unwrap());
        assert_eq!(
            store
                .count_emby_shadow_episodes_by_tmdb(&[1396])
                .await
                .unwrap()
                .get(&1396)
                .copied(),
            Some(1)
        );
        store
            .set_emby_shadow_sync_state("full", &Utc::now().to_rfc3339())
            .await
            .unwrap();
        assert!(
            store
                .get_emby_shadow_sync_state("full")
                .await
                .unwrap()
                .is_some()
        );

        // Subscription activities 24h folding + schedule obligation reschedule tracking + payment events
        let mi_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 1396,
                imdb_id: "tt0903747".into(),
                douban_id: String::new(),
                title: "Breaking Bad".into(),
                original_title: "Breaking Bad".into(),
                year: 2008,
                status: "Ended".into(),
                release_date: "2008-01-20".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let sub_id = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: mi_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: true,
                target_storage_id: "115".into(),
                playback_storage_id: "115".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: "[]".into(),
                downloader_id: String::new(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let a1 = store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: sub_id,
                event_type: "search".into(),
                dedupe_key: "sub:1:wait".into(),
                summary: "waiting for subs".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let a2 = store
            .record_subscription_activity(&SubscriptionActivityRow {
                subscription_id: sub_id,
                event_type: "search".into(),
                dedupe_key: "sub:1:wait".into(),
                summary: "still waiting".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(a1.id, a2.id);
        assert_eq!(a2.repeat_count, 2);

        let (_, resched1) = store
            .upsert_schedule_obligation(
                &SubscriptionScheduleObligationRow {
                    subscription_id: sub_id,
                    media_item_id: mi_id,
                    season_number: 1,
                    episode_number: 1,
                    air_date: "2026-05-01".into(),
                    ..Default::default()
                },
                "initial",
            )
            .await
            .unwrap();
        assert!(!resched1);
        let (ob2, resched2) = store
            .upsert_schedule_obligation(
                &SubscriptionScheduleObligationRow {
                    subscription_id: sub_id,
                    media_item_id: mi_id,
                    season_number: 1,
                    episode_number: 1,
                    air_date: "2026-05-08".into(),
                    ..Default::default()
                },
                "network delay",
            )
            .await
            .unwrap();
        assert!(resched2);
        assert_eq!(ob2.rescheduled_count, 1);
        assert_eq!(ob2.previous_air_date, "2026-05-01");

        // Log anomaly throttle cooldown
        let d1 = store
            .evaluate_log_anomaly_throttle("fp-err-1", "strm", "boom", 600)
            .await
            .unwrap();
        assert!(d1.allow);
        let d2 = store
            .evaluate_log_anomaly_throttle("fp-err-1", "strm", "boom", 600)
            .await
            .unwrap();
        assert!(!d2.allow);
        assert_eq!(d2.suppressed_before, 1);

        // Remote file cache replace_children + list_children + delete_by_file_ids
        store
            .replace_remote_file_children(
                &RemoteFileDirCacheRow {
                    driver_name: "115".into(),
                    path: "/Movies".into(),
                    folder_id: "cid-1".into(),
                    ..Default::default()
                },
                &[
                    RemoteFileCacheRow {
                        id: 0,
                        driver_name: "115".into(),
                        parent_path: "/Movies".into(),
                        path: "/Movies/SubDir".into(),
                        file_id: "f1".into(),
                        parent_id: "cid-1".into(),
                        name: "SubDir".into(),
                        is_dir: true,
                        size: 0,
                        modified_at: 10,
                        pick_code: "pc_dir".into(),
                        sha1: String::new(),
                        updated_at: String::new(),
                    },
                    RemoteFileCacheRow {
                        id: 0,
                        driver_name: "115".into(),
                        parent_path: "/Movies".into(),
                        path: "/Movies/a.mkv".into(),
                        file_id: "f2".into(),
                        parent_id: "cid-1".into(),
                        name: "a.mkv".into(),
                        is_dir: false,
                        size: 4096,
                        modified_at: 20,
                        pick_code: "pc_a".into(),
                        sha1: "AA".into(),
                        updated_at: String::new(),
                    },
                ],
            )
            .await
            .unwrap();
        let children = store
            .list_remote_file_children("115", "/Movies")
            .await
            .unwrap();
        assert_eq!(children.len(), 2);
        assert!(children[0].is_dir);
        assert_eq!(
            store
                .delete_remote_files_by_file_ids("115", &["f2".into()])
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .list_remote_file_children("115", "/Movies")
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn remaining_repos_and_busy_retry_work_end_to_end() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // 1. with_busy_retry retries SQLITE_BUSY and succeeds; does not retry non-busy error
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_c = Arc::clone(&attempts);
        let val = with_busy_retry_policy(
            BusyRetryPolicy {
                max_attempts: 3,
                base_delay: Duration::from_millis(2),
                max_delay: Duration::from_millis(10),
                max_backoff: Duration::from_millis(100),
            },
            || {
                let c = Arc::clone(&attempts_c);
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        Err(HexError::Other("sqlite error: database is locked".into()))
                    } else {
                        Ok(42_i64)
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(val, 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        // 2. binding_generation_states: ensure_and_check + list + purge_driver_remote_caches
        let (g1, bumped1) = store
            .ensure_and_check_binding_generation("115:main", "fp-1", "/Media", "init")
            .await
            .unwrap();
        assert_eq!(g1, 1);
        assert!(!bumped1);
        let (g2, bumped2) = store
            .ensure_and_check_binding_generation("115:main", "fp-2", "/Media", "rebind")
            .await
            .unwrap();
        assert_eq!(g2, 2);
        assert!(bumped2);
        assert_eq!(store.get_binding_generation_high_water().await.unwrap(), 2);
        assert!(store.list_binding_generations().await.unwrap().len() >= 2);
        store
            .replace_remote_file_children(
                &RemoteFileDirCacheRow {
                    driver_name: "115-main".into(),
                    path: "/Media".into(),
                    folder_id: "1".into(),
                    ..Default::default()
                },
                &[],
            )
            .await
            .unwrap();
        assert!(store.purge_driver_remote_caches("115-main").await.unwrap() >= 1);

        // 3. media_pipeline_jobs recovery + interrupted transfer review + share_transfer_snapshots
        let snap_id = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                pipeline_job_id: 1,
                share_code: "sc1".into(),
                save_path: "/Inbox".into(),
                task_index: 0,
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .list_protected_pipeline_snapshots("/Inbox", 0)
                .await
                .unwrap()
                .len(),
            1
        );
        store
            .prepare_share_transfer_snapshot(snap_id, r#"["a.mkv"]"#, 0, 1)
            .await
            .unwrap();
        store
            .complete_share_transfer_snapshot(snap_id, r#"["a.mkv"]"#, 0, 0)
            .await
            .unwrap();
        assert_eq!(
            store
                .batch_record_share_transfer_original_names(&[ShareTransferOriginalNameRow {
                    original_name: "Demo.MKV".into(),
                    share_code: "sc1".into(),
                    save_path: "/Inbox".into(),
                    ..Default::default()
                }])
                .await
                .unwrap(),
            1
        );
        assert!(
            store
                .existing_share_transfer_original_names(&["demo.mkv".into()])
                .await
                .unwrap()
                .contains("demo.mkv")
        );

        let j_transfer = store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "corr-1".into(),
                identity_mode: "locked".into(),
                origin: "sub".into(),
                subscription_id: 1,
                media_request_id: 0,
                media_type: "movie".into(),
                tmdb_id: 550,
                canonical_title: "Fight Club".into(),
                original_title: "Fight Club".into(),
                media_year: 1999,
                season_number: None,
                start_episode_number: 1,
                total_episode_count: 1,
                organizer_task_index: 0,
                strm_task_indexes_json: "[0]".into(),
                auto_organize: true,
                auto_generate_strm: true,
                overwrite_existing: false,
                snapshot_id: 0,
                stage: "transfer".into(),
                status: "queued".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let _j_org = store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: "corr-2".into(),
                identity_mode: "locked".into(),
                origin: "sub".into(),
                subscription_id: 1,
                media_request_id: 0,
                media_type: "movie".into(),
                tmdb_id: 550,
                canonical_title: "Fight Club".into(),
                original_title: "Fight Club".into(),
                media_year: 1999,
                season_number: None,
                start_episode_number: 1,
                total_episode_count: 1,
                organizer_task_index: 0,
                strm_task_indexes_json: "[0]".into(),
                auto_organize: true,
                auto_generate_strm: true,
                overwrite_existing: false,
                snapshot_id: snap_id,
                stage: "organize".into(),
                status: "queued".into(),
                error_code: String::new(),
                error_message: String::new(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .list_recoverable_media_pipelines()
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .mark_interrupted_transfers_needs_review()
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .get_media_pipeline_job(j_transfer)
                .await
                .unwrap()
                .unwrap()
                .status,
            "needs_review"
        );

        // 4. Subscription ecosystem: media_seasons, resource_candidates, attempts, notices, share cache/skips, movie schedule
        store
            .upsert_media_seasons(
                10,
                &[MediaSeasonRow {
                    season_number: 1,
                    name: "Season 1".into(),
                    episode_count: 12,
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        assert_eq!(store.list_media_seasons(10).await.unwrap().len(), 1);

        let cand = store
            .upsert_resource_candidate(&ResourceCandidateRow {
                fingerprint: "fp-cand-1".into(),
                source_kind: "pt".into(),
                provider: "mteam".into(),
                title: "Dune.Part.Two.2024.2160p".into(),
                subtitle: "沙丘2".into(),
                tmdb_id: 693134,
                imdb_id: "TT15239678".into(),
                info_hash: "ABCDEF".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(cand.compact_search_text.contains("duneparttwo20242160p"));
        let matched_cands = store
            .list_candidates_for_media(
                &MediaCandidateFilter {
                    tmdb_id: 693134,
                    titles: vec!["Dune: Part Two".into()],
                    ..Default::default()
                },
                50,
            )
            .await
            .unwrap();
        assert_eq!(matched_cands.len(), 1);

        let att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: 1,
                candidate_id: Some(cand.id),
                candidate_fingerprint: "fp-cand-1".into(),
                delivery_method: "pt_upload".into(),
                owned_by_hexgate: true,
                info_hash: "ABCDEF".into(),
                status: "active".into(),
                blacklisted: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            store
                .find_owned_pack_attempt(1, "abcdef")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .is_candidate_blacklisted(1, "fp-cand-1")
                .await
                .unwrap()
        );
        assert!(
            store
                .get_subscription_attempt(att_id)
                .await
                .unwrap()
                .is_some()
        );

        store
            .upsert_subscription_notice(&SubscriptionNoticeRow {
                dedupe_key: "brake:115".into(),
                scope: "storage".into(),
                severity: "warning".into(),
                status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .list_active_subscription_notices(Some("stor"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .resolve_subscription_notice("brake:115")
                .await
                .unwrap(),
            1
        );

        let future = (Utc::now() + chrono::Duration::hours(24)).to_rfc3339();
        store
            .upsert_share_list_cache(&SubscriptionShareListCacheRow {
                share_code: "SC999".into(),
                provider: "115".into(),
                status: "ok".into(),
                share_title: "Pack".into(),
                entries_gzip: Some(vec![1, 2, 3]),
                expires_at: future.clone(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(store.get_share_list_cache("sc999").await.unwrap().is_some());
        store
            .merge_share_skip_units(1, "SC999", &["s01e01".into()], &future)
            .await
            .unwrap();
        store
            .merge_share_skip_units(1, "sc999", &["s01e02".into()], &future)
            .await
            .unwrap();
        let skip = store.get_share_skip(1, "sc999").await.unwrap().unwrap();
        assert_eq!(skip.hit_count, 2);
        assert!(skip.checked_units_json.contains("s01e01"));
        assert!(skip.checked_units_json.contains("s01e02"));

        let (_, r1) = store
            .upsert_movie_search_schedule(&MovieSearchScheduleRow {
                subscription_id: 1,
                media_item_id: 10,
                release_date: "2026-06-01".into(),
                phase: "pending_release".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!r1);
        let (ms2, r2) = store
            .upsert_movie_search_schedule(&MovieSearchScheduleRow {
                subscription_id: 1,
                media_item_id: 10,
                release_date: "2026-07-01".into(),
                phase: "pending_release".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(r2);
        assert_eq!(ms2.previous_release_date, "2026-06-01");

        // 5. Media segments: intro mark, circuit breaker, backfill queue
        store
            .upsert_season_intro_mark(&MediaSeasonIntroMarkRow {
                series_key: "tmdb:1396".into(),
                tmdb_id: 1396,
                season_number: 1,
                from_episode: 1,
                intro_start_ms: 10_000,
                intro_end_ms: 95_000,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            store
                .match_season_intro_mark(&["tmdb:1396".into()], 1396, 1, 5)
                .await
                .unwrap()
                .is_some()
        );
        store
            .upsert_segment_circuit_state(&SegmentSourceCircuitStateRow {
                source: "introdb".into(),
                category: "rate_limit".into(),
                consecutive_failures: 3,
                last_status_code: 429,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .get_segment_circuit_state("INTRODB")
                .await
                .unwrap()
                .unwrap()
                .consecutive_failures,
            3
        );
        store.reset_segment_circuit_state("introdb").await.unwrap();
        assert_eq!(
            store
                .get_segment_circuit_state("introdb")
                .await
                .unwrap()
                .unwrap()
                .consecutive_failures,
            0
        );
        store
            .enqueue_segment_backfill(
                &SegmentBackfillQueueRow {
                    item_id: "ep-1".into(),
                    priority: 10,
                    reason: "playback".into(),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let claimed = store.claim_next_segment_backfill().await.unwrap().unwrap();
        assert_eq!(claimed.item_id, "ep-1");
        assert_eq!(claimed.attempts, 1);
        store
            .complete_segment_backfill("ep-1", "done", "", None)
            .await
            .unwrap();

        // 6. API request logs stats/hourly, transfer logs, emby path cache, risk events
        store
            .insert_api_logs_batch_timed(&[
                (
                    ApiRequestLogEntry {
                        event_type: "115.downurl".into(),
                        category: "playback".into(),
                        method: "POST".into(),
                        url: "https://proapi.115.com".into(),
                        status_code: 200,
                        driver_type: "115".into(),
                        account_name: "main".into(),
                        duration_ms: 120,
                        is_success: true,
                        error_msg: String::new(),
                        request_size: 10,
                        response_size: 200,
                        client_ip: "127.0.0.1".into(),
                        extra: String::new(),
                    },
                    Utc::now().to_rfc3339(),
                ),
                (
                    ApiRequestLogEntry {
                        event_type: "115.downurl".into(),
                        category: "playback".into(),
                        method: "POST".into(),
                        url: "https://proapi.115.com".into(),
                        status_code: 500,
                        driver_type: "115".into(),
                        account_name: "main".into(),
                        duration_ms: 280,
                        is_success: false,
                        error_msg: "timeout".into(),
                        request_size: 10,
                        response_size: 0,
                        client_ip: "127.0.0.1".into(),
                        extra: String::new(),
                    },
                    Utc::now().to_rfc3339(),
                ),
            ])
            .await
            .unwrap();
        let api_stats = store
            .get_api_request_stats_by_event_type(None, None)
            .await
            .unwrap();
        assert_eq!(api_stats.len(), 1);
        assert_eq!(api_stats[0].total_count, 2);
        assert!((api_stats[0].success_rate - 0.5).abs() < 0.001);
        assert!(
            !store
                .get_api_request_hourly_count(None, None)
                .await
                .unwrap()
                .is_empty()
        );

        store
            .insert_transfer_log(&TransferLogRow {
                path: "/Movies/A.mkv".into(),
                status: "success".into(),
                size: 1024,
                ..Default::default()
            })
            .await
            .unwrap();
        let (_, t_total) = store
            .query_transfer_logs(&TransferLogQuery::default())
            .await
            .unwrap();
        assert_eq!(t_total, 1);

        store
            .set_emby_path_cache("item-x", "/Movies/X.mkv")
            .await
            .unwrap();
        assert_eq!(
            store.get_emby_path_cache("item-x").await.unwrap(),
            Some("/Movies/X.mkv".into())
        );

        store
            .insert_risk_event(&EmbyRiskEventRow {
                rule_type: "ip_limit".into(),
                action: "kick".into(),
                result: "success".into(),
                emby_user_id: "u1".into(),
                emby_user_name: "Alice".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (_, r_total) = store
            .query_risk_events(&EmbyRiskEventQuery {
                rule_type: Some("ip_limit".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(r_total, 1);
    }

    #[test]
    fn parse_compat_timestamp_handles_bare_date_end_of_day_and_existing_formats() {
        // Bare YYYY-MM-DD parses as inclusive end-of-day 23:59:59 UTC (Emby user expiry parity)
        let bare = parse_compat_timestamp("2026-12-31").expect("bare YYYY-MM-DD must parse");
        assert_eq!(bare.to_rfc3339(), "2026-12-31T23:59:59+00:00");
        assert_eq!(
            parse_compat_timestamp("  2026-02-28  ")
                .expect("trimmed bare date must parse")
                .to_rfc3339(),
            "2026-02-28T23:59:59+00:00"
        );

        // Inclusive expiry boundary: not due during 2026-12-31, due right after 23:59:59 UTC
        let mid_day = DateTime::parse_from_rfc3339("2026-12-31T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let exact_end = DateTime::parse_from_rfc3339("2026-12-31T23:59:59Z")
            .unwrap()
            .with_timezone(&Utc);
        let next_day = DateTime::parse_from_rfc3339("2027-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(!is_timestamp_due("2026-12-31", mid_day));
        assert!(is_timestamp_due("2026-12-31", exact_end));
        assert!(is_timestamp_due("2026-12-31", next_day));

        // Existing RFC3339, SQLite CURRENT_TIMESTAMP, Go timezone & modernc formats stay intact
        assert_eq!(
            parse_compat_timestamp("2026-12-25T15:59:59Z")
                .unwrap()
                .to_rfc3339(),
            "2026-12-25T15:59:59+00:00"
        );
        assert_eq!(
            parse_compat_timestamp("2026-12-25 15:59:59")
                .unwrap()
                .to_rfc3339(),
            "2026-12-25T15:59:59+00:00"
        );
        assert_eq!(
            parse_compat_timestamp("2026-12-25 23:59:59+08:00")
                .unwrap()
                .to_rfc3339(),
            "2026-12-25T15:59:59+00:00"
        );
        assert_eq!(
            parse_compat_timestamp("2026-01-01 12:00:00 +0800 CST")
                .unwrap()
                .to_rfc3339(),
            "2026-01-01T04:00:00+00:00"
        );

        // Invalid bare dates / malformed inputs return None
        assert!(parse_compat_timestamp("").is_none());
        assert!(parse_compat_timestamp("2026-02-30").is_none());
        assert!(parse_compat_timestamp("2026-13-01").is_none());
        assert!(parse_compat_timestamp("2026-12-31-extra").is_none());
        assert!(parse_compat_timestamp("1-2-3").is_none());
    }

    #[tokio::test]
    async fn nullable_business_column_matches_schema_and_scrubs_not_null_expires_at() {
        // 1. Programmatically verify `is_nullable_business_column` agrees 100% with schema.rs!
        let fresh = Database::open_in_memory().await.unwrap();
        let tables = fresh.list_all_tables().await.unwrap();
        for table in &tables {
            let sql = sqlx::AssertSqlSafe(format!(
                "SELECT name, \"notnull\", pk FROM pragma_table_info('{table}')"
            ));
            let cols: Vec<(String, i64, i64)> =
                sqlx::query_as(sql).fetch_all(fresh.pool()).await.unwrap();
            for (col, notnull, pk) in cols {
                if pk > 0 {
                    continue;
                }
                let schema_nullable = notnull == 0;
                assert_eq!(
                    is_nullable_business_column(table, &col),
                    schema_nullable,
                    "is_nullable_business_column({table}, {col}) drifted from schema.rs (notnull={notnull})"
                );
            }
        }

        // 2. Verify legacy Go DB with notnull=0 scrubs NOT NULL `expires_at` / `purge_after` /
        // `next_retry_at` / `cooldown_until` while preserving genuinely nullable `expires_at`.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_null_scrub.db");
        let dsn = format!("sqlite://{}", db_path.display());
        {
            let opts = SqliteConnectOptions::from_str(&dsn)
                .unwrap()
                .create_if_missing(true);
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .unwrap();

            sqlx::query("CREATE TABLE emby_invites (code TEXT PRIMARY KEY, expires_at TEXT, account_expiry_date TEXT, used_at TEXT)")
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO emby_invites (code, expires_at, account_expiry_date, used_at) VALUES ('INV1', NULL, NULL, NULL)")
                .execute(&pool).await.unwrap();

            sqlx::query("CREATE TABLE ip_location_cache (ip TEXT PRIMARY KEY, expires_at TEXT, uploaded_at TEXT)")
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO ip_location_cache (ip, expires_at, uploaded_at) VALUES ('8.8.8.8', NULL, NULL)")
                .execute(&pool).await.unwrap();

            sqlx::query("CREATE TABLE pending_deletions (id INTEGER PRIMARY KEY AUTOINCREMENT, status TEXT, purge_after TEXT)")
                .execute(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO pending_deletions (status, purge_after) VALUES ('pending', NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query("CREATE TABLE segment_backfill_queue (item_id TEXT PRIMARY KEY, next_retry_at TEXT)")
                .execute(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO segment_backfill_queue (item_id, next_retry_at) VALUES ('it-1', NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();

            sqlx::query("CREATE TABLE log_anomaly_throttle (id INTEGER PRIMARY KEY AUTOINCREMENT, fingerprint TEXT UNIQUE, cooldown_until TEXT)")
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO log_anomaly_throttle (fingerprint, cooldown_until) VALUES ('fp-null', NULL)")
                .execute(&pool).await.unwrap();

            sqlx::query("CREATE TABLE emby_user_accounts (id INTEGER PRIMARY KEY AUTOINCREMENT, emby_user_id TEXT UNIQUE, expires_at TEXT)")
                .execute(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO emby_user_accounts (emby_user_id, expires_at) VALUES ('u-1', NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();

            pool.close().await;
        }

        let db = Database::connect(&db_path).await.unwrap();

        // NOT NULL columns MUST be scrubbed (no UnexpectedNullError when reading as String!)
        let (inv_exp, inv_acct_exp, inv_used): (String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT expires_at, account_expiry_date, used_at FROM emby_invites WHERE code = 'INV1'")
                .fetch_one(db.pool()).await.unwrap();
        assert_eq!(inv_exp, "");
        assert!(inv_acct_exp.is_none());
        assert!(inv_used.is_none());

        let (ip_exp, ip_up): (String, Option<String>) = sqlx::query_as(
            "SELECT expires_at, uploaded_at FROM ip_location_cache WHERE ip = '8.8.8.8'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(ip_exp, "");
        assert!(ip_up.is_none());

        let (pd_purge,): (String,) =
            sqlx::query_as("SELECT purge_after FROM pending_deletions LIMIT 1")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(pd_purge, "");
        // Empty scrubbed purge_after must NEVER make a pending deletion prematurely due
        assert_eq!(db.store().count_due_pending_deletions().await.unwrap(), 0);

        let (bf_retry,): (String,) = sqlx::query_as(
            "SELECT next_retry_at FROM segment_backfill_queue WHERE item_id = 'it-1'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert!(!bf_retry.is_empty());

        let (lat_cd,): (String,) = sqlx::query_as(
            "SELECT cooldown_until FROM log_anomaly_throttle WHERE fingerprint = 'fp-null'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert!(!lat_cd.is_empty());

        // Genuinely nullable `expires_at` columns MUST stay NULL
        let (user_exp,): (Option<String>,) =
            sqlx::query_as("SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-1'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert!(user_exp.is_none());
    }

    #[tokio::test]
    async fn fresh_database_contains_zero_payment_or_economy_tables() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("fresh_zero_payment.db"))
            .await
            .unwrap();
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(db.pool())
                .await
                .unwrap();
        let names: Vec<String> = rows.into_iter().map(|(n,)| n).collect();
        for forbidden in [
            "payment_products",
            "payment_orders",
            "payment_events",
            "payment_refunds",
            "wallet_transactions",
            "checkin_records",
            "economy_settings",
            "points_shop_items",
            "points_redeem_orders",
            "points_coupons",
            "points_coupon_claims",
        ] {
            assert!(
                !names.iter().any(|n| n == forbidden),
                "fresh DB must not create decoupled payment/economy table {forbidden}"
            );
        }
    }

    #[test]
    fn is_sqlite_busy_error_narrows_to_real_sqlite_busy_and_locked_errors() {
        // Genuine SQLite busy/locked messages & codes -> true
        for msg in [
            "sqlite error: error returned from database: (code: 5) database is locked",
            "sqlite error: error returned from database: (code: 6) database table is locked",
            "sqlite error: error returned from database: (code: 517) database is locked",
            "sqlite error: error returned from database: (code: 261)",
            "sqlite error: error returned from database: (code: 773)",
            "sqlite error: error returned from database: (code: 262)",
            "sqlite error: error returned from database: (code: 518)",
            "database schema is locked",
            "database is busy",
            "SQLITE_BUSY",
            "SQLITE_BUSY_SNAPSHOT",
            "SQLITE_LOCKED",
            "sqlite error 5",
            "sqlite error code 6",
        ] {
            assert!(
                is_sqlite_busy_error(&HexError::Other(msg.into())),
                "expected true for SQLite busy/locked error: {msg}"
            );
        }

        // Unrelated business / HTTP / non-busy SQLite errors -> false
        for msg in [
            "account locked due to failed logins",
            "user is locked out",
            "episode is locked by another subscription",
            "upstream server busy, please retry later",
            "115 api busy",
            "worker pool busy",
            "api error (code: 5) invalid parameter",
            "sqlite error: error returned from database: (code: 19) UNIQUE constraint failed",
            "sqlite error: error returned from database: (code: 2067) UNIQUE constraint failed",
            "sqlite error: error returned from database: (code: 500) internal",
            "sqlite error 50",
        ] {
            assert!(
                !is_sqlite_busy_error(&HexError::Other(msg.into())),
                "expected false for non-SQLite-busy error: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn binding_generation_pickcode_cleanup_and_cursor_reset_parity() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let acc_a = binding_scope_for_account("main-115");
        let acc_b = binding_scope_for_account("backup-115");
        let task0 = binding_scope_for_strm_task(0);
        assert_eq!(acc_a, "115:account:main-115");
        assert_eq!(task0, "strm:task:0");

        // Initial check for account A -> gen=1, not bumped
        let (g1, bumped1) = store
            .reconcile_binding_generation(&acc_a, "uid:10001", "/Movies", "init")
            .await
            .unwrap();
        assert_eq!(g1, 1);
        assert!(!bumped1);
        assert_eq!(store.get_binding_generation(&acc_a).await.unwrap(), 1);

        // Seed path_pickcode rows at gen 0 (legacy) and gen 1
        store
            .upsert_path_pickcodes_batch(&[("/Movies/legacy.mkv".into(), "pc_legacy".into())], 0)
            .await
            .unwrap();
        store
            .upsert_path_pickcodes_batch(
                &[
                    ("/Movies/a.mkv".into(), "pc_a1".into()),
                    ("/Movies/b.mkv".into(), "pc_b1".into()),
                ],
                1,
            )
            .await
            .unwrap();

        // Rebind account A -> bumps to gen=2 AND automatically evicts path_pickcode < 2!
        let (g2, bumped2) = store
            .reconcile_binding_generation(&acc_a, "uid:20002", "/Movies", "rebind")
            .await
            .unwrap();
        assert_eq!(g2, 2);
        assert!(bumped2);
        assert_eq!(store.get_binding_generation(&acc_a).await.unwrap(), 2);
        // Unregistered account B falls back to global high-water (2), NOT hardcoded 1!
        assert_eq!(store.get_binding_generation(&acc_b).await.unwrap(), 2);
        assert_eq!(store.get_binding_generation("").await.unwrap(), 2);
        // Stale gen 0 and gen 1 rows were evicted by reconcile_binding_generation
        assert_eq!(store.get_path_by_pickcode("pc_a1").await.unwrap(), None);
        assert_eq!(store.get_path_by_pickcode("pc_legacy").await.unwrap(), None);

        // Insert gen 2 and gen 3 rows, test explicit delete_path_pickcode_* helpers
        store
            .upsert_path_pickcodes_batch(&[("/Movies/g2.mkv".into(), "pc_g2".into())], 2)
            .await
            .unwrap();
        store
            .upsert_path_pickcodes_batch(
                &[
                    ("/Movies/g3_path.mkv".into(), "pc_g3_path".into()),
                    ("/Movies/g3_pc.mkv".into(), "pc_g3_pc".into()),
                    ("/Movies/g3_keep.mkv".into(), "pc_g3_keep".into()),
                ],
                3,
            )
            .await
            .unwrap();

        assert_eq!(
            store
                .delete_path_pickcode_before_generation(0)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .delete_path_pickcode_before_generation(3)
                .await
                .unwrap(),
            1
        );
        assert_eq!(store.get_path_by_pickcode("pc_g2").await.unwrap(), None);
        assert_eq!(
            store.get_path_by_pickcode("pc_g3_keep").await.unwrap(),
            Some("/Movies/g3_keep.mkv".into())
        );

        assert_eq!(
            store
                .delete_path_pickcode_by_path("/Movies/g3_path.mkv")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store.get_path_by_pickcode("pc_g3_path").await.unwrap(),
            None
        );

        assert_eq!(
            store
                .delete_path_pickcode_by_pick_code("pc_g3_pc")
                .await
                .unwrap(),
            1
        );
        assert_eq!(store.get_path_by_pickcode("pc_g3_pc").await.unwrap(), None);
        assert_eq!(
            store.get_path_by_pickcode("pc_g3_keep").await.unwrap(),
            Some("/Movies/g3_keep.mkv".into())
        );

        // Life-event cursor reset for generation: preserves state row at new gen, clears cursor/errors/processed/baselines
        store
            .upsert_life_event_state("main-115", 2, "cursor-999", 5, "transient err")
            .await
            .unwrap();
        assert!(
            store
                .mark_life_event_processed("main-115", "ev-100", "upload", "fid-1", "a.mkv")
                .await
                .unwrap()
        );
        store
            .save_strm_baseline(&StrmIncrementalBaselineRow {
                task_key: "strm:0".into(),
                account_key: "main-115".into(),
                root_path: "/Movies".into(),
                output_dir: "/strm".into(),
                binding_generation: 2,
                cursor: "cursor-999".into(),
                root_cid: "10".into(),
                last_full_sync_at: Utc::now().to_rfc3339(),
                snapshot_gzip: None,
                updated_at: String::new(),
            })
            .await
            .unwrap();

        store
            .reset_cursor_for_generation("main-115", 3)
            .await
            .unwrap();
        let st = store
            .get_life_event_state("main-115")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.binding_generation, 3);
        assert_eq!(st.cursor, "");
        assert_eq!(st.init_mode, "latest");
        assert_eq!(st.last_error, "");
        assert_eq!(st.consecutive_failures, 0);
        assert!(store.get_strm_baseline("strm:0").await.unwrap().is_none());
        // Processed event dedupe was cleared so ev-100 can be accepted again on the new account
        assert!(
            store
                .mark_life_event_processed("main-115", "ev-100", "upload", "fid-2", "b.mkv")
                .await
                .unwrap()
        );

        // Resetting a previously unseen account creates its state row cleanly
        store
            .reset_cursor_for_generation("brand-new-115", 4)
            .await
            .unwrap();
        let st_new = store
            .get_life_event_state("brand-new-115")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st_new.binding_generation, 4);
        assert_eq!(st_new.cursor, "");
    }

    #[tokio::test]
    async fn run_cleanup_compares_mixed_timestamp_formats_and_reports_table_errors() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let now = Utc::now();
        // Same calendar day as 30d cutoff, +2 hours newer in SQLite space format:
        // Naive string comparison would falsely delete this because ' ' (32) < 'T' (84)!
        let keep_space_same_day = (now - chrono::Duration::days(30) + chrono::Duration::hours(2))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        // 2 hours older than 30d cutoff in SQLite space format -> MUST be deleted
        let old_space = (now - chrono::Duration::days(30) - chrono::Duration::hours(2))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        // +08:00 timezone row whose UTC instant is 2 hours older than 30d cutoff -> MUST be deleted
        let old_tz = (now - chrono::Duration::days(30) - chrono::Duration::hours(2)
            + chrono::Duration::hours(8))
        .format("%Y-%m-%d %H:%M:%S+08:00")
        .to_string();
        // +08:00 timezone row whose UTC instant is 2 hours newer than 30d cutoff -> MUST be kept
        let keep_tz = (now - chrono::Duration::days(30)
            + chrono::Duration::hours(2)
            + chrono::Duration::hours(8))
        .format("%Y-%m-%d %H:%M:%S+08:00")
        .to_string();
        // Standard RFC3339 Z row older than 30d -> MUST be deleted
        let old_rfc3339 = (now - chrono::Duration::days(31))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();

        for (msg, ts) in [
            ("keep_space_same_day", &keep_space_same_day),
            ("old_space", &old_space),
            ("old_tz", &old_tz),
            ("keep_tz", &keep_tz),
            ("old_rfc3339", &old_rfc3339),
        ] {
            sqlx::query("INSERT INTO system_logs (level, category, message, created_at) VALUES ('info', 'sys', ?, ?)")
                .bind(msg)
                .bind(ts)
                .execute(store.pool())
                .await
                .unwrap();
        }

        let report = store.run_cleanup().await.unwrap();
        assert_eq!(report.system_logs, 3);
        assert_eq!(report.failed_tables, 0);
        assert!(report.errors.is_empty());

        let remaining: Vec<(String,)> =
            sqlx::query_as("SELECT message FROM system_logs ORDER BY message ASC")
                .fetch_all(store.pool())
                .await
                .unwrap();
        let names: Vec<&str> = remaining.iter().map(|(m,)| m.as_str()).collect();
        assert_eq!(names, vec!["keep_space_same_day", "keep_tz"]);

        // Error visibility: drop one historical table and verify cleanup still cleans others
        // while reporting the error in `failed_tables` and `errors`.
        sqlx::query("DROP TABLE transfer_logs")
            .execute(store.pool())
            .await
            .unwrap();
        let report_with_err = store.run_cleanup().await.unwrap();
        assert_eq!(report_with_err.failed_tables, 1);
        assert_eq!(report_with_err.errors.len(), 1);
        assert!(report_with_err.errors[0].contains("transfer_logs"));
    }

    #[tokio::test]
    async fn remote_file_cache_and_files_full_crud_and_remote_id_resolution() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let item = RemoteFileCacheRow {
            driver_name: "115-main".into(),
            parent_path: "/Movies".into(),
            path: "/Movies/Dune.mkv".into(),
            file_id: "fid_dune_1".into(),
            parent_id: "cid_movies".into(),
            name: "Dune.mkv".into(),
            is_dir: false,
            size: 10_000,
            modified_at: 1_700_000_000,
            pick_code: "pc_dune_1".into(),
            sha1: "AABB1122".into(),
            ..Default::default()
        };
        store.upsert_remote_file(&item).await.unwrap();

        // Lookup by path (driver-scoped & driver-agnostic)
        let by_path = store
            .get_remote_file_by_path("115-main", "/Movies/Dune.mkv")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_path.file_id, "fid_dune_1");
        assert_eq!(
            store
                .get_remote_file_by_path("", "/Movies/Dune.mkv")
                .await
                .unwrap()
                .unwrap()
                .file_id,
            "fid_dune_1"
        );

        // Lookup by remote_file_id (driver-scoped & driver-agnostic) and pick_code
        assert_eq!(
            store
                .get_remote_file_by_remote_id("115-main", "fid_dune_1")
                .await
                .unwrap()
                .unwrap()
                .path,
            "/Movies/Dune.mkv"
        );
        assert_eq!(
            store
                .get_remote_file_by_remote_id("", "fid_dune_1")
                .await
                .unwrap()
                .unwrap()
                .pick_code,
            "pc_dune_1"
        );
        assert_eq!(
            store
                .get_remote_file_by_pick_code("pc_dune_1")
                .await
                .unwrap()
                .unwrap()
                .file_id,
            "fid_dune_1"
        );

        // Upsert updates existing (driver_name, path) with new remote_file_id
        let mut updated = item.clone();
        updated.file_id = "fid_dune_2".into();
        updated.pick_code = "pc_dune_2".into();
        store.upsert_remote_file(&updated).await.unwrap();
        assert_eq!(
            store
                .resolve_remote_file_id_by_path("115-main", "/Movies/Dune.mkv")
                .await
                .unwrap(),
            Some("fid_dune_2".into())
        );

        // Fallback resolution from `files` table + replacing fid at same UNIQUE(path)
        store
            .upsert_file(&FileRow {
                fid: "fid_files_old".into(),
                cid: "cid_tv".into(),
                name: "S01E01.mkv".into(),
                path: "/TV/Show/S01E01.mkv".into(),
                pick_code: "pc_tv_1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .upsert_file(&FileRow {
                fid: "fid_files_new".into(),
                cid: "cid_tv".into(),
                name: "S01E01.mkv".into(),
                path: "/TV/Show/S01E01.mkv".into(),
                pick_code: "pc_tv_2".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            store
                .get_file_by_fid("fid_files_old")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .get_file_by_pick_code("pc_tv_2")
                .await
                .unwrap()
                .unwrap()
                .fid,
            "fid_files_new"
        );
        assert_eq!(
            store
                .resolve_remote_file_id_by_path("115-main", "/TV/Show/S01E01.mkv")
                .await
                .unwrap(),
            Some("fid_files_new".into())
        );

        // Delete helpers for remote_file_cache and files
        assert_eq!(
            store
                .delete_remote_file_by_remote_id("115-main", "fid_dune_2")
                .await
                .unwrap(),
            1
        );
        assert!(
            store
                .get_remote_file_by_path("115-main", "/Movies/Dune.mkv")
                .await
                .unwrap()
                .is_none()
        );

        store
            .upsert_remote_files_batch(&[
                RemoteFileCacheRow {
                    driver_name: "115-main".into(),
                    path: "/Series/A/E01.mkv".into(),
                    file_id: "fa1".into(),
                    ..Default::default()
                },
                RemoteFileCacheRow {
                    driver_name: "115-main".into(),
                    path: "/Series/A/E02.mkv".into(),
                    file_id: "fa2".into(),
                    ..Default::default()
                },
                RemoteFileCacheRow {
                    driver_name: "115-main".into(),
                    path: "/Series/AB/E01.mkv".into(),
                    file_id: "fab1".into(),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        assert_eq!(
            store
                .delete_remote_file_by_path("115-main", "/Series/A/E01.mkv")
                .await
                .unwrap(),
            1
        );
        // Prefix delete on `/Series/A` must NOT delete sibling `/Series/AB/...`
        assert_eq!(
            store
                .delete_remote_files_by_path_prefix("115-main", "/Series/A")
                .await
                .unwrap(),
            1
        );
        assert!(
            store
                .get_remote_file_by_path("115-main", "/Series/AB/E01.mkv")
                .await
                .unwrap()
                .is_some()
        );

        assert_eq!(
            store
                .delete_file_by_path("/TV/Show/S01E01.mkv")
                .await
                .unwrap(),
            1
        );
        store
            .upsert_files_batch(&[
                FileRow {
                    fid: "fx1".into(),
                    path: "/Dir/Sub/1.mkv".into(),
                    ..Default::default()
                },
                FileRow {
                    fid: "fx2".into(),
                    path: "/Dir/Sub2/1.mkv".into(),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        assert_eq!(
            store.delete_files_by_path_prefix("/Dir/Sub").await.unwrap(),
            1
        );
        assert!(store.get_file_by_fid("fx2").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn pending_deletions_due_count_summary_and_unclamped_circuit_breaker_limit() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let past = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        let future = (Utc::now() + chrono::Duration::hours(24)).to_rfc3339();

        // Insert 505 due pending rows (more than old hardcoded 500 clamp!) + 2 non-due/purged rows
        let mut tx = store.begin_immediate().await.unwrap();
        for idx in 0..505_i64 {
            sqlx::query(
                r#"INSERT INTO pending_deletions
                   (source, driver_name, remote_file_id, remote_path, local_path, size_bytes,
                    reason, status, purge_after, error_message)
                   VALUES ('wash', '115', ?, ?, '', 1024, 'upgrade', 'pending', ?, '')"#,
            )
            .bind(format!("rf_{idx}"))
            .bind(format!("/Movies/file_{idx}.mkv"))
            .bind(&past)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        sqlx::query(
            r#"INSERT INTO pending_deletions
               (source, driver_name, remote_file_id, remote_path, local_path, size_bytes,
                reason, status, purge_after, error_message)
               VALUES
               ('wash', '115', 'rf_future', '/Movies/future.mkv', '', 9999, 'upgrade', 'pending', ?, ''),
               ('wash', '115', 'rf_done', '/Movies/done.mkv', '', 9999, 'upgrade', 'purged', ?, '')"#,
        )
        .bind(&future)
        .bind(&past)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();

        // Exact count & byte summary ignore SQL LIMIT completely
        assert_eq!(store.count_due_pending_deletions().await.unwrap(), 505);
        assert_eq!(
            store.summarize_due_pending_deletions().await.unwrap(),
            (505, 505 * 1024)
        );

        // Passing limit_files + 1 (e.g. 501) is NOT silently clamped to 500!
        let probe = store.list_due_pending_deletions(501).await.unwrap();
        assert_eq!(probe.len(), 501);
        // limit <= 0 defaults to 500 (Go parity)
        assert_eq!(
            store.list_due_pending_deletions(0).await.unwrap().len(),
            500
        );
    }

    #[tokio::test]
    async fn log_anomaly_normalization_and_fingerprinting_dedupes_dynamic_tokens() {
        // 1. Verify NIST SHA-256 test vector ("abc")
        let abc_digest = repos_logs::sha256_bytes(b"abc");
        let mut abc_hex = String::new();
        for b in abc_digest {
            use std::fmt::Write as _;
            let _ = write!(&mut abc_hex, "{b:02x}");
        }
        assert_eq!(
            abc_hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // 2. Dynamic UUIDs, timestamps, URLs, pickcodes (labeled/prefixed/standalone), numbers
        let m1 = "115 download failed at 2026-12-26T05:53:24.123Z req=550e8400-e29b-41d4-a716-446655440000 pick_code=eb8z9k2m4p7q1r3s5 alt=pc_abc123 raw eb8z9k2m4p7q1r3s5 retry 1 url https://cdn1.115.com/dl?k=111";
        let m2 = "115 download failed at 2026-12-26 13:59:59 +0800 CST req=123e4567-e89b-12d3-a456-426614174000 pickcode: z9y8x7w6v5u4t3s2r alt=pc_xyz987 raw z9y8x7w6v5u4t3s2r retry 42 url https://cdn2.115.com/dl?k=999";
        let n1 = normalize_log_anomaly_message(m1);
        let n2 = normalize_log_anomaly_message(m2);
        assert_eq!(n1, n2);
        assert!(n1.contains("<ts>"));
        assert!(n1.contains("<uuid>"));
        assert!(n1.contains("pick_code=<pickcode>"));
        assert!(n1.contains("<pickcode>"));
        assert!(n1.contains("<id>"));
        assert!(n1.contains("<n>"));
        assert!(n1.contains("<url>"));

        let fp1 = build_log_anomaly_fingerprint("Playback", "", m1);
        let fp2 = build_log_anomaly_fingerprint("playback", "", m2);
        assert_eq!(fp1.len(), 32);
        assert_eq!(fp1, fp2);

        // Distinct error text produces distinct fingerprint
        let fp_other = build_log_anomaly_fingerprint("playback", "", "emby websocket disconnected");
        assert_ne!(fp1, fp_other);

        // Explicit action key takes precedence over message variations (Go BuildLogAnomalyFingerprint parity)
        assert_eq!(
            build_log_anomaly_fingerprint("p115", "p115.waf", "error A 123"),
            build_log_anomaly_fingerprint("P115", "P115.WAF", "completely different B 999")
        );

        // 3. Persistent throttle deduplicates repeated errors with varying dynamic tokens
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let d1 = store
            .evaluate_log_anomaly_for_message("playback", "", m1, 600)
            .await
            .unwrap();
        assert!(d1.allow);
        let d2 = store
            .evaluate_log_anomaly_for_message("playback", "", m2, 600)
            .await
            .unwrap();
        assert!(!d2.allow);
        assert_eq!(d2.suppressed_before, 1);

        // Legacy `syslog:<level>:<category>:<msg>` fingerprints also normalize dynamic tokens!
        let s1 = store
            .evaluate_log_anomaly_throttle(
                "syslog:error:strm:sync failed for pick_code=ab12cd34ef56 at 2026-12-26T01:00:00Z id=101",
                "strm",
                "sync failed",
                600,
            )
            .await
            .unwrap();
        assert!(s1.allow);
        let s2 = store
            .evaluate_log_anomaly_throttle(
                "syslog:error:strm:sync failed for pick_code=zz99yy88xx77 at 2026-12-26T02:00:00Z id=202",
                "strm",
                "sync failed",
                600,
            )
            .await
            .unwrap();
        assert!(!s2.allow);
        assert_eq!(s2.suppressed_before, 1);

        // Distinct explicit static keys stay distinct (do not collide)
        assert!(
            store
                .evaluate_log_anomaly_throttle("rule-1", "sys", "a", 600)
                .await
                .unwrap()
                .allow
        );
        assert!(
            store
                .evaluate_log_anomaly_throttle("rule-2", "sys", "b", 600)
                .await
                .unwrap()
                .allow
        );
    }

    #[tokio::test]
    async fn remote_dir_folder_and_file_dir_cache_repos_work() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // 1. remote_dir_cache CRUD
        store
            .upsert_remote_dir_cache("115-main", "115", "/Movies", "cid_100")
            .await
            .unwrap();
        store
            .upsert_remote_dir_cache("115-main", "115", "/TV", "cid_200")
            .await
            .unwrap();
        store
            .upsert_remote_dir_cache("webdav-nas", "webdav", "/Movies", "dav_1")
            .await
            .unwrap();

        let dir_row = store
            .get_remote_dir_cache("115-main", "/Movies")
            .await
            .unwrap()
            .expect("remote_dir_cache hit");
        assert_eq!(dir_row.folder_id, "cid_100");
        assert_eq!(dir_row.driver_type, "115");

        let by_fid = store
            .get_remote_dir_cache_by_folder_id("115-main", "cid_200")
            .await
            .unwrap()
            .expect("lookup by folder_id");
        assert_eq!(by_fid.path, "/TV");

        assert_eq!(
            store
                .delete_remote_dir_cache("115-main", "/TV")
                .await
                .unwrap(),
            1
        );
        assert!(
            store
                .get_remote_dir_cache("115-main", "/TV")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .clear_remote_dir_cache_for_driver("115-main")
                .await
                .unwrap(),
            1
        );
        // Other driver untouched
        assert!(
            store
                .get_remote_dir_cache("webdav-nas", "/Movies")
                .await
                .unwrap()
                .is_some()
        );

        // 2. remote_folder_cache upsert, list, and atomic replace_remote_folder_children
        store
            .upsert_remote_folder_cache(&RemoteFolderCacheRow {
                driver_name: "115-main".into(),
                driver_type: "115".into(),
                parent_path: "/".into(),
                path: "/Zebra".into(),
                folder_id: "cid_z".into(),
                name: "Zebra".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .upsert_remote_folder_cache(&RemoteFolderCacheRow {
                driver_name: "115-main".into(),
                driver_type: "115".into(),
                parent_path: "/".into(),
                path: "/alpha".into(),
                folder_id: "cid_a".into(),
                name: "alpha".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let listed = store
            .list_remote_folder_cache("115-main", "/")
            .await
            .unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "alpha");
        assert_eq!(listed[1].name, "Zebra");

        let replaced = store
            .replace_remote_folder_children(
                &RemoteDirCacheRow {
                    driver_name: "115-main".into(),
                    driver_type: "115".into(),
                    path: "/".into(),
                    folder_id: "0".into(),
                    ..Default::default()
                },
                &[RemoteFolderCacheRow {
                    driver_name: "115-main".into(),
                    driver_type: "115".into(),
                    parent_path: "/".into(),
                    path: "/Cinema".into(),
                    folder_id: "cid_cinema".into(),
                    name: "Cinema".into(),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        assert_eq!(replaced, 1);
        let after = store
            .list_remote_folder_cache("115-main", "/")
            .await
            .unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].folder_id, "cid_cinema");
        // Child folder projected into remote_dir_cache as well
        assert_eq!(
            store
                .get_remote_dir_cache("115-main", "/Cinema")
                .await
                .unwrap()
                .unwrap()
                .folder_id,
            "cid_cinema"
        );

        // 3. remote_file_dir_cache CRUD
        store
            .upsert_remote_file_dir_cache("115-main", "/Cinema/4K", "cid_4k")
            .await
            .unwrap();
        let fdir = store
            .get_remote_file_dir_cache("115-main", "/Cinema/4K")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fdir.folder_id, "cid_4k");
        assert_eq!(
            store
                .get_remote_file_dir_cache_by_folder_id("115-main", "cid_4k")
                .await
                .unwrap()
                .unwrap()
                .path,
            "/Cinema/4K"
        );
        assert_eq!(
            store
                .delete_remote_file_dir_cache("115-main", "/Cinema/4K")
                .await
                .unwrap(),
            1
        );
        assert!(
            store
                .get_remote_file_dir_cache("115-main", "/Cinema/4K")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn emby_path_cache_transfer_logs_share_names_and_api_logs_work() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // 1. emby_path_cache
        store
            .upsert_emby_path_cache("item-1", "/Media/A.mkv")
            .await
            .unwrap();
        store
            .upsert_emby_path_cache("item-2", "pickcode:pc_xyz")
            .await
            .unwrap();
        assert_eq!(
            store
                .get_emby_path_cache("item-1")
                .await
                .unwrap()
                .as_deref(),
            Some("/Media/A.mkv")
        );
        assert_eq!(store.count_emby_path_cache().await.unwrap(), 2);
        assert_eq!(store.delete_emby_path_cache("item-1").await.unwrap(), 1);
        assert_eq!(store.clear_emby_path_cache().await.unwrap(), 1);
        assert_eq!(store.count_emby_path_cache().await.unwrap(), 0);

        // 2. transfer_logs
        let id1 = store
            .insert_transfer_log(&TransferLogRow {
                path: "/a.mkv".into(),
                src: "/src/a.mkv".into(),
                dst: "/dst/a.mkv".into(),
                status: "success".into(),
                size: 1024,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(id1 > 0);
        let batch_n = store
            .insert_transfer_logs_batch(&[
                TransferLogRow {
                    path: "/b.mkv".into(),
                    status: "success".into(),
                    size: 2048,
                    ..Default::default()
                },
                TransferLogRow {
                    path: "/c.mkv".into(),
                    status: "failed".into(),
                    size: 512,
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        assert_eq!(batch_n, 2);
        let page1 = store.list_transfer_logs(2, 0).await.unwrap();
        let page2 = store.list_transfer_logs(2, 2).await.unwrap();
        assert_eq!(page1.len(), 2);
        assert_eq!(page2.len(), 1);

        // 3. share_transfer_original_names
        let sid = store
            .upsert_share_transfer_original_name(&ShareTransferOriginalNameRow {
                original_name: "Dune.Part.Two.2024.2160p.mkv".into(),
                original_path: "/Share/Dune.Part.Two.2024.2160p.mkv".into(),
                share_code: "sc_abc".into(),
                save_path: "/Inbox".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(sid > 0);
        let found = store
            .find_share_transfer_original_name("  dune.part.two.2024.2160p.mkv ")
            .await
            .unwrap()
            .expect("case-insensitive lookup");
        assert_eq!(found.share_code, "sc_abc");
        let by_code = store
            .list_share_transfer_original_names(Some("sc_abc"), 20, 0)
            .await
            .unwrap();
        assert_eq!(by_code.len(), 1);
        assert!(
            store
                .list_share_transfer_original_names(Some("other"), 20, 0)
                .await
                .unwrap()
                .is_empty()
        );

        // 4. api_request_logs insert & filtered listing
        store
            .insert_api_request_log(&ApiRequestLogEntry {
                event_type: "http".into(),
                category: "115".into(),
                method: "GET".into(),
                url: "/api/115/folders".into(),
                status_code: 200,
                driver_type: "115".into(),
                account_name: "main".into(),
                duration_ms: 42,
                is_success: true,
                error_msg: String::new(),
                request_size: 0,
                response_size: 1200,
                client_ip: "127.0.0.1".into(),
                extra: String::new(),
            })
            .await
            .unwrap();
        store
            .insert_api_request_log(&ApiRequestLogEntry {
                event_type: "http".into(),
                category: "115".into(),
                method: "POST".into(),
                url: "/api/115/upload".into(),
                status_code: 502,
                driver_type: "115".into(),
                account_name: "main".into(),
                duration_ms: 300,
                is_success: false,
                error_msg: "upstream 502".into(),
                request_size: 128,
                response_size: 0,
                client_ip: "127.0.0.1".into(),
                extra: String::new(),
            })
            .await
            .unwrap();
        let errors = store
            .list_api_request_logs(Some("post"), Some("/api/115/"), Some(500), 10, 0)
            .await
            .unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].url, "/api/115/upload");
        assert_eq!(errors[0].status_code, 502);
        let all_115 = store
            .list_api_request_logs(None, Some("/api/115/"), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(all_115.len(), 2);
    }

    #[tokio::test]
    async fn hexpool_full_crud_sync_and_transfer_logs_work() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let f1 = store
            .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115-a".into(),
                sha1: "aa11".into(),
                file_size: 1000,
                file_name: "Movie1.mkv".into(),
                file_path: "/Movies/Movie1.mkv".into(),
                pick_code: "pc_1".into(),
                media_type: "movie".into(),
                tmdb_id: 101,
                tmdb_title: "Movie One".into(),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "2160p".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "strm".into(),
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(f1.sha1, "AA11");
        assert!(f1.enabled);

        let f2 = store
            .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115-a".into(),
                sha1: "bb22".into(),
                file_size: 2000,
                file_name: "Movie2.mkv".into(),
                file_path: "/Movies/Movie2.mkv".into(),
                pick_code: "pc_2".into(),
                media_type: "movie".into(),
                tmdb_id: 202,
                tmdb_title: "Movie Two".into(),
                tmdb_year: 2025,
                season: 0,
                episode: 0,
                quality: "1080p".into(),
                source: "BluRay".into(),
                video_codec: "x265".into(),
                publish_origin: "strm".into(),
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let _f3_other_driver = store
            .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115-b".into(),
                sha1: "aa11".into(),
                file_size: 1000,
                file_name: "Movie1.mkv".into(),
                file_path: "/Backup/Movie1.mkv".into(),
                pick_code: "pc_b1".into(),
                media_type: "movie".into(),
                tmdb_id: 101,
                tmdb_title: "Movie One".into(),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "2160p".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "strm".into(),
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // find_other_enabled_hexpool_sha1s detects AA11 is still published on 115-b
        let still_enabled = store
            .find_other_enabled_hexpool_sha1s(&["AA11".into(), "BB22".into()], &[f1.id, f2.id])
            .await
            .unwrap();
        assert!(still_enabled.contains("AA11"));
        assert!(!still_enabled.contains("BB22"));

        // mark disabled by pick_code
        assert_eq!(
            store
                .mark_hexpool_published_disabled_by_pick_code("115-a", "pc_2")
                .await
                .unwrap(),
            1
        );
        let enabled_a = store
            .list_hexpool_published_files(Some("115-a"), true, 50, 0)
            .await
            .unwrap();
        assert_eq!(enabled_a.len(), 1);
        assert_eq!(enabled_a[0].sha1, "AA11");

        // Re-enable via set_hexpool_published_enabled
        assert_eq!(
            store
                .set_hexpool_published_enabled(f2.id, true)
                .await
                .unwrap(),
            1
        );
        let by_path = store
            .list_hexpool_enabled_by_paths_or_sha1s(
                Some("115-a"),
                &["Movies/Movie2.mkv".into()],
                &[],
            )
            .await
            .unwrap();
        assert_eq!(by_path.len(), 1);
        assert_eq!(by_path[0].id, f2.id);

        // delete_hexpool_published_files_not_in_keys removes BB22 on 115-a while keeping AA11 & 115-b
        let pruned = store
            .delete_hexpool_published_files_not_in_keys("115-a", &["aa11".into()])
            .await
            .unwrap();
        assert_eq!(pruned, 1);
        assert!(
            store
                .get_hexpool_published_file(f2.id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .delete_hexpool_published_file_by_id(f1.id)
                .await
                .unwrap(),
            1
        );
        // 115-b still untouched
        assert_eq!(
            store
                .list_hexpool_published_files(Some("115-b"), true, 50, 0)
                .await
                .unwrap()
                .len(),
            1
        );

        // Transfer logs pagination
        for i in 0..3 {
            store
                .insert_hexpool_transfer_log(&HexPoolTransferLogRow {
                    direction: if i == 0 {
                        "receive".into()
                    } else {
                        "assist".into()
                    },
                    sha1: format!("SHA{i}"),
                    file_name: format!("f{i}.mkv"),
                    status: "success".into(),
                    latency_ms: 15,
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        assert_eq!(store.count_hexpool_transfer_logs(None).await.unwrap(), 3);
        assert_eq!(
            store
                .count_hexpool_transfer_logs(Some("assist"))
                .await
                .unwrap(),
            2
        );
        let page = store
            .list_hexpool_transfer_logs_page(Some("assist"), 1, 1)
            .await
            .unwrap();
        assert_eq!(page.len(), 1);
    }

    #[tokio::test]
    async fn media_segments_batch_over_500_and_atomic_circuit_state_work() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // Seed 520 distinct items inside one transaction so >500 chunking is exercised thoroughly.
        let now = Utc::now().to_rfc3339();
        let mut tx = store.begin_immediate().await.unwrap();
        let mut item_ids = Vec::with_capacity(525);
        for i in 0..520 {
            let item_id = format!("item-{i:04}");
            sqlx::query(
                r#"INSERT INTO media_segments
                   (item_id, segment_type, start_ms, end_ms, source, confidence, status, checked_at, created_at, updated_at)
                   VALUES (?, 'intro', 1000, 90000, 'introdb', 0.95, 'ok', ?, ?, ?)"#,
            )
            .bind(&item_id)
            .bind(&now)
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .unwrap();
            item_ids.push(item_id);
        }
        tx.commit().await.unwrap();
        // Add duplicates & blanks to confirm deduplication
        item_ids.push("item-0001".into());
        item_ids.push("   ".into());

        let grouped = store
            .list_media_segments_for_items(&item_ids)
            .await
            .unwrap();
        assert_eq!(grouped.len(), 520);
        assert_eq!(grouped.get("item-0519").unwrap()[0].end_ms, 90_000);

        // Atomic circuit breaker state transitions
        let s1 = store
            .record_segment_source_circuit_outcome("IntroDB", false, 300, 3)
            .await
            .unwrap();
        assert_eq!(s1.source, "introdb");
        assert_eq!(s1.consecutive_failures, 1);
        assert!(s1.open_until.is_none());

        let s2 = store
            .record_segment_source_circuit_outcome("IntroDB", false, 300, 3)
            .await
            .unwrap();
        assert_eq!(s2.consecutive_failures, 2);
        assert!(s2.open_until.is_none());

        let s3 = store
            .record_segment_source_circuit_outcome("IntroDB", false, 600, 3)
            .await
            .unwrap();
        assert_eq!(s3.consecutive_failures, 3);
        let opened_until = parse_compat_timestamp(s3.open_until.as_deref().unwrap()).unwrap();
        assert!(opened_until > Utc::now() + chrono::Duration::seconds(500));

        // Shorter cooldown must NOT shrink an already-open longer window!
        let s4 = store
            .record_segment_source_circuit_outcome("IntroDB", false, 30, 3)
            .await
            .unwrap();
        assert_eq!(s4.consecutive_failures, 4);
        let still_until = parse_compat_timestamp(s4.open_until.as_deref().unwrap()).unwrap();
        assert_eq!(still_until, opened_until);

        // Success resets failures & closes circuit
        let ok_state = store
            .record_segment_source_circuit_outcome("IntroDB", true, 300, 3)
            .await
            .unwrap();
        assert_eq!(ok_state.consecutive_failures, 0);
        assert!(ok_state.open_until.is_none());
        assert!(ok_state.last_success_at.is_some());
    }

    #[tokio::test]
    async fn internal_state_json_store_and_extended_timestamp_normalization_work() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("wave13_audit23.db");
        let db = Database::open(&db_path).await.unwrap();
        let store = db.store();

        // 1. Internal state store uses reserved "__internal__" scope isolated from normal user prefs
        assert!(
            store
                .get_internal_state_json("pt_keepalive_status")
                .await
                .unwrap()
                .is_none()
        );
        store
            .set_internal_state_json("pt_keepalive_status", r#"{"ok":true,"sites":3}"#)
            .await
            .unwrap();
        store
            .set_internal_state_json("debug_115_enabled", "true")
            .await
            .unwrap();
        assert_eq!(
            store
                .get_internal_state_json("pt_keepalive_status")
                .await
                .unwrap()
                .as_deref(),
            Some(r#"{"ok":true,"sites":3}"#)
        );
        // Never visible under admin/default user preferences
        assert!(
            store
                .list_user_preferences("admin")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .delete_internal_state("debug_115_enabled")
                .await
                .unwrap(),
            1
        );
        assert!(
            store
                .get_internal_state_json("debug_115_enabled")
                .await
                .unwrap()
                .is_none()
        );

        // 2. Seed legacy space-formatted timestamps in Audit 2.3 newly covered columns & re-open DB
        sqlx::query(
            "INSERT INTO remote_dir_cache (driver_name, driver_type, path, folder_id, updated_at) VALUES ('115', '115', '/Test', '1', '2026-06-01 12:00:00 +0800 CST')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO share_transfer_snapshots (share_code, save_path, status, updated_at) VALUES ('sc1', '/In', 'pending', '2026-06-01 12:00:00 +0800 CST')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO segment_backfill_queue (item_id, status, next_retry_at, updated_at) VALUES ('ep-1', 'processing', '2026-06-01 12:00:00 +0800 CST', '2026-06-01 12:00:00 +0800 CST')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        db.pool().close().await;

        let db2 = Database::open(&db_path).await.unwrap();
        let dir_row = db2
            .store()
            .get_remote_dir_cache("115", "/Test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dir_row.updated_at, "2026-06-01T04:00:00+00:00");
        let (snap_ts,): (String,) = sqlx::query_as(
            "SELECT updated_at FROM share_transfer_snapshots WHERE share_code = 'sc1'",
        )
        .fetch_one(db2.pool())
        .await
        .unwrap();
        assert_eq!(snap_ts, "2026-06-01T04:00:00+00:00");
        let (bf_ts,): (String,) =
            sqlx::query_as("SELECT updated_at FROM segment_backfill_queue WHERE item_id = 'ep-1'")
                .fetch_one(db2.pool())
                .await
                .unwrap();
        assert_eq!(bf_ts, "2026-06-01T04:00:00+00:00");
    }

    #[test]
    fn wave26_d1_emby_expiry_bare_date_matches_local_calendar_in_utc_plus_8() {
        use chrono::{FixedOffset, TimeZone};
        let tz8 = FixedOffset::east_opt(8 * 3600).unwrap();
        // 2026-12-27 01:00:00 +08:00 (where 2026-12-26T23:59:59Z would falsely be 2026-12-27 07:59:59 +08!)
        let now_plus8 = tz8.with_ymd_and_hms(2026, 12, 27, 1, 0, 0).unwrap();

        assert!(
            is_emby_account_expired_in_tz(Some("2026-12-26"), false, now_plus8),
            "yesterday bare YYYY-MM-DD must already be expired at 01:00 +08:00"
        );
        assert_eq!(
            emby_account_days_left_in_tz(Some("2026-12-26"), false, now_plus8),
            0
        );
        assert!(
            !is_emby_account_expired_in_tz(Some("2026-12-27"), false, now_plus8),
            "today bare YYYY-MM-DD must remain active all day"
        );
        assert_eq!(
            emby_account_days_left_in_tz(Some("2026-12-27"), false, now_plus8),
            1
        );
        assert_eq!(
            emby_account_days_left_in_tz(Some("2026-12-28"), false, now_plus8),
            2
        );
        assert!(
            !is_emby_account_expired_in_tz(Some("2026-12-26"), true, now_plus8),
            "never_expires must override expiry date"
        );
        assert_eq!(
            emby_account_days_left_in_tz(Some("2026-12-28"), true, now_plus8),
            0
        );
    }

    #[test]
    fn wave27_d1_parse_emby_account_expiry_end_in_tz_avoids_utc_plus_one_day_drift() {
        use chrono::{FixedOffset, TimeZone};
        let tz8 = FixedOffset::east_opt(8 * 3600).unwrap();
        let tz_m5 = FixedOffset::west_opt(5 * 3600).unwrap();

        // UTC+8: bare "2026-12-30" -> 2026-12-30 23:59:59 +08:00 (2026-12-30T15:59:59Z)
        let exp_utc = parse_emby_account_expiry_end_in_tz("2026-12-30", &tz8).unwrap();
        assert_eq!(exp_utc.to_rfc3339(), "2026-12-30T15:59:59+00:00");
        // Extending by +1 day yields calendar date 2026-12-31 in +08:00 (NOT 2027-01-01!).
        let extended = exp_utc + chrono::Duration::days(1);
        assert_eq!(
            emby_account_expiry_date_in_tz(Some(&extended.to_rfc3339()), &tz8),
            Some(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap())
        );
        // At 2026-12-31 01:00 +08:00 (2026-12-30T17:00:00Z), "2026-12-30" is already expired.
        let now_after_midnight_p8 = tz8
            .with_ymd_and_hms(2026, 12, 31, 1, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        assert!(exp_utc < now_after_midnight_p8);

        // UTC-5: bare "2026-12-30" -> 2026-12-30 23:59:59 -05:00 (2026-12-31T04:59:59Z)
        let exp_m5 = parse_emby_account_expiry_end_in_tz("2026-12-30", &tz_m5).unwrap();
        assert_eq!(exp_m5.to_rfc3339(), "2026-12-31T04:59:59+00:00");
        // At 2026-12-30 20:00 -05:00 (2026-12-31T01:00:00Z), account is still active!
        let now_evening_m5 = tz_m5
            .with_ymd_and_hms(2026, 12, 30, 20, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        assert!(exp_m5 > now_evening_m5);
    }

    #[tokio::test]
    async fn legacy_timestamp_normalization_handles_all_formats_pk_types_and_edge_cases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ts_formats.db");

        // Initialize full schema first, then inject legacy space-formatted timestamps across both
        // INTEGER PRIMARY KEY (`resource_candidates`) and TEXT PRIMARY KEY (`emby_invites`,
        // `emby_user_accounts`) tables, and re-run `Database::connect`.
        {
            let db = Database::connect(&db_path).await.unwrap();
            let pool = db.pool();

            let cases: &[(&str, Option<&str>, &str, &str)] = &[
                // (fingerprint, published_at, observed_at, expected_published_or_observed)
                (
                    "utc-nano",
                    Some("2026-12-20 07:45:13.158525836+00:00"),
                    "2026-12-20 07:45:13+00:00",
                    "2026-12-20T07:45:13.158525836+00:00|2026-12-20T07:45:13+00:00",
                ),
                (
                    "utc-z-and-naive",
                    Some("2026-12-20 07:45:13.123Z"),
                    "2026-12-20 07:45:13",
                    "2026-12-20T07:45:13.123+00:00|2026-12-20T07:45:13+00:00",
                ),
                (
                    "naive-frac-and-z",
                    Some("2026-12-20 07:45:13.654321"),
                    "2026-12-20 07:45:13Z",
                    "2026-12-20T07:45:13.654321+00:00|2026-12-20T07:45:13+00:00",
                ),
                (
                    "modernc-utc",
                    Some("2026-01-01 12:00:00.123456 +0000 UTC"),
                    "2026-01-01 12:00:00 +0000 UTC",
                    "2026-01-01T12:00:00.123456+00:00|2026-01-01T12:00:00+00:00",
                ),
                (
                    "offset-plus8-cross-year",
                    Some("2026-01-01 00:30:00.158525836+08:00"),
                    "2026-12-25 23:59:59+08:00",
                    "2025-12-31T16:30:00.158525836+00:00|2026-12-25T15:59:59+00:00",
                ),
                (
                    "offset-neg-and-halfhour",
                    Some("2026-12-25 23:59:59-07:00"),
                    "2026-12-20 07:45:13.5+05:30",
                    "2026-12-26T06:59:59+00:00|2026-12-20T02:15:13.5+00:00",
                ),
                (
                    "modernc-cst-and-monotonic-fallback",
                    Some("2026-01-01 12:00:00.123456 +0800 CST m=+0.042"),
                    "2026-01-01 12:00:00 +0800 CST",
                    "2026-01-01T04:00:00.123456+00:00|2026-01-01T04:00:00+00:00",
                ),
                (
                    "trimmed-fallback-and-already-rfc3339",
                    Some("  2026-12-20 07:45:13+00:00  "),
                    "2026-12-20T07:45:13+00:00",
                    "2026-12-20T07:45:13+00:00|2026-12-20T07:45:13+00:00",
                ),
                (
                    "null-and-unparseable",
                    None,
                    "not a valid timestamp",
                    "<NULL>|not a valid timestamp",
                ),
            ];

            for (fp, pub_at, obs_at, _) in cases {
                sqlx::query(
                    "INSERT INTO resource_candidates (fingerprint, title, published_at, observed_at, last_seen_at, created_at, updated_at) VALUES (?, 't', ?, ?, '2026-12-20 07:45:13+00:00', '2026-12-20 07:45:13+00:00', '2026-12-20 07:45:13.999+00:00')",
                )
                .bind(fp)
                .bind(pub_at)
                .bind(obs_at)
                .execute(pool)
                .await
                .unwrap();
            }

            // TEXT PRIMARY KEY table (`emby_invites`) with both SQL fast-path & Rust fallback rows.
            sqlx::query(
                "INSERT INTO emby_invites (code, expires_at, used_at, created_at, updated_at) VALUES ('INV-TS-1', '2026-12-25 23:59:59+08:00', '2026-01-01 12:00:00.250 +0800 CST m=+0.1', '2026-12-20 07:45:13+00:00', '2026-12-20 07:45:13')",
            )
            .execute(pool)
            .await
            .unwrap();

            // TEXT PRIMARY KEY table (`emby_user_accounts`) preserving bare YYYY-MM-DD and NULL.
            sqlx::query(
                "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, expires_at, bound_at, created_at, updated_at) VALUES ('u-bare', 'alice', '2026-12-31', NULL, '2026-12-20 07:45:13+00:00', '2026-12-20 07:45:13.500+08:00')",
            )
            .execute(pool)
            .await
            .unwrap();
        }

        // Reconnect triggers `migrate_legacy_go_schema`.
        let db = Database::connect(&db_path).await.unwrap();
        let pool = db.pool();

        let expected: &[(&str, Option<&str>, &str)] = &[
            (
                "utc-nano",
                Some("2026-12-20T07:45:13.158525836+00:00"),
                "2026-12-20T07:45:13+00:00",
            ),
            (
                "utc-z-and-naive",
                Some("2026-12-20T07:45:13.123+00:00"),
                "2026-12-20T07:45:13+00:00",
            ),
            (
                "naive-frac-and-z",
                Some("2026-12-20T07:45:13.654321+00:00"),
                "2026-12-20T07:45:13+00:00",
            ),
            (
                "modernc-utc",
                Some("2026-01-01T12:00:00.123456+00:00"),
                "2026-01-01T12:00:00+00:00",
            ),
            (
                "offset-plus8-cross-year",
                Some("2025-12-31T16:30:00.158525836+00:00"),
                "2026-12-25T15:59:59+00:00",
            ),
            (
                "offset-neg-and-halfhour",
                Some("2026-12-26T06:59:59+00:00"),
                "2026-12-20T02:15:13.5+00:00",
            ),
            (
                "modernc-cst-and-monotonic-fallback",
                Some("2026-01-01T04:00:00.123456+00:00"),
                "2026-01-01T04:00:00+00:00",
            ),
            (
                "trimmed-fallback-and-already-rfc3339",
                Some("2026-12-20T07:45:13+00:00"),
                "2026-12-20T07:45:13+00:00",
            ),
            ("null-and-unparseable", None, "not a valid timestamp"),
        ];

        for (fp, exp_pub, exp_obs) in expected {
            let (pub_at, obs_at, last_seen, created_at, updated_at): (
                Option<String>,
                String,
                String,
                String,
                String,
            ) = sqlx::query_as(
                "SELECT published_at, observed_at, last_seen_at, created_at, updated_at FROM resource_candidates WHERE fingerprint = ?",
            )
            .bind(fp)
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(
                pub_at.as_deref(),
                *exp_pub,
                "published_at mismatch for {fp}"
            );
            assert_eq!(obs_at, *exp_obs, "observed_at mismatch for {fp}");
            assert_eq!(last_seen, "2026-12-20T07:45:13+00:00");
            assert_eq!(created_at, "2026-12-20T07:45:13+00:00");
            assert_eq!(updated_at, "2026-12-20T07:45:13.999+00:00");
        }

        let (inv_exp, inv_used, inv_created, inv_updated): (String, Option<String>, String, String) =
            sqlx::query_as(
                "SELECT expires_at, used_at, created_at, updated_at FROM emby_invites WHERE code = 'INV-TS-1'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(inv_exp, "2026-12-25T15:59:59+00:00");
        assert_eq!(inv_used.as_deref(), Some("2026-01-01T04:00:00.250+00:00"));
        assert_eq!(inv_created, "2026-12-20T07:45:13+00:00");
        assert_eq!(inv_updated, "2026-12-20T07:45:13+00:00");

        let (u_exp, u_bound, u_created, u_updated): (Option<String>, Option<String>, String, String) =
            sqlx::query_as(
                "SELECT expires_at, bound_at, created_at, updated_at FROM emby_user_accounts WHERE emby_user_id = 'u-bare'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(u_exp.as_deref(), Some("2026-12-31"));
        assert!(u_bound.is_none());
        assert_eq!(u_created, "2026-12-20T07:45:13+00:00");
        assert_eq!(u_updated, "2026-12-19T23:45:13.500+00:00");
    }

    #[tokio::test]
    async fn legacy_timestamp_normalization_is_linear_on_large_tables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ts_large_perf.db");

        // Seed 50,000 rows in `hexpool_published_files` (3 space timestamp cols) and 10,000 rows
        // in `resource_candidates` (5 space timestamp cols, including 2,000 rows that exercise the
        // `rowid`-indexed Rust fallback path with fractional `modernc` `+0800 CST m=+...`).
        {
            let db = Database::connect(&db_path).await.unwrap();
            let store = db.store();
            let mut tx = store.begin_immediate().await.unwrap();

            sqlx::query(
                r#"WITH RECURSIVE cnt(x) AS (
                     SELECT 1
                     UNION ALL
                     SELECT x + 1 FROM cnt WHERE x < 50000
                   )
                   INSERT INTO hexpool_published_files
                     (driver_name, sha1, file_size, file_name, file_path, pick_code, published_at, created_at, updated_at)
                   SELECT
                     '115',
                     printf('sha1-%06d', x),
                     1024,
                     'movie.mkv',
                     printf('/m/%d.mkv', x),
                     printf('pc%d', x),
                     '2026-12-20 07:45:13.158525836+00:00',
                     '2026-12-20 07:45:13.158525836+00:00',
                     '2026-12-20 07:45:13.158525836+00:00'
                   FROM cnt"#,
            )
            .execute(&mut *tx)
            .await
            .unwrap();

            sqlx::query(
                r#"WITH RECURSIVE cnt(x) AS (
                     SELECT 1
                     UNION ALL
                     SELECT x + 1 FROM cnt WHERE x < 10000
                   )
                   INSERT INTO resource_candidates
                     (fingerprint, title, published_at, observed_at, last_seen_at, created_at, updated_at)
                   SELECT
                     printf('fp-%06d', x),
                     'Test.Movie.2026',
                     CASE WHEN x <= 2000
                       THEN '2026-01-01 12:00:00.123456 +0800 CST m=+0.042'
                       ELSE '2013-01-31 18:17:14+00:00'
                     END,
                     '2026-12-20 15:45:13+08:00',
                     '2026-12-20 07:45:13.123+00:00',
                     '2026-12-20 07:45:13',
                     '2026-12-20 07:45:13+00:00'
                   FROM cnt"#,
            )
            .execute(&mut *tx)
            .await
            .unwrap();

            tx.commit().await.unwrap();
        }

        // Reconnect and time full migration (including all 60,000 legacy rows).
        // Under the old O(N^2) CAST(pk AS TEXT) implementation, 50k x 3 + 10k x 5 took hours;
        // set-based SQL + rowid-indexed fallback must finish in a small fraction of 15 seconds.
        let started = Instant::now();
        let db = Database::connect(&db_path).await.unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(15),
            "legacy timestamp migration on 60,000 rows took too long: {elapsed:?}"
        );

        let (hp_left,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM hexpool_published_files WHERE published_at LIKE '% %' OR created_at LIKE '% %' OR updated_at LIKE '% %'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(hp_left, 0);

        let (rc_left,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM resource_candidates WHERE published_at LIKE '% %' OR observed_at LIKE '% %' OR last_seen_at LIKE '% %' OR created_at LIKE '% %' OR updated_at LIKE '% %'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(rc_left, 0);

        let (sample_hp,): (String,) = sqlx::query_as(
            "SELECT published_at FROM hexpool_published_files WHERE sha1 = 'sha1-000001'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(sample_hp, "2026-12-20T07:45:13.158525836+00:00");

        let (sample_rc_fb, sample_rc_obs): (String, String) = sqlx::query_as(
            "SELECT published_at, observed_at FROM resource_candidates WHERE fingerprint = 'fp-000001'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(sample_rc_fb, "2026-01-01T04:00:00.123456+00:00");
        assert_eq!(sample_rc_obs, "2026-12-20T07:45:13+00:00");

        // Second connect must be completely idempotent and fast.
        let second_start = Instant::now();
        let _db2 = Database::connect(&db_path).await.unwrap();
        assert!(
            second_start.elapsed() < Duration::from_secs(5),
            "second connect on already-migrated DB took too long: {:?}",
            second_start.elapsed()
        );
    }

    #[tokio::test]
    async fn perf_h1_h4_h6_h8_h9_wave2_indexes_fts_and_batch_helpers() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // H-9: Verify composite indexes exist and are chosen by EXPLAIN QUERY PLAN.
        let upload_plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT sha1 FROM upload_records WHERE driver_name = 'd1' AND remote_path = '/m.mkv' AND file_size = 100 ORDER BY id DESC LIMIT 1",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert!(
            upload_plan
                .iter()
                .any(|(_, _, _, detail)| detail.contains("idx_upload_records_driver_remote_size")),
            "expected idx_upload_records_driver_remote_size in plan: {upload_plan:?}"
        );

        let dir_plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT * FROM remote_dir_cache WHERE driver_name = 'd1' AND folder_id = 'f1' ORDER BY updated_at DESC, id DESC LIMIT 1",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert!(
            dir_plan
                .iter()
                .any(|(_, _, _, detail)| detail.contains("idx_remote_dir_cache_driver_folder")),
            "expected idx_remote_dir_cache_driver_folder in plan: {dir_plan:?}"
        );

        // H-4: Verify sargable index usage for system_logs.category & media_requests.kind.
        let log_plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT id FROM system_logs WHERE category = 'emby' ORDER BY created_at DESC LIMIT 10",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert!(
            log_plan
                .iter()
                .any(|(_, _, _, detail)| detail.contains("idx_system_logs_category")),
            "expected system_logs category index in plan: {log_plan:?}"
        );

        let req_plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT * FROM media_requests WHERE kind = 'movie' AND tmdb_id = 42 ORDER BY id DESC LIMIT 1",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert!(
            req_plan
                .iter()
                .any(|(_, _, _, detail)| detail.contains("idx_media_requests_kind_tmdb")),
            "expected idx_media_requests_kind_tmdb in plan: {req_plan:?}"
        );

        // H-4: Verify FTS5 trigram search (>= 3 chars) AND LIKE fallback (2-char CJK).
        assert!(store.candidates_fts_enabled());
        store
            .upsert_resource_candidates_batch(&[
                ResourceCandidateRow {
                    fingerprint: "fp-fts-1".into(),
                    title: "Interstellar.2014.2160p.UHD.BluRay".into(),
                    subtitle: "星际穿越".into(),
                    ..Default::default()
                },
                ResourceCandidateRow {
                    fingerprint: "fp-cjk-2".into(),
                    title: "狂飙.2023.S01E01".into(),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        let found_fts = store
            .list_candidates_for_media(
                &MediaCandidateFilter {
                    titles: vec!["Interstellar".into()],
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
        assert!(found_fts.iter().any(|c| c.fingerprint == "fp-fts-1"));
        let found_2char = store
            .list_candidates_for_media(
                &MediaCandidateFilter {
                    titles: vec!["狂飙".into()],
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
        assert!(found_2char.iter().any(|c| c.fingerprint == "fp-cjk-2"));

        // H-1: Verify SQL-filtered match_season_intro_mark picks highest from_episode <= ep.
        store
            .upsert_season_intro_mark(&MediaSeasonIntroMarkRow {
                series_key: "tmdb:555".into(),
                tmdb_id: 555,
                season_number: 1,
                from_episode: 1,
                intro_start_ms: 0,
                intro_end_ms: 90_000,
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .upsert_season_intro_mark(&MediaSeasonIntroMarkRow {
                series_key: "tmdb:555".into(),
                tmdb_id: 555,
                season_number: 1,
                from_episode: 10,
                intro_start_ms: 5_000,
                intro_end_ms: 95_000,
                ..Default::default()
            })
            .await
            .unwrap();
        let ep5 = store
            .match_season_intro_mark(&["tmdb:555".into()], 555, 1, 5)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ep5.from_episode, 1);
        let ep12 = store
            .match_season_intro_mark(&["tmdb:555".into()], 555, 1, 12)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ep12.from_episode, 10);

        // H-6: Verify commit_organizer_results_batch commits records + metas + remote cache atomically.
        let ids = store
            .commit_organizer_results_batch(&[OrganizerResultCommitItem {
                record: OrganizerRecordRow {
                    id: 0,
                    pipeline_job_id: 0,
                    task_index: 0,
                    task_name: "t1".into(),
                    media_type: "movie".into(),
                    status: "success".into(),
                    original_name: "a.mkv".into(),
                    original_path: "/Inbox/a.mkv".into(),
                    current_path: "/Movies/A (2024).mkv".into(),
                    remote_file_id: "fid1".into(),
                    pick_code: "pc1".into(),
                    sha1: String::new(),
                    file_size: 1024,
                    target_name: "A (2024).mkv".into(),
                    target_path: "/Movies/A (2024).mkv".into(),
                    tmdb_id: 100,
                    tmdb_title: "A".into(),
                    tmdb_year: 2024,
                    season: 0,
                    episode: 0,
                    quality: String::new(),
                    source: String::new(),
                    video_codec: String::new(),
                    message: String::new(),
                    manual_override: false,
                    created_at: String::new(),
                    updated_at: String::new(),
                },
                confidence: "high".into(),
                review_reason: String::new(),
                ambiguous_count: 0,
                remote_file_delete: None,
                remote_file_upsert: Some(RemoteFileCacheRow {
                    driver_name: "drv1".into(),
                    parent_path: "/Movies".into(),
                    path: "/Movies/A (2024).mkv".into(),
                    file_id: "fid1".into(),
                    name: "A (2024).mkv".into(),
                    ..Default::default()
                }),
                episode_plan_upsert: None,
            }])
            .await
            .unwrap();
        assert_eq!(ids.len(), 1);
        assert!(ids[0] > 0);

        // H-8: Verify batched share list cache status (no BLOB) & share skips.
        let future = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        store
            .upsert_share_list_cache(&SubscriptionShareListCacheRow {
                share_code: "sc_dead".into(),
                status: "expired".into(),
                entries_gzip: Some(vec![1, 2, 3, 4]),
                expires_at: future.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        let statuses = store
            .load_share_list_cache_statuses_batch(&["SC_DEAD".into(), "sc_missing".into()])
            .await
            .unwrap();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses["sc_dead"].status, "expired");

        store
            .merge_share_skip_units(7, "sc_dead", &["s01e01".into()], &future)
            .await
            .unwrap();
        let skips = store
            .load_share_skips_batch(7, &["sc_dead".into()])
            .await
            .unwrap();
        assert!(skips.contains_key("sc_dead"));

        // Wave-2 batch helpers: get_emby_users_by_ids, primary_group_ids_for_users, find_latest_media_requests_batch.
        sqlx::query("INSERT INTO emby_user_accounts (emby_user_id, emby_user_name) VALUES ('u1','Alice'),('u2','Bob')")
            .execute(store.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO emby_user_group_members (group_id, user_id, created_at) VALUES ('g1','u1','2026-01-01'),('g2','u1','2026-01-02'),('g3','u2','2026-01-01')")
            .execute(store.pool())
            .await
            .unwrap();
        let users_map = store
            .get_emby_users_by_ids(&["u1".into(), "u2".into(), "u_none".into()])
            .await
            .unwrap();
        assert_eq!(users_map.len(), 2);
        assert_eq!(users_map["u1"].emby_user_name, "Alice");
        let groups_map = store
            .primary_group_ids_for_users(&["u1".into(), "u2".into()])
            .await
            .unwrap();
        assert_eq!(groups_map.get("u1").map(String::as_str), Some("g1"));
        assert_eq!(groups_map.get("u2").map(String::as_str), Some("g3"));

        store
            .upsert_media_request_vote(&NewMediaRequestInput {
                kind: "movie".into(),
                tmdb_id: 101,
                douban_id: String::new(),
                title: "Movie 101".into(),
                original_title: String::new(),
                year: 2025,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: Vec::new(),
                lux_user_id: "u1".into(),
                lux_username: "Alice".into(),
                source_channel: "emby".into(),
                source_client: "Infuse".into(),
                initial_status: "pending".into(),
                charge_receipt_id: String::new(),
                charge_status: String::new(),
            })
            .await
            .unwrap();
        let reqs_map = store
            .find_latest_media_requests_batch(&[("MOVIE".into(), 101), ("tv".into(), 999)])
            .await
            .unwrap();
        assert_eq!(reqs_map.len(), 1);
        assert_eq!(reqs_map[&("movie".to_owned(), 101)].title, "Movie 101");
    }
}
