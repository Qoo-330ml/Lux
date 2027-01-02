use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use hexgate_core::path_utils::normalize_cloud_path;
use hexgate_core::pickcode::pick_code_to_id_string;
use hexgate_core::vfs::{DownloadInfo, VfsFile};
use hexgate_core::{HexError, Result};
use parking_lot::{Mutex, RwLock};
use reqwest::header::{COOKIE, RANGE, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};
use tokio::sync::broadcast;

use crate::coplay::clean_115_path;
use crate::guest_cleanup::{GuestFileLedger, GuestFileRecord};
use crate::pool::{
    DirectCacheEntry, compute_safe_cache_ttl, extract_cdn_host, hash_user_agent,
    key_matches_pickcode, normalize_pickcode_filter,
};
use crate::sdk::UA_115_DISK;

pub const PICKCODE_REF_PREFIX: &str = "pickcode:";
pub const DEFAULT_INSTANT_TARGET_DIR: &str = "Lux秒传缓存";
const MAX_REDIRECT_CACHE_ENTRIES: usize = 4096;
const MAX_SOURCE_INFO_CACHE_ENTRIES: usize = 4096;
const SOURCE_INFO_CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_SOURCE_DL_CACHE_ENTRIES: usize = 2048;
const SOURCE_DL_CACHE_MAX_TTL: Duration = Duration::from_secs(300);

/// Outcome of a cross-account rapid upload attempt.
#[derive(Debug, Clone)]
pub enum RapidTransferOutcome {
    /// File was created or matched immediately on the target guest account.
    Created(VfsFile),
    /// 115 returned `status=7`: caller must compute uppercase SHA-1 of `[start, end]`
    /// bytes from the source file and retry with `(sign_key, sign_val)`.
    RangeRequired {
        sign_key: String,
        sign_check: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct InstantTransferOptions {
    pub source_account: String,
    pub target_account: String,
    pub source_path: String,
    pub source_pick_code: String,
    pub target_dir: String,
    pub target_dir_id: String,
    pub filename: String,
    pub size: i64,
    pub sha1: String,
    pub range_sign_key: String,
    pub range_sign_val: String,
    pub skip_existing_check: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstantTransferResult {
    pub target_url: String,
    pub headers: HashMap<String, String>,
    pub trace: String,
    pub file_name: String,
    pub account_name: String,
    pub pick_code: String,
    pub cache_hit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuestAccountSpec {
    pub name: String,
    pub account_key: String,
    pub vip_expire_at: Option<i64>,
    pub enabled: bool,
}

impl GuestAccountSpec {
    pub fn is_playable_at(&self, now_unix: i64) -> bool {
        if !self.enabled || self.name.trim().is_empty() {
            return false;
        }
        match self.vip_expire_at {
            // None => VIP status not yet queried (allow until synced, matching Go `!Known`).
            None => true,
            // Some(exp) => VIP status known: must be strictly in the future (Some(0) => non-VIP/expired).
            Some(exp) => exp > now_unix,
        }
    }
}

/// V2 4-tier guest routing table:
/// P1 (personal bound) -> P2 (group bound) -> P3a (group public) -> P3b (all-users public).
#[derive(Debug, Clone, Default)]
pub struct GuestRoutingTable {
    pub personal_guests: HashMap<String, Vec<GuestAccountSpec>>,
    pub group_bound_guests: HashMap<String, Vec<GuestAccountSpec>>,
    pub group_public_guests: HashMap<String, Vec<GuestAccountSpec>>,
    pub public_guests: Vec<GuestAccountSpec>,
    pub direct_main_user_keys: HashSet<String>,
}

/// Cloud adapter abstraction for Instant Transfer (cross-account rapid upload).
#[async_trait]
pub trait InstantTransferAdapter: Send + Sync {
    async fn get_file_info(&self, account_name: &str, path_or_pickcode: &str) -> Result<VfsFile>;
    async fn ensure_dir(&self, account_name: &str, dir_path: &str) -> Result<VfsFile>;
    async fn rapid_upload(&self, opts: &InstantTransferOptions) -> Result<RapidTransferOutcome>;
    async fn source_range_sha1(
        &self,
        source_account: &str,
        source_path: &str,
        source_pick_code: &str,
        range_spec: &str,
    ) -> Result<String>;
    async fn get_download_info(
        &self,
        account_name: &str,
        path_or_pickcode: &str,
        user_agent: &str,
    ) -> Result<DownloadInfo>;
}

#[derive(Clone)]
struct CachedInstantRedirect {
    result: InstantTransferResult,
    source_pick_code: String,
    user_agent: String,
    created_at: DateTime<Utc>,
    expires_at_utc: DateTime<Utc>,
    ttl_seconds: u64,
    expires_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstantTransferStats {
    pub cached_redirects: usize,
    pub public_guests: usize,
    pub personal_bindings: usize,
}

type InstantInflightSender = broadcast::Sender<std::result::Result<InstantTransferResult, String>>;

struct InstantInflightGuard {
    map: Arc<DashMap<String, (u64, InstantInflightSender)>>,
    key: String,
    gen_id: u64,
}

impl Drop for InstantInflightGuard {
    fn drop(&mut self) {
        self.map.remove_if(&self.key, |_, (g, _)| *g == self.gen_id);
    }
}

/// Cross-account 115 Instant Transfer manager (`transfer_mode="on"`):
/// - V2 4-tier guest routing (P1 -> P2 -> P3a -> P3b) with idle-first & LRU sorting
/// - Automatic `status=7` Range SHA-1 secondary verification handshake
/// - Lock-free redirect cache + singleflight coalescing to prevent fan-out storms
#[derive(Clone)]
pub struct InstantTransferManager {
    routing: Arc<Mutex<GuestRoutingTable>>,
    guest_last_used: Arc<Mutex<HashMap<String, Instant>>>,
    active_playback: Arc<DashMap<String, Instant>>,
    redirect_cache: Arc<DashMap<String, CachedInstantRedirect>>,
    source_info_cache: Arc<DashMap<String, (VfsFile, Instant)>>,
    source_dl_cache: Arc<DashMap<String, (DownloadInfo, Instant)>>,
    inflight: Arc<DashMap<String, (u64, InstantInflightSender)>>,
    inflight_gen: Arc<std::sync::atomic::AtomicU64>,
    target_dir: Arc<Mutex<String>>,
    default_cache_ttl: Duration,
    playback_lease_ttl: Duration,
    guest_ledger: Arc<RwLock<Option<GuestFileLedger>>>,
}

impl Default for InstantTransferManager {
    fn default() -> Self {
        Self::new(DEFAULT_INSTANT_TARGET_DIR, Duration::from_secs(1800))
    }
}

impl InstantTransferManager {
    pub fn new(target_dir: impl Into<String>, default_cache_ttl: Duration) -> Self {
        let dir = target_dir.into();
        let target_dir = if dir.trim().is_empty() {
            DEFAULT_INSTANT_TARGET_DIR.to_owned()
        } else {
            dir.trim().to_owned()
        };
        Self {
            routing: Arc::new(Mutex::new(GuestRoutingTable::default())),
            guest_last_used: Arc::new(Mutex::new(HashMap::new())),
            active_playback: Arc::new(DashMap::new()),
            redirect_cache: Arc::new(DashMap::new()),
            source_info_cache: Arc::new(DashMap::new()),
            source_dl_cache: Arc::new(DashMap::new()),
            inflight: Arc::new(DashMap::new()),
            inflight_gen: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            target_dir: Arc::new(Mutex::new(target_dir)),
            default_cache_ttl: default_cache_ttl.max(Duration::from_secs(30)),
            playback_lease_ttl: Duration::from_secs(8),
            guest_ledger: Arc::new(RwLock::new(None)),
        }
    }

    /// Attach a local `guest_files.json` ledger (builder form) so every rapid-transferred guest
    /// file is recorded for zero-listing cleanup.
    pub fn with_guest_ledger(self, ledger: GuestFileLedger) -> Self {
        *self.guest_ledger.write() = Some(ledger);
        self
    }

    pub fn set_guest_ledger(&self, ledger: Option<GuestFileLedger>) {
        *self.guest_ledger.write() = ledger;
    }

    pub fn guest_ledger(&self) -> Option<GuestFileLedger> {
        self.guest_ledger.read().clone()
    }

    pub fn update_routing(&self, table: GuestRoutingTable) {
        *self.routing.lock() = table;
    }

    /// Update `vip_expire_at` for all matching guest entries in the routing table (matched by
    /// `account_name` or shared `account_key`) so V2 guest VIP gating takes effect immediately.
    pub fn update_guest_vip_expire(
        &self,
        account_name: &str,
        account_key: &str,
        vip_expire_at: Option<i64>,
    ) -> bool {
        let acct = account_name.trim();
        let akey = account_key.trim();
        if acct.is_empty() && akey.is_empty() {
            return false;
        }
        let matches = |g: &GuestAccountSpec| -> bool {
            (!acct.is_empty() && g.name.eq_ignore_ascii_case(acct))
                || (!akey.is_empty() && g.account_key.eq_ignore_ascii_case(akey))
        };
        let mut updated = false;
        let mut r_guard = self.routing.lock();
        let r = &mut *r_guard;
        for map in [
            &mut r.personal_guests,
            &mut r.group_bound_guests,
            &mut r.group_public_guests,
        ] {
            for list in map.values_mut() {
                for g in list.iter_mut() {
                    if matches(g) {
                        g.vip_expire_at = vip_expire_at;
                        updated = true;
                    }
                }
            }
        }
        for g in &mut r.public_guests {
            if matches(g) {
                g.vip_expire_at = vip_expire_at;
                updated = true;
            }
        }
        updated
    }

    /// List live non-expired entries from the instant-transfer redirect cache.
    pub fn list_cached_direct_entries(&self) -> Vec<DirectCacheEntry> {
        let now = Instant::now();
        let mut out = Vec::new();
        for entry in self.redirect_cache.iter() {
            let val = entry.value();
            if now >= val.expires_at {
                continue;
            }
            let remaining_seconds = val.expires_at.saturating_duration_since(now).as_secs();
            let pc = if !val.source_pick_code.is_empty() {
                val.source_pick_code.clone()
            } else {
                val.result.pick_code.clone()
            };
            out.push(DirectCacheEntry {
                key: entry.key().clone(),
                pick_code: pc,
                url: val.result.target_url.clone(),
                account_name: val.result.account_name.clone(),
                file_name: val.result.file_name.clone(),
                ua_hash: hash_user_agent(&val.user_agent),
                user_agent: val.user_agent.clone(),
                cdn_host: extract_cdn_host(&val.result.target_url),
                driver_type: "115".to_owned(),
                trace: val.result.trace.clone(),
                created_at: val.created_at,
                expires_at: val.expires_at_utc,
                ttl_seconds: val.ttl_seconds,
                remaining_seconds,
            });
        }
        out
    }

    /// Evict a single exact key from the instant-transfer redirect cache.
    pub fn evict_by_key(&self, key: &str) -> bool {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.redirect_cache.remove(trimmed).is_some()
    }

    /// Evict all instant-transfer cache entries (`redirect_cache`, `source_info_cache`,
    /// `source_dl_cache`) referencing `pick_code` (handles raw, `"pc:"`, and `"pickcode:"` forms).
    pub fn evict_by_pickcode(&self, pick_code: &str) -> usize {
        let clean_pc = normalize_pickcode_filter(pick_code);
        if clean_pc.is_empty() {
            return 0;
        }
        let mut removed = 0usize;

        let matching_redirects: Vec<String> = self
            .redirect_cache
            .iter()
            .filter(|e| {
                let v = e.value();
                v.source_pick_code.eq_ignore_ascii_case(clean_pc)
                    || v.result.pick_code.eq_ignore_ascii_case(clean_pc)
                    || key_matches_pickcode(e.key(), clean_pc)
            })
            .map(|e| e.key().clone())
            .collect();
        for k in matching_redirects {
            if self.redirect_cache.remove(&k).is_some() {
                removed += 1;
            }
        }

        let matching_sources: Vec<String> = self
            .source_info_cache
            .iter()
            .filter(|e| {
                e.value().0.pick_code.eq_ignore_ascii_case(clean_pc)
                    || key_matches_pickcode(e.key(), clean_pc)
            })
            .map(|e| e.key().clone())
            .collect();
        for k in matching_sources {
            if self.source_info_cache.remove(&k).is_some() {
                removed += 1;
            }
        }

        let matching_dls: Vec<String> = self
            .source_dl_cache
            .iter()
            .filter(|e| {
                e.value().0.pick_code.eq_ignore_ascii_case(clean_pc)
                    || key_matches_pickcode(e.key(), clean_pc)
            })
            .map(|e| e.key().clone())
            .collect();
        for k in matching_dls {
            if self.source_dl_cache.remove(&k).is_some() {
                removed += 1;
            }
        }

        removed
    }

    /// Clear all instant-transfer redirect cache entries and return the number removed.
    pub fn clear_redirect_cache(&self) -> usize {
        let count = self.redirect_cache.len();
        self.redirect_cache.clear();
        count
    }

    pub fn set_target_dir(&self, dir: impl Into<String>) {
        let dir = dir.into();
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            *self.target_dir.lock() = trimmed.to_owned();
        }
    }

    pub fn mark_account_playing(&self, account_name: &str) {
        self.active_playback
            .insert(account_name.to_owned(), Instant::now());
    }

    pub fn is_direct_main_user(&self, user_key: &str) -> bool {
        let key = user_key.trim();
        !key.is_empty() && self.routing.lock().direct_main_user_keys.contains(key)
    }

    pub fn invalidate_cache(&self) {
        self.redirect_cache.clear();
        self.source_info_cache.clear();
        self.source_dl_cache.clear();
    }

    pub fn get_cached_source_download(&self, key: &str) -> Option<DownloadInfo> {
        let now = Instant::now();
        if let Some(entry) = self.source_dl_cache.get(key) {
            if now < entry.value().1 {
                return Some(entry.value().0.clone());
            }
            drop(entry);
            self.source_dl_cache.remove(key);
        }
        None
    }

    pub fn put_cached_source_download(&self, key: String, info: DownloadInfo, ttl: Duration) {
        let now = Instant::now();
        let capped_ttl = ttl
            .min(SOURCE_DL_CACHE_MAX_TTL)
            .max(Duration::from_secs(10));
        if self.source_dl_cache.len() >= MAX_SOURCE_DL_CACHE_ENTRIES {
            self.source_dl_cache.retain(|_, v| now < v.1);
            if self.source_dl_cache.len() >= MAX_SOURCE_DL_CACHE_ENTRIES {
                let mut entries: Vec<(String, Instant)> = self
                    .source_dl_cache
                    .iter()
                    .map(|e| (e.key().clone(), e.value().1))
                    .collect();
                entries.sort_by_key(|(_, exp)| *exp);
                for (k, _) in entries.into_iter().take(MAX_SOURCE_DL_CACHE_ENTRIES / 4) {
                    self.source_dl_cache.remove(&k);
                }
            }
        }
        self.source_dl_cache.insert(key, (info, now + capped_ttl));
    }

    async fn get_source_file_info<A: InstantTransferAdapter + ?Sized>(
        &self,
        adapter: &A,
        source_account: &str,
        source_path: &str,
        force_refresh: bool,
    ) -> Result<VfsFile> {
        let key = format!(
            "{}|{}",
            source_account.trim(),
            normalize_source_ref(source_path)
        );
        let now = Instant::now();
        if !force_refresh && let Some(entry) = self.source_info_cache.get(&key) {
            if now < entry.value().1 {
                return Ok(entry.value().0.clone());
            }
            drop(entry);
            self.source_info_cache.remove(&key);
        }
        let info = adapter
            .get_file_info(source_account, source_path)
            .await
            .map_err(|e| {
                if e.is_rate_limited_or_risk() || e.is_auth() {
                    e
                } else {
                    HexError::Other(format!("get source file info failed: {e}"))
                }
            })?;
        if info.size > 0 && !info.sha1.trim().is_empty() {
            if self.source_info_cache.len() >= MAX_SOURCE_INFO_CACHE_ENTRIES {
                self.source_info_cache.retain(|_, v| now < v.1);
                if self.source_info_cache.len() >= MAX_SOURCE_INFO_CACHE_ENTRIES {
                    let mut entries: Vec<(String, Instant)> = self
                        .source_info_cache
                        .iter()
                        .map(|e| (e.key().clone(), e.value().1))
                        .collect();
                    entries.sort_by_key(|(_, exp)| *exp);
                    for (k, _) in entries.into_iter().take(MAX_SOURCE_INFO_CACHE_ENTRIES / 4) {
                        self.source_info_cache.remove(&k);
                    }
                }
            }
            self.source_info_cache
                .insert(key, (info.clone(), Instant::now() + SOURCE_INFO_CACHE_TTL));
        }
        Ok(info)
    }

    fn insert_redirect_cache(
        &self,
        key: String,
        result: InstantTransferResult,
        source_pick_code: String,
        user_agent: String,
        ttl: Duration,
    ) {
        let now = Instant::now();
        let now_utc = Utc::now();
        let ttl_secs = ttl.as_secs();
        let expires_at_utc = now_utc + chrono::Duration::seconds(ttl_secs as i64);
        if self.redirect_cache.len() >= MAX_REDIRECT_CACHE_ENTRIES {
            self.redirect_cache.retain(|_, v| now < v.expires_at);
            if self.redirect_cache.len() >= MAX_REDIRECT_CACHE_ENTRIES {
                let mut entries: Vec<(String, Instant)> = self
                    .redirect_cache
                    .iter()
                    .map(|e| (e.key().clone(), e.value().expires_at))
                    .collect();
                entries.sort_by_key(|(_, exp)| *exp);
                for (k, _) in entries.into_iter().take(MAX_REDIRECT_CACHE_ENTRIES / 4) {
                    self.redirect_cache.remove(&k);
                }
            }
        }
        self.redirect_cache.insert(
            key,
            CachedInstantRedirect {
                result,
                source_pick_code,
                user_agent,
                created_at: now_utc,
                expires_at_utc,
                ttl_seconds: ttl_secs,
                expires_at: now + ttl,
            },
        );
    }

    pub fn stats(&self) -> InstantTransferStats {
        let r = self.routing.lock();
        InstantTransferStats {
            cached_redirects: self.redirect_cache.len(),
            public_guests: r.public_guests.len(),
            personal_bindings: r.personal_guests.len(),
        }
    }

    fn has_active_playback(&self, account_name: &str, now: Instant) -> bool {
        self.active_playback
            .get(account_name)
            .is_some_and(|t| now.saturating_duration_since(*t.value()) < self.playback_lease_ttl)
    }

    fn sort_tier_idle_and_lru(
        &self,
        raw: &[GuestAccountSpec],
        now_unix: i64,
        now_inst: Instant,
    ) -> Vec<GuestAccountSpec> {
        let mut playable: Vec<GuestAccountSpec> = raw
            .iter()
            .filter(|g| g.is_playable_at(now_unix))
            .cloned()
            .collect();
        if playable.is_empty() {
            return playable;
        }
        let mut used = self.guest_last_used.lock();
        if playable.len() > 1 {
            playable.sort_by(|a, b| {
                let busy_a = self.has_active_playback(&a.name, now_inst);
                let busy_b = self.has_active_playback(&b.name, now_inst);
                busy_a.cmp(&busy_b).then_with(|| {
                    let ta = used.get(&a.name).copied();
                    let tb = used.get(&b.name).copied();
                    ta.cmp(&tb)
                })
            });
        }
        used.insert(playable[0].name.clone(), now_inst);
        playable
    }

    /// Build ordered, deduplicated, VIP-playable guest candidates across V2 tiers:
    /// P1 (personal bound) -> P2 (group bound) -> P3a (group public) -> P3b (all-users public).
    pub fn resolve_candidate_guests(&self, user_key: &str) -> Vec<GuestAccountSpec> {
        let now_unix = chrono::Utc::now().timestamp();
        let now_inst = Instant::now();
        let key = user_key.trim();

        let (p1, p2, p3a, p3b) = {
            let r = self.routing.lock();
            (
                if key.is_empty() {
                    Vec::new()
                } else {
                    r.personal_guests.get(key).cloned().unwrap_or_default()
                },
                if key.is_empty() {
                    Vec::new()
                } else {
                    r.group_bound_guests.get(key).cloned().unwrap_or_default()
                },
                if key.is_empty() {
                    Vec::new()
                } else {
                    r.group_public_guests.get(key).cloned().unwrap_or_default()
                },
                r.public_guests.clone(),
            )
        };

        let mut out = Vec::with_capacity(p1.len() + p2.len() + p3a.len() + p3b.len());
        let mut seen = HashSet::new();
        for tier in [&p1, &p2, &p3a, &p3b] {
            for guest in self.sort_tier_idle_and_lru(tier, now_unix, now_inst) {
                if seen.insert(guest.name.clone()) {
                    out.push(guest);
                }
            }
        }
        out
    }

    /// Resolve a 302 redirect URL by rapid-transferring the source file into a guest account,
    /// handling `status=7` Range SHA-1 callbacks and singleflight coalescing automatically.
    ///
    /// Fast path: checks `redirect_cache` keyed by `(source_account, source_path, guest_key, ua)`
    /// BEFORE issuing any upstream `get_file_info` call, so warm hits trigger 0 upstream requests.
    /// Cold misses coalesce `get_file_info` + rapid-upload + `get_download_info` inside singleflight.
    #[allow(clippy::too_many_arguments)]
    pub async fn resolve_redirect<A: InstantTransferAdapter + ?Sized>(
        &self,
        adapter: &A,
        source_account: &str,
        target_guests: &[GuestAccountSpec],
        source_path: &str,
        filename_override: &str,
        user_agent: &str,
        force_refresh: bool,
    ) -> Result<InstantTransferResult> {
        if source_account.trim().is_empty() {
            return Err(HexError::InvalidInput("source account is empty".into()));
        }
        if target_guests.is_empty() {
            return Err(HexError::NotFound(
                "no target guest account configured".into(),
            ));
        }

        // Fast path: check in-memory redirect cache across all candidate guests in priority
        // order BEFORE touching `adapter.get_file_info` (0 upstream calls on warm cache hits!).
        if !force_refresh {
            let now = Instant::now();
            for guest in target_guests {
                if guest.name.trim().is_empty() {
                    continue;
                }
                let state_key = if guest.account_key.is_empty() {
                    &guest.name
                } else {
                    &guest.account_key
                };
                let cache_key = instant_redirect_cache_key_by_path(
                    source_account,
                    source_path,
                    state_key,
                    user_agent,
                );
                if let Some(cached) = self.redirect_cache.get(&cache_key)
                    && now < cached.expires_at
                    && !cached.result.target_url.is_empty()
                {
                    let mut hit = cached.result.clone();
                    hit.cache_hit = true;
                    hit.trace = "instant cache hit".into();
                    self.mark_account_playing(&guest.name);
                    return Ok(hit);
                }
            }
        }

        let target_dir = self.target_dir.lock().clone();
        let mut failures = Vec::new();

        for guest in target_guests {
            if guest.name.trim().is_empty() {
                continue;
            }
            let state_key = if guest.account_key.is_empty() {
                &guest.name
            } else {
                &guest.account_key
            };
            let cache_key = instant_redirect_cache_key_by_path(
                source_account,
                source_path,
                state_key,
                user_agent,
            );

            if !force_refresh
                && let Some(cached) = self.redirect_cache.get(&cache_key)
                && Instant::now() < cached.expires_at
                && !cached.result.target_url.is_empty()
            {
                let mut hit = cached.result.clone();
                hit.cache_hit = true;
                hit.trace = "instant cache hit".into();
                self.mark_account_playing(&guest.name);
                return Ok(hit);
            }

            let flight_key = if force_refresh {
                format!("force|{cache_key}")
            } else {
                cache_key.clone()
            };

            // Atomic singleflight coalescing with RAII Drop guard so cancelled leaders never deadlock waiters.
            let (tx, gen_id) = loop {
                match self.inflight.entry(flight_key.clone()) {
                    dashmap::mapref::entry::Entry::Occupied(occ) => {
                        let mut rx = occ.get().1.subscribe();
                        drop(occ);
                        match rx.recv().await {
                            Ok(Ok(ok)) => return Ok(ok),
                            Ok(Err(e)) => {
                                failures.push(format!("{}: {e}", guest.name));
                                break (None, 0u64);
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                // Previous leader was cancelled/dropped; retry atomic leader election.
                                continue;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        }
                    }
                    dashmap::mapref::entry::Entry::Vacant(vac) => {
                        let (tx, _) = broadcast::channel(16);
                        let gen_id = self
                            .inflight_gen
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        vac.insert((gen_id, tx.clone()));
                        break (Some(tx), gen_id);
                    }
                }
            };

            let Some(tx) = tx else {
                continue;
            };
            let _flight_guard = InstantInflightGuard {
                map: self.inflight.clone(),
                key: flight_key.clone(),
                gen_id,
            };

            // Fetch source metadata INSIDE singleflight + 5m cache so concurrent cold misses
            // execute at most 1 upstream `get_file_info` call.
            let source_file = match self
                .get_source_file_info(adapter, source_account, source_path, force_refresh)
                .await
            {
                Ok(f) => f,
                Err(err) => {
                    let msg = err.to_string();
                    let _ = tx.send(Err(msg));
                    return Err(err);
                }
            };
            if source_file.size <= 0 || source_file.sha1.trim().is_empty() {
                let err = HexError::InvalidInput(
                    "source file metadata incomplete (size/sha1 required for instant transfer)"
                        .into(),
                );
                let _ = tx.send(Err(err.to_string()));
                return Err(err);
            }
            let filename = if !filename_override.trim().is_empty() {
                filename_override.trim().to_owned()
            } else {
                source_file.name.clone()
            };
            if filename.is_empty() {
                let err = HexError::InvalidInput("source file filename is empty".into());
                let _ = tx.send(Err(err.to_string()));
                return Err(err);
            }

            let attempt = self
                .resolve_for_single_guest(
                    adapter,
                    source_account,
                    guest,
                    source_path,
                    &target_dir,
                    &filename,
                    &source_file,
                    user_agent,
                    &cache_key,
                )
                .await;

            match attempt {
                Ok(res) => {
                    self.mark_account_playing(&guest.name);
                    let _ = tx.send(Ok(res.clone()));
                    return Ok(res);
                }
                Err(err) => {
                    let msg = err.to_string();
                    let _ = tx.send(Err(msg.clone()));
                    failures.push(format!("{}: {msg}", guest.name));
                }
            }
        }

        Err(HexError::Other(format!(
            "all target guest accounts failed: {}",
            failures.join("; ")
        )))
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_for_single_guest<A: InstantTransferAdapter + ?Sized>(
        &self,
        adapter: &A,
        source_account: &str,
        guest: &GuestAccountSpec,
        source_path: &str,
        target_dir: &str,
        filename: &str,
        source_file: &VfsFile,
        user_agent: &str,
        cache_key: &str,
    ) -> Result<InstantTransferResult> {
        let dir = adapter.ensure_dir(&guest.name, target_dir).await?;
        let mut opts = InstantTransferOptions {
            source_account: source_account.to_owned(),
            target_account: guest.name.clone(),
            source_path: source_path.to_owned(),
            source_pick_code: source_file.pick_code.clone(),
            target_dir: target_dir.to_owned(),
            target_dir_id: dir.id,
            filename: filename.to_owned(),
            size: source_file.size,
            sha1: source_file.sha1.clone(),
            range_sign_key: String::new(),
            range_sign_val: String::new(),
            skip_existing_check: false,
        };

        let created = match adapter.rapid_upload(&opts).await? {
            RapidTransferOutcome::Created(file) => file,
            RapidTransferOutcome::RangeRequired {
                sign_key,
                sign_check,
            } => {
                let sign_val = adapter
                    .source_range_sha1(
                        source_account,
                        source_path,
                        &source_file.pick_code,
                        &sign_check,
                    )
                    .await
                    .map_err(|e| {
                        HexError::Other(format!("calculate source range signature failed: {e}"))
                    })?;
                opts.range_sign_key = sign_key;
                opts.range_sign_val = sign_val;
                match adapter.rapid_upload(&opts).await? {
                    RapidTransferOutcome::Created(file) => file,
                    RapidTransferOutcome::RangeRequired { .. } => {
                        return Err(HexError::Other(
                            "115 rapid upload requested secondary range signature twice".into(),
                        ));
                    }
                }
            }
        };

        // Record transferred guest file in local guest_files.json ledger for zero-listing cleanup.
        if let Some(ledger) = self.guest_ledger() {
            let derived_fid = if !created.id.trim().is_empty() {
                created.id.trim().to_owned()
            } else if !created.pick_code.trim().is_empty() {
                pick_code_to_id_string(&created.pick_code)
                    .unwrap_or_else(|| created.pick_code.trim().to_owned())
            } else {
                String::new()
            };
            if !derived_fid.is_empty() {
                let now_ts = Utc::now().timestamp();
                let parent_path = normalize_cloud_path(target_dir);
                let full_path = normalize_cloud_path(&format!("{target_dir}/{filename}"));
                let driver_key = if !guest.account_key.trim().is_empty() {
                    guest.account_key.trim().to_owned()
                } else {
                    guest.name.trim().to_owned()
                };
                let rec = GuestFileRecord {
                    driver_name: driver_key,
                    parent_path,
                    path: full_path,
                    file_id: derived_fid,
                    parent_id: opts.target_dir_id.clone(),
                    name: filename.to_owned(),
                    is_dir: false,
                    size: source_file.size,
                    modified_at: now_ts,
                    pick_code: created.pick_code.clone(),
                    sha1: source_file.sha1.clone(),
                    updated_at: now_ts,
                };
                if let Err(err) = ledger.record_and_save(rec) {
                    tracing::warn!(
                        guest = %guest.name,
                        error = %err,
                        "failed to persist guest_files.json ledger entry"
                    );
                }
            }
        }

        let target_ref = if !created.pick_code.is_empty() {
            created.pick_code.clone()
        } else {
            clean_115_path(&format!("{target_dir}/{filename}"))
        };

        let dl = adapter
            .get_download_info(&guest.name, &target_ref, user_agent)
            .await?;
        if dl.url.trim().is_empty() {
            return Err(HexError::Other("guest download url is empty".into()));
        }

        let ttl = compute_safe_cache_ttl(&dl.url, self.default_cache_ttl);
        let res = InstantTransferResult {
            target_url: dl.url,
            headers: dl.headers,
            trace: format!("instant:{}", guest.name),
            file_name: if dl.file_name.is_empty() {
                filename.to_owned()
            } else {
                dl.file_name
            },
            account_name: guest.name.clone(),
            pick_code: created.pick_code,
            cache_hit: false,
        };

        self.insert_redirect_cache(
            cache_key.to_owned(),
            res.clone(),
            source_file.pick_code.clone(),
            user_agent.trim().to_owned(),
            ttl,
        );
        Ok(res)
    }
}

fn normalize_source_ref(source_path: &str) -> String {
    if let Some(pc) = cut_pickcode_ref(source_path) {
        format!("pc:{pc}")
    } else {
        clean_115_path(source_path)
    }
}

pub fn cut_pickcode_ref(input: &str) -> Option<&str> {
    let trimmed = input.trim();
    trimmed
        .strip_prefix("pc:")
        .or_else(|| trimmed.strip_prefix(PICKCODE_REF_PREFIX))
        .or_else(|| trimmed.strip_prefix("__pickcode:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn instant_redirect_cache_key_by_path(
    source_account: &str,
    source_path: &str,
    target_state_key: &str,
    user_agent: &str,
) -> String {
    format!(
        "{}|{}|{}|{}",
        source_account.trim(),
        normalize_source_ref(source_path),
        target_state_key.trim(),
        user_agent.trim()
    )
}

pub fn instant_redirect_cache_key(
    source_path: &str,
    size: i64,
    sha1: &str,
    target_state_key: &str,
    user_agent: &str,
) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        clean_115_path(source_path),
        size,
        sha1.to_ascii_uppercase(),
        target_state_key,
        user_agent.trim()
    )
}

/// Perform an HTTP `Range: bytes={start}-{end}` fetch against a 115 CDN download URL
/// and return the uppercase hex SHA-1 digest of the exact `[start, end]` slice.
/// Used for `status=7` secondary verification in both Instant Transfer and HexPool.
pub async fn sha1_range_from_download_url(
    http: &reqwest::Client,
    download_url: &str,
    dl_headers: &HashMap<String, String>,
    range_spec: &str,
) -> Result<String> {
    let (start_s, end_s) = range_spec
        .trim()
        .split_once('-')
        .ok_or_else(|| HexError::InvalidInput(format!("invalid range spec: {range_spec}")))?;
    let start: u64 = start_s
        .trim()
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("invalid range start: {range_spec}")))?;
    let end: u64 = end_s
        .trim()
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("invalid range end: {range_spec}")))?;
    if end < start {
        return Err(HexError::InvalidInput(format!(
            "invalid range bounds: {range_spec}"
        )));
    }
    let expected_len = (end - start + 1) as usize;

    let mut req = http
        .get(download_url)
        .header(RANGE, format!("bytes={start}-{end}"));

    let ua = dl_headers
        .get("User-Agent")
        .or_else(|| dl_headers.get("user-agent"))
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(UA_115_DISK);
    req = req.header(USER_AGENT, ua);

    let referer = dl_headers
        .get("Referer")
        .or_else(|| dl_headers.get("referer"))
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("https://115.com/");
    req = req.header(REFERER, referer);

    if let Some(cookie) = dl_headers
        .get("Cookie")
        .or_else(|| dl_headers.get("cookie"))
        .filter(|s| !s.is_empty())
    {
        req = req.header(COOKIE, cookie.as_str());
    }

    let resp = req
        .send()
        .await
        .map_err(|e| HexError::Network(format!("range fetch failed: {e}")))?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(HexError::Upstream {
            code: resp.status().as_u16() as i64,
            message: format!("range request returned HTTP {}", resp.status()),
        });
    }

    let body = resp
        .bytes()
        .await
        .map_err(|e| HexError::Network(format!("read range body failed: {e}")))?;
    if body.len() < expected_len {
        return Err(HexError::Network(format!(
            "short range body: expected {expected_len}, got {}",
            body.len()
        )));
    }

    let digest = Sha1::digest(&body[..expected_len]);
    Ok(hex::encode_upper(digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockInstantAdapter {
        get_info_calls: AtomicUsize,
        range_challenges: AtomicUsize,
        rapid_calls: AtomicUsize,
        fail_guest: Option<String>,
    }

    #[async_trait]
    impl InstantTransferAdapter for MockInstantAdapter {
        async fn get_file_info(&self, _account_name: &str, path: &str) -> Result<VfsFile> {
            self.get_info_calls.fetch_add(1, Ordering::SeqCst);
            Ok(VfsFile {
                id: "src_1".into(),
                name: "Episode01.mkv".into(),
                path: path.to_owned(),
                size: 4096,
                sha1: "11223344556677889900AABBCCDDEEFF11223344".into(),
                pick_code: "pc_src_1".into(),
                ..Default::default()
            })
        }

        async fn ensure_dir(&self, _account_name: &str, dir_path: &str) -> Result<VfsFile> {
            Ok(VfsFile {
                id: "dir_99".into(),
                name: dir_path.to_owned(),
                is_dir: true,
                ..Default::default()
            })
        }

        async fn rapid_upload(
            &self,
            opts: &InstantTransferOptions,
        ) -> Result<RapidTransferOutcome> {
            self.rapid_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_guest.as_deref() == Some(opts.target_account.as_str()) {
                return Err(HexError::Network("guest unavailable".into()));
            }
            if opts.range_sign_val.is_empty() {
                self.range_challenges.fetch_add(1, Ordering::SeqCst);
                return Ok(RapidTransferOutcome::RangeRequired {
                    sign_key: "sk_demo".into(),
                    sign_check: "100-199".into(),
                });
            }
            assert_eq!(opts.range_sign_key, "sk_demo");
            assert_eq!(opts.range_sign_val, "DEADBEEF");
            Ok(RapidTransferOutcome::Created(VfsFile {
                id: "guest_file_1".into(),
                name: opts.filename.clone(),
                size: opts.size,
                sha1: opts.sha1.clone(),
                pick_code: format!("pc_{}", opts.target_account),
                ..Default::default()
            }))
        }

        async fn source_range_sha1(
            &self,
            _source_account: &str,
            _source_path: &str,
            _source_pick_code: &str,
            range_spec: &str,
        ) -> Result<String> {
            assert_eq!(range_spec, "100-199");
            Ok("DEADBEEF".into())
        }

        async fn get_download_info(
            &self,
            account_name: &str,
            pick_code: &str,
            _user_agent: &str,
        ) -> Result<DownloadInfo> {
            Ok(DownloadInfo {
                url: format!("https://cdn.115.com/{account_name}/{pick_code}.mkv"),
                file_name: "Episode01.mkv".into(),
                file_size: 4096,
                pick_code: pick_code.to_owned(),
                headers: HashMap::new(),
            })
        }
    }

    #[test]
    fn resolves_v2_guest_tiers_in_strict_p1_p2_p3a_p3b_order_with_idle_priority() {
        let mgr = InstantTransferManager::default();
        let make = |name: &str, exp: Option<i64>| GuestAccountSpec {
            name: name.into(),
            account_key: name.into(),
            vip_expire_at: exp,
            enabled: true,
        };
        let expired = chrono::Utc::now().timestamp() - 60;
        let future = chrono::Utc::now().timestamp() + 3600;

        let mut table = GuestRoutingTable::default();
        table.personal_guests.insert(
            "u1".into(),
            vec![
                make("p1_busy", Some(future)),
                make("p1_idle", Some(future)),
                make("p1_expired", Some(expired)),
            ],
        );
        table
            .group_bound_guests
            .insert("u1".into(), vec![make("p2_a", None)]);
        table
            .group_public_guests
            .insert("u1".into(), vec![make("p3a_a", None)]);
        table.public_guests = vec![make("p3b_a", None), make("p2_a", None)]; // duplicate p2_a must dedupe
        mgr.update_routing(table);
        mgr.mark_account_playing("p1_busy");

        let ordered = mgr.resolve_candidate_guests("u1");
        let names: Vec<&str> = ordered.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["p1_idle", "p1_busy", "p2_a", "p3a_a", "p3b_a"]);
    }

    #[tokio::test]
    async fn handles_status7_range_challenge_failover_and_caching() {
        let mgr = InstantTransferManager::default();
        let adapter = MockInstantAdapter {
            get_info_calls: AtomicUsize::new(0),
            range_challenges: AtomicUsize::new(0),
            rapid_calls: AtomicUsize::new(0),
            fail_guest: Some("guest_bad".into()),
        };
        let guests = vec![
            GuestAccountSpec {
                name: "guest_bad".into(),
                account_key: "k_bad".into(),
                vip_expire_at: None,
                enabled: true,
            },
            GuestAccountSpec {
                name: "guest_ok".into(),
                account_key: "k_ok".into(),
                vip_expire_at: None,
                enabled: true,
            },
        ];

        let first = mgr
            .resolve_redirect(
                &adapter,
                "main",
                &guests,
                "/Shows/Episode01.mkv",
                "",
                "Infuse",
                false,
            )
            .await
            .unwrap();
        assert_eq!(first.account_name, "guest_ok");
        assert!(!first.cache_hit);
        assert_eq!(adapter.get_info_calls.load(Ordering::SeqCst), 1);
        assert_eq!(adapter.range_challenges.load(Ordering::SeqCst), 1);
        assert_eq!(adapter.rapid_calls.load(Ordering::SeqCst), 3); // 1 fail + 1 status7 + 1 retry

        // Second call hits instant cache with 0 extra get_file_info AND 0 extra rapid calls!
        let second = mgr
            .resolve_redirect(
                &adapter,
                "main",
                &guests,
                "/Shows/Episode01.mkv",
                "",
                "Infuse",
                false,
            )
            .await
            .unwrap();
        assert!(second.cache_hit);
        assert_eq!(second.target_url, first.target_url);
        assert_eq!(adapter.get_info_calls.load(Ordering::SeqCst), 1);
        assert_eq!(adapter.rapid_calls.load(Ordering::SeqCst), 3);

        // Live inspection exposes the instant-transfer entry, and evicting by `"pc:<source_pc>"` removes it!
        let entries = mgr.list_cached_direct_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].pick_code, "pc_src_1");
        assert_eq!(entries[0].account_name, "guest_ok");
        assert_eq!(entries[0].user_agent, "Infuse");

        let removed = mgr.evict_by_pickcode("pc:pc_src_1");
        assert!(removed >= 1);
        assert!(mgr.list_cached_direct_entries().is_empty());
    }

    #[tokio::test]
    async fn records_transferred_guest_files_into_local_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let ledger_path = tmp.path().join("guest_files.json");
        let ledger = GuestFileLedger::load(&ledger_path).unwrap();
        let mgr = InstantTransferManager::default().with_guest_ledger(ledger.clone());
        let adapter = MockInstantAdapter {
            get_info_calls: AtomicUsize::new(0),
            range_challenges: AtomicUsize::new(0),
            rapid_calls: AtomicUsize::new(0),
            fail_guest: None,
        };
        let guests = vec![GuestAccountSpec {
            name: "guest_ok".into(),
            account_key: "uid:7777".into(),
            vip_expire_at: None,
            enabled: true,
        }];

        let res = mgr
            .resolve_redirect(
                &adapter,
                "main",
                &guests,
                "/Movies/Demo.mkv",
                "",
                "Infuse",
                false,
            )
            .await
            .unwrap();
        assert_eq!(res.account_name, "guest_ok");

        let persisted = GuestFileLedger::load(&ledger_path).unwrap();
        let items =
            persisted.list_for_account(&["uid:7777"], &[format!("/{DEFAULT_INSTANT_TARGET_DIR}")]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "Episode01.mkv");
        assert_eq!(items[0].size, 4096);
        assert_eq!(items[0].pick_code, "pc_guest_ok");
    }
}
