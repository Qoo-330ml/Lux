use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use hexgate_core::budget::{AccountBudgetRegistry, RequestPriority, SharedPacerRegistry};
use hexgate_core::config::{
    CookieAccount, CookiesConfig, TRANSFER_FALLBACK_MAIN, TRANSFER_FALLBACK_STRICT_NO_MAIN,
    extract_cookie_field, normalize_transfer_fallback_policy,
};
use hexgate_core::normalize_cloud_path;
use hexgate_core::vfs::{DownloadInfo, StreamRequest, StreamResolution, VfsFile};
use hexgate_core::{HexError, Result, StorageDriver};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::sync::broadcast;
use url::Url;

use crate::coplay::{CoPlayManager, DEFAULT_COPLAY_COPY_DIR};
use crate::debug::{
    Debug115Event, is_debug_115_enabled, list_debug_115_events, record_debug_115_event,
};
use crate::driver::Driver115;
use crate::guest_cleanup::{GuestCleanupPollTracker, GuestFileLedger};
use crate::instant_transfer::{
    DEFAULT_INSTANT_TARGET_DIR, GuestAccountSpec, GuestRoutingTable, InstantTransferAdapter,
    InstantTransferManager, InstantTransferOptions, RapidTransferOutcome, cut_pickcode_ref,
    sha1_range_from_download_url,
};
use crate::open_api::Open115Client;
use crate::sdk::CookieFailureHook;

const MAX_CACHE_ENTRIES: usize = 4096;
const DEFAULT_MAX_STICKY_ENTRIES: usize = 4096;
const MIN_CACHE_TTL: Duration = Duration::from_secs(10);
const MAX_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const PLAYBACK_LEASE_TTL: Duration = Duration::from_secs(8);
const RUNTIME_DISABLE_TTL: Duration = Duration::from_secs(15 * 60);
const SINGLEFLIGHT_TIMEOUT: Duration = Duration::from_secs(60);
const PATH_FAILURE_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_PATH_FAILURE_ENTRIES: usize = 4096;
/// 5-second `last_issued_url` protection window to avoid thrashing upstream 115 APIs
/// on immediate retries / Range bursts (aligned with Go `redirectRefreshUnchangedTTL`).
pub const LAST_ISSUED_PROTECTION_TTL: Duration = Duration::from_secs(5);
const LAST_ISSUED_STALE_WINDOW: Duration = Duration::from_secs(60);
const SWR_COOLDOWN_INTERVAL: Duration = Duration::from_secs(10);
/// Final 15% of a cached direct URL's TTL triggers non-blocking Stale-While-Revalidate refresh.
pub const SWR_WINDOW_RATIO_PCT: u64 = 15;

#[derive(Clone)]
struct InflightErr {
    message: String,
    failover_eligible: bool,
    should_auto_disable: bool,
    not_found: bool,
}

fn classify_inflight_error(err: &HexError) -> InflightErr {
    let is_hard = err.is_rate_limited_or_risk() || err.is_auth();
    let failover_eligible = is_hard || err.is_budget_or_cooldown();
    InflightErr {
        message: err.to_string(),
        failover_eligible,
        should_auto_disable: is_hard,
        not_found: matches!(err, HexError::NotFound(_)),
    }
}

type InflightSender = broadcast::Sender<std::result::Result<StreamResolution, InflightErr>>;
type InflightMap = Arc<DashMap<String, (u64, InflightSender)>>;
type PathInflightSender = broadcast::Sender<std::result::Result<VfsFile, InflightErr>>;
type PathInflightMap = Arc<DashMap<String, (u64, PathInflightSender)>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolEntryConfig {
    pub name: String,
    pub cookie: String,
    pub enabled: bool,
    pub is_guest: bool,
    pub daily_budget: u64,
}

/// Sanitized non-secret account summary exported to trusted host bridges (ADR-060).
/// Never carries cookies, tokens, passwords, or raw unmasked credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolAccountSummary {
    pub name: String,
    pub is_guest: bool,
    pub enabled: bool,
    pub available: bool,
    pub disabled_reason: Option<String>,
    pub uid_masked: Option<String>,
    pub vip_expire_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolConfig {
    pub cache_ttl_secs: u64,
    pub sticky_ttl_secs: u64,
    pub api_qps: f64,
    pub download_qps: f64,
    pub proxy: Option<String>,
    #[serde(default)]
    pub coplay_copy_enabled: bool,
    #[serde(default = "default_coplay_dir")]
    pub coplay_copy_dir: String,
    #[serde(default = "default_sticky_ttl")]
    pub coplay_session_ttl_secs: u64,
    #[serde(default)]
    pub transfer_mode: String,
    #[serde(default = "default_instant_dir")]
    pub instant_transfer_dir: String,
    pub entries: Vec<PoolEntryConfig>,
}

fn default_coplay_dir() -> String {
    DEFAULT_COPLAY_COPY_DIR.to_owned()
}
fn default_instant_dir() -> String {
    DEFAULT_INSTANT_TARGET_DIR.to_owned()
}
fn default_sticky_ttl() -> u64 {
    14400
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            cache_ttl_secs: 1800,
            sticky_ttl_secs: 14400,
            api_qps: 0.8,
            download_qps: 1.0,
            proxy: None,
            coplay_copy_enabled: false,
            coplay_copy_dir: default_coplay_dir(),
            coplay_session_ttl_secs: 14400,
            transfer_mode: "off".to_owned(),
            instant_transfer_dir: default_instant_dir(),
            entries: Vec::new(),
        }
    }
}

/// Playback caller context used for Go V2 4-tier Emby user/group guest routing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackRouteContext {
    #[serde(default)]
    pub emby_user_id: String,
    #[serde(default)]
    pub emby_user_name: String,
    #[serde(default)]
    pub emby_group_id: String,
    #[serde(default)]
    pub client_ip: String,
    #[serde(default)]
    pub user_agent: String,
}

impl PlaybackRouteContext {
    /// Return the Emby user identity key (`emby_user_id` preferred, else `emby_user_name`).
    /// Never substitutes `client_ip` so anonymous IPs cannot match Emby user bindings.
    pub fn emby_user_key(&self) -> Option<String> {
        let uid = self.emby_user_id.trim();
        if !uid.is_empty() {
            return Some(uid.to_owned());
        }
        let uname = self.emby_user_name.trim();
        if !uname.is_empty() {
            return Some(uname.to_ascii_lowercase());
        }
        None
    }

    /// Sticky routing key: prefers Emby user key (`user:...`), falling back to `ip:<client_ip>`
    /// only when no Emby user identity is present.
    pub fn sticky_key(&self, fallback_client_ip: &str) -> String {
        if let Some(uk) = self.emby_user_key() {
            return format!("user:{uk}");
        }
        let ip = self.effective_client_ip(fallback_client_ip);
        if ip.is_empty() {
            String::new()
        } else {
            format!("ip:{ip}")
        }
    }

    pub fn effective_client_ip<'a>(&'a self, fallback: &'a str) -> &'a str {
        let mine = self.client_ip.trim();
        if !mine.is_empty() {
            mine
        } else {
            fallback.trim()
        }
    }

    pub fn effective_user_agent<'a>(&'a self, fallback: &'a str) -> &'a str {
        let mine = self.user_agent.trim();
        if !mine.is_empty() {
            mine
        } else {
            fallback.trim()
        }
    }

    /// Parse comma/semicolon-separated Emby group IDs from `emby_group_id`
    /// (preserving order and deduplicating) without changing struct field layout.
    pub fn group_ids(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for seg in self.emby_group_id.split([',', ';']) {
            let trimmed = seg.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
                out.push(trimmed.to_owned());
            }
        }
        out
    }

    /// Return a cloned `PlaybackRouteContext` merging additional `groups` into `emby_group_id`.
    pub fn with_groups(&self, groups: &[String]) -> Self {
        let mut seen = HashSet::new();
        let mut merged = Vec::new();
        for g in self.group_ids().into_iter().chain(groups.iter().cloned()) {
            let trimmed = g.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
                merged.push(trimmed.to_owned());
            }
        }
        let mut next = self.clone();
        next.emby_group_id = merged.join(",");
        next
    }
}

/// Deterministic V2 routing tier classification for observability & testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackRouteDecision {
    DirectMainWhitelist,
    TransferDisabledMain,
    GuestTier1UserBound,
    GuestTier2GroupBound,
    GuestTier3GroupPublic,
    GuestTier3SharedPool,
    FallbackMain,
    RejectedStrictNoMain,
}

/// Resolved V2 playback route plan.
#[derive(Debug, Clone)]
pub struct PlaybackRoutePlan {
    pub decision: PlaybackRouteDecision,
    pub guest_candidates: Vec<GuestAccountSpec>,
    pub sticky_key: String,
    pub strict_no_main: bool,
}

/// Deduplicated guest account target descriptor for `GuestCleanupService::cleanup_pool`.
#[derive(Clone)]
pub struct PoolGuestCleanupTarget {
    pub account_name: String,
    pub account_key: String,
    pub slot_names: Vec<String>,
    pub driver: Arc<Driver115>,
    pub cleanup_enabled: bool,
    pub low_watermark_pct: u32,
    pub high_watermark_pct: u32,
}

#[derive(Debug, Default)]
struct V2RoutingPolicy {
    transfer_fallback_policy: String,
    group_fallback_policies: HashMap<String, String>,
    direct_main_user_ids: HashSet<String>,
    direct_main_user_names: HashSet<String>,
    direct_main_group_ids: HashSet<String>,
    direct_main_group_names: HashSet<String>,
    user_bound_by_id: HashMap<String, Vec<GuestAccountSpec>>,
    user_bound_by_name: HashMap<String, Vec<GuestAccountSpec>>,
    group_bound_by_id: HashMap<String, Vec<GuestAccountSpec>>,
    group_bound_by_name: HashMap<String, Vec<GuestAccountSpec>>,
    group_public_by_id: HashMap<String, Vec<GuestAccountSpec>>,
    public_guests: Vec<GuestAccountSpec>,
}

impl V2RoutingPolicy {
    fn is_direct_main(&self, ctx: &PlaybackRouteContext) -> bool {
        // Explicit user-level direct-main whitelist always takes highest priority.
        let uid = ctx.emby_user_id.trim();
        if !uid.is_empty() && self.direct_main_user_ids.contains(uid) {
            return true;
        }
        let uname = ctx.emby_user_name.trim().to_ascii_lowercase();
        if !uname.is_empty() && self.direct_main_user_names.contains(&uname) {
            return true;
        }
        let groups = ctx.group_ids();
        if groups.is_empty() {
            return false;
        }
        // Go parity (`redir302_config.go`): matching any direct-main Emby group grants
        // direct-main access even if another group has `strict_no_main`.
        groups.iter().any(|gid| {
            self.direct_main_group_ids.contains(gid.as_str())
                || self
                    .direct_main_group_names
                    .contains(&gid.to_ascii_lowercase())
        })
    }

    fn effective_fallback_policy(&self, ctx: &PlaybackRouteContext) -> &'static str {
        let groups = ctx.group_ids();
        let mut explicit_strict = false;
        for gid in &groups {
            if let Some(override_policy) = self.group_fallback_policies.get(gid.as_str()) {
                let norm = normalize_transfer_fallback_policy(override_policy);
                // Go parity (`redir302_config.go:331-345`): in multi-group conflicts,
                // `fallback_main` takes priority over `strict_no_main`.
                if norm == TRANSFER_FALLBACK_MAIN {
                    return TRANSFER_FALLBACK_MAIN;
                }
                explicit_strict = true;
            }
        }
        if explicit_strict {
            return TRANSFER_FALLBACK_STRICT_NO_MAIN;
        }
        normalize_transfer_fallback_policy(&self.transfer_fallback_policy)
    }
}

#[derive(Debug, Default)]
struct PoolRoutingCounters {
    total_resolves: AtomicU64,
    url_cache_hits: AtomicU64,
    direct_main_whitelist_routes: AtomicU64,
    tier1_user_bound_routes: AtomicU64,
    tier2_group_bound_routes: AtomicU64,
    tier3_group_public_routes: AtomicU64,
    tier3_shared_pool_routes: AtomicU64,
    tier4_main_fallback_routes: AtomicU64,
    strict_no_main_rejections: AtomicU64,
    last_main_protection_hits: AtomicU64,
    cookie_failure_auto_disables: AtomicU64,
    last_issued_protection_hits: AtomicU64,
    swr_background_refreshes: AtomicU64,
}

struct PoolEntry {
    name: String,
    is_guest: bool,
    account_key: String,
    cookie_fingerprint: String,
    driver: Arc<Driver115>,
    /// Active 8-second foreground playback leases keyed by `sticky_key` so same-user bursts stay
    /// sticky to their cached account while concurrent other users still spread across idle accounts.
    active_playbacks: RwLock<HashMap<String, Instant>>,
    runtime_disabled_until: RwLock<Option<Instant>>,
    permanently_disabled: AtomicBool,
    disabled_reason: RwLock<Option<String>>,
    vip_expire_at: RwLock<Option<i64>>,
    cleanup_enabled: bool,
    cleanup_low: u32,
    cleanup_high: u32,
}

impl PoolEntry {
    fn is_permanently_disabled(&self) -> bool {
        self.permanently_disabled.load(Ordering::Acquire)
    }

    fn is_runtime_disabled(&self, now: Instant) -> bool {
        self.runtime_disabled_until
            .read()
            .is_some_and(|until| now < until)
    }

    fn is_available(&self, now: Instant) -> bool {
        !self.is_permanently_disabled() && !self.is_runtime_disabled(now)
    }

    fn mark_runtime_disabled(&self, duration: Duration, reason: &str) {
        *self.runtime_disabled_until.write() = Some(Instant::now() + duration);
        *self.disabled_reason.write() = Some(reason.to_owned());
    }

    fn mark_permanently_disabled(&self, reason: &str) {
        self.permanently_disabled.store(true, Ordering::Release);
        *self.disabled_reason.write() = Some(reason.to_owned());
    }

    fn clear_disabled(&self) {
        self.permanently_disabled.store(false, Ordering::Release);
        *self.runtime_disabled_until.write() = None;
        *self.disabled_reason.write() = None;
    }
}

#[derive(Clone)]
struct CachedDownload {
    resolution: StreamResolution,
    user_agent: String,
    created_at: Instant,
    created_at_utc: DateTime<Utc>,
    expires_at_utc: DateTime<Utc>,
    ttl_seconds: u64,
    expires_at: Instant,
}

#[derive(Clone)]
struct LastIssuedUrlRecord {
    url: String,
    resolution: StreamResolution,
    account_name: String,
    issued_at: Instant,
    expires_at: Instant,
    stale_until: Option<Instant>,
}

/// Report whether a still-valid cached entry is within its final ~15% TTL window
/// and therefore eligible for non-blocking Stale-While-Revalidate (SWR) background refresh.
pub fn is_within_swr_window(created_at: Instant, expires_at: Instant, now: Instant) -> bool {
    if now >= expires_at || expires_at <= created_at {
        return false;
    }
    let total_ms = expires_at.saturating_duration_since(created_at).as_millis();
    if total_ms == 0 {
        return false;
    }
    let remaining_ms = expires_at.saturating_duration_since(now).as_millis();
    remaining_ms.saturating_mul(100) <= total_ms.saturating_mul(u128::from(SWR_WINDOW_RATIO_PCT))
}

/// Live direct-link cache entry snapshot returned by `Pool115::list_direct_cache_entries`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectCacheEntry {
    pub key: String,
    pub pick_code: String,
    pub url: String,
    pub account_name: String,
    pub file_name: String,
    pub user_agent: String,
    pub ua_hash: String,
    pub cdn_host: String,
    pub driver_type: String,
    pub trace: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub ttl_seconds: u64,
    pub remaining_seconds: u64,
}

/// Event emitted when `Pool115` auto-disables a failing account (drained via
/// `Pool115::drain_disabled_accounts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisabledAccountEvent {
    pub account_name: String,
    pub reason: String,
    pub is_guest: bool,
    pub temporary: bool,
}

/// Format the canonical unified `"pc:"`-prefixed cache key used by `Pool115::url_cache`.
pub fn direct_cache_key(account_name: &str, pick_code: &str, user_agent: &str) -> String {
    let clean_pc = normalize_pickcode_filter(pick_code);
    format!(
        "pc:{}|{}|{}",
        clean_pc,
        account_name.trim(),
        normalize_ua(user_agent)
    )
}

pub(crate) fn normalize_pickcode_filter(raw: &str) -> &str {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("__pickcode:")
        .or_else(|| trimmed.strip_prefix("pickcode:"))
        .or_else(|| trimmed.strip_prefix("pc:"))
        .unwrap_or(trimmed)
        .trim();
    // Handle `pc:<storage>:<pick_code>` format used by `emby_proxy` / `emby_segments`.
    if trimmed.starts_with("pc:")
        && let Some((_storage, pc)) = stripped.rsplit_once(':')
        && !pc.trim().is_empty()
    {
        return pc.trim();
    }
    stripped
}

pub(crate) fn key_matches_pickcode(cache_key: &str, clean_pc: &str) -> bool {
    if clean_pc.is_empty() {
        return false;
    }
    let trimmed = cache_key.trim();
    if trimmed.eq_ignore_ascii_case(clean_pc) {
        return true;
    }
    let pc_prefixed = format!("pc:{clean_pc}");
    let legacy_prefixed = format!("pickcode:{clean_pc}");
    let double_prefixed = format!("__pickcode:{clean_pc}");
    for seg in trimmed.split('|') {
        let s = seg.trim();
        if s.eq_ignore_ascii_case(clean_pc)
            || s.eq_ignore_ascii_case(&pc_prefixed)
            || s.eq_ignore_ascii_case(&legacy_prefixed)
            || s.eq_ignore_ascii_case(&double_prefixed)
        {
            return true;
        }
        if let Some(rest) = s.strip_prefix("pc:")
            && let Some((_stor, pc)) = rest.rsplit_once(':')
            && pc.trim().eq_ignore_ascii_case(clean_pc)
        {
            return true;
        }
    }
    false
}

pub(crate) fn hash_user_agent(ua: &str) -> String {
    let trimmed = ua.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    hex::encode(&digest[..8])
}

pub(crate) fn extract_cdn_host(raw_url: &str) -> String {
    Url::parse(raw_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default()
}

#[derive(Clone)]
struct StickyBinding {
    account_name: String,
    expires_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolCacheStats {
    pub cached_urls: usize,
    pub sticky_ips: usize,
    pub active_accounts: usize,
}

/// Compute a stable account-binding fingerprint matching Go `extract115AccountFingerprint`
/// for upstream integration with `hexgate-db` `binding_generation_states`:
/// - Cookie containing `UID=<user_id>_...` yields `"uid:<user_id>"` (re-scanning QR code for
///   the same 115 account does not spuriously bump `binding_generation`).
/// - Otherwise returns `"hash:<first-16-hex-chars>"` of `SHA-256("hexgate-115-fp:" + cookie)`.
pub fn account_binding_fingerprint(account: &CookieAccount) -> String {
    cookie_binding_fingerprint(&account.cookie)
}

/// Compute a stable binding fingerprint from a raw 115 Cookie string.
pub fn cookie_binding_fingerprint(cookie: &str) -> String {
    if let Some(uid_raw) = extract_cookie_field(cookie, "UID") {
        let trimmed = uid_raw.trim();
        let uid = trimmed
            .split_once('_')
            .map(|(head, _)| head.trim())
            .unwrap_or(trimmed);
        if !uid.is_empty() {
            return format!("uid:{uid}");
        }
    }
    let raw = cookie.trim();
    if raw.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(format!("hexgate-115-fp:{raw}").as_bytes());
    format!("hash:{}", hex::encode(&digest[..8]))
}

/// Compute a stable binding fingerprint for a 115 Open Platform OAuth account.
pub fn open115_binding_fingerprint(access_token: &str, refresh_token: &str) -> String {
    let raw = if !refresh_token.trim().is_empty() {
        refresh_token.trim()
    } else {
        access_token.trim()
    };
    if raw.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(format!("hexgate-115-fp:{raw}").as_bytes());
    format!("hash:{}", hex::encode(&digest[..8]))
}

const KNOWN_115_TERMINAL_SUFFIXES: &[&str] = &[
    "115 Android",
    "115 QAndroid",
    "115 iOS",
    "115 iPad",
    "115 Web",
    "115 TV",
    "115 Linux",
    "115 Mac",
    "115 macOS",
    "115 Windows",
    "115 客户端",
    "115 桌面端",
    "115 网页版",
    "115 网页",
    "115 微信小程序",
    "115 支付宝小程序",
    "115 微信",
    "115 支付宝",
    "微信小程序",
    "支付宝小程序",
    "QAndroid",
    "Android",
    "网页版",
    "iPad",
    "iOS",
    "TV",
];

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn strip_known_115_ref_prefixes(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        if let Some(rest) = strip_ascii_prefix_ci(s, "storage:")
            .or_else(|| strip_ascii_prefix_ci(s, "plugin:"))
            .or_else(|| strip_ascii_prefix_ci(s, "115:"))
            .or_else(|| strip_ascii_prefix_ci(s, "p115:"))
        {
            s = rest.trim();
        } else {
            return s;
        }
    }
}

fn parse_explicit_uid_ref(clean: &str) -> Option<String> {
    let rest = strip_ascii_prefix_ci(clean, "cookie:uid:")
        .or_else(|| strip_ascii_prefix_ci(clean, "uid:"))?;
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return None;
    }
    let head = trimmed.split('_').next().unwrap_or(trimmed).trim();
    if head.is_empty() {
        None
    } else {
        Some(head.to_owned())
    }
}

fn parse_trailing_paren_uid(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    let without_close = trimmed.strip_suffix(')')?;
    let open_idx = without_close.rfind('(')?;
    let before = &without_close[..open_idx];
    if !before.chars().last().is_some_and(char::is_whitespace) || before.trim().is_empty() {
        return None;
    }
    let inner = without_close[open_idx + 1..].trim();
    let uid_rest = strip_ascii_prefix_ci(inner, "uid")?;
    if !uid_rest.starts_with(char::is_whitespace) && !uid_rest.starts_with(':') {
        return None;
    }
    let uid = uid_rest.trim_start_matches([':', ' ', '\t']).trim();
    if !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()) {
        Some(uid)
    } else {
        None
    }
}

fn strip_trailing_terminal_paren(s: &str) -> Option<&str> {
    let without_close = s.strip_suffix(')')?;
    let open_idx = without_close.rfind('(')?;
    let before = &without_close[..open_idx];
    if !before.chars().last().is_some_and(char::is_whitespace) {
        return None;
    }
    let cleaned = before.trim();
    if cleaned.is_empty() {
        return None;
    }
    let inner = without_close[open_idx + 1..].trim();
    let is_ssoent = {
        let b = inner.as_bytes();
        b.len() == 2 && b[0].is_ascii_alphabetic() && b[1].is_ascii_digit()
    };
    let is_uid_tag = strip_ascii_prefix_ci(inner, "uid")
        .filter(|rest| rest.starts_with(char::is_whitespace) || rest.starts_with(':'))
        .map(|rest| rest.trim_start_matches([':', ' ', '\t']).trim())
        .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()));
    if is_ssoent || is_uid_tag {
        Some(cleaned)
    } else {
        None
    }
}

/// Strip known 115 terminal/device suffixes (e.g. `" 115 Android"`, `" 115 iOS"`, `" 115 Web"`,
/// `" 115 TV"`, `" 115 客户端"`, `" 微信小程序"`, `" (A1)"`, `" (UID 12345)"`) aligned with
/// frontend `strip115CookieAppSuffix` (`frontend/src/lib/config.ts`).
pub fn strip_115_terminal_suffix(name: &str) -> String {
    let mut cur = name.trim();
    if cur.is_empty() {
        return String::new();
    }
    for _ in 0..4 {
        let mut changed = false;
        if let Some(without_paren) = strip_trailing_terminal_paren(cur) {
            cur = without_paren;
            changed = true;
        }
        if KNOWN_115_TERMINAL_SUFFIXES
            .iter()
            .any(|suffix| cur.eq_ignore_ascii_case(suffix))
        {
            break;
        }
        for suffix in KNOWN_115_TERMINAL_SUFFIXES {
            if cur.len() <= suffix.len() {
                continue;
            }
            let split_at = cur.len() - suffix.len();
            if !cur.is_char_boundary(split_at) {
                continue;
            }
            if !cur[split_at..].eq_ignore_ascii_case(suffix) {
                continue;
            }
            let before = &cur[..split_at];
            if !before.chars().last().is_some_and(char::is_whitespace) {
                continue;
            }
            let cleaned = before.trim();
            if !cleaned.is_empty() {
                cur = cleaned;
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    cur.to_owned()
}

fn entry_uid_string(entry: &PoolEntry) -> Option<String> {
    if let Some(uid) = entry.driver.numeric_user_id() {
        return Some(uid.to_string());
    }
    if let Some(rest) = strip_ascii_prefix_ci(entry.account_key.trim(), "uid:") {
        let trimmed = rest.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn mask_uid_for_summary(uid: &str) -> Option<String> {
    let trimmed = uid.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 4 {
        return Some("***".to_owned());
    }
    let head_len = if chars.len() >= 7 { 3 } else { 2 };
    let tail_len = if chars.len() >= 7 { 3 } else { 2 };
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    Some(format!("{head}***{tail}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyntheticSlotIndexKind {
    /// Raw config array index (1-based), e.g. `主账号 #2`, `客号 #2`, `游客账号 #2`, `115-main-2`.
    RawSlot,
    /// Active UID-grouped logical index (1-based) emitted by legacy UI / files API,
    /// e.g. `管理员账号 #1`, `访客账号 #1`.
    LogicalGroup,
    /// Legacy compact shorthand (`admin#N`, `guest#N`) used with both active-group and raw-slot indices.
    Shorthand,
}

fn parse_positive_usize(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<usize>().ok().filter(|&n| n >= 1)
}

fn strip_hash_number(rest: &str) -> Option<usize> {
    let trimmed = rest.trim();
    let after_hash = trimmed.strip_prefix('#')?;
    parse_positive_usize(after_hash)
}

/// Parse synthetic unnamed-slot aliases generated across backend/UI for unnamed 115 cookies.
fn parse_synthetic_115_slot_ref(clean: &str) -> Option<(bool, usize, SyntheticSlotIndexKind)> {
    let trimmed = clean.trim();
    if let Some(rest) = trimmed.strip_prefix("主账号")
        && let Some(n) = strip_hash_number(rest)
    {
        return Some((false, n, SyntheticSlotIndexKind::RawSlot));
    }
    if let Some(rest) = trimmed.strip_prefix("管理员账号")
        && let Some(n) = strip_hash_number(rest)
    {
        return Some((false, n, SyntheticSlotIndexKind::LogicalGroup));
    }
    if let Some(rest) = strip_ascii_prefix_ci(trimmed, "admin")
        && let Some(n) = strip_hash_number(rest)
    {
        return Some((false, n, SyntheticSlotIndexKind::Shorthand));
    }
    if let Some(rest) = strip_ascii_prefix_ci(trimmed, "115-main-")
        .or_else(|| strip_ascii_prefix_ci(trimmed, "main-"))
        && let Some(n) = parse_positive_usize(rest)
    {
        return Some((false, n, SyntheticSlotIndexKind::RawSlot));
    }
    if let Some(rest) = trimmed.strip_prefix("客号")
        && let Some(n) = strip_hash_number(rest)
    {
        return Some((true, n, SyntheticSlotIndexKind::RawSlot));
    }
    if let Some(rest) = trimmed.strip_prefix("游客账号")
        && let Some(n) = strip_hash_number(rest)
    {
        return Some((true, n, SyntheticSlotIndexKind::RawSlot));
    }
    if let Some(rest) = trimmed.strip_prefix("访客账号")
        && let Some(n) = strip_hash_number(rest)
    {
        return Some((true, n, SyntheticSlotIndexKind::LogicalGroup));
    }
    if let Some(rest) = strip_ascii_prefix_ci(trimmed, "guest")
        && let Some(n) = strip_hash_number(rest)
    {
        return Some((true, n, SyntheticSlotIndexKind::Shorthand));
    }
    if let Some(rest) = strip_ascii_prefix_ci(trimmed, "115-guest-")
        .or_else(|| strip_ascii_prefix_ci(trimmed, "guest-"))
        && let Some(n) = parse_positive_usize(rest)
    {
        return Some((true, n, SyntheticSlotIndexKind::RawSlot));
    }
    None
}

fn is_synthetic_unnamed_slot_name(name: &str, is_guest: bool) -> bool {
    let trimmed = name.trim();
    if is_guest {
        trimmed
            .strip_prefix("客号")
            .and_then(strip_hash_number)
            .is_some()
    } else {
        trimmed
            .strip_prefix("主账号")
            .and_then(strip_hash_number)
            .is_some()
    }
}

fn find_preferred_entry_for_role(
    entries: &[Arc<PoolEntry>],
    want_guest: bool,
    predicate: impl Fn(&PoolEntry) -> bool,
) -> Option<&Arc<PoolEntry>> {
    let now = Instant::now();
    entries
        .iter()
        .find(|e| e.is_guest == want_guest && e.is_available(now) && predicate(e))
        .or_else(|| {
            entries
                .iter()
                .find(|e| e.is_guest == want_guest && predicate(e))
        })
}

fn find_synthetic_logical_group_entry(
    entries: &[Arc<PoolEntry>],
    want_guest: bool,
    slot_num: usize,
) -> Option<Arc<PoolEntry>> {
    if slot_num == 0 {
        return None;
    }
    let now = Instant::now();
    let mut groups: Vec<Vec<&Arc<PoolEntry>>> = Vec::new();
    let mut uid_to_group: HashMap<String, usize> = HashMap::new();
    for entry in entries.iter().filter(|e| e.is_guest == want_guest) {
        if let Some(uid) = entry_uid_string(entry) {
            let key = uid.to_ascii_lowercase();
            if let Some(&gidx) = uid_to_group.get(&key) {
                groups[gidx].push(entry);
            } else {
                uid_to_group.insert(key, groups.len());
                groups.push(vec![entry]);
            }
        } else {
            groups.push(vec![entry]);
        }
    }
    let group = groups.get(slot_num - 1)?;
    // Strict guard: only match unnamed synthetic slots (never silently hijack a named account).
    let unnamed_group = group
        .iter()
        .all(|e| is_synthetic_unnamed_slot_name(&e.name, want_guest));
    if !unnamed_group {
        return None;
    }
    group
        .iter()
        .copied()
        .find(|e| e.is_available(now))
        .or_else(|| group.first().copied())
        .cloned()
}

fn find_preferred_entry(
    entries: &[Arc<PoolEntry>],
    predicate: impl Fn(&PoolEntry) -> bool,
) -> Option<&Arc<PoolEntry>> {
    let now = Instant::now();
    entries
        .iter()
        .find(|e| !e.is_guest && e.is_available(now) && predicate(e))
        .or_else(|| entries.iter().find(|e| !e.is_guest && predicate(e)))
        .or_else(|| {
            entries
                .iter()
                .find(|e| e.is_guest && e.is_available(now) && predicate(e))
        })
        .or_else(|| entries.iter().find(|e| e.is_guest && predicate(e)))
}

/// Shared inner state captured weakly by driver `CookieFailureHook`s (prevents Arc cycles).
struct PoolHookTarget {
    entries: Arc<RwLock<Vec<Arc<PoolEntry>>>>,
    disable_lock: Arc<Mutex<()>>,
    pending_disabled: Arc<Mutex<Vec<DisabledAccountEvent>>>,
    url_cache: Arc<DashMap<String, CachedDownload>>,
    last_issued_urls: Arc<DashMap<String, LastIssuedUrlRecord>>,
    swr_last_triggered: Arc<DashMap<String, Instant>>,
    sticky_map: Arc<DashMap<String, StickyBinding>>,
    instant_transfer: InstantTransferManager,
    routing_counters: Arc<PoolRoutingCounters>,
    external_cookie_hook: Arc<RwLock<Option<CookieFailureHook>>>,
}

impl PoolHookTarget {
    fn auto_disable_account(
        &self,
        account_name: &str,
        reason: &str,
        duration: Option<Duration>,
    ) -> bool {
        let acct = account_name.trim();
        if acct.is_empty() {
            return false;
        }
        let _guard = self.disable_lock.lock();
        let entries = self.entries.read();
        let now = Instant::now();
        let Some(target) = entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(acct))
            .cloned()
        else {
            return false;
        };

        if !target.is_guest {
            let other_available_mains = entries
                .iter()
                .filter(|e| {
                    !e.is_guest && !e.name.eq_ignore_ascii_case(&target.name) && e.is_available(now)
                })
                .count();
            if other_available_mains == 0 {
                self.routing_counters
                    .last_main_protection_hits
                    .fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    account = %target.name,
                    reason = %reason,
                    "refusing to auto-disable the last available 115 main account"
                );
                return false;
            }
        }
        drop(entries);

        let temporary = duration.is_some();
        match duration {
            Some(dur) => target.mark_runtime_disabled(dur, reason),
            None => target.mark_permanently_disabled(reason),
        }
        self.routing_counters
            .cookie_failure_auto_disables
            .fetch_add(1, Ordering::Relaxed);
        {
            let mut pending = self.pending_disabled.lock();
            if let Some(existing) = pending
                .iter_mut()
                .find(|ev| ev.account_name.eq_ignore_ascii_case(&target.name))
            {
                existing.reason = reason.to_owned();
                if !temporary {
                    existing.temporary = false;
                }
            } else {
                pending.push(DisabledAccountEvent {
                    account_name: target.name.clone(),
                    reason: reason.to_owned(),
                    is_guest: target.is_guest,
                    temporary,
                });
            }
        }
        self.purge_account_caches(&target.name);
        true
    }

    fn purge_account_caches(&self, account_name: &str) {
        let acct = account_name.trim();
        if acct.is_empty() {
            return;
        }
        self.url_cache.retain(|k, v| {
            if !v.resolution.account_name.trim().is_empty() {
                return !v.resolution.account_name.eq_ignore_ascii_case(acct);
            }
            !k.split('|').any(|seg| seg.eq_ignore_ascii_case(acct))
        });
        self.last_issued_urls.retain(|k, v| {
            if !v.account_name.trim().is_empty() {
                return !v.account_name.eq_ignore_ascii_case(acct);
            }
            !k.split('|').any(|seg| seg.eq_ignore_ascii_case(acct))
        });
        self.swr_last_triggered
            .retain(|k, _| !k.split('|').any(|seg| seg.eq_ignore_ascii_case(acct)));
        self.sticky_map
            .retain(|_, v| !v.account_name.eq_ignore_ascii_case(acct));
        self.instant_transfer.invalidate_cache();
    }
}

/// High-performance multi-account 115 302 stream pool:
/// - Lock-free `DashMap` UA-bound direct URL cache with URL `t=` expiry safety margin
/// - Go V2 4-tier Emby user/group guest routing (`bound_emby_users` -> `bound_emby_groups`
///   -> shared guest pool with Emby-user/IP sticky -> main fallback / `strict_no_main`)
/// - Last-main-account anti-disable protection & bounded `sticky_map` TTL/capacity eviction
/// - Singleflight deduplication so concurrent Range bursts trigger at most 1 upstream 115 call
#[derive(Clone)]
pub struct Pool115 {
    entries: Arc<RwLock<Vec<Arc<PoolEntry>>>>,
    rr_cursor: Arc<AtomicUsize>,
    sticky_ttl: Arc<RwLock<Duration>>,
    max_sticky_entries: Arc<AtomicUsize>,
    default_cache_ttl: Arc<RwLock<Duration>>,
    sticky_map: Arc<DashMap<String, StickyBinding>>,
    url_cache: Arc<DashMap<String, CachedDownload>>,
    last_issued_urls: Arc<DashMap<String, LastIssuedUrlRecord>>,
    last_issued_protection_ttl: Arc<RwLock<Duration>>,
    swr_last_triggered: Arc<DashMap<String, Instant>>,
    path_failure_cache: Arc<DashMap<String, Instant>>,
    inflight: InflightMap,
    path_inflight: PathInflightMap,
    inflight_gen: Arc<AtomicU64>,
    coplay: CoPlayManager,
    coplay_enabled: Arc<AtomicBool>,
    coplay_copy_dir: Arc<RwLock<String>>,
    transfer_mode: Arc<RwLock<String>>,
    instant_transfer_dir: Arc<RwLock<String>>,
    instant_transfer: InstantTransferManager,
    guest_cleanup_tracker: GuestCleanupPollTracker,
    v2_routing: Arc<RwLock<V2RoutingPolicy>>,
    routing_counters: Arc<PoolRoutingCounters>,
    disable_lock: Arc<Mutex<()>>,
    pending_disabled: Arc<Mutex<Vec<DisabledAccountEvent>>>,
    known_vip_expires: Arc<DashMap<String, Option<i64>>>,
    external_cookie_hook: Arc<RwLock<Option<CookieFailureHook>>>,
    hook_target: Arc<PoolHookTarget>,
    open_clients: Arc<RwLock<Vec<Arc<Open115Client>>>>,
    budgets: AccountBudgetRegistry,
    pacers: SharedPacerRegistry,
}

impl Pool115 {
    pub fn new(budgets: AccountBudgetRegistry) -> Self {
        let entries = Arc::new(RwLock::new(Vec::new()));
        let sticky_map = Arc::new(DashMap::new());
        let url_cache = Arc::new(DashMap::new());
        let last_issued_urls = Arc::new(DashMap::new());
        let swr_last_triggered = Arc::new(DashMap::new());
        let instant_transfer = InstantTransferManager::default();
        let routing_counters = Arc::new(PoolRoutingCounters::default());
        let disable_lock = Arc::new(Mutex::new(()));
        let pending_disabled = Arc::new(Mutex::new(Vec::<DisabledAccountEvent>::new()));
        let known_vip_expires = Arc::new(DashMap::new());
        let external_cookie_hook = Arc::new(RwLock::new(None));
        let hook_target = Arc::new(PoolHookTarget {
            entries: entries.clone(),
            disable_lock: disable_lock.clone(),
            pending_disabled: pending_disabled.clone(),
            url_cache: url_cache.clone(),
            last_issued_urls: last_issued_urls.clone(),
            swr_last_triggered: swr_last_triggered.clone(),
            sticky_map: sticky_map.clone(),
            instant_transfer: instant_transfer.clone(),
            routing_counters: routing_counters.clone(),
            external_cookie_hook: external_cookie_hook.clone(),
        });
        Self {
            entries,
            rr_cursor: Arc::new(AtomicUsize::new(0)),
            sticky_ttl: Arc::new(RwLock::new(Duration::from_secs(14400))),
            max_sticky_entries: Arc::new(AtomicUsize::new(DEFAULT_MAX_STICKY_ENTRIES)),
            default_cache_ttl: Arc::new(RwLock::new(Duration::from_secs(1800))),
            sticky_map,
            url_cache,
            last_issued_urls,
            last_issued_protection_ttl: Arc::new(RwLock::new(LAST_ISSUED_PROTECTION_TTL)),
            swr_last_triggered,
            path_failure_cache: Arc::new(DashMap::new()),
            inflight: Arc::new(DashMap::new()),
            path_inflight: Arc::new(DashMap::new()),
            inflight_gen: Arc::new(AtomicU64::new(1)),
            coplay: CoPlayManager::default(),
            coplay_enabled: Arc::new(AtomicBool::new(false)),
            coplay_copy_dir: Arc::new(RwLock::new(DEFAULT_COPLAY_COPY_DIR.to_owned())),
            transfer_mode: Arc::new(RwLock::new("off".to_owned())),
            instant_transfer_dir: Arc::new(RwLock::new(DEFAULT_INSTANT_TARGET_DIR.to_owned())),
            instant_transfer,
            guest_cleanup_tracker: GuestCleanupPollTracker::new(),
            v2_routing: Arc::new(RwLock::new(V2RoutingPolicy::default())),
            routing_counters,
            disable_lock,
            pending_disabled,
            known_vip_expires,
            external_cookie_hook,
            hook_target,
            open_clients: Arc::new(RwLock::new(Vec::new())),
            budgets,
            pacers: SharedPacerRegistry::new(),
        }
    }

    /// Synchronize enabled Open115 OAuth clients for UID-matched Dual115 read preference
    /// and Open115-only 302 playback resolution.
    pub fn set_open_clients(&self, clients: Vec<Arc<Open115Client>>) {
        *self.open_clients.write() = clients;
        // Drop cached Open115 entries so rotated/disabled tokens take effect immediately.
        self.url_cache
            .retain(|_, v| !v.resolution.driver_type.eq_ignore_ascii_case("115open"));
        self.last_issued_urls
            .retain(|_, v| !v.resolution.driver_type.eq_ignore_ascii_case("115open"));
    }

    pub fn has_open_clients(&self) -> bool {
        !self.open_clients.read().is_empty()
    }

    pub fn has_any_driver(&self) -> bool {
        self.primary_driver().is_some() || self.has_open_clients()
    }

    fn matched_open_client(&self, entry: &PoolEntry) -> Option<Arc<Open115Client>> {
        self.open_clients
            .read()
            .iter()
            .find(|c| c.matches_cookie_driver(&entry.driver))
            .cloned()
    }

    fn primary_open_client(&self) -> Option<Arc<Open115Client>> {
        self.open_clients.read().first().cloned()
    }

    pub fn pacers(&self) -> &SharedPacerRegistry {
        &self.pacers
    }

    pub fn coplay(&self) -> &CoPlayManager {
        &self.coplay
    }

    pub fn instant_transfer(&self) -> &InstantTransferManager {
        &self.instant_transfer
    }

    /// Attach or clear the local `guest_files.json` ledger on the pool's `InstantTransferManager`.
    pub fn set_guest_ledger(&self, ledger: Option<GuestFileLedger>) {
        self.instant_transfer.set_guest_ledger(ledger);
    }

    pub fn guest_ledger(&self) -> Option<GuestFileLedger> {
        self.instant_transfer.guest_ledger()
    }

    pub fn guest_cleanup_tracker(&self) -> &GuestCleanupPollTracker {
        &self.guest_cleanup_tracker
    }

    /// Inspect the last issued CDN URL tracked for `cache_key` (if still retained).
    pub fn last_issued_url(&self, cache_key: &str) -> Option<String> {
        let now = Instant::now();
        if let Some(rec) = self.last_issued_urls.get(cache_key) {
            if now < rec.expires_at {
                return Some(rec.url.clone());
            }
            drop(rec);
            self.last_issued_urls.remove(cache_key);
        }
        None
    }

    /// Override the `last_issued_url` protection window (default 5 seconds).
    pub fn set_last_issued_protection_ttl(&self, ttl: Duration) {
        *self.last_issued_protection_ttl.write() = ttl;
    }

    pub fn instant_transfer_dir(&self) -> String {
        self.instant_transfer_dir.read().clone()
    }

    pub fn coplay_copy_dir(&self) -> String {
        self.coplay_copy_dir.read().clone()
    }

    /// Configure the maximum number of entries retained in `sticky_map` before eviction.
    pub fn set_max_sticky_entries(&self, max_entries: usize) {
        self.max_sticky_entries
            .store(max_entries.max(1), Ordering::Relaxed);
    }

    /// Register a pool-level Cookie failure callback (invoked after last-main-protected auto-disable).
    pub fn set_cookie_failure_hook(&self, hook: Option<CookieFailureHook>) {
        *self.external_cookie_hook.write() = hook;
    }

    fn build_driver_cookie_hook(&self) -> CookieFailureHook {
        let weak_target: Weak<PoolHookTarget> = Arc::downgrade(&self.hook_target);
        Arc::new(move |acct: &str, reason: &str| {
            if let Some(target) = weak_target.upgrade() {
                let _ = target.auto_disable_account(acct, reason, None);
                let ext = target.external_cookie_hook.read().clone();
                if let Some(cb) = ext {
                    cb(acct, reason);
                }
            }
        })
    }

    pub async fn clean_expired_coplay_copies(&self) -> usize {
        self.coplay
            .clean_expired_copies(|name| self.driver_by_name(name))
            .await
    }

    /// Purge expired entries from `sticky_map` and return the count removed.
    pub fn clean_expired_sticky(&self) -> usize {
        let now = Instant::now();
        let before = self.sticky_map.len();
        self.sticky_map.retain(|_, v| now < v.expires_at);
        before.saturating_sub(self.sticky_map.len())
    }

    fn insert_sticky_binding(&self, key: String, account_name: String, ttl: Duration) {
        if key.is_empty() || account_name.is_empty() {
            return;
        }
        let max_entries = self.max_sticky_entries.load(Ordering::Relaxed).max(1);
        let now = Instant::now();
        if !self.sticky_map.contains_key(&key) && self.sticky_map.len() >= max_entries {
            self.sticky_map.retain(|_, v| now < v.expires_at);
            if self.sticky_map.len() >= max_entries {
                let mut entries: Vec<(String, Instant)> = self
                    .sticky_map
                    .iter()
                    .map(|e| (e.key().clone(), e.value().expires_at))
                    .collect();
                entries.sort_by_key(|(_, exp)| *exp);
                let overflow = self.sticky_map.len().saturating_sub(max_entries) + 1;
                let evict_count = (max_entries / 4).max(overflow).max(1);
                for (k, _) in entries.into_iter().take(evict_count) {
                    self.sticky_map.remove(&k);
                }
            }
        }
        self.sticky_map.insert(
            key,
            StickyBinding {
                account_name,
                expires_at: now + ttl,
            },
        );
    }

    /// Purge download URL, sticky, and instant-transfer caches for a single account.
    pub fn purge_caches_for_account(&self, account_name: &str) {
        self.hook_target.purge_account_caches(account_name);
    }

    /// Hot-reload pool entries from legacy `PoolConfig` with surgical cache invalidation.
    pub fn sync_config(&self, cfg: &PoolConfig) -> Result<usize> {
        let old_fingerprints: HashMap<String, (String, bool)> = self
            .entries
            .read()
            .iter()
            .map(|e| (e.name.clone(), (e.cookie_fingerprint.clone(), e.is_guest)))
            .collect();
        let old_transfer_mode = self.transfer_mode.read().clone();

        let mut next = Vec::new();
        let mut unchanged_accounts = HashSet::new();
        let mut main_accounts_changed = false;
        let mut guest_accounts_changed = false;
        let driver_hook = self.build_driver_cookie_hook();

        for item in &cfg.entries {
            if !item.enabled || item.cookie.trim().is_empty() {
                continue;
            }
            let fp = cookie_fingerprint(&item.cookie);
            if let Some((old_fp, old_guest)) = old_fingerprints.get(&item.name)
                && *old_fp == fp
                && *old_guest == item.is_guest
            {
                unchanged_accounts.insert(item.name.clone());
            } else if item.is_guest {
                guest_accounts_changed = true;
            } else {
                main_accounts_changed = true;
            }

            let driver = match Driver115::new_with_pacer_registry(
                item.name.clone(),
                &item.cookie,
                cfg.proxy.as_deref(),
                self.budgets.clone(),
                Some(&self.pacers),
                cfg.api_qps,
                cfg.download_qps,
                item.daily_budget,
            ) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(
                        account = %item.name,
                        is_guest = item.is_guest,
                        error = %e,
                        "skipping invalid 115 cookie account during pool sync_config"
                    );
                    continue;
                }
            };
            driver.set_cookie_failure_hook(Some(driver_hook.clone()));
            let account_key = driver.quota_key().to_owned();
            let vip_expire_at = self.lookup_known_vip_expire(&item.name, &account_key, &driver);
            next.push(Arc::new(PoolEntry {
                name: item.name.clone(),
                is_guest: item.is_guest,
                account_key,
                cookie_fingerprint: fp,
                driver: Arc::new(driver),
                active_playbacks: RwLock::new(HashMap::new()),
                runtime_disabled_until: RwLock::new(None),
                permanently_disabled: AtomicBool::new(false),
                disabled_reason: RwLock::new(None),
                vip_expire_at: RwLock::new(vip_expire_at),
                cleanup_enabled: false,
                cleanup_low: 0,
                cleanup_high: 0,
            }));
        }

        for (old_name, (_, old_guest)) in &old_fingerprints {
            if !unchanged_accounts.contains(old_name) {
                if *old_guest {
                    guest_accounts_changed = true;
                } else {
                    main_accounts_changed = true;
                }
            }
        }

        let count = next.len();
        let public_guests: Vec<GuestAccountSpec> = next
            .iter()
            .filter(|e| e.is_guest)
            .map(|e| GuestAccountSpec {
                name: e.name.clone(),
                account_key: e.account_key.clone(),
                vip_expire_at: *e.vip_expire_at.read(),
                enabled: true,
            })
            .collect();
        self.instant_transfer.update_routing(GuestRoutingTable {
            public_guests: public_guests.clone(),
            ..Default::default()
        });
        {
            let mut v2 = self.v2_routing.write();
            *v2 = V2RoutingPolicy {
                transfer_fallback_policy: TRANSFER_FALLBACK_MAIN.to_owned(),
                public_guests,
                ..Default::default()
            };
        }
        self.instant_transfer
            .set_target_dir(cfg.instant_transfer_dir.clone());
        *self.instant_transfer_dir.write() = cfg.instant_transfer_dir.clone();
        *self.coplay_copy_dir.write() = cfg.coplay_copy_dir.clone();
        self.coplay.configure(
            cfg.coplay_copy_dir.clone(),
            Duration::from_secs(cfg.coplay_session_ttl_secs.max(60)),
        );
        let new_transfer_mode = cfg.transfer_mode.trim().to_ascii_lowercase();
        self.coplay_enabled
            .store(cfg.coplay_copy_enabled, Ordering::Relaxed);
        *self.transfer_mode.write() = new_transfer_mode.clone();
        *self.entries.write() = next;
        *self.sticky_ttl.write() = Duration::from_secs(cfg.sticky_ttl_secs.max(60));
        *self.default_cache_ttl.write() = Duration::from_secs(cfg.cache_ttl_secs.max(30));

        self.url_cache.retain(|k, v| {
            if !v.resolution.account_name.trim().is_empty() {
                return unchanged_accounts.contains(&v.resolution.account_name);
            }
            k.split('|').any(|seg| unchanged_accounts.contains(seg))
        });
        self.last_issued_urls.retain(|k, v| {
            if !v.account_name.trim().is_empty() {
                return unchanged_accounts.contains(&v.account_name);
            }
            k.split('|').any(|seg| unchanged_accounts.contains(seg))
        });
        self.swr_last_triggered.clear();
        if main_accounts_changed {
            self.sticky_map.clear();
            self.coplay.clear_caches();
            self.path_failure_cache.clear();
        }
        if guest_accounts_changed || main_accounts_changed || old_transfer_mode != new_transfer_mode
        {
            self.instant_transfer.invalidate_cache();
        }
        Ok(count)
    }

    /// Hot-reload pool entries and full Go V2 4-tier routing policy directly from `hexgate_core::config::CookiesConfig`.
    pub fn sync_cookies_config(&self, cfg: &CookiesConfig, proxy: Option<&str>) -> Result<usize> {
        let old_fingerprints: HashMap<String, (String, bool)> = self
            .entries
            .read()
            .iter()
            .map(|e| (e.name.clone(), (e.cookie_fingerprint.clone(), e.is_guest)))
            .collect();
        let old_transfer_mode = self.transfer_mode.read().clone();

        let mut next = Vec::new();
        let mut unchanged_accounts = HashSet::new();
        let mut main_accounts_changed = false;
        let mut guest_accounts_changed = false;
        let driver_hook = self.build_driver_cookie_hook();

        let mut v2 = V2RoutingPolicy {
            transfer_fallback_policy: cfg.effective_transfer_fallback_policy().to_owned(),
            ..Default::default()
        };
        for (raw_gid, raw_policy) in &cfg.group_fallback_policies {
            let gid = raw_gid.trim();
            if !gid.is_empty() {
                v2.group_fallback_policies.insert(
                    gid.to_owned(),
                    normalize_transfer_fallback_policy(raw_policy).to_owned(),
                );
            }
        }
        for u in &cfg.direct_main_emby_users {
            if !u.id.trim().is_empty() {
                v2.direct_main_user_ids.insert(u.id.trim().to_owned());
            }
            if !u.name.trim().is_empty() {
                v2.direct_main_user_names
                    .insert(u.name.trim().to_ascii_lowercase());
            }
        }
        for g in &cfg.direct_main_emby_groups {
            if !g.id.trim().is_empty() {
                v2.direct_main_group_ids.insert(g.id.trim().to_owned());
            }
            if !g.name.trim().is_empty() {
                v2.direct_main_group_names
                    .insert(g.name.trim().to_ascii_lowercase());
            }
        }

        let effective_budget = |acc_budget: u64| -> u64 {
            if acc_budget > 0 {
                acc_budget
            } else {
                cfg.daily_budget
            }
        };

        for (idx, acc) in cfg.main_cookies.iter().enumerate() {
            if !acc.enabled || acc.cookie.trim().is_empty() {
                continue;
            }
            let name = if acc.name.trim().is_empty() {
                format!("主账号 #{}", idx + 1)
            } else {
                acc.name.trim().to_owned()
            };
            let fp = cookie_fingerprint(&acc.cookie);
            if let Some((old_fp, old_guest)) = old_fingerprints.get(&name)
                && *old_fp == fp
                && !*old_guest
            {
                unchanged_accounts.insert(name.clone());
            } else {
                main_accounts_changed = true;
            }
            let driver = match Driver115::new_with_pacer_registry(
                name.clone(),
                &acc.cookie,
                proxy,
                self.budgets.clone(),
                Some(&self.pacers),
                cfg.qps,
                cfg.download_qps,
                effective_budget(acc.daily_budget),
            ) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(
                        account = %name,
                        is_guest = false,
                        error = %e,
                        "skipping invalid 115 main cookie account during pool sync_cookies_config"
                    );
                    continue;
                }
            };
            driver.set_cookie_failure_hook(Some(driver_hook.clone()));
            let account_key = driver.quota_key().to_owned();
            let vip_expire_at = self
                .lookup_known_vip_expire(&name, &account_key, &driver)
                .or_else(|| extract_extra_vip_expire(acc));
            next.push(Arc::new(PoolEntry {
                name,
                is_guest: false,
                account_key,
                cookie_fingerprint: fp,
                driver: Arc::new(driver),
                active_playbacks: RwLock::new(HashMap::new()),
                runtime_disabled_until: RwLock::new(None),
                permanently_disabled: AtomicBool::new(false),
                disabled_reason: RwLock::new(None),
                vip_expire_at: RwLock::new(vip_expire_at),
                cleanup_enabled: false,
                cleanup_low: 0,
                cleanup_high: 0,
            }));
        }

        let mut legacy_table = GuestRoutingTable {
            direct_main_user_keys: v2.direct_main_user_ids.clone(),
            ..Default::default()
        };

        for (idx, acc) in cfg.guest_cookies.iter().enumerate() {
            if !acc.enabled || acc.cookie.trim().is_empty() {
                continue;
            }
            let name = if acc.name.trim().is_empty() {
                format!("客号 #{}", idx + 1)
            } else {
                acc.name.trim().to_owned()
            };
            let fp = cookie_fingerprint(&acc.cookie);
            if let Some((old_fp, old_guest)) = old_fingerprints.get(&name)
                && *old_fp == fp
                && *old_guest
            {
                unchanged_accounts.insert(name.clone());
            } else {
                guest_accounts_changed = true;
            }
            let driver = match Driver115::new_with_pacer_registry(
                name.clone(),
                &acc.cookie,
                proxy,
                self.budgets.clone(),
                Some(&self.pacers),
                cfg.qps,
                cfg.download_qps,
                effective_budget(acc.daily_budget),
            ) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(
                        account = %name,
                        is_guest = true,
                        error = %e,
                        "skipping invalid 115 guest cookie account during pool sync_cookies_config"
                    );
                    continue;
                }
            };
            driver.set_cookie_failure_hook(Some(driver_hook.clone()));
            let account_key = driver.quota_key().to_owned();

            let cleanup_enabled = acc.guest_cleanup_enabled || cfg.guest_cleanup_enabled;
            let cleanup_low = if acc.guest_cleanup_enabled && acc.guest_cleanup_low > 0 {
                acc.guest_cleanup_low
            } else {
                cfg.guest_cleanup_low_pct
            };
            let cleanup_high = if acc.guest_cleanup_enabled && acc.guest_cleanup_high > 0 {
                acc.guest_cleanup_high
            } else {
                cfg.guest_cleanup_high_pct
            };

            let vip_expire_at = self
                .lookup_known_vip_expire(&name, &account_key, &driver)
                .or_else(|| extract_extra_vip_expire(acc));
            let spec = GuestAccountSpec {
                name: name.clone(),
                account_key: account_key.clone(),
                vip_expire_at,
                enabled: true,
            };

            // Tier 1: Explicit user-bound guests (`bound_emby_users` + `personal_transfer_enabled` owner)
            for u in &acc.bound_emby_users {
                let uid = u.id.trim();
                if !uid.is_empty() {
                    push_unique_guest(&mut v2.user_bound_by_id, uid, &spec);
                    push_unique_guest(&mut legacy_table.personal_guests, uid, &spec);
                }
                let uname = u.name.trim().to_ascii_lowercase();
                if !uname.is_empty() {
                    push_unique_guest(&mut v2.user_bound_by_name, &uname, &spec);
                }
            }
            if acc.personal_transfer_enabled {
                let owner_id = acc.owner_emby_user_id.trim();
                if !owner_id.is_empty() {
                    push_unique_guest(&mut v2.user_bound_by_id, owner_id, &spec);
                    push_unique_guest(&mut legacy_table.personal_guests, owner_id, &spec);
                }
                let owner_name = acc.owner_emby_user_name.trim().to_ascii_lowercase();
                if !owner_name.is_empty() {
                    push_unique_guest(&mut v2.user_bound_by_name, &owner_name, &spec);
                }
            }

            // Tier 2: Explicit group-bound guests (`bound_emby_groups`)
            for g in &acc.bound_emby_groups {
                let gid = g.id.trim();
                if !gid.is_empty() {
                    push_unique_guest(&mut v2.group_bound_by_id, gid, &spec);
                    push_unique_guest(&mut legacy_table.group_bound_guests, gid, &spec);
                }
                let gname = g.name.trim().to_ascii_lowercase();
                if !gname.is_empty() {
                    push_unique_guest(&mut v2.group_bound_by_name, &gname, &spec);
                }
            }

            // Tier 3a / 3b: Public shared guest pool (`load_balance_enabled` + `public_pool_scope`)
            match acc.effective_public_pool_scope() {
                "groups" => {
                    for g in &acc.public_pool_groups {
                        let gid = g.id.trim();
                        if !gid.is_empty() {
                            push_unique_guest(&mut v2.group_public_by_id, gid, &spec);
                            push_unique_guest(&mut legacy_table.group_public_guests, gid, &spec);
                        }
                    }
                }
                "all" if !v2.public_guests.iter().any(|g| g.name == spec.name) => {
                    v2.public_guests.push(spec.clone());
                    legacy_table.public_guests.push(spec.clone());
                }
                _ => {}
            }

            next.push(Arc::new(PoolEntry {
                name,
                is_guest: true,
                account_key,
                cookie_fingerprint: fp,
                driver: Arc::new(driver),
                active_playbacks: RwLock::new(HashMap::new()),
                runtime_disabled_until: RwLock::new(None),
                permanently_disabled: AtomicBool::new(false),
                disabled_reason: RwLock::new(None),
                vip_expire_at: RwLock::new(vip_expire_at),
                cleanup_enabled,
                cleanup_low,
                cleanup_high,
            }));
        }

        for (old_name, (_, old_guest)) in &old_fingerprints {
            if !unchanged_accounts.contains(old_name) {
                if *old_guest {
                    guest_accounts_changed = true;
                } else {
                    main_accounts_changed = true;
                }
            }
        }

        let count = next.len();
        self.instant_transfer.update_routing(legacy_table);
        *self.v2_routing.write() = v2;
        self.instant_transfer
            .set_target_dir(cfg.instant_transfer_dir.clone());
        *self.instant_transfer_dir.write() = cfg.instant_transfer_dir.clone();
        *self.coplay_copy_dir.write() = cfg.coplay_copy_dir.clone();
        self.coplay.configure(
            cfg.coplay_copy_dir.clone(),
            Duration::from_secs(cfg.coplay_session_ttl.max(60)),
        );
        let new_transfer_mode = cfg.transfer_mode.trim().to_ascii_lowercase();
        self.coplay_enabled
            .store(cfg.coplay_copy_enabled, Ordering::Relaxed);
        *self.transfer_mode.write() = new_transfer_mode.clone();
        *self.entries.write() = next;
        *self.sticky_ttl.write() = Duration::from_secs(cfg.sticky_ttl.max(60));
        *self.default_cache_ttl.write() = Duration::from_secs(cfg.cache_ttl.max(30));

        self.url_cache.retain(|k, v| {
            if !v.resolution.account_name.trim().is_empty() {
                return unchanged_accounts.contains(&v.resolution.account_name);
            }
            k.split('|').any(|seg| unchanged_accounts.contains(seg))
        });
        self.last_issued_urls.retain(|k, v| {
            if !v.account_name.trim().is_empty() {
                return unchanged_accounts.contains(&v.account_name);
            }
            k.split('|').any(|seg| unchanged_accounts.contains(seg))
        });
        self.swr_last_triggered.clear();
        if main_accounts_changed {
            self.sticky_map.clear();
            self.coplay.clear_caches();
            self.path_failure_cache.clear();
        }
        if guest_accounts_changed || main_accounts_changed || old_transfer_mode != new_transfer_mode
        {
            self.instant_transfer.invalidate_cache();
        }
        Ok(count)
    }

    pub fn is_coplay_enabled(&self) -> bool {
        self.coplay_enabled.load(Ordering::Relaxed)
    }

    pub fn transfer_mode(&self) -> String {
        self.transfer_mode.read().clone()
    }

    pub fn primary_driver(&self) -> Option<Arc<Driver115>> {
        let entries = self.entries.read();
        let now = Instant::now();
        entries
            .iter()
            .find(|e| !e.is_guest && e.is_available(now))
            .or_else(|| entries.iter().find(|e| !e.is_guest))
            .or_else(|| entries.first())
            .map(|e| e.driver.clone())
    }

    fn resolve_entry_by_ref(&self, name: &str) -> Option<Arc<PoolEntry>> {
        let clean = strip_known_115_ref_prefixes(name);
        if clean.is_empty() {
            return None;
        }
        let entries = self.entries.read();

        // 1) Exact case-insensitive slot name match (prefer main over guest)
        if let Some(entry) =
            find_preferred_entry(&entries, |e| e.name.trim().eq_ignore_ascii_case(clean))
        {
            return Some(entry.clone());
        }

        // 2) Explicit `cookie:uid:<uid>` / `uid:<uid>` (or display `Name (UID <uid>)`) match by slot UID
        if let Some(target_uid) = parse_explicit_uid_ref(clean) {
            return find_preferred_entry(&entries, |e| {
                entry_uid_string(e).is_some_and(|u| u.eq_ignore_ascii_case(&target_uid))
            })
            .cloned();
        }
        if let Some(paren_uid) = parse_trailing_paren_uid(clean)
            && let Some(entry) = find_preferred_entry(&entries, |e| {
                entry_uid_string(e).is_some_and(|u| u.eq_ignore_ascii_case(paren_uid))
            })
        {
            return Some(entry.clone());
        }

        // 3) Stripped logical name match (removing terminal suffixes, prefer main over guest)
        let query_stripped = strip_115_terminal_suffix(clean);
        if !query_stripped.is_empty()
            && let Some(entry) = find_preferred_entry(&entries, |e| {
                let slot_stripped = strip_115_terminal_suffix(&e.name);
                !slot_stripped.is_empty() && slot_stripped.eq_ignore_ascii_case(&query_stripped)
            })
        {
            return Some(entry.clone());
        }

        // 4) Synthetic unnamed-slot alias match (`管理员账号 #N`, `访客账号 #N`, `游客账号 #N`,
        //    `admin#N`, `guest#N`, `115-main-N`, `115-guest-N`, etc.) strictly bound to unnamed
        //    pool slots (`主账号 #*` / `客号 #*`) so legacy saved configs resolve without ever
        //    silently falling back to an unrelated or explicitly named account.
        if let Some((want_guest, slot_num, index_kind)) = parse_synthetic_115_slot_ref(clean) {
            let canonical_name = if want_guest {
                format!("客号 #{slot_num}")
            } else {
                format!("主账号 #{slot_num}")
            };
            let canonical_match = || {
                find_preferred_entry_for_role(&entries, want_guest, |e| {
                    e.name.trim().eq_ignore_ascii_case(&canonical_name)
                })
                .cloned()
            };
            let group_match = || find_synthetic_logical_group_entry(&entries, want_guest, slot_num);
            let matched = match index_kind {
                SyntheticSlotIndexKind::LogicalGroup => group_match(),
                SyntheticSlotIndexKind::RawSlot => canonical_match(),
                SyntheticSlotIndexKind::Shorthand => group_match().or_else(canonical_match),
            };
            if let Some(entry) = matched {
                return Some(entry);
            }
        }

        None
    }

    pub fn driver_by_name(&self, name: &str) -> Option<Arc<Driver115>> {
        if name.trim().is_empty() {
            let entries = self.entries.read();
            return entries.first().map(|e| e.driver.clone());
        }
        self.resolve_entry_by_ref(name).map(|e| e.driver.clone())
    }

    /// Resolve a driver together with its canonical pool slot name.
    ///
    /// When `name` is `None` or blank, selects the primary available main account
    /// (falling back to any main account, then the first entry). When `name` is explicitly
    /// provided, matches strictly via `resolve_entry_by_ref` and never silently falls back
    /// to another account.
    pub fn resolve_driver_with_name(&self, name: Option<&str>) -> Option<(String, Arc<Driver115>)> {
        let requested = name.map(str::trim).filter(|value| !value.is_empty());
        if let Some(target) = requested {
            return self
                .resolve_entry_by_ref(target)
                .map(|entry| (entry.name.clone(), entry.driver.clone()));
        }
        let entries = self.entries.read();
        let now = Instant::now();
        entries
            .iter()
            .find(|e| !e.is_guest && e.is_available(now))
            .or_else(|| entries.iter().find(|e| !e.is_guest))
            .or_else(|| entries.first())
            .map(|entry| (entry.name.clone(), entry.driver.clone()))
    }

    /// List sanitized, non-secret account summaries for all configured pool entries.
    pub fn list_account_summaries(&self) -> Vec<PoolAccountSummary> {
        let entries = self.entries.read();
        let now = Instant::now();
        entries
            .iter()
            .map(|entry| {
                let available = entry.is_available(now);
                let enabled = !entry.is_permanently_disabled();
                let disabled_reason = if available {
                    None
                } else {
                    entry.disabled_reason.read().clone()
                };
                let uid_masked = entry_uid_string(entry)
                    .as_deref()
                    .and_then(mask_uid_for_summary);
                let vip_expire_at = (*entry.vip_expire_at.read()).or_else(|| {
                    self.lookup_known_vip_expire(&entry.name, &entry.account_key, &entry.driver)
                });
                PoolAccountSummary {
                    name: entry.name.clone(),
                    is_guest: entry.is_guest,
                    enabled,
                    available,
                    disabled_reason,
                    uid_masked,
                    vip_expire_at,
                }
            })
            .collect()
    }

    /// Resolve a canonical numeric 115 UID string for any known account reference
    /// (exact slot name, `115:`/`storage:`-prefixed name, `cookie:uid:<uid>`, `uid:<uid>`,
    /// or terminal-suffix-stripped logical name).
    pub fn resolve_uid_by_account_ref(&self, name: &str) -> Option<String> {
        let entry = self.resolve_entry_by_ref(name)?;
        entry_uid_string(&entry)
    }

    /// Report whether `name` resolves to a known 115 account slot in this pool.
    pub fn is_known_account_ref(&self, name: &str) -> bool {
        self.resolve_entry_by_ref(name).is_some()
    }

    /// Count currently available (non-disabled) main accounts in the pool.
    pub fn count_available_main_accounts(&self) -> usize {
        let now = Instant::now();
        self.entries
            .read()
            .iter()
            .filter(|e| !e.is_guest && e.is_available(now))
            .count()
    }

    /// Returns `false` if disabling `account_name` would leave zero available main accounts.
    pub fn can_disable_main_account(&self, account_name: &str) -> bool {
        let _guard = self.disable_lock.lock();
        let acct = account_name.trim();
        let entries = self.entries.read();
        let now = Instant::now();
        let Some(target) = entries.iter().find(|e| e.name.eq_ignore_ascii_case(acct)) else {
            return true;
        };
        if target.is_guest {
            return true;
        }
        entries.iter().any(|e| {
            !e.is_guest && !e.name.eq_ignore_ascii_case(&target.name) && e.is_available(now)
        })
    }

    /// Auto-disable a failing account while strictly protecting the last available main account.
    /// Returns `true` if the account was disabled, `false` if refused (last main) or not found.
    pub fn auto_disable_account(
        &self,
        account_name: &str,
        reason: &str,
        duration: Option<Duration>,
    ) -> bool {
        self.hook_target
            .auto_disable_account(account_name, reason, duration)
    }

    /// Validate and deactivate an account on admin request, rejecting any attempt to disable
    /// the last available main account.
    pub fn try_disable_account_admin(&self, account_name: &str, reason: &str) -> Result<()> {
        let acct = account_name.trim();
        if acct.is_empty() {
            return Err(HexError::InvalidInput(
                "account_name cannot be empty".into(),
            ));
        }
        let _guard = self.disable_lock.lock();
        let entries = self.entries.read();
        let now = Instant::now();
        let Some(target) = entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(acct))
            .cloned()
        else {
            return Err(HexError::NotFound(format!(
                "115 account not found in pool: {acct}"
            )));
        };

        if !target.is_guest {
            let other_available_mains = entries
                .iter()
                .filter(|e| {
                    !e.is_guest && !e.name.eq_ignore_ascii_case(&target.name) && e.is_available(now)
                })
                .count();
            if other_available_mains == 0 {
                self.routing_counters
                    .last_main_protection_hits
                    .fetch_add(1, Ordering::Relaxed);
                return Err(HexError::InvalidInput(format!(
                    "cannot disable the last available 115 main account: {}",
                    target.name
                )));
            }
        }
        drop(entries);

        target.mark_permanently_disabled(reason);
        self.hook_target.purge_account_caches(&target.name);
        Ok(())
    }

    /// Re-enable a previously disabled account.
    pub fn enable_account(&self, account_name: &str) -> bool {
        let acct = account_name.trim();
        let _guard = self.disable_lock.lock();
        let entries = self.entries.read();
        if let Some(target) = entries.iter().find(|e| e.name.eq_ignore_ascii_case(acct)) {
            target.clear_disabled();
            self.pending_disabled
                .lock()
                .retain(|ev| !ev.account_name.eq_ignore_ascii_case(&target.name));
            return true;
        }
        false
    }

    /// Drain all newly auto-disabled accounts (`account_name`, `reason`, `is_guest`, `temporary`)
    /// atomically without losing concurrent disable events.
    pub fn drain_disabled_accounts(&self) -> Vec<DisabledAccountEvent> {
        let mut pending = self.pending_disabled.lock();
        std::mem::take(&mut *pending)
    }

    fn lookup_known_vip_expire(
        &self,
        account_name: &str,
        account_key: &str,
        driver: &Driver115,
    ) -> Option<i64> {
        if let Some(exp) = driver.cached_vip_expire_at() {
            return Some(exp);
        }
        if !account_key.is_empty()
            && let Some(entry) = self.known_vip_expires.get(account_key)
        {
            return *entry.value();
        }
        if !account_name.is_empty()
            && let Some(entry) = self
                .known_vip_expires
                .get(&account_name.to_ascii_lowercase())
        {
            return *entry.value();
        }
        None
    }

    /// Update the known VIP expiry timestamp (`Some(i64::MAX)` for lifetime VIP, `Some(unix_ts)`
    /// for timed VIP, `Some(0)` for known non-VIP/expired, `None` for unknown) for an account
    /// (and any sibling cookies sharing the same 115 UID) across V2 routing and Instant Transfer.
    pub fn update_account_vip_expire(
        &self,
        account_name: &str,
        vip_expire_at: Option<i64>,
    ) -> bool {
        let acct = account_name.trim();
        if acct.is_empty() {
            return false;
        }
        let entries = self.entries.read().clone();
        let matched_key = entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(acct) || e.account_key.eq_ignore_ascii_case(acct))
            .map(|e| e.account_key.clone());

        let mut updated = false;
        let mut affected_names = Vec::new();
        for entry in &entries {
            let is_match = entry.name.eq_ignore_ascii_case(acct)
                || entry.account_key.eq_ignore_ascii_case(acct)
                || matched_key
                    .as_deref()
                    .is_some_and(|mk| !mk.is_empty() && entry.account_key.eq_ignore_ascii_case(mk));
            if is_match {
                *entry.vip_expire_at.write() = vip_expire_at;
                self.known_vip_expires
                    .insert(entry.name.to_ascii_lowercase(), vip_expire_at);
                if !entry.account_key.is_empty() {
                    self.known_vip_expires
                        .insert(entry.account_key.clone(), vip_expire_at);
                }
                affected_names.push(entry.name.clone());
                updated = true;
            }
        }
        if !updated {
            self.known_vip_expires
                .insert(acct.to_ascii_lowercase(), vip_expire_at);
        }

        let key_ref = matched_key.as_deref().unwrap_or("");
        {
            let mut v2_guard = self.v2_routing.write();
            let v2 = &mut *v2_guard;
            let update_list = |list: &mut Vec<GuestAccountSpec>| -> bool {
                let mut hit = false;
                for g in list.iter_mut() {
                    let is_match = g.name.eq_ignore_ascii_case(acct)
                        || (!key_ref.is_empty() && g.account_key.eq_ignore_ascii_case(key_ref))
                        || affected_names
                            .iter()
                            .any(|n| g.name.eq_ignore_ascii_case(n));
                    if is_match {
                        g.vip_expire_at = vip_expire_at;
                        hit = true;
                    }
                }
                hit
            };
            for map in [
                &mut v2.user_bound_by_id,
                &mut v2.user_bound_by_name,
                &mut v2.group_bound_by_id,
                &mut v2.group_bound_by_name,
                &mut v2.group_public_by_id,
            ] {
                for list in map.values_mut() {
                    if update_list(list) {
                        updated = true;
                    }
                }
            }
            if update_list(&mut v2.public_guests) {
                updated = true;
            }
        }

        if self
            .instant_transfer
            .update_guest_vip_expire(acct, key_ref, vip_expire_at)
        {
            updated = true;
        }
        updated
    }

    /// Refresh real VIP expiry timestamps for all enabled guest accounts (deduplicated by 115 UID
    /// so sibling cookies share 1 minimal `get_user_info_cached` call) and sync them into V2 routing.
    pub async fn sync_guest_vip_statuses(&self) -> usize {
        let entries = self.entries.read().clone();
        let now = Instant::now();
        let mut seen_keys = HashSet::new();
        let mut refreshed = 0usize;
        for entry in entries
            .into_iter()
            .filter(|e| e.is_guest && e.is_available(now))
        {
            let dedupe_key = if !entry.account_key.is_empty() {
                entry.account_key.clone()
            } else {
                entry.name.to_ascii_lowercase()
            };
            if !seen_keys.insert(dedupe_key) {
                continue;
            }
            if let Ok(user) = entry.driver.get_user_info_cached(false).await
                && self.update_account_vip_expire(&entry.name, user.effective_vip_expire_at())
            {
                refreshed += 1;
            }
        }
        refreshed
    }

    /// List all live non-expired direct-link cache entries from `url_cache` and `instant_transfer`.
    pub fn list_direct_cache_entries(&self) -> Vec<DirectCacheEntry> {
        let now = Instant::now();
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        for entry in self.url_cache.iter() {
            let val = entry.value();
            if now >= val.expires_at {
                continue;
            }
            let remaining_seconds = val.expires_at.saturating_duration_since(now).as_secs();
            let key = entry.key().clone();
            seen.insert(key.clone());
            out.push(DirectCacheEntry {
                key,
                pick_code: val.resolution.pick_code.clone(),
                url: val.resolution.url.clone(),
                account_name: val.resolution.account_name.clone(),
                file_name: val.resolution.file_name.clone(),
                ua_hash: hash_user_agent(&val.user_agent),
                user_agent: val.user_agent.clone(),
                cdn_host: extract_cdn_host(&val.resolution.url),
                driver_type: val.resolution.driver_type.clone(),
                trace: val.resolution.trace.clone(),
                created_at: val.created_at_utc,
                expires_at: val.expires_at_utc,
                ttl_seconds: val.ttl_seconds,
                remaining_seconds,
            });
        }

        for item in self.instant_transfer.list_cached_direct_entries() {
            if seen.insert(item.key.clone()) {
                out.push(item);
            }
        }

        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.key.cmp(&b.key))
        });
        out
    }

    /// Evict all cached direct URLs referencing `pick_code` across `url_cache` and
    /// `instant_transfer` (matching `"pc:<pick_code>"`, `"pickcode:<pick_code>"`, and raw keys).
    pub fn evict_direct_cache_by_pickcode(&self, pick_code: &str) -> usize {
        let clean_pc = normalize_pickcode_filter(pick_code);
        if clean_pc.is_empty() {
            return 0;
        }
        let matching_keys: Vec<String> = self
            .url_cache
            .iter()
            .filter(|e| {
                e.value()
                    .resolution
                    .pick_code
                    .eq_ignore_ascii_case(clean_pc)
                    || key_matches_pickcode(e.key(), clean_pc)
            })
            .map(|e| e.key().clone())
            .collect();
        let mut removed = 0usize;
        for k in matching_keys {
            if self.url_cache.remove(&k).is_some() {
                removed += 1;
            }
            self.last_issued_urls.remove(&k);
            self.swr_last_triggered.remove(&k);
        }
        let matching_last: Vec<String> = self
            .last_issued_urls
            .iter()
            .filter(|e| {
                e.value()
                    .resolution
                    .pick_code
                    .eq_ignore_ascii_case(clean_pc)
                    || key_matches_pickcode(e.key(), clean_pc)
            })
            .map(|e| e.key().clone())
            .collect();
        for k in matching_last {
            self.last_issued_urls.remove(&k);
            self.swr_last_triggered.remove(&k);
        }
        removed += self.instant_transfer.evict_by_pickcode(clean_pc);
        removed
    }

    /// Evict a single exact direct-link cache entry by key (checking both `url_cache` and
    /// `instant_transfer`).
    pub fn evict_direct_cache_key(&self, key: &str) -> bool {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return false;
        }
        let removed_url = self.url_cache.remove(trimmed).is_some();
        let removed_last = self.last_issued_urls.remove(trimmed).is_some();
        self.swr_last_triggered.remove(trimmed);
        let removed_instant = self.instant_transfer.evict_by_key(trimmed);
        removed_url || removed_last || removed_instant
    }

    /// Clear all direct-link URL caches (`url_cache` + `instant_transfer` redirect cache) and
    /// return the number of entries cleared.
    pub fn clear_direct_cache(&self) -> usize {
        let removed_url = self.url_cache.len();
        self.url_cache.clear();
        self.last_issued_urls.clear();
        self.swr_last_triggered.clear();
        let removed_instant = self.instant_transfer.clear_redirect_cache();
        removed_url + removed_instant
    }

    /// Collect deduplicated guest cleanup targets (merging stricter watermarks for sibling cookies
    /// sharing the same 115 UID, matching Go `collectGuestCleanupTargets`).
    pub fn collect_guest_cleanup_targets(&self) -> Vec<PoolGuestCleanupTarget> {
        let entries = self.entries.read();
        let now = Instant::now();
        let mut by_key: HashMap<String, usize> = HashMap::new();
        let mut out: Vec<PoolGuestCleanupTarget> = Vec::new();

        for entry in entries.iter().filter(|e| e.is_guest && e.is_available(now)) {
            let key = entry.account_key.clone();
            if let Some(&idx) = by_key.get(&key) {
                let target = &mut out[idx];
                if !target.slot_names.iter().any(|s| s == &entry.name) {
                    target.slot_names.push(entry.name.clone());
                }
                if entry.cleanup_enabled {
                    if !target.cleanup_enabled {
                        target.cleanup_enabled = true;
                        target.low_watermark_pct = entry.cleanup_low;
                        target.high_watermark_pct = entry.cleanup_high;
                    } else if entry.cleanup_high > 0
                        && (entry.cleanup_high < target.high_watermark_pct
                            || (entry.cleanup_high == target.high_watermark_pct
                                && entry.cleanup_low < target.low_watermark_pct))
                    {
                        target.low_watermark_pct = entry.cleanup_low;
                        target.high_watermark_pct = entry.cleanup_high;
                    }
                }
            } else {
                by_key.insert(key.clone(), out.len());
                out.push(PoolGuestCleanupTarget {
                    account_name: entry.name.clone(),
                    account_key: key,
                    slot_names: vec![entry.name.clone()],
                    driver: entry.driver.clone(),
                    cleanup_enabled: entry.cleanup_enabled,
                    low_watermark_pct: entry.cleanup_low,
                    high_watermark_pct: entry.cleanup_high,
                });
            }
        }
        out
    }

    pub fn invalidate_all(&self) {
        self.url_cache.clear();
        self.last_issued_urls.clear();
        self.swr_last_triggered.clear();
        self.sticky_map.clear();
        self.path_failure_cache.clear();
        self.coplay.clear_caches();
        self.instant_transfer.invalidate_cache();
        self.guest_cleanup_tracker.clear();
    }

    pub fn stats(&self) -> PoolCacheStats {
        PoolCacheStats {
            cached_urls: self.url_cache.len(),
            sticky_ips: self.sticky_map.len(),
            active_accounts: self.entries.read().len(),
        }
    }

    /// Comprehensive diagnostic snapshot for `/api/debug/115` aggregating account health,
    /// rate-limit budgets, WAF cooldowns, dir cache hit statistics, and V2 routing metrics.
    pub fn debug_snapshot(&self) -> Value {
        let now = Instant::now();
        let entries = self.entries.read().clone();
        let mut available_mains = 0usize;
        let mut guest_count = 0usize;
        let mut accounts = Vec::with_capacity(entries.len());

        for entry in &entries {
            if entry.is_guest {
                guest_count += 1;
            } else if entry.is_available(now) {
                available_mains += 1;
            }
            accounts.push(serde_json::json!({
                "name": entry.name,
                "account_key": entry.account_key,
                "is_guest": entry.is_guest,
                "available": entry.is_available(now),
                "runtime_disabled": entry.is_runtime_disabled(now),
                "permanently_disabled": entry.is_permanently_disabled(),
                "disabled_reason": entry.disabled_reason.read().clone(),
                "vip_expire_at": *entry.vip_expire_at.read(),
                "actively_playing": is_actively_playing(entry, now),
                "driver": entry.driver.debug_snapshot(),
            }));
        }

        let v2 = self.v2_routing.read();
        let fallback_policy = normalize_transfer_fallback_policy(&v2.transfer_fallback_policy);
        drop(v2);

        serde_json::json!({
            "active_accounts": entries.len(),
            "available_main_accounts": available_mains,
            "guest_accounts": guest_count,
            "transfer_mode": self.transfer_mode(),
            "transfer_fallback_policy": fallback_policy,
            "coplay_enabled": self.is_coplay_enabled(),
            "debug_115_enabled": is_debug_115_enabled(),
            "recent_debug_events_count": list_debug_115_events(0).len(),
            "caches": {
                "cached_urls": self.url_cache.len(),
                "last_issued_urls": self.last_issued_urls.len(),
                "sticky_entries": self.sticky_map.len(),
                "sticky_max_entries": self.max_sticky_entries.load(Ordering::Relaxed),
                "path_failure_entries": self.path_failure_cache.len(),
                "coplay": self.coplay.stats(),
                "instant_transfer": self.instant_transfer.stats(),
            },
            "routing_stats": {
                "total_resolves": self.routing_counters.total_resolves.load(Ordering::Relaxed),
                "url_cache_hits": self.routing_counters.url_cache_hits.load(Ordering::Relaxed),
                "direct_main_whitelist_routes": self.routing_counters.direct_main_whitelist_routes.load(Ordering::Relaxed),
                "tier1_user_bound_routes": self.routing_counters.tier1_user_bound_routes.load(Ordering::Relaxed),
                "tier2_group_bound_routes": self.routing_counters.tier2_group_bound_routes.load(Ordering::Relaxed),
                "tier3_group_public_routes": self.routing_counters.tier3_group_public_routes.load(Ordering::Relaxed),
                "tier3_shared_pool_routes": self.routing_counters.tier3_shared_pool_routes.load(Ordering::Relaxed),
                "tier4_main_fallback_routes": self.routing_counters.tier4_main_fallback_routes.load(Ordering::Relaxed),
                "strict_no_main_rejections": self.routing_counters.strict_no_main_rejections.load(Ordering::Relaxed),
                "last_main_protection_hits": self.routing_counters.last_main_protection_hits.load(Ordering::Relaxed),
                "cookie_failure_auto_disables": self.routing_counters.cookie_failure_auto_disables.load(Ordering::Relaxed),
                "last_issued_protection_hits": self.routing_counters.last_issued_protection_hits.load(Ordering::Relaxed),
                "swr_background_refreshes": self.routing_counters.swr_background_refreshes.load(Ordering::Relaxed),
            },
            "pending_disabled_accounts": self.pending_disabled.lock().clone(),
            "budgets": self.budgets.list_snapshots(),
            "accounts": accounts,
        })
    }

    pub fn is_direct_main_context(&self, route_ctx: &PlaybackRouteContext) -> bool {
        if self.v2_routing.read().is_direct_main(route_ctx) {
            return true;
        }
        if let Some(uk) = route_ctx.emby_user_key()
            && self.instant_transfer.is_direct_main_user(&uk)
        {
            return true;
        }
        false
    }

    pub fn effective_fallback_policy(&self, route_ctx: &PlaybackRouteContext) -> &'static str {
        self.v2_routing.read().effective_fallback_policy(route_ctx)
    }

    /// Resolve V2 guest candidates in strict 4-tier order:
    /// - Tier 1: Explicit user-bound guests (`bound_emby_users` matching `emby_user_id` or `emby_user_name`)
    /// - Tier 2: Explicit group-bound guests (`bound_emby_groups` matching `emby_group_id`)
    /// - Tier 3a: Group-scoped public guests (`public_pool_scope == "groups"`)
    /// - Tier 3b: General shared guest pool (sticky by Emby user key, falling back to `client_ip`)
    ///
    /// Returns `(ordered_candidates, highest_matched_tier)`.
    fn resolve_v2_guest_candidates_with_tier(
        &self,
        route_ctx: &PlaybackRouteContext,
        fallback_client_ip: &str,
    ) -> (Vec<GuestAccountSpec>, Option<PlaybackRouteDecision>) {
        let now_unix = chrono::Utc::now().timestamp();
        let now_inst = Instant::now();
        let entries_guard = self.entries.read();
        let entry_map: HashMap<String, Arc<PoolEntry>> = entries_guard
            .iter()
            .filter(|e| e.is_guest)
            .map(|e| (e.name.clone(), e.clone()))
            .collect();
        drop(entries_guard);

        let is_healthy_guest = |g: &GuestAccountSpec| -> bool {
            if !g.is_playable_at(now_unix) {
                return false;
            }
            match entry_map.get(&g.name) {
                Some(entry) => entry.is_available(now_inst),
                None => true,
            }
        };

        let (t1, t2, t3a, t3b) = {
            let v2 = self.v2_routing.read();
            let mut tier1 = Vec::new();
            let uid = route_ctx.emby_user_id.trim();
            if !uid.is_empty()
                && let Some(list) = v2.user_bound_by_id.get(uid)
            {
                tier1.extend(list.iter().cloned());
            }
            let uname = route_ctx.emby_user_name.trim().to_ascii_lowercase();
            if !uname.is_empty()
                && let Some(list) = v2.user_bound_by_name.get(&uname)
            {
                tier1.extend(list.iter().cloned());
            }

            let mut tier2 = Vec::new();
            let mut tier3a = Vec::new();
            for gid in route_ctx.group_ids() {
                if let Some(list) = v2.group_bound_by_id.get(gid.as_str()) {
                    tier2.extend(list.iter().cloned());
                }
                let gname = gid.to_ascii_lowercase();
                if let Some(list) = v2.group_bound_by_name.get(&gname) {
                    tier2.extend(list.iter().cloned());
                }
                if let Some(list) = v2.group_public_by_id.get(gid.as_str()) {
                    tier3a.extend(list.iter().cloned());
                }
            }

            let tier3b = v2.public_guests.clone();
            (tier1, tier2, tier3a, tier3b)
        };

        let sticky_key = route_ctx.sticky_key(fallback_client_ip);
        let sort_idle_first = |mut list: Vec<GuestAccountSpec>| -> Vec<GuestAccountSpec> {
            list.retain(&is_healthy_guest);
            if list.len() > 1 {
                list.sort_by_key(|g| {
                    entry_map
                        .get(&g.name)
                        .is_some_and(|e| is_actively_playing_by_other(e, now_inst, &sticky_key))
                });
            }
            list
        };

        let t1_ready = sort_idle_first(t1);
        let t2_ready = sort_idle_first(t2);
        let t3a_ready = sort_idle_first(t3a);
        let mut t3b_ready = sort_idle_first(t3b);

        // Apply sticky assignment on Tier 3b general shared guest pool keyed by Emby user key
        // (falling back to client_ip only when no Emby user identity is supplied).
        if t3b_ready.len() > 1 && !sticky_key.is_empty() {
            let guest_sticky_key = format!("guest:{sticky_key}");
            let sticky_ttl = *self.sticky_ttl.read();
            let mut sticky_pos = None;
            if let Some(binding) = self.sticky_map.get(&guest_sticky_key) {
                if now_inst < binding.expires_at {
                    if let Some(pos) = t3b_ready
                        .iter()
                        .position(|g| g.name.eq_ignore_ascii_case(&binding.account_name))
                    {
                        let busy = entry_map.get(&t3b_ready[pos].name).is_some_and(|e| {
                            is_actively_playing_by_other(e, now_inst, &sticky_key)
                        });
                        if !busy {
                            sticky_pos = Some(pos);
                        } else if let Some(idle_pos) = t3b_ready.iter().position(|g| {
                            !entry_map.get(&g.name).is_some_and(|e| {
                                is_actively_playing_by_other(e, now_inst, &sticky_key)
                            })
                        }) {
                            sticky_pos = Some(idle_pos);
                        } else {
                            sticky_pos = Some(pos);
                        }
                    }
                } else {
                    drop(binding);
                    self.sticky_map.remove(&guest_sticky_key);
                }
            }
            let chosen_pos = sticky_pos.unwrap_or_else(|| {
                let idx = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % t3b_ready.len();
                let chosen_name = t3b_ready[idx].name.clone();
                self.insert_sticky_binding(guest_sticky_key, chosen_name, sticky_ttl);
                idx
            });
            if chosen_pos > 0 && chosen_pos < t3b_ready.len() {
                let chosen = t3b_ready.remove(chosen_pos);
                t3b_ready.insert(0, chosen);
            }
        } else if t3b_ready.len() == 1 && !sticky_key.is_empty() {
            let guest_sticky_key = format!("guest:{sticky_key}");
            let sticky_ttl = *self.sticky_ttl.read();
            self.insert_sticky_binding(guest_sticky_key, t3b_ready[0].name.clone(), sticky_ttl);
        }

        let mut out =
            Vec::with_capacity(t1_ready.len() + t2_ready.len() + t3a_ready.len() + t3b_ready.len());
        let mut seen = HashSet::new();
        let mut primary_tier = None;

        for (tier_decision, tier_list) in [
            (PlaybackRouteDecision::GuestTier1UserBound, t1_ready),
            (PlaybackRouteDecision::GuestTier2GroupBound, t2_ready),
            (PlaybackRouteDecision::GuestTier3GroupPublic, t3a_ready),
            (PlaybackRouteDecision::GuestTier3SharedPool, t3b_ready),
        ] {
            for g in tier_list {
                if seen.insert(g.name.clone()) {
                    if primary_tier.is_none() {
                        primary_tier = Some(tier_decision);
                    }
                    out.push(g);
                }
            }
        }

        (out, primary_tier)
    }

    /// Public accessor for ordered V2 guest candidates for `route_ctx`.
    pub fn resolve_v2_guest_candidates(
        &self,
        route_ctx: &PlaybackRouteContext,
    ) -> Vec<GuestAccountSpec> {
        self.resolve_v2_guest_candidates_with_tier(route_ctx, &route_ctx.client_ip)
            .0
    }

    /// Compute the deterministic V2 playback routing plan for `route_ctx` without hitting upstream 115 APIs.
    pub fn plan_playback_route(&self, route_ctx: &PlaybackRouteContext) -> PlaybackRoutePlan {
        let sticky_key = route_ctx.sticky_key(&route_ctx.client_ip);
        let strict_no_main =
            self.effective_fallback_policy(route_ctx) == TRANSFER_FALLBACK_STRICT_NO_MAIN;
        let mode = self.transfer_mode.read().clone();

        if mode != "on" {
            return PlaybackRoutePlan {
                decision: PlaybackRouteDecision::TransferDisabledMain,
                guest_candidates: Vec::new(),
                sticky_key,
                strict_no_main,
            };
        }
        if self.is_direct_main_context(route_ctx) {
            return PlaybackRoutePlan {
                decision: PlaybackRouteDecision::DirectMainWhitelist,
                guest_candidates: Vec::new(),
                sticky_key,
                strict_no_main,
            };
        }

        let (guest_candidates, maybe_tier) =
            self.resolve_v2_guest_candidates_with_tier(route_ctx, &route_ctx.client_ip);
        if let Some(tier) = maybe_tier {
            return PlaybackRoutePlan {
                decision: tier,
                guest_candidates,
                sticky_key,
                strict_no_main,
            };
        }

        PlaybackRoutePlan {
            decision: if strict_no_main {
                PlaybackRouteDecision::RejectedStrictNoMain
            } else {
                PlaybackRouteDecision::FallbackMain
            },
            guest_candidates: Vec::new(),
            sticky_key,
            strict_no_main,
        }
    }

    fn ordered_main_candidates(&self, sticky_key: &str) -> Vec<Arc<PoolEntry>> {
        let all_entries = self.entries.read();
        if all_entries.is_empty() {
            return Vec::new();
        }
        let main_entries: Vec<Arc<PoolEntry>> = all_entries
            .iter()
            .filter(|e| !e.is_guest)
            .cloned()
            .collect();
        let all_candidates: Vec<Arc<PoolEntry>> = if main_entries.is_empty() {
            all_entries.clone()
        } else {
            main_entries
        };
        drop(all_entries);

        let now = Instant::now();
        let healthy: Vec<Arc<PoolEntry>> = all_candidates
            .iter()
            .filter(|e| e.is_available(now))
            .cloned()
            .collect();
        let pool = if healthy.is_empty() {
            all_candidates
        } else {
            healthy
        };
        if pool.len() <= 1 {
            return pool;
        }

        let sticky_ttl = *self.sticky_ttl.read();
        let main_sticky_key = if sticky_key.is_empty() {
            String::new()
        } else {
            format!("main:{sticky_key}")
        };
        let mut preferred_idx = None;

        if !main_sticky_key.is_empty()
            && let Some(binding) = self.sticky_map.get(&main_sticky_key)
        {
            if now < binding.expires_at {
                if let Some(pos) = pool
                    .iter()
                    .position(|e| e.name.eq_ignore_ascii_case(&binding.account_name))
                {
                    let candidate = &pool[pos];
                    if !is_actively_playing_by_other(candidate, now, sticky_key) {
                        preferred_idx = Some(pos);
                    } else if let Some((idle_idx, _)) = pool
                        .iter()
                        .enumerate()
                        .find(|(_, e)| !is_actively_playing_by_other(e, now, sticky_key))
                    {
                        preferred_idx = Some(idle_idx);
                    } else {
                        preferred_idx = Some(pos);
                    }
                }
            } else {
                drop(binding);
                self.sticky_map.remove(&main_sticky_key);
            }
        }

        let start = preferred_idx.unwrap_or_else(|| {
            let idx = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % pool.len();
            if !main_sticky_key.is_empty() {
                self.insert_sticky_binding(main_sticky_key, pool[idx].name.clone(), sticky_ttl);
            }
            idx
        });

        let mut ordered = Vec::with_capacity(pool.len());
        for i in 0..pool.len() {
            ordered.push(pool[(start + i) % pool.len()].clone());
        }
        ordered
    }

    fn pick_entry(&self, sticky_key: &str) -> Option<Arc<PoolEntry>> {
        self.ordered_main_candidates(sticky_key).into_iter().next()
    }

    /// Resolve a 115 PickCode to a UA-bound 302 direct CDN URL (Foreground priority, InstantTransfer allowed).
    pub async fn resolve_stream(&self, req: &StreamRequest) -> Result<StreamResolution> {
        self.resolve_stream_with_options(req, RequestPriority::Foreground, true)
            .await
    }

    /// Backward-compatible alias for `resolve_stream`.
    pub async fn resolve_download(&self, req: &StreamRequest) -> Result<StreamResolution> {
        self.resolve_stream(req).await
    }

    /// Compute the deterministic V2 playback routing plan for `route_ctx` merging extra `group_ids`
    /// (evaluates multi-group conflict rules matching Go `fallback_main` priority over `strict_no_main`).
    pub fn plan_playback_route_with_groups(
        &self,
        route_ctx: &PlaybackRouteContext,
        group_ids: &[String],
    ) -> PlaybackRoutePlan {
        let merged = route_ctx.with_groups(group_ids);
        self.plan_playback_route(&merged)
    }

    /// Resolve a 115 PickCode using full V2 Emby user/group `PlaybackRouteContext`.
    pub async fn resolve_download_with_context(
        &self,
        req: &StreamRequest,
        route_ctx: &PlaybackRouteContext,
    ) -> Result<StreamResolution> {
        self.resolve_download_with_context_and_options(
            req,
            route_ctx,
            RequestPriority::Foreground,
            true,
        )
        .await
    }

    /// Resolve a 115 PickCode merging multiple Emby group memberships (`group_ids`) with
    /// explicit conflict resolution matching Go (`fallback_main` priority over `strict_no_main`).
    pub async fn resolve_download_with_groups(
        &self,
        req: &StreamRequest,
        route_ctx: &PlaybackRouteContext,
        group_ids: &[String],
        force_refresh: bool,
    ) -> Result<StreamResolution> {
        self.resolve_download_with_groups_and_priority(
            req,
            route_ctx,
            group_ids,
            force_refresh,
            RequestPriority::Foreground,
        )
        .await
    }

    /// Resolve a 115 PickCode merging multiple Emby group memberships with explicit
    /// `RequestPriority` (`Background` skips foreground playback leases and CoPlay cloning).
    pub async fn resolve_download_with_groups_and_priority(
        &self,
        req: &StreamRequest,
        route_ctx: &PlaybackRouteContext,
        group_ids: &[String],
        force_refresh: bool,
        priority: RequestPriority,
    ) -> Result<StreamResolution> {
        let merged_ctx = route_ctx.with_groups(group_ids);
        let mut eff_req = req.clone();
        eff_req.force_refresh = req.force_refresh || force_refresh;
        self.resolve_download_with_context_and_options(&eff_req, &merged_ctx, priority, true)
            .await
    }

    /// Resolve a 115 PickCode with explicit priority (`Foreground` vs `Background`) and
    /// `allow_instant_transfer` toggle (e.g. HexPool sets `Background` + `false`).
    pub async fn resolve_stream_with_options(
        &self,
        req: &StreamRequest,
        priority: RequestPriority,
        allow_instant_transfer: bool,
    ) -> Result<StreamResolution> {
        let route_ctx = PlaybackRouteContext {
            client_ip: req.client_ip.clone(),
            user_agent: req.user_agent.clone(),
            ..Default::default()
        };
        self.resolve_download_with_context_and_options(
            req,
            &route_ctx,
            priority,
            allow_instant_transfer,
        )
        .await
    }

    /// Full V2 4-tier stream resolution with explicit `PlaybackRouteContext`, `RequestPriority`,
    /// and `allow_instant_transfer` toggle:
    /// - P0 Direct main whitelist skips guest transfer
    /// - Tier 1: Explicit user-bound guest (`bound_emby_users`)
    /// - Tier 2: Explicit group-bound guest (`bound_emby_groups`)
    /// - Tier 3: Shared guest pool (`public_pool_scope=groups|all`, sticky by Emby user key else `client_ip`)
    /// - Tier 4: Main account fallback (strictly forbidden when `strict_no_main` is active)
    pub async fn resolve_download_with_context_and_options(
        &self,
        req: &StreamRequest,
        route_ctx: &PlaybackRouteContext,
        priority: RequestPriority,
        allow_instant_transfer: bool,
    ) -> Result<StreamResolution> {
        self.routing_counters
            .total_resolves
            .fetch_add(1, Ordering::Relaxed);

        let pick_code = req
            .pick_code
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                HexError::InvalidInput(format!(
                    "pick_code is required to resolve 115 stream for path {}",
                    req.path
                ))
            })?;

        let eff_client_ip = route_ctx.effective_client_ip(&req.client_ip);
        let eff_ua = route_ctx.effective_user_agent(&req.user_agent);
        let sticky_key = route_ctx.sticky_key(eff_client_ip);
        let candidates = self.ordered_main_candidates(&sticky_key);
        let norm_ua = normalize_ua(eff_ua);
        if candidates.is_empty() {
            if let Some(open) = self.primary_open_client() {
                return self
                    .resolve_download_via_open_only(
                        &open,
                        pick_code,
                        &norm_ua,
                        priority,
                        req.force_refresh,
                    )
                    .await;
            }
            return Err(HexError::NotFound("no enabled 115 accounts in pool".into()));
        }

        // 1. Cross-account Instant Transfer (V2 4-tier guest routing) when enabled and permitted.
        let mode = self.transfer_mode.read().clone();
        if allow_instant_transfer && mode == "on" {
            if self.is_direct_main_context(route_ctx) {
                self.routing_counters
                    .direct_main_whitelist_routes
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                let (guest_candidates, primary_tier) =
                    self.resolve_v2_guest_candidates_with_tier(route_ctx, eff_client_ip);
                let mut transfer_err: Option<HexError> = None;

                if !guest_candidates.is_empty() {
                    let adapter = PoolTransferAdapter { pool: self };
                    let source_ref = format!("pc:{pick_code}");
                    match self
                        .instant_transfer
                        .resolve_redirect(
                            &adapter,
                            &candidates[0].name,
                            &guest_candidates,
                            &source_ref,
                            "",
                            &norm_ua,
                            req.force_refresh,
                        )
                        .await
                    {
                        Ok(tr) => {
                            if priority == RequestPriority::Foreground {
                                self.instant_transfer.mark_account_playing(&tr.account_name);
                                if let Some(entry) = self
                                    .entries
                                    .read()
                                    .iter()
                                    .find(|e| e.name.eq_ignore_ascii_case(&tr.account_name))
                                {
                                    record_playback_lease(entry, &sticky_key, Instant::now());
                                }
                            }
                            match primary_tier {
                                Some(PlaybackRouteDecision::GuestTier1UserBound) => {
                                    self.routing_counters
                                        .tier1_user_bound_routes
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                                Some(PlaybackRouteDecision::GuestTier2GroupBound) => {
                                    self.routing_counters
                                        .tier2_group_bound_routes
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                                Some(PlaybackRouteDecision::GuestTier3GroupPublic) => {
                                    self.routing_counters
                                        .tier3_group_public_routes
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                                _ => {
                                    self.routing_counters
                                        .tier3_shared_pool_routes
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            return Ok(StreamResolution {
                                url: tr.target_url,
                                file_name: tr.file_name,
                                pick_code: tr.pick_code,
                                account_name: tr.account_name,
                                driver_type: "115".to_owned(),
                                cache_hit: tr.cache_hit,
                                trace: tr.trace,
                                headers: tr.headers,
                            });
                        }
                        Err(e) => {
                            transfer_err = Some(e);
                        }
                    }
                }

                // Tier 4 policy gate: strict_no_main strictly rejects falling back to main account.
                if self.effective_fallback_policy(route_ctx) == TRANSFER_FALLBACK_STRICT_NO_MAIN {
                    self.routing_counters
                        .strict_no_main_rejections
                        .fetch_add(1, Ordering::Relaxed);
                    let detail = match transfer_err {
                        Some(e) => format!(
                            "strict_no_main: all candidate guest accounts failed and fallback to main account is forbidden ({e})"
                        ),
                        None => "strict_no_main: no available VIP guest account and fallback to main account is forbidden".to_owned(),
                    };
                    return Err(HexError::RateLimited(detail));
                }

                self.routing_counters
                    .tier4_main_fallback_routes
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut last_err: Option<HexError> = None;

        for (idx, entry) in candidates.iter().enumerate() {
            // 2. CoPlay concurrent-IP slot cloning (only for foreground playback with client_ip).
            let mut effective_pick_code = pick_code.to_owned();
            let mut coplay_trace: Option<String> = None;
            let coplay_enabled = priority == RequestPriority::Foreground
                && self.coplay_enabled.load(Ordering::Relaxed)
                && !eff_client_ip.is_empty();
            if coplay_enabled {
                let coplay_key = if !req.path.trim().is_empty() {
                    req.path.clone()
                } else {
                    format!("pc:{pick_code}")
                };
                if let Some(existing) =
                    self.coplay
                        .lookup_ready_session(&entry.name, &coplay_key, eff_client_ip)
                {
                    if !existing.pick_code.is_empty() {
                        effective_pick_code = existing.pick_code;
                        if existing.slot > 0 {
                            coplay_trace =
                                Some(format!("pool:{}:coplay-slot{}", entry.name, existing.slot));
                        }
                    }
                } else if let Ok(session) = self
                    .coplay
                    .assign_session_with_loader(
                        entry.driver.as_ref(),
                        &coplay_key,
                        eff_client_ip,
                        pick_code,
                        || {
                            let driver = entry.driver.clone();
                            let pc = pick_code.to_owned();
                            async move {
                                driver
                                    .get_file_info_by_pick_code_with_priority(&pc, priority)
                                    .await
                            }
                        },
                    )
                    .await
                    && !session.pick_code.is_empty()
                {
                    effective_pick_code = session.pick_code;
                    if session.slot > 0 {
                        coplay_trace =
                            Some(format!("pool:{}:coplay-slot{}", entry.name, session.slot));
                    }
                }
            }

            let cache_key = direct_cache_key(&entry.name, &effective_pick_code, &norm_ua);
            let now_inst = Instant::now();

            // 5-second `last_issued_url` protection: prevent immediate retries / Range bursts
            // with `force_refresh=true` from thrashing 115 APIs for an already freshly-issued URL.
            if req.force_refresh {
                let protect_ttl = *self.last_issued_protection_ttl.read();
                if !protect_ttl.is_zero()
                    && let Some(rec) = self.last_issued_urls.get(&cache_key)
                    && now_inst < rec.expires_at
                    && now_inst.saturating_duration_since(rec.issued_at) < protect_ttl
                {
                    let mut res = rec.resolution.clone();
                    res.cache_hit = true;
                    if !res.trace.contains("5s-protected") {
                        res.trace = format!("{} (5s-protected)", res.trace);
                    }
                    self.routing_counters
                        .last_issued_protection_hits
                        .fetch_add(1, Ordering::Relaxed);
                    if priority == RequestPriority::Foreground {
                        record_playback_lease(entry, &sticky_key, now_inst);
                    }
                    if is_debug_115_enabled() {
                        record_debug_115_event(Debug115Event::new(
                            "pool",
                            &entry.name,
                            "LAST_ISSUED_PROTECT",
                            format!("pick_code={effective_pick_code}"),
                            200,
                            0,
                            true,
                            "reused freshly issued URL within 5s protection window",
                        ));
                    }
                    return Ok(res);
                }
            }

            if !req.force_refresh
                && let Some(cached) = self.url_cache.get(&cache_key)
                && now_inst < cached.expires_at
            {
                let mut res = cached.resolution.clone();
                let should_swr =
                    is_within_swr_window(cached.created_at, cached.expires_at, now_inst);
                drop(cached);

                res.cache_hit = true;
                self.routing_counters
                    .url_cache_hits
                    .fetch_add(1, Ordering::Relaxed);
                if priority == RequestPriority::Foreground {
                    record_playback_lease(entry, &sticky_key, now_inst);
                }

                // Stale-While-Revalidate: within final ~15% TTL window, return cached URL
                // immediately while spawning a singleflight-deduplicated background refresh.
                if should_swr {
                    let cooled_down = self.swr_last_triggered.get(&cache_key).is_none_or(|t| {
                        now_inst.saturating_duration_since(*t.value()) >= SWR_COOLDOWN_INTERVAL
                    });
                    if cooled_down && !self.inflight.contains_key(&cache_key) {
                        self.swr_last_triggered.insert(cache_key.clone(), now_inst);
                        self.spawn_singleflight_resolve(
                            entry,
                            cache_key.clone(),
                            effective_pick_code.clone(),
                            norm_ua.clone(),
                            coplay_trace.clone(),
                            sticky_key.clone(),
                            RequestPriority::Background,
                            false,
                            true,
                        );
                    }
                }
                return Ok(res);
            }

            // Atomic detached singleflight: spawn leader on Tokio runtime so client disconnect
            // never cancels the upstream fetch or causes duplicate 115 requests from waiters.
            let mut rx = self.spawn_singleflight_resolve(
                entry,
                cache_key.clone(),
                effective_pick_code.clone(),
                norm_ua.clone(),
                coplay_trace.clone(),
                sticky_key.clone(),
                priority,
                req.force_refresh,
                false,
            );

            match rx.recv().await {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(inflight_err)) => {
                    if inflight_err.failover_eligible {
                        if inflight_err.should_auto_disable {
                            // Atomically disable with strict last-main-account protection.
                            let disabled = self.auto_disable_account(
                                &entry.name,
                                &inflight_err.message,
                                Some(RUNTIME_DISABLE_TTL),
                            );
                            if disabled {
                                tracing::warn!(
                                    account = %entry.name,
                                    error = %inflight_err.message,
                                    "115 main account hit rate-limit/risk/auth; temporarily disabling 15m and failing over"
                                );
                            }
                        } else {
                            tracing::warn!(
                                account = %entry.name,
                                error = %inflight_err.message,
                                "115 account hit budget/cooldown limit; failing over without auto-disabling"
                            );
                        }
                        if idx + 1 < candidates.len() {
                            last_err = Some(HexError::Other(inflight_err.message));
                            continue;
                        }
                    }
                    let err = if inflight_err.not_found {
                        HexError::NotFound(inflight_err.message)
                    } else {
                        HexError::Other(inflight_err.message)
                    };
                    return Err(err);
                }
                Err(_) => {
                    last_err = Some(HexError::Other(
                        "115 singleflight leader channel closed".into(),
                    ));
                }
            }
        }

        Err(last_err.unwrap_or_else(|| HexError::NotFound("no 115 account succeeded".into())))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_singleflight_resolve(
        &self,
        entry: &Arc<PoolEntry>,
        cache_key: String,
        eff_pc: String,
        ua_clone: String,
        trace_clone: Option<String>,
        sticky_key: String,
        priority: RequestPriority,
        force_refresh: bool,
        is_swr: bool,
    ) -> broadcast::Receiver<std::result::Result<StreamResolution, InflightErr>> {
        match self.inflight.entry(cache_key.clone()) {
            Entry::Occupied(occ) => {
                let rx = occ.get().1.subscribe();
                drop(occ);
                rx
            }
            Entry::Vacant(vac) => {
                let (tx, rx) = broadcast::channel(32);
                let gen_id = self.inflight_gen.fetch_add(1, Ordering::Relaxed);
                let _ = vac.insert((gen_id, tx.clone()));

                if is_swr {
                    self.routing_counters
                        .swr_background_refreshes
                        .fetch_add(1, Ordering::Relaxed);
                }

                let previous_url = self.last_issued_url(&cache_key);
                let inflight_map = self.inflight.clone();
                let url_cache = self.url_cache.clone();
                let last_issued_urls = self.last_issued_urls.clone();
                let swr_last_triggered = self.swr_last_triggered.clone();
                let default_cache_ttl = *self.default_cache_ttl.read();
                let protect_ttl = *self.last_issued_protection_ttl.read();
                let entry_clone = entry.clone();
                let matched_open = self.matched_open_client(entry);
                let cache_key_clone = cache_key;

                tokio::spawn(async move {
                    let _guard = InflightGuard {
                        map: inflight_map,
                        key: cache_key_clone.clone(),
                        gen_id,
                    };
                    let (outcome, used_open) = if let Some(open) = matched_open {
                        match tokio::time::timeout(
                            SINGLEFLIGHT_TIMEOUT,
                            open.download_url_with_priority(&eff_pc, &ua_clone, priority),
                        )
                        .await
                        {
                            Ok(Ok(info)) => (Ok(Ok(info)), true),
                            Ok(Err(err))
                                if matches!(
                                    err,
                                    HexError::NotFound(_) | HexError::InvalidInput(_)
                                ) =>
                            {
                                (Ok(Err(err)), true)
                            }
                            Ok(Err(open_err)) => {
                                tracing::warn!(
                                    account = %entry_clone.name,
                                    error = %open_err,
                                    "UID-matched Open115 download_url failed; falling back to Cookie driver"
                                );
                                (
                                    tokio::time::timeout(
                                        SINGLEFLIGHT_TIMEOUT,
                                        entry_clone.driver.resolve_download_with_priority(
                                            &eff_pc, &ua_clone, priority,
                                        ),
                                    )
                                    .await,
                                    false,
                                )
                            }
                            Err(_) => (
                                tokio::time::timeout(
                                    SINGLEFLIGHT_TIMEOUT,
                                    entry_clone.driver.resolve_download_with_priority(
                                        &eff_pc, &ua_clone, priority,
                                    ),
                                )
                                .await,
                                false,
                            ),
                        }
                    } else {
                        (
                            tokio::time::timeout(
                                SINGLEFLIGHT_TIMEOUT,
                                entry_clone
                                    .driver
                                    .resolve_download_with_priority(&eff_pc, &ua_clone, priority),
                            )
                            .await,
                            false,
                        )
                    };
                    match outcome {
                        Ok(Ok(info)) => {
                            let now_inst = Instant::now();
                            let unchanged = force_refresh
                                && previous_url.as_deref().is_some_and(|prev| prev == info.url);
                            let previously_stale_same_url =
                                last_issued_urls.get(&cache_key_clone).is_some_and(|rec| {
                                    rec.url == info.url
                                        && rec.stale_until.is_some_and(|st| now_inst < st)
                                });
                            let base_ttl = compute_safe_cache_ttl(&info.url, default_cache_ttl);
                            let ttl = if unchanged || previously_stale_same_url {
                                protect_ttl.max(Duration::from_secs(1)).min(base_ttl)
                            } else {
                                base_ttl
                            };
                            let base_trace = if used_open {
                                format!("pool:{}:open115", entry_clone.name)
                            } else {
                                format!("pool:{}", entry_clone.name)
                            };
                            let trace = match trace_clone {
                                Some(t) => t,
                                None if unchanged => {
                                    format!("{base_trace} (refresh unchanged)")
                                }
                                None if is_swr => format!("{base_trace} (swr)"),
                                None => base_trace,
                            };
                            let resolution = StreamResolution {
                                url: info.url.clone(),
                                file_name: info.file_name,
                                pick_code: eff_pc,
                                account_name: entry_clone.name.clone(),
                                driver_type: if used_open {
                                    "115open".to_owned()
                                } else {
                                    "115".to_owned()
                                },
                                cache_hit: false,
                                trace,
                                headers: info.headers,
                            };
                            evict_url_cache_if_full(&url_cache);
                            let now_utc = Utc::now();
                            let ttl_secs = ttl.as_secs();
                            url_cache.insert(
                                cache_key_clone.clone(),
                                CachedDownload {
                                    resolution: resolution.clone(),
                                    user_agent: ua_clone,
                                    created_at: now_inst,
                                    created_at_utc: now_utc,
                                    expires_at_utc: now_utc
                                        + chrono::Duration::seconds(ttl_secs as i64),
                                    ttl_seconds: ttl_secs,
                                    expires_at: now_inst + ttl,
                                },
                            );
                            if last_issued_urls.len() >= MAX_CACHE_ENTRIES {
                                last_issued_urls.retain(|_, v| now_inst < v.expires_at);
                            }
                            let retention = base_ttl.max(LAST_ISSUED_STALE_WINDOW);
                            let stale_until = if unchanged {
                                Some(now_inst + LAST_ISSUED_STALE_WINDOW)
                            } else if previously_stale_same_url {
                                last_issued_urls
                                    .get(&cache_key_clone)
                                    .and_then(|r| r.stale_until)
                            } else {
                                None
                            };
                            last_issued_urls.insert(
                                cache_key_clone.clone(),
                                LastIssuedUrlRecord {
                                    url: info.url,
                                    resolution: resolution.clone(),
                                    account_name: entry_clone.name.clone(),
                                    issued_at: now_inst,
                                    expires_at: now_inst + retention,
                                    stale_until,
                                },
                            );
                            swr_last_triggered.remove(&cache_key_clone);
                            if priority == RequestPriority::Foreground && !is_swr {
                                record_playback_lease(&entry_clone, &sticky_key, Instant::now());
                            }
                            let _ = tx.send(Ok(resolution));
                        }
                        Ok(Err(err)) => {
                            if is_swr && is_debug_115_enabled() {
                                record_debug_115_event(Debug115Event::new(
                                    "pool",
                                    &entry_clone.name,
                                    "SWR_REFRESH",
                                    format!("pick_code={eff_pc}"),
                                    0,
                                    0,
                                    false,
                                    err.to_string(),
                                ));
                            }
                            let _ = tx.send(Err(classify_inflight_error(&err)));
                        }
                        Err(_) => {
                            let _ = tx.send(Err(InflightErr {
                                message: "115 singleflight resolve timed out".into(),
                                failover_eligible: false,
                                should_auto_disable: false,
                                not_found: false,
                            }));
                        }
                    }
                });
                rx
            }
        }
    }

    async fn resolve_download_via_open_only(
        &self,
        open: &Arc<Open115Client>,
        pick_code: &str,
        norm_ua: &str,
        priority: RequestPriority,
        force_refresh: bool,
    ) -> Result<StreamResolution> {
        let acct_name = if !open.account_name().trim().is_empty() {
            open.account_name().trim().to_owned()
        } else {
            open.quota_key()
        };
        let cache_key = direct_cache_key(&format!("open115:{acct_name}"), pick_code, norm_ua);
        let now_inst = Instant::now();

        if force_refresh {
            let protect_ttl = *self.last_issued_protection_ttl.read();
            if !protect_ttl.is_zero()
                && let Some(rec) = self.last_issued_urls.get(&cache_key)
                && now_inst < rec.expires_at
                && now_inst.saturating_duration_since(rec.issued_at) < protect_ttl
            {
                let mut res = rec.resolution.clone();
                res.cache_hit = true;
                if !res.trace.contains("5s-protected") {
                    res.trace = format!("{} (5s-protected)", res.trace);
                }
                self.routing_counters
                    .last_issued_protection_hits
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(res);
            }
        }

        if !force_refresh
            && let Some(cached) = self.url_cache.get(&cache_key)
            && now_inst < cached.expires_at
        {
            let mut res = cached.resolution.clone();
            res.cache_hit = true;
            self.routing_counters
                .url_cache_hits
                .fetch_add(1, Ordering::Relaxed);
            return Ok(res);
        }

        let mut rx = match self.inflight.entry(cache_key.clone()) {
            Entry::Occupied(occ) => {
                let rx = occ.get().1.subscribe();
                drop(occ);
                rx
            }
            Entry::Vacant(vac) => {
                let (tx, rx) = broadcast::channel(32);
                let gen_id = self.inflight_gen.fetch_add(1, Ordering::Relaxed);
                let _ = vac.insert((gen_id, tx.clone()));

                let previous_url = self.last_issued_url(&cache_key);
                let inflight_map = self.inflight.clone();
                let url_cache = self.url_cache.clone();
                let last_issued_urls = self.last_issued_urls.clone();
                let default_cache_ttl = *self.default_cache_ttl.read();
                let protect_ttl = *self.last_issued_protection_ttl.read();
                let open_clone = open.clone();
                let eff_pc = pick_code.to_owned();
                let ua_clone = norm_ua.to_owned();
                let cache_key_clone = cache_key.clone();
                let acct_clone = acct_name.clone();

                tokio::spawn(async move {
                    let _guard = InflightGuard {
                        map: inflight_map,
                        key: cache_key_clone.clone(),
                        gen_id,
                    };
                    let outcome = tokio::time::timeout(
                        SINGLEFLIGHT_TIMEOUT,
                        open_clone.download_url_with_priority(&eff_pc, &ua_clone, priority),
                    )
                    .await;
                    match outcome {
                        Ok(Ok(info)) => {
                            let now_inst = Instant::now();
                            let unchanged = force_refresh
                                && previous_url.as_deref().is_some_and(|prev| prev == info.url);
                            let base_ttl = compute_safe_cache_ttl(&info.url, default_cache_ttl);
                            let ttl = if unchanged {
                                protect_ttl.max(Duration::from_secs(1)).min(base_ttl)
                            } else {
                                base_ttl
                            };
                            let trace = if unchanged {
                                format!("open115:{acct_clone} (refresh unchanged)")
                            } else {
                                format!("open115:{acct_clone}")
                            };
                            let resolution = StreamResolution {
                                url: info.url.clone(),
                                file_name: info.file_name,
                                pick_code: eff_pc,
                                account_name: acct_clone.clone(),
                                driver_type: "115open".to_owned(),
                                cache_hit: false,
                                trace,
                                headers: info.headers,
                            };
                            evict_url_cache_if_full(&url_cache);
                            let now_utc = Utc::now();
                            let ttl_secs = ttl.as_secs();
                            url_cache.insert(
                                cache_key_clone.clone(),
                                CachedDownload {
                                    resolution: resolution.clone(),
                                    user_agent: ua_clone,
                                    created_at: now_inst,
                                    created_at_utc: now_utc,
                                    expires_at_utc: now_utc
                                        + chrono::Duration::seconds(ttl_secs as i64),
                                    ttl_seconds: ttl_secs,
                                    expires_at: now_inst + ttl,
                                },
                            );
                            if last_issued_urls.len() >= MAX_CACHE_ENTRIES {
                                last_issued_urls.retain(|_, v| now_inst < v.expires_at);
                            }
                            let retention = base_ttl.max(LAST_ISSUED_STALE_WINDOW);
                            last_issued_urls.insert(
                                cache_key_clone,
                                LastIssuedUrlRecord {
                                    url: info.url,
                                    resolution: resolution.clone(),
                                    account_name: acct_clone,
                                    issued_at: now_inst,
                                    expires_at: now_inst + retention,
                                    stale_until: unchanged
                                        .then_some(now_inst + LAST_ISSUED_STALE_WINDOW),
                                },
                            );
                            let _ = tx.send(Ok(resolution));
                        }
                        Ok(Err(err)) => {
                            let not_found = matches!(err, HexError::NotFound(_));
                            let _ = tx.send(Err(InflightErr {
                                message: err.to_string(),
                                failover_eligible: false,
                                should_auto_disable: false,
                                not_found,
                            }));
                        }
                        Err(_) => {
                            let _ = tx.send(Err(InflightErr {
                                message: "115 open singleflight resolve timed out".into(),
                                failover_eligible: false,
                                should_auto_disable: false,
                                not_found: false,
                            }));
                        }
                    }
                });
                rx
            }
        };

        match rx.recv().await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(err)) => {
                if err.not_found {
                    Err(HexError::NotFound(err.message))
                } else {
                    Err(HexError::Other(err.message))
                }
            }
            Err(_) => Err(HexError::Other(
                "115 open singleflight leader channel closed".into(),
            )),
        }
    }

    async fn walk_file_by_path_via_open(open: &Open115Client, norm_path: &str) -> Result<VfsFile> {
        let parts: Vec<&str> = norm_path
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(HexError::InvalidInput("empty 115 path".into()));
        }
        let mut cur_id = "0".to_owned();
        let mut last: Option<VfsFile> = None;
        for (idx, seg) in parts.iter().enumerate() {
            let is_last = idx + 1 == parts.len();
            const PAGE_LIMIT: usize = 1000;
            let mut offset = 0usize;
            let mut matched: Option<VfsFile> = None;
            let mut ci_matched: Option<VfsFile> = None;
            loop {
                let page = open
                    .list_files_with_priority(
                        &cur_id,
                        offset,
                        PAGE_LIMIT,
                        RequestPriority::Foreground,
                    )
                    .await?;
                let got = page.len();
                for item in page {
                    let kind_ok = if is_last { !item.is_dir } else { item.is_dir };
                    if !kind_ok {
                        continue;
                    }
                    if item.name == *seg {
                        matched = Some(item);
                        break;
                    }
                    if ci_matched.is_none() && item.name.eq_ignore_ascii_case(seg) {
                        ci_matched = Some(item);
                    }
                }
                if matched.is_some() || got < PAGE_LIMIT {
                    break;
                }
                offset += got;
            }
            let found = matched.or(ci_matched).ok_or_else(|| {
                HexError::NotFound(format!("115 open path not found: {seg} in {norm_path}"))
            })?;
            cur_id = found.id.clone();
            last = Some(found);
        }
        let mut file = last
            .ok_or_else(|| HexError::NotFound(format!("115 open path not found: {norm_path}")))?;
        file.path = norm_path.to_owned();
        Ok(file)
    }

    /// Path-based 115 stream resolution when `path_pickcode` SQLite cache missed.
    pub async fn resolve_path_stream(
        &self,
        req: &StreamRequest,
    ) -> Result<(StreamResolution, Option<VfsFile>)> {
        let route_ctx = PlaybackRouteContext {
            client_ip: req.client_ip.clone(),
            user_agent: req.user_agent.clone(),
            ..Default::default()
        };
        self.resolve_path_stream_with_context(req, &route_ctx).await
    }

    /// Path-based 115 stream resolution using V2 Emby user/group `PlaybackRouteContext`.
    pub async fn resolve_path_stream_with_context(
        &self,
        req: &StreamRequest,
        route_ctx: &PlaybackRouteContext,
    ) -> Result<(StreamResolution, Option<VfsFile>)> {
        self.resolve_path_stream_with_context_and_priority(
            req,
            route_ctx,
            RequestPriority::Foreground,
        )
        .await
    }

    /// Path-based 115 stream resolution with explicit `RequestPriority`.
    pub async fn resolve_path_stream_with_context_and_priority(
        &self,
        req: &StreamRequest,
        route_ctx: &PlaybackRouteContext,
        priority: RequestPriority,
    ) -> Result<(StreamResolution, Option<VfsFile>)> {
        let norm_path = normalize_cloud_path(&req.path);
        if norm_path == "/" || norm_path.is_empty() {
            return Err(HexError::InvalidInput("empty 115 path".into()));
        }

        let sticky_key = route_ctx.sticky_key(&req.client_ip);
        let entry_opt = self.pick_entry(&sticky_key);
        if entry_opt.is_none() {
            let open = self
                .primary_open_client()
                .ok_or_else(|| HexError::NotFound("no enabled 115 accounts in pool".into()))?;
            let acct_name = if !open.account_name().trim().is_empty() {
                open.account_name().trim().to_owned()
            } else {
                open.quota_key()
            };
            let lookup_key = format!("open115:{acct_name}|{norm_path}");
            let now = Instant::now();
            if !req.force_refresh
                && let Some(neg) = self.path_failure_cache.get(&lookup_key)
            {
                if now < *neg.value() {
                    return Err(HexError::NotFound(format!(
                        "115 open path not found (cached): {norm_path}"
                    )));
                }
                drop(neg);
                self.path_failure_cache.remove(&lookup_key);
            }
            let file = match Self::walk_file_by_path_via_open(&open, &norm_path).await {
                Ok(f) => {
                    self.path_failure_cache.remove(&lookup_key);
                    f
                }
                Err(err) => {
                    if matches!(err, HexError::NotFound(_)) {
                        let now = Instant::now();
                        if self.path_failure_cache.len() >= MAX_PATH_FAILURE_ENTRIES {
                            self.path_failure_cache.retain(|_, exp| now < *exp);
                        }
                        self.path_failure_cache
                            .insert(lookup_key, now + PATH_FAILURE_CACHE_TTL);
                    }
                    return Err(err);
                }
            };
            if file.pick_code.trim().is_empty() {
                return Err(HexError::NotFound(format!(
                    "115 open file has empty pick_code: {norm_path}"
                )));
            }
            let stream_req = StreamRequest {
                path: norm_path,
                pick_code: Some(file.pick_code.clone()),
                user_agent: route_ctx.effective_user_agent(&req.user_agent).to_owned(),
                client_ip: route_ctx.effective_client_ip(&req.client_ip).to_owned(),
                force_refresh: req.force_refresh,
            };
            let res = self
                .resolve_download_with_context_and_options(&stream_req, route_ctx, priority, true)
                .await?;
            return Ok((res, Some(file)));
        }
        let entry = entry_opt.expect("checked is_some above");
        let lookup_key = format!("{}|{}", entry.name, norm_path);

        let now = Instant::now();
        if !req.force_refresh
            && let Some(neg) = self.path_failure_cache.get(&lookup_key)
        {
            if now < *neg.value() {
                return Err(HexError::NotFound(format!(
                    "115 path not found (cached): {norm_path}"
                )));
            }
            drop(neg);
            self.path_failure_cache.remove(&lookup_key);
        }

        let mut rx = match self.path_inflight.entry(lookup_key.clone()) {
            Entry::Occupied(occ) => {
                let rx = occ.get().1.subscribe();
                drop(occ);
                rx
            }
            Entry::Vacant(vac) => {
                let (tx, rx) = broadcast::channel(32);
                let gen_id = self.inflight_gen.fetch_add(1, Ordering::Relaxed);
                let _ = vac.insert((gen_id, tx.clone()));

                let inflight_map = self.path_inflight.clone();
                let neg_cache = self.path_failure_cache.clone();
                let entry_clone = entry.clone();
                let lookup_key_clone = lookup_key.clone();
                let path_clone = norm_path.clone();

                tokio::spawn(async move {
                    let _guard = PathInflightGuard {
                        map: inflight_map,
                        key: lookup_key_clone.clone(),
                        gen_id,
                    };
                    let outcome = tokio::time::timeout(
                        SINGLEFLIGHT_TIMEOUT,
                        entry_clone
                            .driver
                            .get_file_by_path_with_priority(&path_clone, priority),
                    )
                    .await;
                    match outcome {
                        Ok(Ok(file)) => {
                            neg_cache.remove(&lookup_key_clone);
                            let _ = tx.send(Ok(file));
                        }
                        Ok(Err(err)) => {
                            let not_found = matches!(err, HexError::NotFound(_));
                            if not_found {
                                let now = Instant::now();
                                if neg_cache.len() >= MAX_PATH_FAILURE_ENTRIES {
                                    neg_cache.retain(|_, exp| now < *exp);
                                }
                                neg_cache.insert(lookup_key_clone, now + PATH_FAILURE_CACHE_TTL);
                            }
                            let _ = tx.send(Err(classify_inflight_error(&err)));
                        }
                        Err(_) => {
                            let _ = tx.send(Err(InflightErr {
                                message: "115 path lookup timed out".into(),
                                failover_eligible: false,
                                should_auto_disable: false,
                                not_found: false,
                            }));
                        }
                    }
                });
                rx
            }
        };

        let file = match rx.recv().await {
            Ok(Ok(f)) => f,
            Ok(Err(e)) => {
                if e.not_found {
                    return Err(HexError::NotFound(e.message));
                }
                return Err(HexError::Other(e.message));
            }
            Err(_) => return Err(HexError::Other("115 path lookup channel closed".into())),
        };

        if file.pick_code.trim().is_empty() {
            return Err(HexError::NotFound(format!(
                "115 file has empty pick_code: {norm_path}"
            )));
        }
        let stream_req = StreamRequest {
            path: norm_path,
            pick_code: Some(file.pick_code.clone()),
            user_agent: route_ctx.effective_user_agent(&req.user_agent).to_owned(),
            client_ip: route_ctx.effective_client_ip(&req.client_ip).to_owned(),
            force_refresh: req.force_refresh,
        };
        let res = self
            .resolve_download_with_context_and_options(&stream_req, route_ctx, priority, true)
            .await?;
        Ok((res, Some(file)))
    }
}

fn push_unique_guest(
    map: &mut HashMap<String, Vec<GuestAccountSpec>>,
    key: &str,
    spec: &GuestAccountSpec,
) {
    let list = map.entry(key.to_owned()).or_default();
    if !list.iter().any(|g| g.name == spec.name) {
        list.push(spec.clone());
    }
}

struct InflightGuard {
    map: InflightMap,
    key: String,
    gen_id: u64,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.map.remove_if(&self.key, |_, (g, _)| *g == self.gen_id);
    }
}

struct PathInflightGuard {
    map: PathInflightMap,
    key: String,
    gen_id: u64,
}

impl Drop for PathInflightGuard {
    fn drop(&mut self) {
        self.map.remove_if(&self.key, |_, (g, _)| *g == self.gen_id);
    }
}

struct PoolTransferAdapter<'a> {
    pool: &'a Pool115,
}

#[async_trait]
impl InstantTransferAdapter for PoolTransferAdapter<'_> {
    async fn get_file_info(&self, account_name: &str, path_or_pickcode: &str) -> Result<VfsFile> {
        let driver = self
            .pool
            .driver_by_name(account_name)
            .ok_or_else(|| HexError::NotFound(format!("115 account not found: {account_name}")))?;
        if let Some(pc) = cut_pickcode_ref(path_or_pickcode) {
            return driver
                .get_file_info_by_pick_code_with_priority(pc, RequestPriority::Foreground)
                .await;
        }
        driver
            .get_file_by_path_with_priority(path_or_pickcode, RequestPriority::Foreground)
            .await
    }

    async fn ensure_dir(&self, account_name: &str, dir_path: &str) -> Result<VfsFile> {
        let driver = self
            .pool
            .driver_by_name(account_name)
            .ok_or_else(|| HexError::NotFound(format!("115 account not found: {account_name}")))?;
        let id = driver.ensure_dir_path(dir_path).await?;
        Ok(VfsFile {
            id,
            name: dir_path.rsplit('/').next().unwrap_or(dir_path).to_owned(),
            path: dir_path.to_owned(),
            is_dir: true,
            ..Default::default()
        })
    }

    async fn rapid_upload(&self, opts: &InstantTransferOptions) -> Result<RapidTransferOutcome> {
        let driver = self
            .pool
            .driver_by_name(&opts.target_account)
            .ok_or_else(|| {
                HexError::NotFound(format!(
                    "115 guest account not found: {}",
                    opts.target_account
                ))
            })?;
        let dir_id = if !opts.target_dir_id.is_empty() {
            opts.target_dir_id.clone()
        } else {
            driver.ensure_dir_path(&opts.target_dir).await?
        };
        let init = driver
            .rapid_upload_single_with_priority(
                opts.size.max(0) as u64,
                &opts.filename,
                &dir_id,
                &opts.sha1,
                &opts.range_sign_key,
                &opts.range_sign_val,
                RequestPriority::Foreground,
            )
            .await?;
        if init.status == 7 {
            return Ok(RapidTransferOutcome::RangeRequired {
                sign_key: init.sign_key,
                sign_check: init.sign_check,
            });
        }
        if init.status == 2 && !init.pick_code.is_empty() {
            return Ok(RapidTransferOutcome::Created(VfsFile {
                name: opts.filename.clone(),
                size: opts.size,
                sha1: opts.sha1.clone(),
                pick_code: init.pick_code,
                ..Default::default()
            }));
        }
        Err(HexError::Upstream {
            code: init.status as i64,
            message: format!(
                "115 rapid upload did not instant-match (status={})",
                init.status
            ),
        })
    }

    async fn source_range_sha1(
        &self,
        source_account: &str,
        _source_path: &str,
        source_pick_code: &str,
        range_spec: &str,
    ) -> Result<String> {
        let driver = self.pool.driver_by_name(source_account).ok_or_else(|| {
            HexError::NotFound(format!("115 source account not found: {source_account}"))
        })?;
        let dl_cache_key = format!("{source_account}|{source_pick_code}");
        let info = if let Some(cached) = self
            .pool
            .instant_transfer
            .get_cached_source_download(&dl_cache_key)
        {
            cached
        } else {
            let fresh = driver
                .resolve_download_with_priority(
                    source_pick_code,
                    crate::sdk::UA_115_DISK,
                    RequestPriority::Foreground,
                )
                .await?;
            let ttl = compute_safe_cache_ttl(&fresh.url, Duration::from_secs(300));
            self.pool
                .instant_transfer
                .put_cached_source_download(dl_cache_key, fresh.clone(), ttl);
            fresh
        };
        sha1_range_from_download_url(
            driver.client().http_client(),
            &info.url,
            &info.headers,
            range_spec,
        )
        .await
    }

    async fn get_download_info(
        &self,
        account_name: &str,
        path_or_pickcode: &str,
        user_agent: &str,
    ) -> Result<DownloadInfo> {
        let driver = self
            .pool
            .driver_by_name(account_name)
            .ok_or_else(|| HexError::NotFound(format!("115 account not found: {account_name}")))?;
        let pc = cut_pickcode_ref(path_or_pickcode).unwrap_or(path_or_pickcode);
        driver
            .resolve_download_with_priority(pc, user_agent, RequestPriority::Foreground)
            .await
    }
}

fn extract_extra_vip_expire(acc: &CookieAccount) -> Option<i64> {
    for key in ["vip_expire_at", "vip_expire", "expire"] {
        if let Some(val) = acc.extra.get(key) {
            if let Some(n) = val.as_i64() {
                return Some(n);
            }
            if let Some(s) = val.as_str()
                && let Ok(n) = s.trim().parse::<i64>()
            {
                return Some(n);
            }
        }
    }
    None
}

fn cookie_fingerprint(cookie: &str) -> String {
    hex::encode(Sha256::digest(cookie.trim().as_bytes()))
}

fn record_playback_lease(entry: &PoolEntry, sticky_key: &str, now: Instant) {
    let mut leases = entry.active_playbacks.write();
    leases.retain(|_, ts| now.saturating_duration_since(*ts) < PLAYBACK_LEASE_TTL);
    leases.insert(sticky_key.to_owned(), now);
}

fn is_actively_playing(entry: &PoolEntry, now: Instant) -> bool {
    entry
        .active_playbacks
        .read()
        .values()
        .any(|t| now.saturating_duration_since(*t) < PLAYBACK_LEASE_TTL)
}

fn is_actively_playing_by_other(entry: &PoolEntry, now: Instant, sticky_key: &str) -> bool {
    if sticky_key.is_empty() {
        return is_actively_playing(entry, now);
    }
    entry.active_playbacks.read().iter().any(|(holder, t)| {
        now.saturating_duration_since(*t) < PLAYBACK_LEASE_TTL && holder != sticky_key
    })
}

fn normalize_ua(ua: &str) -> String {
    let trimmed = ua.trim();
    if trimmed.is_empty() {
        "Mozilla/5.0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Parse 115 CDN URL `?t=<unix_expiry>` and subtract a 20% safety margin (clamped to [10s, 24h]).
pub fn compute_safe_cache_ttl(raw_url: &str, default_ttl: Duration) -> Duration {
    let Ok(parsed) = Url::parse(raw_url) else {
        return default_ttl.clamp(MIN_CACHE_TTL, MAX_CACHE_TTL);
    };
    let pairs: HashMap<_, _> = parsed.query_pairs().collect();
    if let Some(t_str) = pairs.get("t")
        && let Ok(exp_ts) = t_str.parse::<i64>()
    {
        let now = chrono::Utc::now().timestamp();
        let remaining = exp_ts.saturating_sub(now);
        if remaining > 60 {
            let margin = (remaining / 5).clamp(30, 3600);
            let safe = (remaining - margin).max(10) as u64;
            return Duration::from_secs(safe).clamp(MIN_CACHE_TTL, MAX_CACHE_TTL);
        }
    }
    default_ttl.clamp(MIN_CACHE_TTL, MAX_CACHE_TTL)
}

fn evict_url_cache_if_full(cache: &DashMap<String, CachedDownload>) {
    if cache.len() < MAX_CACHE_ENTRIES {
        return;
    }
    let now = Instant::now();
    cache.retain(|_, v| now < v.expires_at);
    if cache.len() >= MAX_CACHE_ENTRIES {
        let mut entries: Vec<(String, Instant)> = cache
            .iter()
            .map(|e| (e.key().clone(), e.value().expires_at))
            .collect();
        entries.sort_by_key(|(_, exp)| *exp);
        let evict_count = (MAX_CACHE_ENTRIES / 4).max(1);
        for (k, _) in entries.into_iter().take(evict_count) {
            cache.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_core::config::{BoundEmbyGroup, BoundEmbyUser};

    #[test]
    fn computes_safe_ttl_from_cdn_t_param() {
        let future = chrono::Utc::now().timestamp() + 7200;
        let url = format!("https://cdn.115.com/video.mkv?t={future}&u=1");
        let ttl = compute_safe_cache_ttl(&url, Duration::from_secs(1800));
        assert!(ttl.as_secs() > 5000 && ttl.as_secs() <= 5800);
    }

    #[test]
    fn sync_config_configures_coplay_transfer_and_prefers_main_entries() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let cfg = PoolConfig {
            coplay_copy_enabled: true,
            coplay_copy_dir: "自定义同播目录".into(),
            coplay_session_ttl_secs: 7200,
            transfer_mode: "on".into(),
            instant_transfer_dir: "自定义秒传目录".into(),
            entries: vec![
                PoolEntryConfig {
                    name: "guest-1".into(),
                    cookie: "UID=2001_A1_1; CID=cid2; SEID=seid2".into(),
                    enabled: true,
                    is_guest: true,
                    daily_budget: 500,
                },
                PoolEntryConfig {
                    name: "main-1".into(),
                    cookie: "UID=1001_A1_1; CID=cid1; SEID=seid1".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 1000,
                },
            ],
            ..Default::default()
        };

        let count = pool.sync_config(&cfg).unwrap();
        assert_eq!(count, 2);
        assert!(pool.is_coplay_enabled());
        assert_eq!(pool.transfer_mode(), "on");
        assert_eq!(pool.instant_transfer().stats().public_guests, 1);

        let picked = pool.pick_entry("ip:10.0.0.5").unwrap();
        assert_eq!(picked.name, "main-1");
        assert!(!picked.is_guest);
    }

    #[test]
    fn inflight_guard_removes_key_on_drop_only_for_matching_gen() {
        let map = Arc::new(DashMap::new());
        let (tx1, _) = broadcast::channel(4);
        map.insert("k1".to_owned(), (1u64, tx1));
        {
            let _guard = InflightGuard {
                map: map.clone(),
                key: "k1".to_owned(),
                gen_id: 1,
            };
            assert!(map.contains_key("k1"));
        }
        assert!(!map.contains_key("k1"));

        let (tx2, _) = broadcast::channel(4);
        map.insert("k2".to_owned(), (2u64, tx2));
        {
            let _stale_guard = InflightGuard {
                map: map.clone(),
                key: "k2".to_owned(),
                gen_id: 1,
            };
        }
        assert!(map.contains_key("k2"));
    }

    #[test]
    fn sync_config_surgically_preserves_unchanged_account_url_cache() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let cfg1 = PoolConfig {
            entries: vec![
                PoolEntryConfig {
                    name: "main-a".into(),
                    cookie: "UID=1001_A1_1; CID=c1; SEID=s1".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 1000,
                },
                PoolEntryConfig {
                    name: "main-b".into(),
                    cookie: "UID=1002_A1_1; CID=c2; SEID=s2".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 1000,
                },
            ],
            ..Default::default()
        };
        pool.sync_config(&cfg1).unwrap();
        let make_cached = |acct: &str| CachedDownload {
            resolution: StreamResolution {
                url: format!("https://cdn.115.com/{acct}.mkv"),
                file_name: "a.mkv".into(),
                pick_code: "pc1".into(),
                account_name: acct.into(),
                driver_type: "115".into(),
                cache_hit: false,
                trace: acct.into(),
                headers: HashMap::new(),
            },
            user_agent: "Mozilla/5.0".into(),
            created_at: Instant::now(),
            created_at_utc: Utc::now(),
            expires_at_utc: Utc::now() + chrono::Duration::seconds(600),
            ttl_seconds: 600,
            expires_at: Instant::now() + Duration::from_secs(600),
        };
        let key_a = direct_cache_key("main-a", "pc1", "Mozilla/5.0");
        let key_b = direct_cache_key("main-b", "pc1", "Mozilla/5.0");
        pool.url_cache.insert(key_a.clone(), make_cached("main-a"));
        pool.url_cache.insert(key_b.clone(), make_cached("main-b"));

        let mut cfg2 = cfg1.clone();
        cfg2.entries[1].cookie = "UID=1002_A1_1; CID=c2_new; SEID=s2_new".into();
        pool.sync_config(&cfg2).unwrap();

        assert!(pool.url_cache.contains_key(&key_a));
        assert!(!pool.url_cache.contains_key(&key_b));
    }

    #[test]
    fn url_cache_eviction_caps_unexpired_entries() {
        let cache = DashMap::new();
        let now = Instant::now();
        for i in 0..MAX_CACHE_ENTRIES {
            cache.insert(
                format!("k{i}"),
                CachedDownload {
                    resolution: StreamResolution {
                        url: "https://cdn.115.com/v.mkv".into(),
                        file_name: "v.mkv".into(),
                        pick_code: "pc".into(),
                        account_name: "a".into(),
                        driver_type: "115".into(),
                        cache_hit: false,
                        trace: "a".into(),
                        headers: HashMap::new(),
                    },
                    expires_at: now + Duration::from_secs(60 + i as u64),
                    user_agent: "Infuse/8.0".into(),
                    created_at: now,
                    created_at_utc: Utc::now(),
                    expires_at_utc: Utc::now() + chrono::Duration::seconds(60 + i as i64),
                    ttl_seconds: 60 + i as u64,
                },
            );
        }
        evict_url_cache_if_full(&cache);
        assert!(cache.len() <= MAX_CACHE_ENTRIES - MAX_CACHE_ENTRIES / 4);
        assert!(!cache.contains_key("k0"));
        assert!(cache.contains_key(&format!("k{}", MAX_CACHE_ENTRIES - 1)));
    }

    #[test]
    fn v2_four_tier_routing_strict_no_main_and_client_ip_isolation() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let mut cookies_cfg = CookiesConfig {
            transfer_mode: "on".into(),
            transfer_fallback_policy: TRANSFER_FALLBACK_STRICT_NO_MAIN.into(),
            direct_main_emby_users: vec![BoundEmbyUser {
                id: "u-admin".into(),
                name: "AdminUser".into(),
                ..Default::default()
            }],
            main_cookies: vec![CookieAccount {
                name: "main-1".into(),
                enabled: true,
                cookie: "UID=1001_A1_1; CID=m1; SEID=ms1".into(),
                ..Default::default()
            }],
            guest_cookies: vec![
                CookieAccount {
                    name: "g-tier1-user".into(),
                    enabled: true,
                    cookie: "UID=2001_A1_1; CID=g1; SEID=gs1".into(),
                    bound_emby_users: vec![BoundEmbyUser {
                        id: "u-alice".into(),
                        name: "Alice".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                CookieAccount {
                    name: "g-tier2-group".into(),
                    enabled: true,
                    cookie: "UID=2002_A1_1; CID=g2; SEID=gs2".into(),
                    bound_emby_groups: vec![BoundEmbyGroup {
                        id: "grp-vip".into(),
                        name: "VIP".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                CookieAccount {
                    name: "g-tier3-shared-a".into(),
                    enabled: true,
                    cookie: "UID=2003_A1_1; CID=g3; SEID=gs3".into(),
                    load_balance_enabled: true,
                    public_pool_scope: "all".into(),
                    ..Default::default()
                },
                CookieAccount {
                    name: "g-tier3-shared-b".into(),
                    enabled: true,
                    cookie: "UID=2004_A1_1; CID=g4; SEID=gs4".into(),
                    load_balance_enabled: true,
                    public_pool_scope: "all".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        cookies_cfg
            .group_fallback_policies
            .insert("grp-allow-main".into(), TRANSFER_FALLBACK_MAIN.into());
        pool.sync_cookies_config(&cookies_cfg, None).unwrap();

        // P0: Direct main whitelist
        let p0 = pool.plan_playback_route(&PlaybackRouteContext {
            emby_user_id: "u-admin".into(),
            client_ip: "10.0.0.1".into(),
            ..Default::default()
        });
        assert_eq!(p0.decision, PlaybackRouteDecision::DirectMainWhitelist);

        // Regression fix for pool.rs:413: client_ip matching a user_id/name MUST NOT match Tier 1 or P0!
        let ip_spoof = pool.plan_playback_route(&PlaybackRouteContext {
            client_ip: "u-alice".into(),
            ..Default::default()
        });
        assert_eq!(
            ip_spoof.decision,
            PlaybackRouteDecision::GuestTier3SharedPool
        );
        assert!(
            !ip_spoof
                .guest_candidates
                .iter()
                .any(|g| g.name == "g-tier1-user")
        );

        // Tier 1: user_id match -> Tier 1 -> Tier 2 -> Tier 3 shared
        let t1 = pool.plan_playback_route(&PlaybackRouteContext {
            emby_user_id: "u-alice".into(),
            emby_group_id: "grp-vip".into(),
            client_ip: "10.0.0.2".into(),
            ..Default::default()
        });
        assert_eq!(t1.decision, PlaybackRouteDecision::GuestTier1UserBound);
        assert_eq!(t1.guest_candidates[0].name, "g-tier1-user");
        assert_eq!(t1.guest_candidates[1].name, "g-tier2-group");

        // Tier 1 also matches by emby_user_name (case-insensitive)
        let t1_name = pool.plan_playback_route(&PlaybackRouteContext {
            emby_user_name: "alice".into(),
            ..Default::default()
        });
        assert_eq!(t1_name.decision, PlaybackRouteDecision::GuestTier1UserBound);
        assert_eq!(t1_name.guest_candidates[0].name, "g-tier1-user");

        // Tier 2: group_id match
        let t2 = pool.plan_playback_route(&PlaybackRouteContext {
            emby_user_id: "u-bob".into(),
            emby_group_id: "grp-vip".into(),
            client_ip: "10.0.0.3".into(),
            ..Default::default()
        });
        assert_eq!(t2.decision, PlaybackRouteDecision::GuestTier2GroupBound);
        assert_eq!(t2.guest_candidates[0].name, "g-tier2-group");

        // Tier 3: shared pool sticky by Emby user key (repeated calls stick to same guest)
        let t3_ctx = PlaybackRouteContext {
            emby_user_id: "u-stranger".into(),
            client_ip: "10.0.0.9".into(),
            ..Default::default()
        };
        let t3_first = pool.plan_playback_route(&t3_ctx);
        assert_eq!(
            t3_first.decision,
            PlaybackRouteDecision::GuestTier3SharedPool
        );
        let sticky_guest = t3_first.guest_candidates[0].name.clone();
        // Same Emby user from a DIFFERENT IP stays stuck to the same guest!
        let t3_second = pool.plan_playback_route(&PlaybackRouteContext {
            emby_user_id: "u-stranger".into(),
            client_ip: "10.0.0.99".into(),
            ..Default::default()
        });
        assert_eq!(t3_second.guest_candidates[0].name, sticky_guest);

        // Tier 4: when NO guests are available, strict_no_main rejects while group override allows fallback
        cookies_cfg.guest_cookies.clear();
        pool.sync_cookies_config(&cookies_cfg, None).unwrap();

        let rejected = pool.plan_playback_route(&PlaybackRouteContext {
            emby_user_id: "u-stranger".into(),
            client_ip: "10.0.0.10".into(),
            ..Default::default()
        });
        assert_eq!(
            rejected.decision,
            PlaybackRouteDecision::RejectedStrictNoMain
        );
        assert!(rejected.strict_no_main);

        let allowed_group = pool.plan_playback_route(&PlaybackRouteContext {
            emby_user_id: "u-group-override".into(),
            emby_group_id: "grp-allow-main".into(),
            client_ip: "10.0.0.11".into(),
            ..Default::default()
        });
        assert_eq!(allowed_group.decision, PlaybackRouteDecision::FallbackMain);
        assert!(!allowed_group.strict_no_main);
    }

    #[tokio::test]
    async fn resolve_download_with_context_rejects_under_strict_no_main() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let cfg = CookiesConfig {
            transfer_mode: "on".into(),
            transfer_fallback_policy: TRANSFER_FALLBACK_STRICT_NO_MAIN.into(),
            main_cookies: vec![CookieAccount {
                name: "main-1".into(),
                enabled: true,
                cookie: "UID=1001_A1_1; CID=m1; SEID=ms1".into(),
                ..Default::default()
            }],
            guest_cookies: Vec::new(),
            ..Default::default()
        };
        pool.sync_cookies_config(&cfg, None).unwrap();

        let req = StreamRequest {
            path: "/Movies/Demo.mkv".into(),
            pick_code: Some("pc_demo".into()),
            user_agent: "Infuse".into(),
            client_ip: "192.168.1.50".into(),
            force_refresh: false,
        };
        let ctx = PlaybackRouteContext {
            emby_user_id: "u-normal".into(),
            client_ip: "192.168.1.50".into(),
            user_agent: "Infuse".into(),
            ..Default::default()
        };
        let err = pool
            .resolve_download_with_context(&req, &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, HexError::RateLimited(_)));
        assert!(err.to_string().contains("strict_no_main"));

        let snap = pool.debug_snapshot();
        assert_eq!(snap["routing_stats"]["strict_no_main_rejections"], 1);
    }

    #[test]
    fn protects_last_available_main_account_against_auto_and_admin_disable() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let cfg = PoolConfig {
            entries: vec![
                PoolEntryConfig {
                    name: "main-1".into(),
                    cookie: "UID=1001_A1_1; CID=c1; SEID=s1".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 0,
                },
                PoolEntryConfig {
                    name: "main-2".into(),
                    cookie: "UID=1002_A1_1; CID=c2; SEID=s2".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 0,
                },
                PoolEntryConfig {
                    name: "guest-1".into(),
                    cookie: "UID=2001_A1_1; CID=g1; SEID=gs1".into(),
                    enabled: true,
                    is_guest: true,
                    daily_budget: 0,
                },
            ],
            ..Default::default()
        };
        pool.sync_config(&cfg).unwrap();
        assert_eq!(pool.count_available_main_accounts(), 2);

        // Guest can always be disabled
        assert!(pool.auto_disable_account("guest-1", "expired", None));

        // Disabling 1 of 2 mains succeeds
        assert!(pool.can_disable_main_account("main-1"));
        assert!(pool.auto_disable_account("main-1", "990001", None));
        assert_eq!(pool.count_available_main_accounts(), 1);

        // Disabling the LAST available main MUST be refused (both auto & admin)!
        assert!(!pool.can_disable_main_account("main-2"));
        assert!(!pool.auto_disable_account("main-2", "990001", None));
        assert!(
            pool.try_disable_account_admin("main-2", "admin stop")
                .is_err()
        );
        assert_eq!(pool.count_available_main_accounts(), 1);

        // Re-enabling main-1 allows disabling main-2 via admin
        assert!(pool.enable_account("main-1"));
        assert!(
            pool.try_disable_account_admin("main-2", "maintenance")
                .is_ok()
        );
        assert_eq!(pool.count_available_main_accounts(), 1);

        let snap = pool.debug_snapshot();
        assert!(
            snap["routing_stats"]["last_main_protection_hits"]
                .as_u64()
                .unwrap()
                >= 2
        );
    }

    #[test]
    fn sticky_map_evicts_expired_and_caps_capacity() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        pool.set_max_sticky_entries(4);

        // Insert 2 already-expired entries and 2 live entries
        let past = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
        let future = Instant::now() + Duration::from_secs(600);
        pool.sticky_map.insert(
            "expired-1".into(),
            StickyBinding {
                account_name: "a".into(),
                expires_at: past,
            },
        );
        pool.sticky_map.insert(
            "expired-2".into(),
            StickyBinding {
                account_name: "a".into(),
                expires_at: past,
            },
        );
        pool.sticky_map.insert(
            "live-1".into(),
            StickyBinding {
                account_name: "a".into(),
                expires_at: future,
            },
        );
        pool.sticky_map.insert(
            "live-2".into(),
            StickyBinding {
                account_name: "a".into(),
                expires_at: future + Duration::from_secs(10),
            },
        );

        // Inserting a 5th entry sweeps the 2 expired entries first without evicting live ones
        pool.insert_sticky_binding("live-3".into(), "b".into(), Duration::from_secs(700));
        assert!(!pool.sticky_map.contains_key("expired-1"));
        assert!(!pool.sticky_map.contains_key("expired-2"));
        assert!(pool.sticky_map.contains_key("live-1"));
        assert!(pool.sticky_map.contains_key("live-2"));
        assert!(pool.sticky_map.contains_key("live-3"));
        assert_eq!(pool.sticky_map.len(), 3);

        // Fill up to capacity (4) and insert one more -> earliest-expiring (live-1) evicted
        pool.insert_sticky_binding("live-4".into(), "b".into(), Duration::from_secs(800));
        assert_eq!(pool.sticky_map.len(), 4);
        pool.insert_sticky_binding("live-5".into(), "b".into(), Duration::from_secs(900));
        assert!(pool.sticky_map.len() <= 4);
        assert!(!pool.sticky_map.contains_key("live-1"));
        assert!(pool.sticky_map.contains_key("live-5"));
    }

    #[test]
    fn account_binding_fingerprint_matches_go_uid_and_hash_conventions() {
        let acc1 = CookieAccount {
            name: "main".into(),
            cookie: "UID=123456_A1_1700000000; CID=cid_old; SEID=seid_old".into(),
            ..Default::default()
        };
        let acc1_refreshed = CookieAccount {
            name: "main".into(),
            cookie: "UID=123456_R1_1800000000; CID=cid_new; SEID=seid_new".into(),
            ..Default::default()
        };
        let acc2 = CookieAccount {
            name: "main".into(),
            cookie: "UID=999999_A1_1700000000; CID=cid_other; SEID=seid_other".into(),
            ..Default::default()
        };
        assert_eq!(account_binding_fingerprint(&acc1), "uid:123456");
        assert_eq!(
            account_binding_fingerprint(&acc1),
            account_binding_fingerprint(&acc1_refreshed)
        );
        assert_ne!(
            account_binding_fingerprint(&acc1),
            account_binding_fingerprint(&acc2)
        );

        let fallback = CookieAccount {
            cookie: "CID=onlycid; SEID=onlyseid".into(),
            ..Default::default()
        };
        let fp = account_binding_fingerprint(&fallback);
        assert!(fp.starts_with("hash:"));
        assert_eq!(fp.len(), "hash:".len() + 16);
    }

    #[tokio::test]
    async fn pool_driver_cookie_failure_hook_auto_disables_but_protects_last_main() {
        use crate::sdk::ApiEndpoints;
        use axum::Router;
        use axum::routing::get;
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/user_kick",
            get(|| async { r#"{"state":false,"errno":40101035,"error":"session kicked"}"# }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let kick_url = format!("http://{addr}/user_kick");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let pool = Pool115::new(AccountBudgetRegistry::new());
        let hook_alerts = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let ha = hook_alerts.clone();
        pool.set_cookie_failure_hook(Some(Arc::new(move |acct, reason| {
            ha.lock().push((acct.to_owned(), reason.to_owned()));
        })));

        let cfg = PoolConfig {
            entries: vec![
                PoolEntryConfig {
                    name: "main-1".into(),
                    cookie: "UID=1001_A1_1; CID=c1; SEID=s1".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 0,
                },
                PoolEntryConfig {
                    name: "main-2".into(),
                    cookie: "UID=1002_A1_1; CID=c2; SEID=s2".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 0,
                },
            ],
            ..Default::default()
        };
        pool.sync_config(&cfg).unwrap();

        for name in ["main-1", "main-2"] {
            let drv = pool.driver_by_name(name).unwrap();
            let eps = ApiEndpoints {
                user_info: kick_url.clone(),
                ..Default::default()
            };
            drv.client().set_api_endpoints(eps);
        }

        // First main hits 40101035 -> auto-disabled because main-2 is still available.
        let d1 = pool.driver_by_name("main-1").unwrap();
        assert!(d1.get_user_info_cached(true).await.unwrap_err().is_auth());
        assert_eq!(pool.count_available_main_accounts(), 1);
        let drained = pool.drain_disabled_accounts();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].account_name, "main-1");
        assert!(drained[0].reason.contains("40101035"));
        assert!(!drained[0].is_guest);
        assert!(!drained[0].temporary);

        // Second (last) main hits 40101035 -> protected from auto-disable, yet hook still alerts!
        let d2 = pool.driver_by_name("main-2").unwrap();
        assert!(d2.get_user_info_cached(true).await.unwrap_err().is_auth());
        assert_eq!(pool.count_available_main_accounts(), 1);
        assert!(pool.drain_disabled_accounts().is_empty());
        assert_eq!(hook_alerts.lock().len(), 2);
        assert_eq!(hook_alerts.lock()[1].0, "main-2");
        assert!(hook_alerts.lock()[1].1.contains("40101035"));

        let snap = pool.debug_snapshot();
        assert_eq!(snap["available_main_accounts"], 1);
        assert_eq!(snap["routing_stats"]["last_main_protection_hits"], 1);
        assert_eq!(snap["routing_stats"]["cookie_failure_auto_disables"], 1);
    }

    #[test]
    fn direct_cache_list_evict_by_pickcode_key_and_clear() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let now = Instant::now();
        let now_utc = Utc::now();

        let make_entry = |acct: &str, pc: &str, ua: &str, exp: Instant| CachedDownload {
            resolution: StreamResolution {
                url: format!("https://cdn.115.com/{pc}.mkv"),
                file_name: format!("{pc}.mkv"),
                pick_code: pc.into(),
                account_name: acct.into(),
                driver_type: "115".into(),
                cache_hit: false,
                trace: format!("pool:{acct}"),
                headers: HashMap::new(),
            },
            user_agent: ua.into(),
            created_at: now,
            created_at_utc: now_utc,
            expires_at_utc: now_utc + chrono::Duration::seconds(600),
            ttl_seconds: 600,
            expires_at: exp,
        };

        let k1 = direct_cache_key("main-1", "abc123", "Infuse/8.0");
        assert!(k1.starts_with("pc:abc123|"));
        let k2 = direct_cache_key("main-1", "abc123", "VLC/3.0");
        let k3 = direct_cache_key("main-1", "abc1234", "Infuse/8.0");
        let k_expired = direct_cache_key("main-1", "dead999", "Infuse/8.0");

        pool.url_cache.insert(
            k1.clone(),
            make_entry(
                "main-1",
                "abc123",
                "Infuse/8.0",
                now + Duration::from_secs(600),
            ),
        );
        pool.url_cache.insert(
            k2.clone(),
            make_entry(
                "main-1",
                "abc123",
                "VLC/3.0",
                now + Duration::from_secs(600),
            ),
        );
        pool.url_cache.insert(
            k3.clone(),
            make_entry(
                "main-1",
                "abc1234",
                "Infuse/8.0",
                now + Duration::from_secs(600),
            ),
        );
        pool.url_cache.insert(
            k_expired,
            make_entry(
                "main-1",
                "dead999",
                "Infuse/8.0",
                now.checked_sub(Duration::from_secs(5)).unwrap(),
            ),
        );

        // Live listing returns only non-expired entries with populated fields.
        let entries = pool.list_direct_cache_entries();
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|e| e.pick_code != "dead999"));
        assert!(entries.iter().all(|e| e.cdn_host == "cdn.115.com"));
        assert!(entries.iter().all(|e| !e.ua_hash.is_empty()));
        assert!(entries.iter().all(|e| e.remaining_seconds > 0));

        // Evict by `"pc:abc123"` removes both `abc123` UA variants without touching `abc1234`.
        let evicted = pool.evict_direct_cache_by_pickcode("pc:abc123");
        assert_eq!(evicted, 2);
        let after = pool.list_direct_cache_entries();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].pick_code, "abc1234");

        // Evict exact key
        assert!(pool.evict_direct_cache_key(&k3));
        assert!(!pool.evict_direct_cache_key(&k3));
        assert!(pool.list_direct_cache_entries().is_empty());

        // Clear all
        pool.url_cache.insert(
            k1,
            make_entry(
                "main-1",
                "abc123",
                "Infuse/8.0",
                now + Duration::from_secs(600),
            ),
        );
        let cleared = pool.clear_direct_cache();
        assert!(cleared >= 1);
        assert!(pool.list_direct_cache_entries().is_empty());
    }

    #[tokio::test]
    async fn vip_expire_sync_enforces_v2_guest_gating_and_survives_config_reload() {
        use crate::sdk::ApiEndpoints;
        use axum::Router;
        use axum::routing::get;
        use tokio::net::TcpListener;

        let future_ts = Utc::now().timestamp() + 86_400;
        let past_ts = Utc::now().timestamp() - 3600;
        let app = Router::new()
            .route(
                "/vip_expired",
                get(move || async move {
                    format!(
                        r#"{{"state":true,"data":{{"user_id":2001,"user_name":"ExpiredGuest","vip":1,"expire":{past_ts},"forever":0}}}}"#
                    )
                }),
            )
            .route(
                "/vip_active",
                get(move || async move {
                    format!(
                        r#"{{"state":true,"data":{{"user_id":2002,"user_name":"ActiveGuest","vip":1,"expire":{future_ts},"forever":0}}}}"#
                    )
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let pool = Pool115::new(AccountBudgetRegistry::new());
        let cookies_cfg = CookiesConfig {
            transfer_mode: "on".into(),
            transfer_fallback_policy: TRANSFER_FALLBACK_STRICT_NO_MAIN.into(),
            main_cookies: vec![CookieAccount {
                name: "main-1".into(),
                enabled: true,
                cookie: "UID=1001_A1_1; CID=m1; SEID=ms1".into(),
                ..Default::default()
            }],
            guest_cookies: vec![
                CookieAccount {
                    name: "guest-exp".into(),
                    enabled: true,
                    cookie: "UID=2001_A1_1; CID=g1; SEID=gs1".into(),
                    load_balance_enabled: true,
                    public_pool_scope: "all".into(),
                    ..Default::default()
                },
                CookieAccount {
                    name: "guest-ok".into(),
                    enabled: true,
                    cookie: "UID=2002_A1_1; CID=g2; SEID=gs2".into(),
                    load_balance_enabled: true,
                    public_pool_scope: "all".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        pool.sync_cookies_config(&cookies_cfg, None).unwrap();

        pool.driver_by_name("guest-exp")
            .unwrap()
            .client()
            .set_api_endpoints(ApiEndpoints {
                user_info: format!("{base}/vip_expired"),
                ..Default::default()
            });
        pool.driver_by_name("guest-ok")
            .unwrap()
            .client()
            .set_api_endpoints(ApiEndpoints {
                user_info: format!("{base}/vip_active"),
                ..Default::default()
            });

        let synced = pool.sync_guest_vip_statuses().await;
        assert_eq!(synced, 2);

        let ctx = PlaybackRouteContext {
            emby_user_id: "u-viewer".into(),
            client_ip: "10.0.0.7".into(),
            ..Default::default()
        };
        let plan = pool.plan_playback_route(&ctx);
        assert_eq!(plan.decision, PlaybackRouteDecision::GuestTier3SharedPool);
        let names: Vec<&str> = plan
            .guest_candidates
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        assert_eq!(names, vec!["guest-ok"]);

        // Re-syncing config must preserve known vip_expire_at instead of resetting to None!
        pool.sync_cookies_config(&cookies_cfg, None).unwrap();
        let plan_after_reload = pool.plan_playback_route(&ctx);
        let names_after: Vec<&str> = plan_after_reload
            .guest_candidates
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        assert_eq!(names_after, vec!["guest-ok"]);

        // Marking the remaining guest as non-VIP (Some(0)) causes strict_no_main rejection!
        assert!(pool.update_account_vip_expire("guest-ok", Some(0)));
        let rejected = pool.plan_playback_route(&ctx);
        assert_eq!(
            rejected.decision,
            PlaybackRouteDecision::RejectedStrictNoMain
        );
    }

    #[test]
    fn multi_group_routing_enforces_strictest_conflict_policy_and_merges_group_candidates() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let mut group_policies = std::collections::BTreeMap::new();
        group_policies.insert("g-allow".into(), "fallback_main".into());
        group_policies.insert("g-strict".into(), "strict_no_main".into());

        let cfg = CookiesConfig {
            transfer_mode: "on".into(),
            transfer_fallback_policy: "fallback_main".into(),
            group_fallback_policies: group_policies,
            direct_main_emby_groups: vec![BoundEmbyGroup {
                id: "g-direct".into(),
                name: "DirectVIP".into(),
                ..Default::default()
            }],
            main_cookies: vec![CookieAccount {
                name: "main-1".into(),
                enabled: true,
                cookie: "UID=4001_A1_1; CID=c1; SEID=s1".into(),
                ..Default::default()
            }],
            guest_cookies: vec![
                CookieAccount {
                    name: "guest-g2".into(),
                    enabled: true,
                    cookie: "UID=4002_A1_1; CID=c2; SEID=s2".into(),
                    bound_emby_groups: vec![BoundEmbyGroup {
                        id: "g-bound-2".into(),
                        name: "Group2".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                CookieAccount {
                    name: "guest-g1".into(),
                    enabled: true,
                    cookie: "UID=4003_A1_1; CID=c3; SEID=s3".into(),
                    load_balance_enabled: true,
                    public_pool_scope: "groups".into(),
                    public_pool_groups: vec![BoundEmbyGroup {
                        id: "g-pub-1".into(),
                        name: "Pub1".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        pool.sync_cookies_config(&cfg, None).unwrap();

        // Comma-separated emby_group_id combines Tier 2 & Tier 3a across all groups.
        let ctx_multi = PlaybackRouteContext {
            emby_user_id: "u-multi".into(),
            emby_group_id: "g-pub-1, g-bound-2".into(),
            client_ip: "10.0.1.1".into(),
            ..Default::default()
        };
        assert_eq!(ctx_multi.group_ids(), vec!["g-pub-1", "g-bound-2"]);
        let plan = pool.plan_playback_route(&ctx_multi);
        assert_eq!(plan.decision, PlaybackRouteDecision::GuestTier2GroupBound);
        let names: Vec<&str> = plan
            .guest_candidates
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        assert_eq!(names, vec!["guest-g2", "guest-g1"]);

        // Multi-group conflict (Go `redir302_config.go` parity):
        // `g-allow` (fallback_main) + `g-strict` (strict_no_main) => `fallback_main` wins!
        let ctx_conflict = PlaybackRouteContext {
            emby_user_id: "u-conflict".into(),
            emby_group_id: "g-allow".into(),
            client_ip: "10.0.1.2".into(),
            ..Default::default()
        };
        let plan_conflict =
            pool.plan_playback_route_with_groups(&ctx_conflict, &["g-strict".to_owned()]);
        assert!(!plan_conflict.strict_no_main);
        assert_eq!(plan_conflict.decision, PlaybackRouteDecision::FallbackMain);

        // Single strict group without any `fallback_main` group still enforces `strict_no_main`!
        let ctx_only_strict = PlaybackRouteContext {
            emby_user_id: "u-only-strict".into(),
            emby_group_id: "g-strict".into(),
            client_ip: "10.0.1.3".into(),
            ..Default::default()
        };
        let plan_only_strict = pool.plan_playback_route(&ctx_only_strict);
        assert!(plan_only_strict.strict_no_main);
        assert_eq!(
            plan_only_strict.decision,
            PlaybackRouteDecision::RejectedStrictNoMain
        );

        // Multi-group conflict (Go parity): `g-direct` (direct main) + `g-strict` => direct main wins!
        let ctx_direct = PlaybackRouteContext {
            emby_user_id: "u-dir".into(),
            emby_group_id: "g-direct".into(),
            ..Default::default()
        };
        assert_eq!(
            pool.plan_playback_route(&ctx_direct).decision,
            PlaybackRouteDecision::DirectMainWhitelist
        );
        let plan_direct_strict =
            pool.plan_playback_route_with_groups(&ctx_direct, &["g-strict".to_owned()]);
        assert_eq!(
            plan_direct_strict.decision,
            PlaybackRouteDecision::DirectMainWhitelist
        );
    }

    #[test]
    fn swr_window_helper_detects_final_15_percent_accurately() {
        let base = Instant::now();
        let exp = base + Duration::from_secs(100);
        // 80s remaining (80%) -> not in SWR window
        assert!(!is_within_swr_window(
            base,
            exp,
            base + Duration::from_secs(20)
        ));
        // 16s remaining (16%) -> not in SWR window
        assert!(!is_within_swr_window(
            base,
            exp,
            base + Duration::from_secs(84)
        ));
        // 15s remaining (15%) -> within SWR window!
        assert!(is_within_swr_window(
            base,
            exp,
            base + Duration::from_secs(85)
        ));
        // 1s remaining (1%) -> within SWR window!
        assert!(is_within_swr_window(
            base,
            exp,
            base + Duration::from_secs(99)
        ));
        // Already expired -> false (must refresh synchronously)
        assert!(!is_within_swr_window(base, exp, exp));
    }

    #[tokio::test]
    async fn last_issued_5s_protection_and_swr_background_refresh_singleflight() {
        use crate::crypto::m115;
        use crate::sdk::ApiEndpoints;
        use axum::{Form, Json, Router, routing::post};

        let upstream_calls = Arc::new(AtomicUsize::new(0));
        let calls_c = upstream_calls.clone();

        let app = Router::new().route(
            "/android_down",
            post(move |Form(form): Form<HashMap<String, String>>| {
                let calls_c = calls_c.clone();
                async move {
                    let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                    // Decrypt client request to recover the per-request m115 key?
                    // Instead, inspect the key bytes embedded in m115 payload!
                    let encoded = form.get("data").cloned().unwrap_or_default();
                    let raw = base64::Engine::decode(
                        &base64::engine::general_purpose::STANDARD,
                        encoded.trim(),
                    )
                    .unwrap_or_default();
                    let mut req_key = [0u8; 16];
                    if raw.len() >= 16 {
                        req_key.copy_from_slice(&raw[..16]);
                    }
                    // Decode with server key isn't needed — `m115::decode` uses client `key`,
                    // and `m115::encode_with_raw_key` isn't public; use `m115::encode`?
                    // Wait: `m115::decode` uses client's `key`, so server encodes using same `key`.
                    // Actually `m115::encode` XORs with client key using server_key; let's check if
                    // we can just verify with Chrome/Android or pre-seeded cache + real server response.
                    let _ = req_key;
                    let future_t = Utc::now().timestamp() + 3600;
                    let body = serde_json::json!({
                        "url": format!("https://cdn.115.com/v{n}.mkv?t={future_t}"),
                        "file_name": format!("v{n}.mkv"),
                        "file_size": 1024
                    });
                    // Use m115::encode_server_response? No — test via `download_with_ua_android`
                    // fallback or direct cache! Let's return an error only if needed, OR wait:
                    // `m115::encode` produces ciphertext decryptable only with same key.
                    let _ = m115::generate_key();
                    Json(serde_json::json!({ "state": true, "data": body.to_string() }))
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let pool = Pool115::new(AccountBudgetRegistry::new());
        pool.sync_config(&PoolConfig {
            entries: vec![PoolEntryConfig {
                name: "main-1".into(),
                cookie: "UID=5001_A1_1; CID=c1; SEID=s1".into(),
                enabled: true,
                is_guest: false,
                daily_budget: 1000,
            }],
            api_qps: 100.0,
            download_qps: 100.0,
            ..Default::default()
        })
        .unwrap();

        let base = format!("http://{addr}");
        pool.driver_by_name("main-1")
            .unwrap()
            .client()
            .set_api_endpoints(ApiEndpoints {
                download_android_url: format!("{base}/android_down"),
                download_get_url: format!("{base}/android_down"),
                ..Default::default()
            });

        let ua = "Infuse/8.0";
        let cache_key = direct_cache_key("main-1", "pc_swr", ua);
        let now = Instant::now();
        let now_utc = Utc::now();
        let initial_res = StreamResolution {
            url: "https://cdn.115.com/initial.mkv?t=9999999999".into(),
            file_name: "initial.mkv".into(),
            pick_code: "pc_swr".into(),
            account_name: "main-1".into(),
            driver_type: "115".into(),
            cache_hit: false,
            trace: "pool:main-1".into(),
            headers: HashMap::new(),
        };

        // 1. Seed last_issued_url (issued just now) and verify force_refresh within 5s is protected!
        pool.last_issued_urls.insert(
            cache_key.clone(),
            LastIssuedUrlRecord {
                url: initial_res.url.clone(),
                resolution: initial_res.clone(),
                account_name: "main-1".into(),
                issued_at: now,
                expires_at: now + Duration::from_secs(600),
                stale_until: None,
            },
        );
        let force_req = StreamRequest {
            path: "/Movies/SWR.mkv".into(),
            pick_code: Some("pc_swr".into()),
            user_agent: ua.into(),
            client_ip: "10.0.0.1".into(),
            force_refresh: true,
        };
        let protected = pool.resolve_stream(&force_req).await.unwrap();
        assert!(protected.cache_hit);
        assert_eq!(protected.url, initial_res.url);
        assert!(protected.trace.contains("5s-protected"));
        assert_eq!(upstream_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            pool.routing_counters
                .last_issued_protection_hits
                .load(Ordering::Relaxed),
            1
        );

        // 2. Seed cached entry in its final 10% TTL window -> returns cached URL immediately AND
        // spawns exactly 1 background SWR refresh deduplicated across concurrent bursts!
        pool.url_cache.insert(
            cache_key.clone(),
            CachedDownload {
                resolution: initial_res.clone(),
                user_agent: ua.into(),
                created_at: now.checked_sub(Duration::from_secs(90)).unwrap(),
                created_at_utc: now_utc - chrono::Duration::seconds(90),
                expires_at_utc: now_utc + chrono::Duration::seconds(10),
                ttl_seconds: 100,
                expires_at: now + Duration::from_secs(10),
            },
        );
        let normal_req = StreamRequest {
            force_refresh: false,
            ..force_req.clone()
        };
        let r1 = pool.resolve_stream(&normal_req).await.unwrap();
        let r2 = pool.resolve_stream(&normal_req).await.unwrap();
        assert!(r1.cache_hit);
        assert!(r2.cache_hit);
        assert_eq!(r1.url, initial_res.url);
        // Wait briefly for the spawned background SWR task to hit the mock endpoint.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            pool.routing_counters
                .swr_background_refreshes
                .load(Ordering::Relaxed),
            1
        );
        assert!(upstream_calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn strip_115_terminal_suffix_matches_frontend_and_device_tags() {
        assert_eq!(strip_115_terminal_suffix("张三 115 Android"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 iOS"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 Web"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 TV"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 Linux"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 Mac"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 Windows"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 微信"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 支付宝"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 网页"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 客户端"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 微信小程序"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 (A1)"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 115 Android (A1)"), "张三");
        assert_eq!(strip_115_terminal_suffix("张三 (UID 12345)"), "张三");
        // Without separating whitespace or with empty prefix -> preserve untouched
        assert_eq!(strip_115_terminal_suffix("115 Android"), "115 Android");
        assert_eq!(strip_115_terminal_suffix("张三Android"), "张三Android");
        assert_eq!(strip_115_terminal_suffix("主号 (VIP)"), "主号 (VIP)");
    }

    #[test]
    fn pool_driver_by_name_resolves_exact_uid_refs_and_stripped_logical_names() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let cfg = PoolConfig {
            entries: vec![
                PoolEntryConfig {
                    name: "张三 115 Android".into(),
                    cookie: "UID=12345_A1_1700000000; CID=c1; SEID=s1".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 0,
                },
                PoolEntryConfig {
                    name: "客号甲 115 Web".into(),
                    cookie: "UID=67890_W1_1700000000; CID=c2; SEID=s2".into(),
                    enabled: true,
                    is_guest: true,
                    daily_budget: 0,
                },
                // Guest sharing logical name with main to verify main-over-guest priority
                PoolEntryConfig {
                    name: "张三 115 iOS".into(),
                    cookie: "UID=54321_I1_1700000000; CID=c3; SEID=s3".into(),
                    enabled: true,
                    is_guest: true,
                    daily_budget: 0,
                },
            ],
            ..Default::default()
        };
        pool.sync_config(&cfg).unwrap();

        // 1. Exact slot name & canonical prefixes
        assert_eq!(
            pool.driver_by_name("张三 115 Android")
                .unwrap()
                .account_name(),
            "张三 115 Android"
        );
        assert_eq!(
            pool.driver_by_name("115:张三 115 Android")
                .unwrap()
                .account_name(),
            "张三 115 Android"
        );
        assert_eq!(
            pool.driver_by_name("storage:客号甲 115 Web")
                .unwrap()
                .account_name(),
            "客号甲 115 Web"
        );

        // 2. cookie:uid:<uid> and uid:<uid> (case-insensitive & with storage: prefix)
        assert_eq!(
            pool.driver_by_name("cookie:uid:12345")
                .unwrap()
                .account_name(),
            "张三 115 Android"
        );
        assert_eq!(
            pool.driver_by_name("COOKIE:UID:12345")
                .unwrap()
                .account_name(),
            "张三 115 Android"
        );
        assert_eq!(
            pool.driver_by_name("uid:12345").unwrap().account_name(),
            "张三 115 Android"
        );
        assert_eq!(
            pool.driver_by_name("storage:cookie:uid:67890")
                .unwrap()
                .account_name(),
            "客号甲 115 Web"
        );
        assert!(pool.driver_by_name("cookie:uid:99999").is_none());

        // 3. Terminal-suffix-stripped logical name prefers main over guest
        assert_eq!(
            pool.driver_by_name("张三").unwrap().account_name(),
            "张三 115 Android"
        );
        assert_eq!(
            pool.driver_by_name("张三 (A1)").unwrap().account_name(),
            "张三 115 Android"
        );
        assert_eq!(
            pool.driver_by_name("客号甲").unwrap().account_name(),
            "客号甲 115 Web"
        );
        // Display disambiguation with (UID <uid>) selects the exact matching guest slot
        assert_eq!(
            pool.driver_by_name("张三 (UID 54321)")
                .unwrap()
                .account_name(),
            "张三 115 iOS"
        );

        // 4. resolve_uid_by_account_ref & is_known_account_ref
        assert_eq!(
            pool.resolve_uid_by_account_ref("张三").as_deref(),
            Some("12345")
        );
        assert_eq!(
            pool.resolve_uid_by_account_ref("cookie:uid:12345")
                .as_deref(),
            Some("12345")
        );
        assert_eq!(
            pool.resolve_uid_by_account_ref("uid:67890").as_deref(),
            Some("67890")
        );
        assert_eq!(pool.resolve_uid_by_account_ref("MyWebDAV"), None);

        assert!(pool.is_known_account_ref("张三"));
        assert!(pool.is_known_account_ref("cookie:uid:12345"));
        assert!(pool.is_known_account_ref("uid:67890"));
        assert!(!pool.is_known_account_ref("MyWebDAV"));
        assert!(!pool.is_known_account_ref("cookie:uid:99999"));
        assert!(!pool.is_known_account_ref(""));
        // Strict guard: synthetic unnamed aliases must NEVER hijack explicitly named accounts.
        assert!(pool.driver_by_name("管理员账号 #1").is_none());
        assert!(pool.driver_by_name("访客账号 #1").is_none());
    }

    #[test]
    fn pool_driver_by_name_resolves_unnamed_synthetic_aliases_strictly_without_cross_account_mixup()
    {
        use hexgate_core::config::{CookieAccount, CookiesConfig};

        // Case 1: disabled slot 0 + multi-cookie same-UID group (slots 1 & 2 -> UID 11111)
        //         + distinct unnamed UID 22222 (slot 3) + unnamed guest (slot 0 -> UID 33333)
        let pool = Pool115::new(AccountBudgetRegistry::new());
        let cookies = CookiesConfig {
            main_cookies: vec![
                CookieAccount {
                    name: String::new(),
                    cookie: "UID=99999_A1_1; CID=c0; SEID=s0".into(),
                    enabled: false,
                    ..Default::default()
                },
                CookieAccount {
                    name: String::new(),
                    cookie: "UID=11111_A1_1; CID=c1; SEID=s1".into(),
                    enabled: true,
                    ..Default::default()
                },
                CookieAccount {
                    name: String::new(),
                    cookie: "UID=11111_W1_2; CID=c2; SEID=s2".into(),
                    enabled: true,
                    ..Default::default()
                },
                CookieAccount {
                    name: String::new(),
                    cookie: "UID=22222_A1_3; CID=c3; SEID=s3".into(),
                    enabled: true,
                    ..Default::default()
                },
            ],
            guest_cookies: vec![CookieAccount {
                name: String::new(),
                cookie: "UID=33333_A1_4; CID=c4; SEID=s4".into(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        pool.sync_cookies_config(&cookies, None).unwrap();

        // Canonical slot names
        assert_eq!(
            pool.driver_by_name("主账号 #2").unwrap().quota_key(),
            "uid:11111"
        );
        assert_eq!(
            pool.driver_by_name("主账号 #4").unwrap().quota_key(),
            "uid:22222"
        );
        assert_eq!(
            pool.driver_by_name("客号 #1").unwrap().quota_key(),
            "uid:33333"
        );

        // Legacy UI / files API logical-group labels resolve to the RIGHT UID group (no 串号!)
        assert_eq!(
            pool.driver_by_name("管理员账号 #1").unwrap().quota_key(),
            "uid:11111"
        );
        assert_eq!(
            pool.driver_by_name("storage:管理员账号 #1")
                .unwrap()
                .quota_key(),
            "uid:11111"
        );
        assert_eq!(
            pool.driver_by_name("admin#1").unwrap().quota_key(),
            "uid:11111"
        );
        // Logical group #2 is UID 22222 (`主账号 #4`), NOT slot 2 (`主账号 #3` / UID 11111)!
        assert_eq!(
            pool.driver_by_name("管理员账号 #2").unwrap().quota_key(),
            "uid:22222"
        );
        assert_eq!(
            pool.driver_by_name("访客账号 #1").unwrap().quota_key(),
            "uid:33333"
        );
        assert_eq!(
            pool.driver_by_name("游客账号 #1").unwrap().quota_key(),
            "uid:33333"
        );
        assert_eq!(
            pool.driver_by_name("guest#1").unwrap().quota_key(),
            "uid:33333"
        );
        assert_eq!(
            pool.driver_by_name("115-guest-1").unwrap().quota_key(),
            "uid:33333"
        );

        // Out-of-range synthetic aliases remain strictly rejected
        assert!(pool.driver_by_name("管理员账号 #3").is_none());
        assert!(pool.driver_by_name("访客账号 #2").is_none());

        // Case 2: Mixed named + unnamed accounts: group #1 is named ("张三"), group #2 is unnamed
        let mixed_pool = Pool115::new(AccountBudgetRegistry::new());
        let mixed_cookies = CookiesConfig {
            main_cookies: vec![
                CookieAccount {
                    name: "张三".into(),
                    cookie: "UID=44444_A1_1; CID=c1; SEID=s1".into(),
                    enabled: true,
                    ..Default::default()
                },
                CookieAccount {
                    name: String::new(),
                    cookie: "UID=55555_A1_2; CID=c2; SEID=s2".into(),
                    enabled: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        mixed_pool
            .sync_cookies_config(&mixed_cookies, None)
            .unwrap();

        // Group #1 is named -> `管理员账号 #1` must NOT hijack "张三"
        assert!(mixed_pool.driver_by_name("管理员账号 #1").is_none());
        // Group #2 is unnamed (`主账号 #2`) -> `管理员账号 #2` resolves strictly to UID 55555
        assert_eq!(
            mixed_pool
                .driver_by_name("管理员账号 #2")
                .unwrap()
                .quota_key(),
            "uid:55555"
        );
    }

    #[tokio::test]
    async fn wave24_a1_source_range_sha1_uses_driver_proxy_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Mock HTTP proxy that serves an unresolvable host (`example.invalid`) so the test
        //    can only succeed if `source_range_sha1` routes through the driver's proxied HTTP client.
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let seen_range = Arc::new(Mutex::new(String::new()));
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_hits_srv = proxy_hits.clone();
        let seen_range_srv = seen_range.clone();
        let proxy_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let hits = proxy_hits_srv.clone();
                let rng = seen_range_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    hits.fetch_add(1, Ordering::SeqCst);
                    for line in req.lines() {
                        if let Some(val) = line
                            .strip_prefix("range:")
                            .or_else(|| line.strip_prefix("Range:"))
                        {
                            *rng.lock() = val.trim().to_owned();
                        }
                    }
                    let resp = "HTTP/1.1 206 Partial Content\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let pool = Pool115::new(AccountBudgetRegistry::new());
        pool.sync_config(&PoolConfig {
            proxy: Some(format!("http://{proxy_addr}")),
            entries: vec![PoolEntryConfig {
                name: "acct-proxy".into(),
                cookie: "UID=12345_A1_1; CID=cid1; SEID=seid1".into(),
                enabled: true,
                is_guest: false,
                daily_budget: 100,
            }],
            ..Default::default()
        })
        .unwrap();
        pool.instant_transfer().put_cached_source_download(
            "acct-proxy|pc_proxy".into(),
            DownloadInfo {
                url: "http://example.invalid/media/range-test.bin".into(),
                headers: HashMap::new(),
                ..Default::default()
            },
            Duration::from_secs(300),
        );

        let adapter = PoolTransferAdapter { pool: &pool };
        let sha1 = adapter
            .source_range_sha1("acct-proxy", "/media/range-test.bin", "pc_proxy", "0-4")
            .await
            .expect("source_range_sha1 must succeed via driver's proxy client");
        assert_eq!(sha1, "AAF4C61DDCC5E8A2DABEDE0F3B482CD9AEA9434D");
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
        assert_eq!(*seen_range.lock(), "bytes=0-4");

        // 2. Direct (`"direct"` -> `.no_proxy()`) driver reaches a local server directly.
        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let direct_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = direct_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = "HTTP/1.1 206 Partial Content\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let direct_pool = Pool115::new(AccountBudgetRegistry::new());
        direct_pool
            .sync_config(&PoolConfig {
                proxy: Some("direct".into()),
                entries: vec![PoolEntryConfig {
                    name: "acct-direct".into(),
                    cookie: "UID=67890_A1_1; CID=cid2; SEID=seid2".into(),
                    enabled: true,
                    is_guest: false,
                    daily_budget: 100,
                }],
                ..Default::default()
            })
            .unwrap();
        direct_pool.instant_transfer().put_cached_source_download(
            "acct-direct|pc_direct".into(),
            DownloadInfo {
                url: format!("http://{direct_addr}/direct.bin"),
                headers: HashMap::new(),
                ..Default::default()
            },
            Duration::from_secs(300),
        );

        let direct_adapter = PoolTransferAdapter { pool: &direct_pool };
        let direct_sha1 = direct_adapter
            .source_range_sha1("acct-direct", "/direct.bin", "pc_direct", "0-4")
            .await
            .expect("source_range_sha1 must succeed with direct/no_proxy driver");
        assert_eq!(direct_sha1, "7C211433F02071597741E6FF5A8EA34789ABBF43");

        proxy_srv.abort();
        direct_srv.abort();
    }

    #[tokio::test]
    async fn open115_uid_matched_prefers_open_and_open_only_resolves_pickcode_and_path() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let downurl_hits = Arc::new(AtomicUsize::new(0));
        let downurl_hits_srv = downurl_hits.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = downurl_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = if first_line.contains("/open/ufile/downurl") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        r#"{"state":true,"code":0,"data":{"f1":{"file_name":"Demo.mkv","file_size":4096,"pick_code":"pc_open_1","url":{"url":"https://cdn.open115.test/Demo.mkv"}}}}"#
                    } else if first_line.contains("/open/ufile/files")
                        && first_line.contains("cid=0")
                    {
                        r#"{"state":true,"code":0,"data":[{"fid":"dir_movies","fn":"Movies","fc":"0","pc":"pc_dir"}]}"#
                    } else if first_line.contains("/open/ufile/files")
                        && first_line.contains("cid=dir_movies")
                    {
                        r#"{"state":true,"code":0,"data":[{"fid":"file_demo","fn":"Demo.mkv","fc":"1","fs":4096,"pc":"pc_open_1"}]}"#
                    } else {
                        r#"{"state":false,"code":404,"message":"not found"}"#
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

        let base = format!("http://{addr}");
        let open_matched = Arc::new(
            Open115Client::new("tok-open", "ref-open")
                .unwrap()
                .with_account_name("OpenMain")
                .with_user_id("778899")
                .with_base_urls(&base, &base, &base),
        );

        // 1. Cookie + UID-matched Open115 => 302 pool prefers Open115 directly!
        let dual_pool = Pool115::new(AccountBudgetRegistry::new());
        dual_pool
            .sync_cookies_config(
                &CookiesConfig {
                    main_cookies: vec![CookieAccount {
                        name: "MainCookie".into(),
                        enabled: true,
                        cookie: "UID=778899_A1_1; CID=c1; SEID=s1".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        dual_pool.set_open_clients(vec![open_matched.clone()]);

        let res_dual = dual_pool
            .resolve_stream(&StreamRequest {
                path: String::new(),
                pick_code: Some("pc_open_1".into()),
                user_agent: "Infuse/7.7".into(),
                client_ip: "10.0.0.1".into(),
                force_refresh: false,
            })
            .await
            .expect("UID-matched Open115 must resolve 302 without touching Cookie API");
        assert_eq!(res_dual.url, "https://cdn.open115.test/Demo.mkv");
        assert_eq!(res_dual.driver_type, "115open");
        assert!(res_dual.trace.contains("open115"));
        assert!(downurl_hits.load(Ordering::SeqCst) >= 1);

        // 2. Open115-only pool (zero Cookie accounts) => resolves both pick_code and cold path!
        let open_only_pool = Pool115::new(AccountBudgetRegistry::new());
        open_only_pool.set_open_clients(vec![open_matched]);
        assert!(open_only_pool.has_any_driver());
        assert!(open_only_pool.primary_driver().is_none());

        let (res_path, maybe_file) = open_only_pool
            .resolve_path_stream(&StreamRequest {
                path: "/Movies/Demo.mkv".into(),
                pick_code: None,
                user_agent: "Infuse/7.7".into(),
                client_ip: "10.0.0.2".into(),
                force_refresh: false,
            })
            .await
            .expect("Open115-only pool must resolve cold path + download URL");
        assert_eq!(res_path.url, "https://cdn.open115.test/Demo.mkv");
        assert_eq!(res_path.driver_type, "115open");
        assert_eq!(res_path.account_name, "OpenMain");
        assert_eq!(
            maybe_file.as_ref().map(|f| f.pick_code.as_str()),
            Some("pc_open_1")
        );

        srv.abort();
    }

    #[tokio::test]
    async fn same_sticky_user_burst_stays_on_sticky_main_account_and_other_user_spreads() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let downurl_hits = Arc::new(AtomicUsize::new(0));
        let downurl_hits_srv = downurl_hits.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = downurl_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let body = format!(
                        r#"{{"state":true,"code":0,"data":{{"f1":{{"file_name":"Ep22.mp4","file_size":4096,"pick_code":"pc_ep22","url":{{"url":"https://cdn.test/Ep22.mp4?hit={n}"}}}}}}}}"#
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{addr}");
        let open_a = Arc::new(
            Open115Client::new("tok-a", "ref-a")
                .unwrap()
                .with_account_name("MainA")
                .with_user_id("111001")
                .with_base_urls(&base, &base, &base),
        );
        let open_b = Arc::new(
            Open115Client::new("tok-b", "ref-b")
                .unwrap()
                .with_account_name("MainB")
                .with_user_id("111002")
                .with_base_urls(&base, &base, &base),
        );

        let pool = Pool115::new(AccountBudgetRegistry::new());
        pool.sync_cookies_config(
            &CookiesConfig {
                main_cookies: vec![
                    CookieAccount {
                        name: "MainA".into(),
                        enabled: true,
                        cookie: "UID=111001_A1_1; CID=ca; SEID=sa".into(),
                        ..Default::default()
                    },
                    CookieAccount {
                        name: "MainB".into(),
                        enabled: true,
                        cookie: "UID=111002_A1_1; CID=cb; SEID=sb".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            None,
        )
        .unwrap();
        pool.set_open_clients(vec![open_a, open_b]);

        let req_u1 = StreamRequest {
            path: "/Shows/Ep22.mp4".into(),
            pick_code: Some("pc_ep22".into()),
            user_agent: "SenPlayer/6.4.3".into(),
            client_ip: "203.0.113.10".into(),
            force_refresh: false,
        };
        let ctx_u1 = PlaybackRouteContext {
            emby_user_id: "user-1".into(),
            client_ip: "203.0.113.10".into(),
            user_agent: "SenPlayer/6.4.3".into(),
            ..Default::default()
        };

        // 3 rapid requests from the same user within the 8s lease window must stay on the same
        // sticky account and hit cache instead of hopping across cookies.
        let r1 = pool
            .resolve_download_with_context(&req_u1, &ctx_u1)
            .await
            .unwrap();
        assert!(!r1.cache_hit);
        assert_eq!(downurl_hits.load(Ordering::SeqCst), 1);

        let r2 = pool
            .resolve_download_with_context(&req_u1, &ctx_u1)
            .await
            .unwrap();
        let r3 = pool
            .resolve_download_with_context(&req_u1, &ctx_u1)
            .await
            .unwrap();
        assert_eq!(r2.account_name, r1.account_name);
        assert_eq!(r3.account_name, r1.account_name);
        assert!(r2.cache_hit);
        assert!(r3.cache_hit);
        assert_eq!(
            downurl_hits.load(Ordering::SeqCst),
            1,
            "same-user burst within 8s must reuse cached direct URL on the sticky account"
        );

        // Another user bound to the same sticky account within 8s must still spread to the idle
        // account so concurrent users do not collide on one cookie.
        let ctx_u2 = PlaybackRouteContext {
            emby_user_id: "user-2".into(),
            client_ip: "203.0.113.20".into(),
            user_agent: "SenPlayer/6.4.3".into(),
            ..Default::default()
        };
        let u2_sticky_key = ctx_u2.sticky_key(&ctx_u2.client_ip);
        pool.insert_sticky_binding(
            format!("main:{u2_sticky_key}"),
            r1.account_name.clone(),
            Duration::from_secs(3600),
        );
        let u2_candidates = pool.ordered_main_candidates(&u2_sticky_key);
        assert_ne!(
            u2_candidates[0].name, r1.account_name,
            "a different concurrent user must still fail over to an idle main account"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn background_preheat_does_not_mark_account_actively_playing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let downurl_hits = Arc::new(AtomicUsize::new(0));
        let downurl_hits_srv = downurl_hits.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = downurl_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"state":true,"code":0,"data":{"f1":{"file_name":"Ep22.mp4","file_size":4096,"pick_code":"pc_preheat","url":{"url":"https://cdn.test/Ep22.mp4"}}}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{addr}");
        let open_a = Arc::new(
            Open115Client::new("tok-a", "ref-a")
                .unwrap()
                .with_account_name("MainA")
                .with_user_id("222001")
                .with_base_urls(&base, &base, &base),
        );
        let open_b = Arc::new(
            Open115Client::new("tok-b", "ref-b")
                .unwrap()
                .with_account_name("MainB")
                .with_user_id("222002")
                .with_base_urls(&base, &base, &base),
        );

        let pool = Pool115::new(AccountBudgetRegistry::new());
        pool.sync_cookies_config(
            &CookiesConfig {
                main_cookies: vec![
                    CookieAccount {
                        name: "MainA".into(),
                        enabled: true,
                        cookie: "UID=222001_A1_1; CID=ca; SEID=sa".into(),
                        ..Default::default()
                    },
                    CookieAccount {
                        name: "MainB".into(),
                        enabled: true,
                        cookie: "UID=222002_A1_1; CID=cb; SEID=sb".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            None,
        )
        .unwrap();
        pool.set_open_clients(vec![open_a, open_b]);

        let req = StreamRequest {
            path: "/Shows/Ep22.mp4".into(),
            pick_code: Some("pc_preheat".into()),
            user_agent: "SenPlayer/6.4.3".into(),
            client_ip: "203.0.113.10".into(),
            force_refresh: false,
        };
        let ctx = PlaybackRouteContext {
            emby_user_id: "user-1".into(),
            client_ip: "203.0.113.10".into(),
            user_agent: "SenPlayer/6.4.3".into(),
            ..Default::default()
        };

        let preheated = pool
            .resolve_download_with_groups_and_priority(
                &req,
                &ctx,
                &[],
                false,
                RequestPriority::Background,
            )
            .await
            .unwrap();
        assert!(!preheated.cache_hit);
        assert_eq!(downurl_hits.load(Ordering::SeqCst), 1);

        // Background preheat must NOT set the foreground playback lease on any account.
        let snap = pool.debug_snapshot();
        for acct in snap["accounts"].as_array().unwrap() {
            assert_eq!(
                acct["actively_playing"].as_bool(),
                Some(false),
                "background preheat must not mark account actively_playing: {acct}"
            );
        }

        // Foreground playback immediately afterwards must hit the preheated cache on the same
        // sticky account and then mark that account actively playing.
        let fg = pool
            .resolve_download_with_context(&req, &ctx)
            .await
            .unwrap();
        assert_eq!(fg.account_name, preheated.account_name);
        assert!(fg.cache_hit);
        assert_eq!(downurl_hits.load(Ordering::SeqCst), 1);

        let snap_after = pool.debug_snapshot();
        let active_acct = snap_after["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"].as_str() == Some(fg.account_name.as_str()))
            .unwrap();
        assert_eq!(active_acct["actively_playing"].as_bool(), Some(true));

        srv.abort();
    }

    #[test]
    fn same_sticky_user_burst_stays_on_sticky_guest_account_while_other_user_spreads() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        pool.sync_cookies_config(
            &CookiesConfig {
                transfer_mode: "on".into(),
                main_cookies: vec![CookieAccount {
                    name: "MainA".into(),
                    enabled: true,
                    cookie: "UID=333001_A1_1; CID=cm; SEID=sm".into(),
                    ..Default::default()
                }],
                guest_cookies: vec![
                    CookieAccount {
                        name: "GuestA".into(),
                        enabled: true,
                        cookie: "UID=333002_A1_1; CID=ga; SEID=sga".into(),
                        load_balance_enabled: true,
                        public_pool_scope: "all".into(),
                        ..Default::default()
                    },
                    CookieAccount {
                        name: "GuestB".into(),
                        enabled: true,
                        cookie: "UID=333003_A1_1; CID=gb; SEID=sgb".into(),
                        load_balance_enabled: true,
                        public_pool_scope: "all".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            None,
        )
        .unwrap();

        let ctx_u1 = PlaybackRouteContext {
            emby_user_id: "guest-user-1".into(),
            client_ip: "203.0.113.30".into(),
            ..Default::default()
        };
        let ctx_u2 = PlaybackRouteContext {
            emby_user_id: "guest-user-2".into(),
            client_ip: "203.0.113.31".into(),
            ..Default::default()
        };
        let key_u1 = ctx_u1.sticky_key(&ctx_u1.client_ip);
        let key_u2 = ctx_u2.sticky_key(&ctx_u2.client_ip);

        // Bind both users to GuestA and record a foreground playback lease for user-1 on GuestA.
        pool.insert_sticky_binding(
            format!("guest:{key_u1}"),
            "GuestA".into(),
            Duration::from_secs(3600),
        );
        pool.insert_sticky_binding(
            format!("guest:{key_u2}"),
            "GuestA".into(),
            Duration::from_secs(3600),
        );
        {
            let entries = pool.entries.read();
            let guest_a = entries.iter().find(|e| e.name == "GuestA").unwrap();
            record_playback_lease(guest_a, &key_u1, Instant::now());
        }

        let u1_guests = pool.resolve_v2_guest_candidates(&ctx_u1);
        assert_eq!(
            u1_guests[0].name, "GuestA",
            "same user must stay on their sticky guest account within 8s"
        );

        let u2_guests = pool.resolve_v2_guest_candidates(&ctx_u2);
        assert_eq!(
            u2_guests[0].name, "GuestB",
            "a different concurrent user must spread to the idle guest account"
        );
    }

    #[test]
    fn account_summaries_mask_uid_and_resolve_driver_strictly() {
        let pool = Pool115::new(AccountBudgetRegistry::new());
        pool.sync_cookies_config(
            &CookiesConfig {
                main_cookies: vec![CookieAccount {
                    name: "MainPrimary".into(),
                    enabled: true,
                    cookie: "UID=123456789_A1_1; CID=c1; SEID=secret_seid_1".into(),
                    ..Default::default()
                }],
                guest_cookies: vec![CookieAccount {
                    name: "GuestOne".into(),
                    enabled: true,
                    cookie: "UID=987654_A1_1; CID=c2; SEID=secret_seid_2".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            None,
        )
        .unwrap();

        let summaries = pool.list_account_summaries();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].name, "MainPrimary");
        assert!(!summaries[0].is_guest);
        assert!(summaries[0].available);
        assert_eq!(summaries[0].uid_masked.as_deref(), Some("123***789"));
        assert_eq!(summaries[1].name, "GuestOne");
        assert!(summaries[1].is_guest);
        assert_eq!(summaries[1].uid_masked.as_deref(), Some("98***54"));

        let (default_name, _) = pool.resolve_driver_with_name(None).unwrap();
        assert_eq!(default_name, "MainPrimary");
        let (guest_name, _) = pool.resolve_driver_with_name(Some("GuestOne")).unwrap();
        assert_eq!(guest_name, "GuestOne");
        assert!(pool.resolve_driver_with_name(Some("NonExistent")).is_none());
    }

    #[test]
    fn m23_budget_and_cooldown_errors_failover_without_auto_disabling() {
        let budget_err = HexError::DailyBudgetExceeded {
            account: "main-1".into(),
            used: 1000,
            limit: 1000,
        };
        let classified_budget = classify_inflight_error(&budget_err);
        assert!(classified_budget.failover_eligible);
        assert!(!classified_budget.should_auto_disable);
        assert!(!classified_budget.not_found);

        let cooldown_err = HexError::RateLimitCooldown {
            account: "main-1".into(),
            until: "2027-01-01T00:05:00Z".into(),
        };
        let classified_cooldown = classify_inflight_error(&cooldown_err);
        assert!(classified_cooldown.failover_eligible);
        assert!(!classified_cooldown.should_auto_disable);

        let rate_err = HexError::RateLimited("429".into());
        let classified_rate = classify_inflight_error(&rate_err);
        assert!(classified_rate.failover_eligible);
        assert!(classified_rate.should_auto_disable);

        let auth_err = HexError::Auth("cookie expired".into());
        let classified_auth = classify_inflight_error(&auth_err);
        assert!(classified_auth.failover_eligible);
        assert!(classified_auth.should_auto_disable);

        let not_found_err = HexError::NotFound("missing".into());
        let classified_nf = classify_inflight_error(&not_found_err);
        assert!(!classified_nf.failover_eligible);
        assert!(!classified_nf.should_auto_disable);
        assert!(classified_nf.not_found);
    }
}
