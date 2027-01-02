use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use hexgate_core::budget::{
    AccountBudgetRegistry, PriorityPacer, RequestPriority, SharedPacerRegistry,
};
use hexgate_core::path_utils::{join_cloud_path, normalize_cloud_path};
use hexgate_core::vfs::{
    BehaviorEvent, DownloadInfo, SpaceInfo, StorageDriver, UploadOutcome, VfsFile, VfsKind,
};
use hexgate_core::{HexError, Result, pick_code_to_id_string};
use parking_lot::Mutex;
use serde_json::Value;

use crate::crypto::digest;
use crate::debug::{Debug115Event, is_debug_115_enabled, record_debug_115_event};
use crate::oss::{CALLBACK_203_RETRY_DELAYS, OSS_MULTIPART_THRESHOLD, OssUploader};
use crate::sdk::{
    AccountInfo, CookieFailureHook, DownFolderItem, MAX_DIR_PAGE_LIMIT, OfflineTaskListResponse,
    Pan115Client, RecycleBinItem, ShareSendInfo, ShareSendOptions, UploadInitResult, UserInfo,
};

const ANDROID_FALLBACK_FAILURE_THRESHOLD: u32 = 3;
const ANDROID_FALLBACK_COOLDOWN: Duration = Duration::from_secs(60);
const DIR_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const DIR_CACHE_MAX_ENTRIES: usize = 4096;
const SHARE_SNAP_POS_TTL: Duration = Duration::from_secs(6 * 3600);
const SHARE_SNAP_NEG_TTL: Duration = Duration::from_secs(30 * 60);
const SHARE_SNAP_CACHE_MAX: usize = 1024;
const ACCOUNT_INFO_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const OFFLINE_BATCH_CHUNK: usize = 100;
const SHARE_RECEIVE_CHUNK: usize = 500;
const SHARE_SNAP_PAGE_LIMIT: usize = 1000;
const SHARE_SNAP_MAX_PAGES: usize = 10;

#[derive(Debug, Clone, Copy)]
struct AndroidAttempt {
    probe: bool,
    prev_open_until: Option<Instant>,
    prev_failures: u32,
    probe_open_until: Option<Instant>,
}

/// Per-account circuit breaker for the 115 Android download endpoint
/// (1:1 port of Go `drivers/115/internal/p115/download_fallback.go`).
#[derive(Debug, Default)]
pub struct AndroidApiHealth {
    state: Mutex<AndroidHealthState>,
}

#[derive(Debug, Default)]
struct AndroidHealthState {
    failures: u32,
    open_until: Option<Instant>,
}

impl AndroidApiHealth {
    fn allow_android(&self, now: Instant) -> (AndroidAttempt, bool) {
        let mut st = self.state.lock();
        let Some(open_until) = st.open_until else {
            return (
                AndroidAttempt {
                    probe: false,
                    prev_open_until: None,
                    prev_failures: st.failures,
                    probe_open_until: None,
                },
                true,
            );
        };
        if now < open_until {
            return (
                AndroidAttempt {
                    probe: false,
                    prev_open_until: Some(open_until),
                    prev_failures: st.failures,
                    probe_open_until: None,
                },
                false,
            );
        }
        // Cooldown elapsed: temporarily extend window so only one half-open probe runs.
        let probe_until = now + ANDROID_FALLBACK_COOLDOWN;
        let attempt = AndroidAttempt {
            probe: true,
            prev_open_until: Some(open_until),
            prev_failures: st.failures,
            probe_open_until: Some(probe_until),
        };
        st.open_until = Some(probe_until);
        (attempt, true)
    }

    fn rollback_probe(&self, attempt: AndroidAttempt) {
        if !attempt.probe {
            return;
        }
        let mut st = self.state.lock();
        if st.open_until == attempt.probe_open_until && st.failures == attempt.prev_failures {
            st.open_until = attempt.prev_open_until;
        }
    }

    fn record_success(&self) -> bool {
        let mut st = self.state.lock();
        let recovered = st.open_until.is_some();
        st.failures = 0;
        st.open_until = None;
        recovered
    }

    fn record_failure(&self, now: Instant) -> bool {
        let mut st = self.state.lock();
        st.failures = st.failures.saturating_add(1);
        if st.failures >= ANDROID_FALLBACK_FAILURE_THRESHOLD {
            st.open_until = Some(now + ANDROID_FALLBACK_COOLDOWN);
            return true;
        }
        false
    }

    pub fn is_circuit_open(&self, now: Instant) -> bool {
        let st = self.state.lock();
        st.open_until.is_some_and(|until| now < until)
    }
}

pub fn is_115_security_or_rate_limit(err: &HexError) -> bool {
    if err.is_rate_limited_or_risk()
        || matches!(
            err,
            HexError::RateLimitCooldown { .. } | HexError::DailyBudgetExceeded { .. }
        )
    {
        return true;
    }
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    msg.contains("访问的URL可能对网站造成安全威胁")
        || msg.contains("访问被阻断")
        || lower.contains("risk blocked")
        || msg.contains("请求过于频繁")
        || msg.contains("频率限制")
        || msg.contains("限流")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
}

/// Errors that will fail identically on Chrome (credential invalidation, deleted/missing file,
/// directory download) — never fallback to Chrome and never trip the Android circuit breaker.
pub fn is_115_account_or_file_fatal(err: &HexError) -> bool {
    if matches!(err, HexError::InvalidInput(_)) {
        return true;
    }
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if matches!(err, HexError::NotFound(_)) {
        // Empty URL returned by Android endpoint is degradable; missing/deleted file is fatal.
        return !lower.contains("android download url empty")
            && !lower.contains("missing encrypted data");
    }
    if matches!(err, HexError::Auth(_)) {
        // Explicit fatal login/session errors (99 / 990001 / bad cookie) do not fallback;
        // broad HTTP 401/403 cookie-uncertain hints may still work on Chrome without tripping breaker.
        return !is_115_cookie_uncertain(err);
    }
    if let HexError::Upstream { code, .. } = err
        && matches!(code, 99 | 990001 | 50003 | 50028)
    {
        return true;
    }
    msg.contains("凭据失效")
        || msg.contains("未登录")
        || msg.contains("请重新登录")
        || msg.contains("文件不存在")
        || lower.contains("bad cookie")
        || lower.contains("credential invalid")
        || lower.contains("session exited")
        || lower.contains("pick_code not exist")
        || lower.contains("download directory")
}

/// Broad cookie/401/403 error that may be endpoint-specific: allow Chrome fallback,
/// but do NOT count against Android circuit breaker health.
pub fn is_115_cookie_uncertain(err: &HexError) -> bool {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    let is_fatal_session = msg.contains("990001")
        || msg.contains("凭据失效")
        || msg.contains("未登录")
        || msg.contains("请重新登录")
        || lower.contains("bad cookie")
        || lower.contains("credential invalid")
        || lower.contains("session exited");
    if is_fatal_session {
        return false;
    }
    matches!(err, HexError::Auth(_))
        && (lower.contains("cookie") || lower.contains("401") || lower.contains("403"))
}

/// Network timeouts should count toward the Android circuit breaker (Go `policyStopCountFailure`)
/// WITHOUT doubling load onto Chrome while upstream/network is already stalling.
pub fn is_115_network_timeout(err: &HexError) -> bool {
    if !matches!(err, HexError::Network(_)) {
        return false;
    }
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("timeout") || lower.contains("timed out") || lower.contains("deadline elapsed")
}

type ShareSnapCacheEntry = (std::result::Result<Vec<VfsFile>, String>, Instant);
type ShareSnapCache = Arc<DashMap<String, ShareSnapCacheEntry>>;

/// High-level 115 driver wrapping `Pan115Client` with:
/// - TTL-bounded, reverse-indexed `DashMap` path -> CID and dirID -> PickCode caches
/// - UID-shared priority-aware QPS pacer + daily budget & 405/429 risk cooldown enforcement
/// - Minimal-request flat tree scanner (`downfolders` + `show_dir=0&limit=1150`)
/// - Android-primary -> Chrome-fallback download resolution with 60s circuit breaker & risk guard
#[derive(Debug, Default)]
struct DriverCacheCounters {
    dir_cache_hits: AtomicU64,
    dir_cache_misses: AtomicU64,
    dir_pickcode_hits: AtomicU64,
    dir_pickcode_misses: AtomicU64,
}

#[derive(Clone)]
pub struct Driver115 {
    account_name: String,
    quota_key: String,
    client: Pan115Client,
    budgets: AccountBudgetRegistry,
    pacer: PriorityPacer,
    dir_cache: Arc<DashMap<String, (String, Instant)>>,
    cid_to_paths: Arc<DashMap<String, Vec<String>>>,
    dir_pickcode_cache: Arc<DashMap<String, (String, Instant)>>,
    share_snap_cache: ShareSnapCache,
    user_info_cache: Arc<Mutex<Option<(UserInfo, Instant)>>>,
    latest_vip_expire_at: Arc<Mutex<Option<i64>>>,
    cookie_check_cache: Arc<Mutex<Option<Instant>>>,
    android_health: Arc<AndroidApiHealth>,
    cache_counters: Arc<DriverCacheCounters>,
}

impl Driver115 {
    pub fn new(
        account_name: impl Into<String>,
        cookie: &str,
        proxy: Option<&str>,
        budgets: AccountBudgetRegistry,
        api_qps: f64,
        download_qps: f64,
        daily_budget: u64,
    ) -> Result<Self> {
        Self::new_with_pacer_registry(
            account_name,
            cookie,
            proxy,
            budgets,
            None,
            api_qps,
            download_qps,
            daily_budget,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_pacer_registry(
        account_name: impl Into<String>,
        cookie: &str,
        proxy: Option<&str>,
        budgets: AccountBudgetRegistry,
        pacer_registry: Option<&SharedPacerRegistry>,
        api_qps: f64,
        download_qps: f64,
        daily_budget: u64,
    ) -> Result<Self> {
        let account_name = account_name.into();
        let client = Pan115Client::from_cookie(cookie, proxy)?;
        client.set_account_name(account_name.clone());
        let quota_key = client
            .credential()
            .and_then(|c| c.numeric_user_id())
            .map(|id| format!("uid:{id}"))
            .unwrap_or_else(|| account_name.clone());

        budgets.register_alias(&account_name, &quota_key);
        if daily_budget > 0 {
            budgets.set_daily_budget(&quota_key, daily_budget);
        }

        // Single combined QPS bucket per canonical UID (eliminates split 0.8 + 1.0 = 1.8 QPS leak).
        let combined_qps = if api_qps > 0.0 && download_qps > 0.0 {
            api_qps.max(download_qps)
        } else if api_qps > 0.0 {
            api_qps
        } else {
            download_qps
        };
        let pacer = match pacer_registry {
            Some(reg) => reg.get_or_create(&quota_key, combined_qps),
            None => PriorityPacer::new(combined_qps),
        };

        let dir_cache = Arc::new(DashMap::new());
        let cid_to_paths = Arc::new(DashMap::new());
        let far_future = Instant::now() + Duration::from_secs(365 * 24 * 3600);
        dir_cache.insert("/".to_owned(), ("0".to_owned(), far_future));
        cid_to_paths.insert("0".to_owned(), vec!["/".to_owned()]);

        Ok(Self {
            account_name,
            quota_key,
            client,
            budgets,
            pacer,
            dir_cache,
            cid_to_paths,
            dir_pickcode_cache: Arc::new(DashMap::new()),
            share_snap_cache: Arc::new(DashMap::new()),
            user_info_cache: Arc::new(Mutex::new(None)),
            latest_vip_expire_at: Arc::new(Mutex::new(None)),
            cookie_check_cache: Arc::new(Mutex::new(None)),
            android_health: Arc::new(AndroidApiHealth::default()),
            cache_counters: Arc::new(DriverCacheCounters::default()),
        })
    }

    pub fn set_cookie_failure_hook(&self, hook: Option<CookieFailureHook>) {
        self.client.set_cookie_failure_hook(hook);
    }

    /// Structured per-account diagnostic snapshot (budget, WAF cooldown, pacer, cache hit stats, SDK client).
    pub fn debug_snapshot(&self) -> Value {
        let budget = self.budgets.snapshot(&self.quota_key);
        let dir_hits = self.cache_counters.dir_cache_hits.load(Ordering::Relaxed);
        let dir_misses = self.cache_counters.dir_cache_misses.load(Ordering::Relaxed);
        let dir_total = dir_hits + dir_misses;
        let dir_hit_rate = if dir_total == 0 {
            0.0
        } else {
            dir_hits as f64 / dir_total as f64
        };
        serde_json::json!({
            "account_name": self.account_name,
            "quota_key": self.quota_key,
            "android_circuit_open": self.android_health.is_circuit_open(Instant::now()),
            "pacer": {
                "qps": self.pacer.qps(),
                "high_waiters": self.pacer.high_waiters(),
            },
            "budget": budget,
            "dir_cache": {
                "entries": self.dir_cache.len(),
                "hits": dir_hits,
                "misses": dir_misses,
                "hit_rate": dir_hit_rate,
            },
            "dir_pickcode_cache": {
                "entries": self.dir_pickcode_cache.len(),
                "hits": self.cache_counters.dir_pickcode_hits.load(Ordering::Relaxed),
                "misses": self.cache_counters.dir_pickcode_misses.load(Ordering::Relaxed),
            },
            "share_snap_cache_entries": self.share_snap_cache.len(),
            "debug_115_enabled": is_debug_115_enabled(),
            "client": self.client.debug_snapshot(),
        })
    }

    pub fn android_health(&self) -> &AndroidApiHealth {
        &self.android_health
    }

    /// Fetch full file metadata (including `size` and `sha1`) from a 115 pick_code via `pick_code_to_id`.
    pub async fn get_file_info_by_pick_code(&self, pick_code: &str) -> Result<VfsFile> {
        self.get_file_info_by_pick_code_with_priority(pick_code, RequestPriority::Background)
            .await
    }

    pub async fn get_file_info_by_pick_code_with_priority(
        &self,
        pick_code: &str,
        priority: RequestPriority,
    ) -> Result<VfsFile> {
        let fid = pick_code_to_id_string(pick_code)
            .ok_or_else(|| HexError::InvalidInput(format!("invalid 115 pick_code: {pick_code}")))?;
        self.pace_and_charge(priority).await?;
        let mut file = self.handle_upstream_error(self.client.get_file_stat(&fid).await)?;
        if file.pick_code.is_empty() {
            file.pick_code = pick_code.to_owned();
        }
        Ok(file)
    }

    /// Single-shot rapid upload attempt with explicit range-challenge `(sign_key, sign_val)`.
    pub async fn rapid_upload_single(
        &self,
        file_size: u64,
        file_name: &str,
        dir_id: &str,
        sha1_hex: &str,
        sign_key: &str,
        sign_val: &str,
    ) -> Result<UploadInitResult> {
        self.rapid_upload_single_with_priority(
            file_size,
            file_name,
            dir_id,
            sha1_hex,
            sign_key,
            sign_val,
            RequestPriority::Background,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn rapid_upload_single_with_priority(
        &self,
        file_size: u64,
        file_name: &str,
        dir_id: &str,
        sha1_hex: &str,
        sign_key: &str,
        sign_val: &str,
        priority: RequestPriority,
    ) -> Result<UploadInitResult> {
        self.pace_and_charge(priority).await?;
        self.handle_upstream_error(
            self.client
                .rapid_upload_init_single(
                    file_size, file_name, dir_id, sha1_hex, sign_key, sign_val,
                )
                .await,
        )
    }

    /// Core Android-primary -> Chrome-fallback download resolver with 60s circuit breaker
    /// and strict non-fallback guards for risk/rate-limit/timeout/fatal account or file errors.
    pub async fn fetch_download_with_fallback<FA, FutA, FC, FutC>(
        health: &AndroidApiHealth,
        now: Instant,
        android_fetch: FA,
        chrome_fetch: FC,
    ) -> Result<DownloadInfo>
    where
        FA: FnOnce() -> FutA,
        FutA: Future<Output = Result<DownloadInfo>>,
        FC: FnOnce() -> FutC,
        FutC: Future<Output = Result<DownloadInfo>>,
    {
        let (attempt, allowed) = health.allow_android(now);
        if !allowed {
            return chrome_fetch().await;
        }

        // Cancel-safe guard: if android_fetch is dropped/cancelled mid-probe, rollback probe state immediately.
        struct ProbeGuard<'a> {
            health: &'a AndroidApiHealth,
            attempt: AndroidAttempt,
            disarmed: bool,
        }
        impl Drop for ProbeGuard<'_> {
            fn drop(&mut self) {
                if !self.disarmed {
                    self.health.rollback_probe(self.attempt);
                }
            }
        }
        let mut probe_guard = ProbeGuard {
            health,
            attempt,
            disarmed: false,
        };

        match android_fetch().await {
            Ok(info) if !info.url.trim().is_empty() => {
                probe_guard.disarmed = true;
                health.record_success();
                Ok(info)
            }
            Ok(_) => {
                probe_guard.disarmed = true;
                health.record_failure(now);
                chrome_fetch().await
            }
            Err(android_err) => {
                probe_guard.disarmed = true;
                if is_115_security_or_rate_limit(&android_err)
                    || is_115_account_or_file_fatal(&android_err)
                {
                    health.rollback_probe(attempt);
                    return Err(android_err);
                }
                if is_115_network_timeout(&android_err) {
                    // Go `policyStopCountFailure`: count timeout toward breaker, do NOT double onto Chrome.
                    health.record_failure(now);
                    return Err(android_err);
                }
                if is_115_cookie_uncertain(&android_err) {
                    health.rollback_probe(attempt);
                } else {
                    health.record_failure(now);
                }
                chrome_fetch().await.map_err(|chrome_err| {
                    HexError::Other(format!(
                        "android downurl failed ({android_err}); chrome fallback failed ({chrome_err})"
                    ))
                })
            }
        }
    }

    pub fn client(&self) -> &Pan115Client {
        &self.client
    }

    pub fn quota_key(&self) -> &str {
        &self.quota_key
    }

    /// Return the numeric 115 user ID parsed from this driver's Cookie credential, if available.
    pub fn numeric_user_id(&self) -> Option<i64> {
        self.client.credential().and_then(|c| c.numeric_user_id())
    }

    pub fn invalidate_caches(&self) {
        self.dir_cache.clear();
        self.cid_to_paths.clear();
        let far_future = Instant::now() + Duration::from_secs(365 * 24 * 3600);
        self.dir_cache
            .insert("/".to_owned(), ("0".to_owned(), far_future));
        self.cid_to_paths
            .insert("0".to_owned(), vec!["/".to_owned()]);
        self.dir_pickcode_cache.clear();
        self.share_snap_cache.clear();
        *self.user_info_cache.lock() = None;
        *self.cookie_check_cache.lock() = None;
    }

    fn get_cached_dir_id(&self, norm_path: &str) -> Option<String> {
        if norm_path == "/" {
            self.cache_counters
                .dir_cache_hits
                .fetch_add(1, Ordering::Relaxed);
            return Some("0".to_owned());
        }
        let now = Instant::now();
        if let Some(entry) = self.dir_cache.get(norm_path) {
            if now < entry.value().1 {
                self.cache_counters
                    .dir_cache_hits
                    .fetch_add(1, Ordering::Relaxed);
                return Some(entry.value().0.clone());
            }
            drop(entry);
            self.dir_cache.remove(norm_path);
        }
        self.cache_counters
            .dir_cache_misses
            .fetch_add(1, Ordering::Relaxed);
        None
    }

    fn cache_dir_entry(&self, norm_path: &str, cid: &str) {
        if norm_path.is_empty() || cid.is_empty() || norm_path == "/" {
            return;
        }
        let now = Instant::now();
        if self.dir_cache.len() >= DIR_CACHE_MAX_ENTRIES {
            self.dir_cache.retain(|k, v| k == "/" || now < v.1);
            if self.dir_cache.len() >= DIR_CACHE_MAX_ENTRIES {
                let mut entries: Vec<(String, Instant)> = self
                    .dir_cache
                    .iter()
                    .filter(|e| e.key() != "/")
                    .map(|e| (e.key().clone(), e.value().1))
                    .collect();
                entries.sort_by_key(|(_, exp)| *exp);
                let to_evict = (DIR_CACHE_MAX_ENTRIES / 8).max(1);
                for (k, _) in entries.into_iter().take(to_evict) {
                    self.dir_cache.remove(&k);
                }
            }
        }
        self.dir_cache
            .insert(norm_path.to_owned(), (cid.to_owned(), now + DIR_CACHE_TTL));
        let mut paths = self.cid_to_paths.entry(cid.to_owned()).or_default();
        if !paths.iter().any(|p| p == norm_path) {
            paths.push(norm_path.to_owned());
        }
    }

    fn evict_dir_cids(&self, cids: &[String]) {
        if cids.is_empty() {
            return;
        }
        let mut prefixes = Vec::new();
        for cid in cids {
            if cid.is_empty() || cid == "0" {
                continue;
            }
            self.dir_pickcode_cache.remove(cid);
            if let Some((_, paths)) = self.cid_to_paths.remove(cid) {
                for p in paths {
                    self.dir_cache.remove(&p);
                    if p != "/" {
                        prefixes.push(format!("{p}/"));
                    }
                }
            }
        }
        if !prefixes.is_empty() {
            self.dir_cache
                .retain(|k, _| k == "/" || !prefixes.iter().any(|pfx| k.starts_with(pfx)));
        }
    }

    async fn pace_and_charge(&self, priority: RequestPriority) -> Result<()> {
        self.budgets.acquire(&self.quota_key, priority)?;
        self.pacer.wait(priority).await;
        Ok(())
    }

    pub(crate) async fn pace_and_charge_background(&self) -> Result<()> {
        self.pace_and_charge(RequestPriority::Background).await
    }

    fn handle_upstream_error<T>(&self, res: Result<T>) -> Result<T> {
        if let Err(ref e) = res {
            if e.is_rate_limited_or_risk() {
                self.budgets.record_rate_limit(&self.quota_key);
                *self.cookie_check_cache.lock() = None;
            } else if e.is_auth() {
                *self.cookie_check_cache.lock() = None;
                *self.user_info_cache.lock() = None;
            }
            if is_debug_115_enabled() {
                record_debug_115_event(Debug115Event::new(
                    "driver",
                    &self.account_name,
                    "UPSTREAM_ERR",
                    format!("quota={}", self.quota_key),
                    0,
                    0,
                    false,
                    e.to_string(),
                ));
            }
        }
        res
    }

    pub(crate) fn handle_upstream_error_pub<T>(&self, res: Result<T>) -> Result<T> {
        self.handle_upstream_error(res)
    }

    // ---- Recycle Bin, Offline Management & Share Extensions (Paced + WAF-protected) ----

    pub async fn rb_list(&self, offset: usize, limit: usize) -> Result<Vec<RecycleBinItem>> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.rb_list(offset, limit).await)
    }

    pub async fn rb_clean(&self, password: &str, rids: &[String]) -> Result<()> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.rb_clean(password, rids).await)
    }

    pub async fn rb_revert(&self, rids: &[String]) -> Result<()> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.rb_revert(rids).await)
    }

    pub async fn offline_list(&self, page: u64) -> Result<OfflineTaskListResponse> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.offline_list(page).await)
    }

    pub async fn offline_delete(&self, hashes: &[String], delete_files: bool) -> Result<()> {
        if hashes.is_empty() {
            return Ok(());
        }
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.offline_delete(hashes, delete_files).await)
    }

    pub async fn offline_clear(&self, clear_flag: i64) -> Result<()> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.offline_clear(clear_flag).await)
    }

    pub async fn share_send(
        &self,
        file_ids: &[String],
        opts: Option<&ShareSendOptions>,
    ) -> Result<ShareSendInfo> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.share_send(file_ids, opts).await)
    }

    pub async fn mkdir_paced(&self, parent_id: &str, name: &str) -> Result<String> {
        <Self as StorageDriver>::mkdir(self, parent_id, name).await
    }

    pub async fn delete_files_paced(&self, file_ids: &[String]) -> Result<()> {
        <Self as StorageDriver>::delete_files(self, file_ids).await
    }

    pub async fn receive_share_selective_paced(
        &self,
        share_code: &str,
        receive_code: &str,
        target_dir_id: &str,
        file_ids: &[String],
    ) -> Result<()> {
        <Self as StorageDriver>::receive_share_selective(
            self,
            share_code,
            receive_code,
            target_dir_id,
            Some(file_ids),
        )
        .await
    }

    pub async fn resolve_download_paced(
        &self,
        pick_code: &str,
        user_agent: &str,
    ) -> Result<DownloadInfo> {
        <Self as StorageDriver>::resolve_download(self, pick_code, user_agent).await
    }

    /// Recursively browse a 115 share link with depth, directory-visit, and page-count guards,
    /// pacing and budgeting every page through the Wave 5 per-UID limiter, and returning
    /// `(share_title, files)`.
    pub async fn list_share_files_recursive_with_title(
        &self,
        share_code: &str,
        receive_code: &str,
        max_depth: usize,
    ) -> Result<(String, Vec<VfsFile>)> {
        let eff_max_depth = if max_depth == 0 { 4 } else { max_depth.min(8) };
        const MAX_DIRS_VISITED: usize = 40;

        let fetch_dir = |cid: String| async move {
            let mut all = Vec::new();
            let mut active_cid = cid;
            let mut title = String::new();
            for page_idx in 0..SHARE_SNAP_MAX_PAGES {
                let offset = page_idx * SHARE_SNAP_PAGE_LIMIT;
                self.pace_and_charge(RequestPriority::Background).await?;
                let mut page = self.handle_upstream_error(
                    self.client
                        .share_snap_page(
                            share_code,
                            receive_code,
                            &active_cid,
                            offset,
                            SHARE_SNAP_PAGE_LIMIT,
                        )
                        .await,
                )?;
                if page_idx == 0 {
                    if !page.forbid_reason.is_empty() || page.have_vio_file > 0 {
                        return Err(HexError::RiskBlocked(format!(
                            "share content forbidden or violated: {}",
                            page.forbid_reason
                        )));
                    }
                    if title.is_empty() && !page.share_title.trim().is_empty() {
                        title = page.share_title.trim().to_owned();
                    }
                    if page.items.is_empty() && active_cid == "0" {
                        active_cid = String::new();
                        self.pace_and_charge(RequestPriority::Background).await?;
                        page = self.handle_upstream_error(
                            self.client
                                .share_snap_page(
                                    share_code,
                                    receive_code,
                                    "",
                                    0,
                                    SHARE_SNAP_PAGE_LIMIT,
                                )
                                .await,
                        )?;
                        if !page.forbid_reason.is_empty() || page.have_vio_file > 0 {
                            return Err(HexError::RiskBlocked(format!(
                                "share content forbidden or violated: {}",
                                page.forbid_reason
                            )));
                        }
                        if title.is_empty() && !page.share_title.trim().is_empty() {
                            title = page.share_title.trim().to_owned();
                        }
                    }
                }
                let got = page.items.len();
                let total = page.count;
                all.extend(page.items);
                if got < SHARE_SNAP_PAGE_LIMIT || all.len() >= total {
                    break;
                }
            }
            Ok::<(String, Vec<crate::sdk::ShareSnapItem>), HexError>((title, all))
        };

        let (mut share_title, root_items) = fetch_dir("0".to_owned()).await?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();

        crate::sdk::append_share_snap_items(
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
            match fetch_dir(cid).await {
                Ok((dir_title, items)) => {
                    if share_title.is_empty() && !dir_title.is_empty() {
                        share_title = dir_title;
                    }
                    crate::sdk::append_share_snap_items(
                        items,
                        &prefix,
                        depth,
                        eff_max_depth,
                        &mut seen,
                        &mut queue,
                        &mut out,
                    );
                }
                Err(e)
                    if e.is_rate_limited_or_risk()
                        || e.is_auth()
                        || matches!(
                            e,
                            HexError::RateLimitCooldown { .. }
                                | HexError::DailyBudgetExceeded { .. }
                        ) =>
                {
                    return Err(e);
                }
                Err(_) => continue,
            }
        }

        Ok((share_title, out))
    }

    /// Recursively browse a 115 share link with depth, directory-visit, and page-count guards,
    /// pacing and budgeting every page through the Wave 5 per-UID limiter.
    pub async fn list_share_files_recursive(
        &self,
        share_code: &str,
        receive_code: &str,
        max_depth: usize,
    ) -> Result<Vec<VfsFile>> {
        self.list_share_files_recursive_with_title(share_code, receive_code, max_depth)
            .await
            .map(|(_title, files)| files)
    }

    /// Minimal-request flat descendant file listing (`show_dir=0&limit=1150`) without `downfolders`.
    /// Used by `GuestCleanupService` where only file IDs, sizes, and timestamps are needed.
    pub async fn list_flat_files_in_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        let mut all = Vec::new();
        let mut offset = 0usize;
        loop {
            self.pace_and_charge(RequestPriority::Background).await?;
            let (page, total, raw_len) = self.handle_upstream_error(
                self.client
                    .list_page_raw(dir_id, offset, MAX_DIR_PAGE_LIMIT, false, None)
                    .await,
            )?;
            all.extend(page.into_iter().filter(|f| !f.is_dir));
            if raw_len == 0 {
                break;
            }
            offset += raw_len;
            if offset >= total {
                break;
            }
        }
        Ok(all)
    }

    /// Return the last known effective VIP expiry timestamp (`Some(i64::MAX)` for lifetime VIP,
    /// `Some(ts)` for timed VIP, `Some(0)` for known non-VIP, `None` if not yet queried).
    pub fn cached_vip_expire_at(&self) -> Option<i64> {
        *self.latest_vip_expire_at.lock()
    }

    /// Paced & budget-accounted `get_user` with a 5-minute positive cache (for admin routes/dashboard).
    pub async fn get_user_info_cached(&self, force_refresh: bool) -> Result<UserInfo> {
        if !force_refresh {
            let guard = self.user_info_cache.lock();
            if let Some((ref info, exp)) = *guard
                && Instant::now() < exp
            {
                return Ok(info.clone());
            }
        }
        self.pace_and_charge(RequestPriority::Foreground).await?;
        let info = self.handle_upstream_error(self.client.get_user().await)?;
        *self.latest_vip_expire_at.lock() = info.effective_vip_expire_at();
        *self.user_info_cache.lock() =
            Some((info.clone(), Instant::now() + ACCOUNT_INFO_CACHE_TTL));
        Ok(info)
    }

    /// Paced & budget-accounted full account profile (`get_user` + `index_info`, 2 minimal requests)
    /// returning `level_name`, `expire`, `total_size`, `used_size`, `ssoent`, and `login_devices`.
    pub async fn get_account_info(&self) -> Result<AccountInfo> {
        let user = self.get_user_info_cached(true).await?;
        self.pace_and_charge(RequestPriority::Foreground).await?;
        let idx = self.handle_upstream_error(self.client.index_info().await)?;
        Ok(self.client.assemble_account_info(&user, idx))
    }

    /// Paced & budget-accounted cookie validity check with a 5-minute positive cache.
    pub async fn cookie_check_cached(&self, force_refresh: bool) -> Result<()> {
        if !force_refresh {
            let guard = self.cookie_check_cache.lock();
            if let Some(exp) = *guard
                && Instant::now() < exp
            {
                return Ok(());
            }
        }
        self.pace_and_charge(RequestPriority::Foreground).await?;
        self.handle_upstream_error(self.client.cookie_check().await)?;
        *self.cookie_check_cache.lock() = Some(Instant::now() + ACCOUNT_INFO_CACHE_TTL);
        Ok(())
    }

    /// Paced & budget-accounted daily 115 points sign-in.
    pub async fn points_sign_in(&self) -> Result<Value> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.points_sign_in().await)
    }

    /// Paced & budget-accounted single-page directory listing (for interactive admin folder browser).
    pub async fn list_dir_page(
        &self,
        dir_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<VfsFile>, usize)> {
        self.pace_and_charge(RequestPriority::Foreground).await?;
        let (items, total, _) = self.handle_upstream_error(
            self.client
                .list_page_raw(
                    dir_id,
                    offset,
                    limit.clamp(1, MAX_DIR_PAGE_LIMIT),
                    true,
                    None,
                )
                .await,
        )?;
        Ok((items, total))
    }

    /// Paced & budget-accounted bounded recursive file listing under `dir_id` (excluding root `"0"`).
    /// Returns `(files_with_rel_dir, truncated)`.
    pub async fn list_dir_recursive_paced(
        &self,
        dir_id: &str,
        max_depth: usize,
        max_files: usize,
    ) -> Result<(Vec<(VfsFile, String)>, bool)> {
        let root_cid = dir_id.trim();
        if root_cid.is_empty() || root_cid == "0" {
            return Err(HexError::InvalidInput(
                "recursive directory scan requires a non-root dir_id".into(),
            ));
        }
        let max_depth = max_depth.clamp(1, 8);
        let max_files = max_files.clamp(1, 5000);
        const MAX_DIRS: usize = 500;
        const MAX_PAGES_PER_DIR: usize = 40;

        let mut queue = VecDeque::new();
        let mut visited_dirs = HashSet::new();
        visited_dirs.insert(root_cid.to_owned());
        queue.push_back((root_cid.to_owned(), String::new(), 0usize));

        let mut files = Vec::new();
        let mut truncated = false;

        while let Some((cid, rel_dir, depth)) = queue.pop_front() {
            let mut offset = 0usize;
            for _ in 0..MAX_PAGES_PER_DIR {
                self.pace_and_charge(RequestPriority::Background).await?;
                let (page, total, raw_len) = self.handle_upstream_error(
                    self.client
                        .list_page_raw(&cid, offset, MAX_DIR_PAGE_LIMIT, true, None)
                        .await,
                )?;
                for item in page {
                    if item.is_dir {
                        if depth < max_depth && !item.id.is_empty() {
                            if visited_dirs.len() >= MAX_DIRS {
                                truncated = true;
                                continue;
                            }
                            if visited_dirs.insert(item.id.clone()) {
                                let next_rel = if rel_dir.is_empty() {
                                    item.name.clone()
                                } else {
                                    format!("{rel_dir}/{}", item.name)
                                };
                                queue.push_back((item.id, next_rel, depth + 1));
                            }
                        } else if depth >= max_depth && !item.id.is_empty() {
                            truncated = true;
                        }
                    } else {
                        if files.len() >= max_files {
                            truncated = true;
                            return Ok((files, truncated));
                        }
                        files.push((item, rel_dir.clone()));
                    }
                }
                if raw_len == 0 {
                    break;
                }
                offset = offset.saturating_add(raw_len);
                if offset >= total {
                    break;
                }
            }
        }

        Ok((files, truncated))
    }

    /// Resolve a file by full cloud path using `get_dir_by_path` + server-side `files/search`
    /// (1–2 API calls instead of full paginated `list_dir`).
    pub async fn get_file_by_path_with_priority(
        &self,
        path: &str,
        priority: RequestPriority,
    ) -> Result<VfsFile> {
        let norm = normalize_cloud_path(path);
        let trimmed = norm.trim_start_matches('/');
        if trimmed.is_empty() {
            return Err(HexError::InvalidInput("file path is empty".into()));
        }
        let (parent, name) = match trimmed.rsplit_once('/') {
            Some((p, n)) => (format!("/{p}"), n),
            None => ("/".to_owned(), trimmed),
        };
        let parent_dir = self
            .get_dir_by_path_with_priority(&parent, priority)
            .await?;
        if let Some(mut found) = self
            .search_file_in_dir_with_priority(&parent_dir.id, name, priority)
            .await?
        {
            if found.path.is_empty() {
                found.path = norm;
            }
            return Ok(found);
        }
        // Fallback: single first page of list_dir only if search missed (e.g., search index lag on brand-new files).
        self.pace_and_charge(priority).await?;
        let (entries, _, _) = self.handle_upstream_error(
            self.client
                .list_page_raw(&parent_dir.id, 0, MAX_DIR_PAGE_LIMIT, true, None)
                .await,
        )?;
        if let Some(mut found) = entries
            .into_iter()
            .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name))
        {
            if found.path.is_empty() {
                found.path = norm;
            }
            return Ok(found);
        }
        Err(HexError::NotFound(format!("115 path not found: {path}")))
    }

    pub async fn search_file_in_dir_with_priority(
        &self,
        parent_dir_id: &str,
        name: &str,
        priority: RequestPriority,
    ) -> Result<Option<VfsFile>> {
        self.pace_and_charge(priority).await?;
        let candidates = self.handle_upstream_error(
            self.client
                .search(parent_dir_id, name, None, None, 0, 100)
                .await,
        )?;
        let exact = candidates.into_iter().find(|f| {
            !f.is_dir
                && f.name.eq_ignore_ascii_case(name)
                && (f.parent_id.is_empty() || f.parent_id == parent_dir_id)
        });
        Ok(exact)
    }

    /// Ensure a nested cloud directory path exists, creating missing segments on demand.
    /// Avoids redundant `get_dir_by_path` misses right after creating a parent directory
    /// and immediately propagates risk/rate-limit/auth errors instead of swallowing them.
    pub async fn ensure_dir_path(&self, cloud_path: &str) -> Result<String> {
        let norm = normalize_cloud_path(cloud_path);
        if let Some(cid) = self.get_cached_dir_id(&norm) {
            return Ok(cid);
        }
        match self.get_dir_by_path(&norm).await {
            Ok(file) => return Ok(file.id),
            Err(e)
                if e.is_rate_limited_or_risk()
                    || e.is_auth()
                    || matches!(
                        e,
                        HexError::RateLimitCooldown { .. } | HexError::DailyBudgetExceeded { .. }
                    ) =>
            {
                return Err(e);
            }
            Err(_) => {}
        }

        let mut current_path = String::from("/");
        let mut current_id = String::from("0");
        let mut parent_just_created = false;
        for seg in norm
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
        {
            let next_path = join_cloud_path(&current_path, seg);
            if let Some(cached) = self.get_cached_dir_id(&next_path) {
                current_id = cached;
                current_path = next_path;
                parent_just_created = false;
                continue;
            }
            if !parent_just_created {
                match self.get_dir_by_path(&next_path).await {
                    Ok(found) => {
                        current_id = found.id;
                        current_path = next_path;
                        continue;
                    }
                    Err(e)
                        if e.is_rate_limited_or_risk()
                            || e.is_auth()
                            || matches!(
                                e,
                                HexError::RateLimitCooldown { .. }
                                    | HexError::DailyBudgetExceeded { .. }
                            ) =>
                    {
                        return Err(e);
                    }
                    Err(_) => {}
                }
            }
            self.pace_and_charge(RequestPriority::Background).await?;
            let new_id = self.handle_upstream_error(self.client.mkdir(&current_id, seg).await)?;
            self.cache_dir_entry(&next_path, &new_id);
            current_id = new_id;
            current_path = next_path;
            parent_just_created = true;
        }
        Ok(current_id)
    }

    /// Build an O(N) local `cid -> full cloud path` resolver from `downfolders` items.
    pub fn build_dir_path_map(
        root_dir_id: &str,
        root_path: &str,
        folders: &[DownFolderItem],
    ) -> HashMap<String, String> {
        let norm_root = normalize_cloud_path(root_path);
        let mut by_id: HashMap<&str, (&str, &str)> = HashMap::with_capacity(folders.len());
        for f in folders {
            by_id.insert(f.fid.as_str(), (f.pid.as_str(), f.name.as_str()));
        }

        let mut resolved: HashMap<String, String> = HashMap::with_capacity(folders.len() + 1);
        resolved.insert(root_dir_id.to_owned(), norm_root.clone());

        for f in folders {
            if resolved.contains_key(&f.fid) {
                continue;
            }
            let mut chain: Vec<(&str, &str)> = Vec::new();
            let mut cursor = f.fid.as_str();
            let mut base = norm_root.clone();
            let mut depth = 0usize;

            while cursor != root_dir_id && depth < 128 {
                if let Some(existing) = resolved.get(cursor) {
                    base = existing.clone();
                    break;
                }
                let Some(&(pid, name)) = by_id.get(cursor) else {
                    break;
                };
                chain.push((cursor, name));
                if pid == cursor || pid.is_empty() {
                    break;
                }
                cursor = pid;
                depth += 1;
            }

            let mut acc = base;
            for (cid, name) in chain.into_iter().rev() {
                acc = join_cloud_path(&acc, name);
                resolved.insert(cid.to_owned(), acc.clone());
            }
        }
        resolved
    }

    /// Resolve a directory's pick_code with a 15-minute cache, preferring lightweight
    /// `GET /files/get_info` over heavier `GET /category/get`. Returns `(pick_code, was_cached)`.
    async fn resolve_dir_pickcode_inner(&self, dir_id: &str) -> Result<(String, bool)> {
        let now = Instant::now();
        if let Some(entry) = self.dir_pickcode_cache.get(dir_id) {
            if now < entry.value().1 {
                self.cache_counters
                    .dir_pickcode_hits
                    .fetch_add(1, Ordering::Relaxed);
                return Ok((entry.value().0.clone(), true));
            }
            drop(entry);
            self.dir_pickcode_cache.remove(dir_id);
        }
        self.cache_counters
            .dir_pickcode_misses
            .fetch_add(1, Ordering::Relaxed);
        self.pace_and_charge(RequestPriority::Background).await?;
        let pc = match self.handle_upstream_error(self.client.get_file_info(dir_id).await) {
            Ok(info) if !info.pick_code.is_empty() => info.pick_code,
            Err(e) if e.is_rate_limited_or_risk() || e.is_auth() => return Err(e),
            _ => {
                self.pace_and_charge(RequestPriority::Background).await?;
                let st = self.handle_upstream_error(self.client.stat(dir_id).await)?;
                st.pick_code
            }
        };
        if !pc.is_empty() {
            if self.dir_pickcode_cache.len() >= DIR_CACHE_MAX_ENTRIES {
                self.dir_pickcode_cache.retain(|_, v| now < v.1);
            }
            self.dir_pickcode_cache
                .insert(dir_id.to_owned(), (pc.clone(), now + DIR_CACHE_TTL));
        }
        Ok((pc, false))
    }

    pub async fn resolve_dir_pickcode(&self, dir_id: &str) -> Result<String> {
        self.resolve_dir_pickcode_inner(dir_id)
            .await
            .map(|(pc, _)| pc)
    }

    /// Pull all pages of `proapi/downfolders`, pacing & budgeting EVERY page individually.
    async fn download_dir_folders_paced(
        &self,
        root_pick_code: &str,
    ) -> Result<Vec<DownFolderItem>> {
        const MAX_PAGES: usize = 10_000;
        let mut all = Vec::new();
        let mut seen_fids: HashSet<String> = HashSet::new();
        for page in 1..=MAX_PAGES {
            self.pace_and_charge(RequestPriority::Background).await?;
            let (items, has_next) = self.handle_upstream_error(
                self.client
                    .download_dir_folders_page(root_pick_code, page)
                    .await,
            )?;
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
                    account = %self.account_name,
                    root_pick_code = %root_pick_code,
                    page = page,
                    "115 paced downfolders pagination made zero progress while claiming has_next; stopping"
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
}

#[async_trait]
impl StorageDriver for Driver115 {
    fn kind(&self) -> VfsKind {
        VfsKind::P115
    }

    fn account_name(&self) -> &str {
        &self.account_name
    }

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        self.get_dir_by_path_with_priority(path, RequestPriority::Background)
            .await
    }

    async fn get_dir_by_path_with_priority(
        &self,
        path: &str,
        priority: RequestPriority,
    ) -> Result<VfsFile> {
        let norm = normalize_cloud_path(path);
        if let Some(cached) = self.get_cached_dir_id(&norm) {
            if is_debug_115_enabled() {
                record_debug_115_event(Debug115Event::new(
                    "driver",
                    &self.account_name,
                    "DIR_LOOKUP",
                    &norm,
                    200,
                    0,
                    true,
                    format!("cache_hit cid={cached}"),
                ));
            }
            return Ok(VfsFile {
                id: cached,
                name: norm.rsplit('/').next().unwrap_or_default().to_owned(),
                path: norm,
                is_dir: true,
                ..Default::default()
            });
        }
        let started = Instant::now();
        self.pace_and_charge(priority).await?;
        let cid = self.handle_upstream_error(self.client.dir_name_to_cid(&norm).await)?;
        self.cache_dir_entry(&norm, &cid);
        if is_debug_115_enabled() {
            record_debug_115_event(Debug115Event::new(
                "driver",
                &self.account_name,
                "DIR_LOOKUP",
                &norm,
                200,
                started.elapsed().as_millis() as u64,
                true,
                format!("cache_miss cid={cid}"),
            ));
        }
        Ok(VfsFile {
            id: cid,
            name: norm.rsplit('/').next().unwrap_or_default().to_owned(),
            path: norm,
            is_dir: true,
            ..Default::default()
        })
    }

    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        let mut all = Vec::new();
        let mut offset = 0usize;
        loop {
            self.pace_and_charge(RequestPriority::Background).await?;
            let (page, total, raw_len) = self.handle_upstream_error(
                self.client
                    .list_page_raw(dir_id, offset, MAX_DIR_PAGE_LIMIT, true, None)
                    .await,
            )?;
            all.extend(page);
            if raw_len == 0 {
                break;
            }
            offset += raw_len;
            if offset >= total {
                break;
            }
        }
        Ok(all)
    }

    async fn search_file_in_dir(&self, parent_dir_id: &str, name: &str) -> Result<Option<VfsFile>> {
        self.search_file_in_dir_with_priority(parent_dir_id, name, RequestPriority::Background)
            .await
    }

    /// Optimal minimal-request flat scan:
    /// 1) `downfolders` (5000/page, every page paced) -> local O(N) `cid -> full path` map
    /// 2) `/files?show_dir=0&limit=1150(&type=4)` -> all descendant files with full metadata
    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>> {
        let (files, _) = self
            .list_flat_tree_with_dirs(dir_id, root_path, file_type)
            .await?;
        Ok(files)
    }

    async fn list_flat_tree_with_dirs(
        &self,
        dir_id: &str,
        root_path: &str,
        file_type: Option<u8>,
    ) -> Result<(Vec<VfsFile>, HashMap<String, String>)> {
        let norm_root = normalize_cloud_path(root_path);
        let folders = if dir_id == "0" {
            // Root directory ("0") has no single pick_code for downfolders; enumerate top-level
            // subdirectories and stitch their downfolders trees so nested paths are never lost.
            let top_entries = self.list_dir("0").await?;
            let mut combined = Vec::new();
            for entry in top_entries.into_iter().filter(|e| e.is_dir) {
                combined.push(DownFolderItem {
                    fid: entry.id.clone(),
                    pid: "0".to_owned(),
                    name: entry.name.clone(),
                });
                let sub_pc = if !entry.pick_code.is_empty() {
                    entry.pick_code
                } else {
                    self.resolve_dir_pickcode(&entry.id).await?
                };
                if !sub_pc.is_empty() {
                    let sub_folders = self.download_dir_folders_paced(&sub_pc).await?;
                    combined.extend(sub_folders);
                }
            }
            combined
        } else {
            // Never silently degrade to empty folder map on error: missing subfolders would
            // flatten all child paths to root and trigger catastrophic STRM orphan deletion.
            let (dir_pickcode, was_cached) = self.resolve_dir_pickcode_inner(dir_id).await?;
            if dir_pickcode.is_empty() {
                return Err(HexError::Upstream {
                    code: -1,
                    message: format!(
                        "115 directory {dir_id} returned empty pick_code for downfolders"
                    ),
                });
            }
            match self.download_dir_folders_paced(&dir_pickcode).await {
                Ok(f) => f,
                Err(err)
                    if was_cached
                        && !err.is_rate_limited_or_risk()
                        && !err.is_auth()
                        && !matches!(
                            err,
                            HexError::RateLimitCooldown { .. }
                                | HexError::DailyBudgetExceeded { .. }
                        ) =>
                {
                    // Cached dir pick_code may be stale; evict and retry once with a fresh lookup.
                    self.dir_pickcode_cache.remove(dir_id);
                    let fresh_pc = self.resolve_dir_pickcode(dir_id).await?;
                    if fresh_pc.is_empty() {
                        return Err(err);
                    }
                    self.download_dir_folders_paced(&fresh_pc).await?
                }
                Err(err) => return Err(err),
            }
        };

        let dir_map = Self::build_dir_path_map(dir_id, &norm_root, &folders);

        let mut all_files = Vec::new();
        let mut offset = 0usize;
        loop {
            self.pace_and_charge(RequestPriority::Background).await?;
            let (page, total, raw_len) = self.handle_upstream_error(
                self.client
                    .list_page_raw(dir_id, offset, MAX_DIR_PAGE_LIMIT, false, file_type)
                    .await,
            )?;
            for mut f in page {
                if f.is_dir {
                    continue;
                }
                let parent_path = dir_map
                    .get(&f.parent_id)
                    .map(String::as_str)
                    .unwrap_or(norm_root.as_str());
                f.path = join_cloud_path(parent_path, &f.name);
                all_files.push(f);
            }
            if raw_len == 0 {
                break;
            }
            offset += raw_len;
            if offset >= total {
                break;
            }
        }
        Ok((all_files, dir_map))
    }

    async fn resolve_download(&self, pick_code: &str, user_agent: &str) -> Result<DownloadInfo> {
        self.resolve_download_with_priority(pick_code, user_agent, RequestPriority::Foreground)
            .await
    }

    async fn resolve_download_with_priority(
        &self,
        pick_code: &str,
        user_agent: &str,
        priority: RequestPriority,
    ) -> Result<DownloadInfo> {
        let now = Instant::now();
        // Note: both branches already invoke `self.handle_upstream_error` which records
        // rate-limit/risk cooldown once; do not double-charge cooldown at the outer layer.
        let res = Self::fetch_download_with_fallback(
            &self.android_health,
            now,
            || async {
                self.pace_and_charge(priority).await?;
                self.handle_upstream_error(
                    self.client
                        .download_with_ua_android(pick_code, user_agent)
                        .await,
                )
            },
            || async {
                self.pace_and_charge(priority).await?;
                self.handle_upstream_error(
                    self.client.download_with_ua(pick_code, user_agent).await,
                )
            },
        )
        .await;
        if is_debug_115_enabled() {
            let (ok, detail) = match &res {
                Ok(info) => (
                    true,
                    format!("file={} size={}", info.file_name, info.file_size),
                ),
                Err(e) => (false, e.to_string()),
            };
            record_debug_115_event(Debug115Event::new(
                "driver",
                &self.account_name,
                "RESOLVE_DOWNLOAD",
                format!("pick_code={pick_code}"),
                if ok { 200 } else { 0 },
                now.elapsed().as_millis() as u64,
                ok,
                detail,
            ));
        }
        res
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        self.pace_and_charge(RequestPriority::Background).await?;
        let new_id = self.handle_upstream_error(self.client.mkdir(parent_id, name).await)?;
        let parent_paths: Vec<String> = self
            .cid_to_paths
            .get(parent_id)
            .map(|v| v.value().clone())
            .unwrap_or_default();
        for p in parent_paths {
            let child = join_cloud_path(&p, name);
            self.cache_dir_entry(&child, &new_id);
        }
        Ok(new_id)
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        self.pace_and_charge(RequestPriority::Background).await?;
        let res = self.handle_upstream_error(self.client.move_files(dst_dir_id, file_ids).await);
        if res.is_ok() {
            self.evict_dir_cids(file_ids);
        }
        res
    }

    async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.copy_files(dst_dir_id, file_ids).await)
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        self.pace_and_charge(RequestPriority::Background).await?;
        let res = self.handle_upstream_error(self.client.batch_rename(renames).await);
        if res.is_ok() {
            let ids: Vec<String> = renames.keys().cloned().collect();
            self.evict_dir_cids(&ids);
        }
        res
    }

    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        self.pace_and_charge(RequestPriority::Background).await?;
        let res = self.handle_upstream_error(self.client.delete_files(file_ids).await);
        if res.is_ok() {
            self.evict_dir_cids(file_ids);
        }
        res
    }

    async fn list_share_files(
        &self,
        share_code: &str,
        receive_code: &str,
        cid: &str,
    ) -> Result<Vec<VfsFile>> {
        let req_cid = if cid.trim().is_empty() {
            "0"
        } else {
            cid.trim()
        };
        let cache_key = format!("{}|{}|{}", share_code.trim(), receive_code.trim(), req_cid);
        let now = Instant::now();
        if let Some(entry) = self.share_snap_cache.get(&cache_key) {
            if now < entry.value().1 {
                return match &entry.value().0 {
                    Ok(files) => Ok(files.clone()),
                    Err(msg) => Err(HexError::NotFound(msg.clone())),
                };
            }
            drop(entry);
            self.share_snap_cache.remove(&cache_key);
        }

        let mut all = Vec::new();
        let mut active_cid = req_cid;
        for page in 0..SHARE_SNAP_MAX_PAGES {
            let offset = page * SHARE_SNAP_PAGE_LIMIT;
            self.pace_and_charge(RequestPriority::Background).await?;
            match self.handle_upstream_error(
                self.client
                    .share_snap(
                        share_code,
                        receive_code,
                        active_cid,
                        offset,
                        SHARE_SNAP_PAGE_LIMIT,
                    )
                    .await,
            ) {
                Ok(mut items) => {
                    if page == 0 && items.is_empty() && active_cid == "0" {
                        // Go parity: retry root snap once with cid="" when cid="0" yields empty.
                        active_cid = "";
                        self.pace_and_charge(RequestPriority::Background).await?;
                        items = self.handle_upstream_error(
                            self.client
                                .share_snap(share_code, receive_code, "", 0, SHARE_SNAP_PAGE_LIMIT)
                                .await,
                        )?;
                    }
                    let count = items.len();
                    all.extend(items.into_iter().map(|i| VfsFile {
                        id: i.file_id,
                        parent_id: i.parent_id,
                        name: i.name,
                        size: i.size,
                        is_dir: i.is_dir,
                        sha1: i.sha1,
                        ..Default::default()
                    }));
                    if count < SHARE_SNAP_PAGE_LIMIT {
                        break;
                    }
                }
                Err(e) => {
                    if !e.is_rate_limited_or_risk() && !e.is_auth() {
                        if self.share_snap_cache.len() >= SHARE_SNAP_CACHE_MAX {
                            self.share_snap_cache.retain(|_, v| now < v.1);
                        }
                        self.share_snap_cache.insert(
                            cache_key,
                            (Err(e.to_string()), Instant::now() + SHARE_SNAP_NEG_TTL),
                        );
                    }
                    return Err(e);
                }
            }
        }

        if self.share_snap_cache.len() >= SHARE_SNAP_CACHE_MAX {
            self.share_snap_cache.retain(|_, v| now < v.1);
        }
        self.share_snap_cache.insert(
            cache_key,
            (Ok(all.clone()), Instant::now() + SHARE_SNAP_POS_TTL),
        );
        Ok(all)
    }

    async fn receive_share(
        &self,
        share_code: &str,
        receive_code: &str,
        target_dir_id: &str,
    ) -> Result<()> {
        self.receive_share_selective(share_code, receive_code, target_dir_id, None)
            .await
    }

    async fn receive_share_selective(
        &self,
        share_code: &str,
        receive_code: &str,
        target_dir_id: &str,
        file_ids: Option<&[String]>,
    ) -> Result<()> {
        let ids: Vec<String> = match file_ids {
            Some(explicit) if !explicit.is_empty() => explicit.to_vec(),
            _ => {
                let items = self.list_share_files(share_code, receive_code, "0").await?;
                items.into_iter().map(|i| i.id).collect()
            }
        };
        if ids.is_empty() {
            return Err(HexError::NotFound(format!(
                "share {share_code} contains no files"
            )));
        }
        for chunk in ids.chunks(SHARE_RECEIVE_CHUNK) {
            self.pace_and_charge(RequestPriority::Background).await?;
            self.handle_upstream_error(
                self.client
                    .share_receive(share_code, receive_code, target_dir_id, chunk)
                    .await,
            )?;
        }
        Ok(())
    }

    async fn add_offline_download(&self, url: &str, target_dir_id: &str) -> Result<String> {
        let hashes = self
            .add_offline_downloads(&[url.to_owned()], target_dir_id)
            .await?;
        Ok(hashes.into_iter().next().unwrap_or_default())
    }

    async fn add_offline_downloads(
        &self,
        urls: &[String],
        target_dir_id: &str,
    ) -> Result<Vec<String>> {
        if urls.is_empty() {
            return Ok(Vec::new());
        }
        let user_id = match self.client.credential().and_then(|c| c.numeric_user_id()) {
            Some(uid) if uid > 0 => uid,
            _ => {
                self.pace_and_charge(RequestPriority::Background).await?;
                self.handle_upstream_error(self.client.ensure_user_id().await)?
            }
        };
        let mut all_hashes = Vec::with_capacity(urls.len());
        for chunk in urls.chunks(OFFLINE_BATCH_CHUNK) {
            self.pace_and_charge(RequestPriority::Background).await?;
            let (sign, time_val) =
                self.handle_upstream_error(self.client.fetch_offline_space().await)?;
            self.pace_and_charge(RequestPriority::Background).await?;
            let hashes = self.handle_upstream_error(
                self.client
                    .submit_offline_uris_with_sign(user_id, &sign, &time_val, chunk, target_dir_id)
                    .await,
            )?;
            all_hashes.extend(hashes);
        }
        Ok(all_hashes)
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        self.upload_file_with_sha1(local_path, remote_dir_id, remote_name, None)
            .await
    }

    async fn upload_file_with_sha1(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
        precomputed_sha1: Option<&str>,
    ) -> Result<UploadOutcome> {
        let valid_sha1 = precomputed_sha1
            .map(str::trim)
            .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|s| s.to_ascii_uppercase());

        let (file_size, quick_id) = if let Some(sha1) = valid_sha1 {
            let meta = tokio::fs::metadata(local_path).await?;
            (meta.len(), sha1)
        } else {
            let path_for_hash = local_path.to_path_buf();
            let dig = tokio::task::spawn_blocking(move || {
                let mut file = std::fs::File::open(&path_for_hash)?;
                digest::compute_digest(&mut file)
            })
            .await
            .map_err(|e| HexError::Other(format!("digest task join error: {e}")))??;
            (dig.size, dig.quick_id)
        };

        self.pace_and_charge(RequestPriority::Background).await?;
        let init = self.handle_upstream_error(
            self.client
                .rapid_upload_init_for_path(
                    file_size,
                    remote_name,
                    remote_dir_id,
                    &quick_id,
                    local_path,
                )
                .await,
        )?;

        if init.status == 2 {
            return Ok(UploadOutcome {
                rapid: true,
                file_name: remote_name.to_owned(),
                file_size: file_size as i64,
                sha1: quick_id,
                remote_dir_id: remote_dir_id.to_owned(),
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

        self.pace_and_charge(RequestPriority::Background).await?;
        let creds = self.handle_upstream_error(self.client.get_oss_token().await)?;
        if !self.client.has_cached_oss_endpoint() {
            self.pace_and_charge(RequestPriority::Background).await?;
        }
        let resolved_ep = self.handle_upstream_error(self.client.resolve_oss_endpoint().await)?;
        let uploader =
            OssUploader::new(self.client.oss_http_client().clone(), &resolved_ep.endpoint);

        let verify_driver = self.clone();
        let verify_dir_id = remote_dir_id.to_owned();
        let simple_put_limit = OSS_MULTIPART_THRESHOLD.min(128 * 1024 * 1024);
        let oss_res = if file_size <= simple_put_limit {
            let path_for_read = local_path.to_path_buf();
            let body = tokio::task::spawn_blocking(move || std::fs::read(&path_for_read))
                .await
                .map_err(|e| HexError::Other(format!("file read task join error: {e}")))??;
            uploader
                .put_object_with_recovery(
                    &creds,
                    &oss_params,
                    body,
                    &quick_id,
                    remote_name,
                    file_size as i64,
                    CALLBACK_203_RETRY_DELAYS,
                    move || {
                        let d = verify_driver.clone();
                        let did = verify_dir_id.clone();
                        async move {
                            d.pace_and_charge(RequestPriority::Background).await?;
                            d.handle_upstream_error(
                                d.client
                                    .list_page_raw(&did, 0, MAX_DIR_PAGE_LIMIT, true, None)
                                    .await,
                            )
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
            let driver_ref = self.clone();
            uploader
                .upload_file_multipart_with_recovery(
                    creds,
                    &oss_params,
                    &mut file,
                    file_size,
                    &quick_id,
                    remote_name,
                    CALLBACK_203_RETRY_DELAYS,
                    move || {
                        let d = driver_ref.clone();
                        async move {
                            d.pace_and_charge(RequestPriority::Background).await?;
                            d.handle_upstream_error(d.client.get_oss_token().await)
                        }
                    },
                    move || {
                        let d = verify_driver.clone();
                        let did = verify_dir_id.clone();
                        async move {
                            d.pace_and_charge(RequestPriority::Background).await?;
                            d.handle_upstream_error(
                                d.client
                                    .list_page_raw(&did, 0, MAX_DIR_PAGE_LIMIT, true, None)
                                    .await,
                            )
                            .map(|(items, _, _)| items)
                        }
                    },
                )
                .await?
        };

        Ok(UploadOutcome {
            rapid: false,
            file_name: remote_name.to_owned(),
            file_size: file_size as i64,
            sha1: quick_id,
            remote_dir_id: remote_dir_id.to_owned(),
            pick_code: (!oss_res.pick_code.is_empty()).then_some(oss_res.pick_code),
        })
    }

    async fn list_changes(&self, offset: usize, limit: usize) -> Result<Vec<BehaviorEvent>> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.get_behavior_detail(offset, limit).await)
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        self.pace_and_charge(RequestPriority::Background).await?;
        self.handle_upstream_error(self.client.space_info().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_nested_folder_hierarchy_in_linear_time() {
        let folders = vec![
            DownFolderItem {
                fid: "10".into(),
                pid: "1".into(),
                name: "Movies".into(),
            },
            DownFolderItem {
                fid: "20".into(),
                pid: "10".into(),
                name: "2025".into(),
            },
            DownFolderItem {
                fid: "30".into(),
                pid: "20".into(),
                name: "Sci-Fi".into(),
            },
        ];
        let map = Driver115::build_dir_path_map("1", "/媒体库", &folders);
        assert_eq!(map.get("1").map(String::as_str), Some("/媒体库"));
        assert_eq!(map.get("10").map(String::as_str), Some("/媒体库/Movies"));
        assert_eq!(
            map.get("30").map(String::as_str),
            Some("/媒体库/Movies/2025/Sci-Fi")
        );
    }

    fn ok_download(url: &str) -> DownloadInfo {
        DownloadInfo {
            url: url.to_owned(),
            file_name: "movie.mkv".into(),
            file_size: 1024,
            pick_code: "pc1".into(),
            headers: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn download_uses_android_primary_without_hitting_chrome() {
        let health = AndroidApiHealth::default();
        let chrome_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cc = chrome_calls.clone();

        let res = Driver115::fetch_download_with_fallback(
            &health,
            Instant::now(),
            || async { Ok(ok_download("https://cdn.example/android.mkv")) },
            || async move {
                cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ok_download("https://cdn.example/chrome.mkv"))
            },
        )
        .await
        .unwrap();

        assert_eq!(res.url, "https://cdn.example/android.mkv");
        assert_eq!(chrome_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn risk_rate_limit_and_fatal_errors_never_fallback_or_trip_circuit() {
        let health = AndroidApiHealth::default();
        let now = Instant::now();
        let fatal_cases = vec![
            HexError::RiskBlocked("访问被阻断".into()),
            HexError::RateLimited("请求过于频繁".into()),
            HexError::Auth("请重新登录 990001".into()),
            HexError::NotFound("file deleted".into()),
        ];

        for err in fatal_cases {
            let chrome_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let cc = chrome_calls.clone();
            let out = Driver115::fetch_download_with_fallback(
                &health,
                now,
                || async { Err(err) },
                || async move {
                    cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(ok_download("https://cdn.example/should-not-run.mkv"))
                },
            )
            .await;
            assert!(out.is_err());
            assert_eq!(chrome_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(!health.is_circuit_open(now));
        }
    }

    #[tokio::test]
    async fn network_timeout_counts_failure_without_hitting_chrome() {
        let health = AndroidApiHealth::default();
        let t0 = Instant::now();
        let chrome_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..3 {
            let cc = chrome_calls.clone();
            let res = Driver115::fetch_download_with_fallback(
                &health,
                t0,
                || async { Err(HexError::Network("request timeout".into())) },
                || async move {
                    cc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(ok_download("https://cdn.example/chrome.mkv"))
                },
            )
            .await;
            assert!(res.is_err());
        }
        // Timeouts count toward breaker (policyStopCountFailure) without doubling into Chrome.
        assert_eq!(chrome_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(health.is_circuit_open(t0));
    }

    #[tokio::test]
    async fn circuit_trips_after_three_failures_and_half_open_probe_rolls_back_on_risk() {
        let health = AndroidApiHealth::default();
        let t0 = Instant::now();

        for _ in 0..3 {
            let res = Driver115::fetch_download_with_fallback(
                &health,
                t0,
                || async {
                    Err(HexError::Upstream {
                        code: 502,
                        message: "bad gateway".into(),
                    })
                },
                || async { Ok(ok_download("https://cdn.example/chrome.mkv")) },
            )
            .await
            .unwrap();
            assert_eq!(res.url, "https://cdn.example/chrome.mkv");
        }
        assert!(health.is_circuit_open(t0));

        // While open, Android must be skipped completely.
        let android_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ac = android_calls.clone();
        let _ = Driver115::fetch_download_with_fallback(
            &health,
            t0 + Duration::from_secs(10),
            || async move {
                ac.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ok_download("https://cdn.example/android.mkv"))
            },
            || async { Ok(ok_download("https://cdn.example/chrome.mkv")) },
        )
        .await
        .unwrap();
        assert_eq!(android_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // After cooldown, probe interrupted by rate-limit must roll back without locking another 60s.
        let t_probe = t0 + ANDROID_FALLBACK_COOLDOWN + Duration::from_secs(1);
        let err = Driver115::fetch_download_with_fallback(
            &health,
            t_probe,
            || async { Err(HexError::RateLimited("too many requests".into())) },
            || async { Ok(ok_download("https://cdn.example/chrome.mkv")) },
        )
        .await;
        assert!(err.is_err());
        assert!(!health.is_circuit_open(t_probe));

        // Next probe succeeds and closes circuit cleanly.
        let ok = Driver115::fetch_download_with_fallback(
            &health,
            t_probe,
            || async { Ok(ok_download("https://cdn.example/android-back.mkv")) },
            || async { Ok(ok_download("https://cdn.example/chrome.mkv")) },
        )
        .await
        .unwrap();
        assert_eq!(ok.url, "https://cdn.example/android-back.mkv");
        assert!(!health.is_circuit_open(t_probe));
    }

    #[tokio::test]
    async fn driver_paced_share_recursive_recycle_offline_and_debug_snapshot() {
        use crate::sdk::ApiEndpoints;
        use axum::Router;
        use axum::routing::{get, post};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route(
                "/getid",
                get(|| async { r#"{"state":true,"id":"555"}"# }),
            )
            .route(
                "/rb",
                get(|| async { r#"{"state":true,"data":[{"id":"rb1","file_name":"trash.mkv","file_size":123,"cid":"0","dtime":1700000000}]}"# }),
            )
            .route(
                "/offline/list",
                post(|| async { r#"{"state":true,"page":1,"page_count":1,"count":1,"total":100,"quota":99,"tasks":[]}"# }),
            )
            .route(
                "/share/snap",
                get(|| async { r#"{"state":true,"data":{"count":1,"list":[{"fid":"sf1","cid":"0","n":"ep1.mkv","s":500,"sha":"AA"}]}}"# }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let budgets = AccountBudgetRegistry::new();
        let drv = Driver115::new(
            "drv-debug",
            "UID=7777_A1_1; CID=c1; SEID=s1",
            None,
            budgets,
            100.0,
            100.0,
            500,
        )
        .unwrap();
        drv.client().set_api_endpoints(ApiEndpoints {
            dir_name_2_cid: format!("{base}/getid"),
            recycle_list: format!("{base}/rb"),
            offline_list: format!("{base}/offline/list"),
            share_snap: format!("{base}/share/snap"),
            ..Default::default()
        });

        // 1st dir lookup misses cache, 2nd hits cache
        assert_eq!(drv.get_dir_by_path("/Movies").await.unwrap().id, "555");
        assert_eq!(drv.get_dir_by_path("/Movies").await.unwrap().id, "555");

        let rb = drv.rb_list(0, 10).await.unwrap();
        assert_eq!(rb.len(), 1);
        let off = drv.offline_list(1).await.unwrap();
        assert_eq!(off.quota_total, 100);
        assert_eq!(off.quota_remain, 99);
        let share_files = drv
            .list_share_files_recursive("sc1", "pw1", 2)
            .await
            .unwrap();
        assert_eq!(share_files.len(), 1);
        assert_eq!(share_files[0].path, "/ep1.mkv");

        let snap = drv.debug_snapshot();
        assert_eq!(snap["account_name"], "drv-debug");
        assert_eq!(snap["quota_key"], "uid:7777");
        assert_eq!(snap["dir_cache"]["hits"], 1);
        assert_eq!(snap["dir_cache"]["misses"], 1);
        assert_eq!(snap["budget"]["used"], 4);
    }

    #[tokio::test]
    async fn list_share_files_recursive_with_title_preserves_share_title() {
        use crate::sdk::ApiEndpoints;
        use axum::Router;
        use axum::routing::get;
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/share/snap",
            get(|| async {
                r#"{"state":true,"data":{"shareinfo":{"share_title":"Dune Collection 4K"},"count":1,"list":[{"fid":"sf9","cid":"0","n":"Dune.2021.mkv","s":1024,"sha":"BB"}]}}"#
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let drv = Driver115::new(
            "drv-share-title",
            "UID=8888_A1_1; CID=c1; SEID=s1",
            None,
            AccountBudgetRegistry::new(),
            100.0,
            100.0,
            500,
        )
        .unwrap();
        drv.client().set_api_endpoints(ApiEndpoints {
            share_snap: format!("http://{addr}/share/snap"),
            ..Default::default()
        });

        let (title, files) = drv
            .list_share_files_recursive_with_title("sc_dune", "pw99", 2)
            .await
            .unwrap();
        assert_eq!(title, "Dune Collection 4K");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "/Dune.2021.mkv");
    }
}
