//! Source-level active playback lease (8s default), detail-page debounced preheat state,
//! and 3x reopen / repeated-Range forced direct-URL refresh judge.
//!
//! Aligned 1:1 with Go `internal/playbackstate/playbackstate.go`,
//! `plugins/redir302_detail_preheat.go`, and `plugins/redir302_download.go`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

/// Default source-level active playback lease duration (8 seconds).
pub const DEFAULT_PLAYBACK_LEASE_TTL: Duration = Duration::from_secs(8);
/// Default detail-page preheat debounce delay (800 ms, clamped to 100ms..=30s).
pub const DEFAULT_DETAIL_PREHEAT_DEBOUNCE_MS: u64 = 800;
/// Negative cache TTL for detail-page items without a resolvable 115 source.
pub const DETAIL_PREHEAT_MISS_TTL: Duration = Duration::from_secs(60);
/// Window for 3x playback reopen detection (30 seconds).
pub const PLAYBACK_REOPEN_REFRESH_WINDOW: Duration = Duration::from_secs(30);
/// Threshold for playback reopen forced refresh (3 requests within 30s).
pub const PLAYBACK_REOPEN_REFRESH_COUNT: usize = 3;
/// Cooldown after a reopen-triggered forced refresh (60 seconds per source + UA).
pub const PLAYBACK_REOPEN_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);
/// Window for repeated identical Range detection (5 seconds).
pub const PLAYBACK_REPEATED_RANGE_WINDOW: Duration = Duration::from_secs(5);
/// Threshold for repeated identical Range forced refresh (3 requests within 5s).
pub const PLAYBACK_REPEATED_RANGE_COUNT: usize = 3;
/// Window for repeated `PlaybackInfo` forced CDN refresh detection (5 seconds).
pub const PLAYBACK_INFO_REFRESH_WINDOW: Duration = Duration::from_secs(5);
/// Threshold for repeated `PlaybackInfo` forced CDN refresh (3 requests within 5s).
pub const PLAYBACK_INFO_REFRESH_COUNT: usize = 3;

const SWEEP_EVERY_MARKS: u64 = 256;
const SWEEP_MIN_INTERVAL: Duration = Duration::from_secs(30);
const SWEEP_SIZE_THRESHOLD: usize = 1024;
const MAX_REFRESH_ENTRIES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LeaseKey {
    account_name: String,
    source_key: String,
    client_ip: String,
    user_agent: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SourceLeaseKey {
    source_key: String,
    client_ip: String,
    user_agent: String,
}

struct SourceBucket {
    max_exp: Instant,
    accounts: HashMap<String, Instant>,
}

struct AccountBucket {
    max_exp: Instant,
    sources: HashMap<SourceLeaseKey, Instant>,
}

#[derive(Default)]
struct LeaseStore {
    by_key: HashMap<LeaseKey, Instant>,
    by_source: HashMap<SourceLeaseKey, SourceBucket>,
    by_account: HashMap<String, AccountBucket>,
    mark_ops: u64,
    last_sweep: Option<Instant>,
}

impl LeaseStore {
    fn sweep_expired(&mut self, now: Instant) {
        self.last_sweep = Some(now);
        self.by_key.retain(|_, exp| now < *exp);
        self.by_source.retain(|_, bucket| {
            if now >= bucket.max_exp {
                return false;
            }
            bucket.accounts.retain(|_, exp| now < *exp);
            !bucket.accounts.is_empty()
        });
        self.by_account.retain(|_, bucket| {
            if now >= bucket.max_exp {
                return false;
            }
            bucket.sources.retain(|_, exp| now < *exp);
            !bucket.sources.is_empty()
        });
    }
}

#[derive(Debug, Clone)]
struct RefreshCounterEntry {
    range_header: String,
    count: usize,
    expires_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackStateSnapshot {
    pub active_leases: usize,
    pub active_sources: usize,
    pub active_accounts: usize,
    pub pending_detail_preheats: usize,
    pub detail_miss_cache_size: usize,
    pub detail_preheat_enabled: bool,
    pub detail_preheat_debounce_ms: u64,
}

type DetailTimerMap = Arc<Mutex<HashMap<String, (u64, JoinHandle<()>)>>>;

/// Manages 8-second source-level active playback leases, detail-page debounced preheat state,
/// and 3x reopen / repeated-Range forced CDN refresh decisions.
#[derive(Clone)]
pub struct PlaybackStateService {
    leases: Arc<Mutex<LeaseStore>>,
    detail_timers: DetailTimerMap,
    detail_seq: Arc<std::sync::atomic::AtomicU64>,
    detail_miss_cache: Arc<DashMap<String, Instant>>,
    detail_inflight: Arc<DashMap<String, Instant>>,
    detail_config: Arc<Mutex<(bool, u64)>>,
    refresh_state: Arc<Mutex<HashMap<String, RefreshCounterEntry>>>,
}

impl Default for PlaybackStateService {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackStateService {
    pub fn new() -> Self {
        Self {
            leases: Arc::new(Mutex::new(LeaseStore::default())),
            detail_timers: Arc::new(Mutex::new(HashMap::new())),
            detail_seq: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            detail_miss_cache: Arc::new(DashMap::new()),
            detail_inflight: Arc::new(DashMap::new()),
            detail_config: Arc::new(Mutex::new((true, DEFAULT_DETAIL_PREHEAT_DEBOUNCE_MS))),
            refresh_state: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn configure_detail_preheat(&self, enabled: bool, debounce_ms: u64) {
        let clamped = if debounce_ms == 0 {
            DEFAULT_DETAIL_PREHEAT_DEBOUNCE_MS
        } else {
            debounce_ms.clamp(100, 30_000)
        };
        if let Ok(mut cfg) = self.detail_config.lock() {
            *cfg = (enabled, clamped);
        }
    }

    pub fn detail_preheat_settings(&self) -> (bool, Duration) {
        let (enabled, ms) = self
            .detail_config
            .lock()
            .map(|g| *g)
            .unwrap_or((true, DEFAULT_DETAIL_PREHEAT_DEBOUNCE_MS));
        (enabled, Duration::from_millis(ms))
    }

    // -------------------------------------------------------------------------
    // 8s Source-Level Active Playback Lease
    // -------------------------------------------------------------------------

    /// Mark an active playback lease using the default 8-second TTL.
    pub fn mark_default_lease(
        &self,
        account_name: &str,
        source_key: &str,
        client_ip: &str,
        user_agent: &str,
    ) {
        self.mark_lease(
            account_name,
            source_key,
            client_ip,
            user_agent,
            DEFAULT_PLAYBACK_LEASE_TTL,
        );
    }

    /// Mark an active playback lease for `(account, source, client_ip, user_agent)` with `ttl`.
    pub fn mark_lease(
        &self,
        account_name: &str,
        source_key: &str,
        client_ip: &str,
        user_agent: &str,
        ttl: Duration,
    ) {
        self.mark_lease_at(
            Instant::now(),
            account_name,
            source_key,
            client_ip,
            user_agent,
            ttl,
        );
    }

    pub fn mark_lease_at(
        &self,
        now: Instant,
        account_name: &str,
        source_key: &str,
        client_ip: &str,
        user_agent: &str,
        ttl: Duration,
    ) {
        let account_name = account_name.trim();
        let source_key = source_key.trim();
        if account_name.is_empty() || source_key.is_empty() || ttl.is_zero() {
            return;
        }
        let client_ip = client_ip.trim().to_owned();
        let user_agent = user_agent.trim().to_owned();
        let exp = now + ttl;

        let k = LeaseKey {
            account_name: account_name.to_owned(),
            source_key: source_key.to_owned(),
            client_ip: client_ip.clone(),
            user_agent: user_agent.clone(),
        };
        let sk = SourceLeaseKey {
            source_key: source_key.to_owned(),
            client_ip,
            user_agent,
        };

        let Ok(mut store) = self.leases.lock() else {
            return;
        };
        store.by_key.insert(k, exp);

        match store.by_source.get_mut(&sk) {
            Some(sb) => {
                let prev = sb.accounts.insert(account_name.to_owned(), exp);
                if exp > sb.max_exp {
                    sb.max_exp = exp;
                } else if prev.is_some_and(|old| old == sb.max_exp && exp < old) {
                    sb.max_exp = sb.accounts.values().copied().max().unwrap_or(exp);
                }
            }
            None => {
                let mut accounts = HashMap::new();
                accounts.insert(account_name.to_owned(), exp);
                store.by_source.insert(
                    sk.clone(),
                    SourceBucket {
                        max_exp: exp,
                        accounts,
                    },
                );
            }
        }

        match store.by_account.get_mut(account_name) {
            Some(ab) => {
                let prev = ab.sources.insert(sk, exp);
                if exp > ab.max_exp {
                    ab.max_exp = exp;
                } else if prev.is_some_and(|old| old == ab.max_exp && exp < old) {
                    ab.max_exp = ab.sources.values().copied().max().unwrap_or(exp);
                }
            }
            None => {
                let mut sources = HashMap::new();
                sources.insert(sk, exp);
                store.by_account.insert(
                    account_name.to_owned(),
                    AccountBucket {
                        max_exp: exp,
                        sources,
                    },
                );
            }
        }

        store.mark_ops += 1;
        let should_sweep = store
            .last_sweep
            .is_none_or(|t| now.saturating_duration_since(t) >= SWEEP_MIN_INTERVAL)
            && (store.mark_ops.is_multiple_of(SWEEP_EVERY_MARKS)
                || store.by_key.len() > SWEEP_SIZE_THRESHOLD);
        if should_sweep {
            store.sweep_expired(now);
        }
    }

    pub fn has_lease(
        &self,
        account_name: &str,
        source_key: &str,
        client_ip: &str,
        user_agent: &str,
    ) -> bool {
        self.has_lease_at(
            Instant::now(),
            account_name,
            source_key,
            client_ip,
            user_agent,
        )
    }

    pub fn has_lease_at(
        &self,
        now: Instant,
        account_name: &str,
        source_key: &str,
        client_ip: &str,
        user_agent: &str,
    ) -> bool {
        let account_name = account_name.trim();
        let source_key = source_key.trim();
        if account_name.is_empty() || source_key.is_empty() {
            return false;
        }
        let k = LeaseKey {
            account_name: account_name.to_owned(),
            source_key: source_key.to_owned(),
            client_ip: client_ip.trim().to_owned(),
            user_agent: user_agent.trim().to_owned(),
        };
        let Ok(store) = self.leases.lock() else {
            return false;
        };
        store.by_key.get(&k).is_some_and(|exp| now < *exp)
    }

    pub fn has_lease_for_source(
        &self,
        source_key: &str,
        client_ip: &str,
        user_agent: &str,
    ) -> bool {
        self.has_lease_for_source_at(Instant::now(), source_key, client_ip, user_agent)
    }

    pub fn has_lease_for_source_at(
        &self,
        now: Instant,
        source_key: &str,
        client_ip: &str,
        user_agent: &str,
    ) -> bool {
        let source_key = source_key.trim();
        if source_key.is_empty() {
            return false;
        }
        let sk = SourceLeaseKey {
            source_key: source_key.to_owned(),
            client_ip: client_ip.trim().to_owned(),
            user_agent: user_agent.trim().to_owned(),
        };
        let Ok(store) = self.leases.lock() else {
            return false;
        };
        store.by_source.get(&sk).is_some_and(|sb| now < sb.max_exp)
    }

    pub fn has_active_account(&self, account_name: &str) -> bool {
        self.has_active_account_at(Instant::now(), account_name)
    }

    pub fn has_active_account_at(&self, now: Instant, account_name: &str) -> bool {
        let account_name = account_name.trim();
        if account_name.is_empty() {
            return false;
        }
        let Ok(store) = self.leases.lock() else {
            return false;
        };
        store
            .by_account
            .get(account_name)
            .is_some_and(|ab| now < ab.max_exp)
    }

    pub fn sweep_expired(&self) {
        let now = Instant::now();
        if let Ok(mut store) = self.leases.lock() {
            store.sweep_expired(now);
        }
        self.detail_miss_cache.retain(|_, exp| now < *exp);
        self.detail_inflight.retain(|_, exp| now < *exp);
        if let Ok(mut state) = self.refresh_state.lock() {
            state.retain(|_, entry| now < entry.expires_at);
        }
    }

    // -------------------------------------------------------------------------
    // Detail-Page Debounced Preheat State
    // -------------------------------------------------------------------------

    pub fn record_detail_preheat_miss(&self, item_id: &str) {
        let id = item_id.trim();
        if id.is_empty() {
            return;
        }
        let now = Instant::now();
        if self.detail_miss_cache.len() >= MAX_REFRESH_ENTRIES {
            self.detail_miss_cache.retain(|_, exp| now < *exp);
        }
        self.detail_miss_cache
            .insert(id.to_owned(), now + DETAIL_PREHEAT_MISS_TTL);
    }

    pub fn is_detail_preheat_missed(&self, item_id: &str) -> bool {
        let id = item_id.trim();
        if id.is_empty() {
            return false;
        }
        let now = Instant::now();
        if let Some(exp) = self.detail_miss_cache.get(id) {
            if now < *exp {
                return true;
            }
            drop(exp);
            self.detail_miss_cache.remove(id);
        }
        false
    }

    /// Try to claim an in-flight singleflight slot for `(item_id, user_agent, user_key)` so
    /// concurrent detail preheats for the same media do not trigger duplicate 115 requests.
    pub fn try_begin_detail_preheat(
        &self,
        item_id: &str,
        user_agent: &str,
        user_key: &str,
    ) -> Option<String> {
        let id = item_id.trim();
        if id.is_empty() || self.is_detail_preheat_missed(id) {
            return None;
        }
        let sf_key = format!("{}|{}|{}", id, user_agent.trim(), user_key.trim());
        let now = Instant::now();
        if let Some(exp) = self.detail_inflight.get(&sf_key)
            && now < *exp
        {
            return None;
        }
        self.detail_inflight
            .insert(sf_key.clone(), now + Duration::from_secs(25));
        Some(sf_key)
    }

    pub fn finish_detail_preheat(&self, sf_key: &str) {
        self.detail_inflight.remove(sf_key);
    }

    /// Schedule a debounced background preheat task keyed by `(client_ip, item_id)`.
    /// Rapid consecutive triggers for the same `(client_ip, item_id)` cancel the previous pending
    /// timer and reset the debounce delay.
    pub fn schedule_detail_preheat<F, Fut>(
        &self,
        client_ip: &str,
        item_id: &str,
        override_delay: Option<Duration>,
        task: F,
    ) -> bool
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let item_id = item_id.trim();
        if item_id.is_empty() || self.is_detail_preheat_missed(item_id) {
            return false;
        }
        let (enabled, default_delay) = self.detail_preheat_settings();
        if !enabled {
            return false;
        }
        let delay = override_delay.unwrap_or(default_delay);
        let debounce_key = format!("{}|{}", client_ip.trim(), item_id);
        let token = self
            .detail_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let timers = self.detail_timers.clone();
        let key_clone = debounce_key.clone();

        let handle = tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Ok(mut map) = timers.lock()
                && map.get(&key_clone).is_some_and(|(t, _)| *t == token)
            {
                map.remove(&key_clone);
            }
            task().await;
        });

        if let Ok(mut map) = self.detail_timers.lock()
            && let Some((_, prev)) = map.insert(debounce_key, (token, handle))
        {
            prev.abort();
        }
        true
    }

    pub fn cancel_all_detail_preheats(&self) {
        if let Ok(mut map) = self.detail_timers.lock() {
            for (_, (_, handle)) in map.drain() {
                handle.abort();
            }
        }
    }

    // -------------------------------------------------------------------------
    // 3x Reopen & Repeated Range Forced Direct-URL Refresh Judge
    // -------------------------------------------------------------------------

    /// Trigger forced CDN refresh when the same `(client_ip, user_agent)` reopens playback
    /// (`GET` with empty Range or `bytes=0-`) 3 times within 30s, subject to a 60s cooldown
    /// per `(source, user_agent)`.
    pub fn should_refresh_on_playback_reopen(
        &self,
        client_ip: &str,
        source: &str,
        user_agent: &str,
        method: &str,
        range_header: &str,
    ) -> bool {
        self.should_refresh_on_playback_reopen_at(
            Instant::now(),
            client_ip,
            source,
            user_agent,
            method,
            range_header,
        )
    }

    pub fn should_refresh_on_playback_reopen_at(
        &self,
        now: Instant,
        client_ip: &str,
        source: &str,
        user_agent: &str,
        method: &str,
        range_header: &str,
    ) -> bool {
        if client_ip.trim().is_empty()
            || source.trim().is_empty()
            || !method.eq_ignore_ascii_case("GET")
            || !is_playback_reopen_request(range_header)
        {
            return false;
        }

        let count_key = format!(
            "reopen-count|{}|{}|{}",
            source.trim(),
            client_ip.trim(),
            user_agent.trim()
        );
        let cooldown_key = format!("reopen-cooldown|{}|{}", source.trim(), user_agent.trim());

        let Ok(mut state) = self.refresh_state.lock() else {
            return false;
        };
        if state.len() >= MAX_REFRESH_ENTRIES {
            state.retain(|_, v| now < v.expires_at);
        }

        if let Some(cd) = state.get(&cooldown_key) {
            if now < cd.expires_at {
                return false;
            }
            state.remove(&cooldown_key);
        }

        let triggered = bump_refresh_counter(
            &mut state,
            &count_key,
            "reopen",
            now,
            PLAYBACK_REOPEN_REFRESH_WINDOW,
            PLAYBACK_REOPEN_REFRESH_COUNT,
        );
        if !triggered {
            return false;
        }
        state.insert(
            cooldown_key,
            RefreshCounterEntry {
                range_header: "reopen-cooldown".into(),
                count: 1,
                expires_at: now + PLAYBACK_REOPEN_REFRESH_COOLDOWN,
            },
        );
        true
    }

    /// Trigger forced CDN refresh when the same single `Range` header is repeated 3 times
    /// within 5 seconds for `(source, user_agent)`.
    pub fn should_refresh_on_repeated_range(
        &self,
        client_ip: &str,
        source: &str,
        user_agent: &str,
        method: &str,
        range_header: &str,
    ) -> bool {
        self.should_refresh_on_repeated_range_at(
            Instant::now(),
            client_ip,
            source,
            user_agent,
            method,
            range_header,
        )
    }

    pub fn should_refresh_on_repeated_range_at(
        &self,
        now: Instant,
        client_ip: &str,
        source: &str,
        user_agent: &str,
        method: &str,
        range_header: &str,
    ) -> bool {
        if client_ip.trim().is_empty()
            || source.trim().is_empty()
            || !method.eq_ignore_ascii_case("GET")
        {
            return false;
        }
        let range = range_header.trim();
        if range.is_empty()
            || !range.to_ascii_lowercase().starts_with("bytes=")
            || range.contains(',')
        {
            return false;
        }
        let key = format!("range|{}|{}", source.trim(), user_agent.trim());
        let Ok(mut state) = self.refresh_state.lock() else {
            return false;
        };
        if state.len() >= MAX_REFRESH_ENTRIES {
            state.retain(|_, v| now < v.expires_at);
        }
        bump_refresh_counter(
            &mut state,
            &key,
            range,
            now,
            PLAYBACK_REPEATED_RANGE_WINDOW,
            PLAYBACK_REPEATED_RANGE_COUNT,
        )
    }

    /// Combined forced refresh check: evaluates BOTH 3x reopen (30s window, 60s cooldown)
    /// and 3x repeated identical Range (5s window) independently.
    pub fn should_force_refresh_playback(
        &self,
        client_ip: &str,
        source: &str,
        user_agent: &str,
        method: &str,
        range_header: &str,
    ) -> bool {
        self.should_force_refresh_playback_at(
            Instant::now(),
            client_ip,
            source,
            user_agent,
            method,
            range_header,
        )
    }

    pub fn should_force_refresh_playback_at(
        &self,
        now: Instant,
        client_ip: &str,
        source: &str,
        user_agent: &str,
        method: &str,
        range_header: &str,
    ) -> bool {
        let reopen = self.should_refresh_on_playback_reopen_at(
            now,
            client_ip,
            source,
            user_agent,
            method,
            range_header,
        );
        let repeated_range = self.should_refresh_on_repeated_range_at(
            now,
            client_ip,
            source,
            user_agent,
            method,
            range_header,
        );
        reopen || repeated_range
    }

    /// Trigger forced CDN refresh when `PlaybackInfo` is requested 3 times within 5 seconds
    /// for the same `key` (uses an isolated `playbackinfo:` key namespace so it NEVER interferes
    /// with stream `reopen-count` 30s window / 60s cooldown or repeated-Range counters; Go
    /// `plugins/redir302_download.go:390-404` parity).
    pub fn should_refresh_playback_info_cdn(&self, key: &str) -> bool {
        self.should_refresh_playback_info_cdn_at(Instant::now(), key)
    }

    pub fn should_refresh_playback_info_cdn_at(&self, now: Instant, key: &str) -> bool {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return false;
        }
        let state_key = if trimmed.starts_with("playbackinfo:") {
            trimmed.to_owned()
        } else {
            format!("playbackinfo:{trimmed}")
        };
        let Ok(mut state) = self.refresh_state.lock() else {
            return false;
        };
        if state.len() >= MAX_REFRESH_ENTRIES {
            state.retain(|_, v| now < v.expires_at);
        }
        bump_refresh_counter(
            &mut state,
            &state_key,
            "playbackinfo",
            now,
            PLAYBACK_INFO_REFRESH_WINDOW,
            PLAYBACK_INFO_REFRESH_COUNT,
        )
    }

    pub fn snapshot(&self) -> PlaybackStateSnapshot {
        self.sweep_expired();
        let (active_leases, active_sources, active_accounts) = self
            .leases
            .lock()
            .map(|s| (s.by_key.len(), s.by_source.len(), s.by_account.len()))
            .unwrap_or((0, 0, 0));
        let pending_detail_preheats = self.detail_timers.lock().map(|m| m.len()).unwrap_or(0);
        let (detail_preheat_enabled, detail_preheat_debounce_ms) = self
            .detail_config
            .lock()
            .map(|g| *g)
            .unwrap_or((true, DEFAULT_DETAIL_PREHEAT_DEBOUNCE_MS));
        PlaybackStateSnapshot {
            active_leases,
            active_sources,
            active_accounts,
            pending_detail_preheats,
            detail_miss_cache_size: self.detail_miss_cache.len(),
            detail_preheat_enabled,
            detail_preheat_debounce_ms,
        }
    }
}

/// Returns true iff `range_header` represents a playback reopen (empty or `bytes=0-`),
/// NOT a seek/continuation range or multi-range request.
pub fn is_playback_reopen_request(range_header: &str) -> bool {
    let trimmed = range_header.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("bytes=") else {
        return false;
    };
    if rest.contains(',') {
        return false;
    }
    rest.trim() == "0-"
}

fn bump_refresh_counter(
    state: &mut HashMap<String, RefreshCounterEntry>,
    key: &str,
    range_header: &str,
    now: Instant,
    window: Duration,
    threshold: usize,
) -> bool {
    if let Some(entry) = state.get_mut(key)
        && now < entry.expires_at
        && entry.range_header == range_header
    {
        entry.count += 1;
        if entry.count >= threshold {
            state.remove(key);
            return true;
        }
        return false;
    }
    state.insert(
        key.to_owned(),
        RefreshCounterEntry {
            range_header: range_header.to_owned(),
            count: 1,
            expires_at: now + window,
        },
    );
    false
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn playback_lease_tracks_account_and_source_for_8s_window() {
        let svc = PlaybackStateService::new();
        let t0 = Instant::now();
        svc.mark_lease_at(
            t0,
            "main115",
            "pickcode:abc",
            "1.2.3.4",
            "Infuse",
            DEFAULT_PLAYBACK_LEASE_TTL,
        );

        assert!(svc.has_lease_at(
            t0 + Duration::from_secs(7),
            "main115",
            "pickcode:abc",
            "1.2.3.4",
            "Infuse"
        ));
        assert!(svc.has_lease_for_source_at(
            t0 + Duration::from_secs(7),
            "pickcode:abc",
            "1.2.3.4",
            "Infuse"
        ));
        assert!(svc.has_active_account_at(t0 + Duration::from_secs(7), "main115"));

        // Expires at exactly 8s
        assert!(!svc.has_lease_at(
            t0 + Duration::from_secs(8),
            "main115",
            "pickcode:abc",
            "1.2.3.4",
            "Infuse"
        ));
        assert!(!svc.has_lease_for_source_at(
            t0 + Duration::from_secs(8),
            "pickcode:abc",
            "1.2.3.4",
            "Infuse"
        ));
        assert!(!svc.has_active_account_at(t0 + Duration::from_secs(8), "main115"));
    }

    #[test]
    fn three_reopens_within_30s_trigger_refresh_with_60s_cooldown_and_repeated_range() {
        let svc = PlaybackStateService::new();
        let t0 = Instant::now();

        // Continuation range & HEAD must not trigger reopen
        assert!(!is_playback_reopen_request("bytes=1024-"));
        assert!(is_playback_reopen_request("bytes=0-"));
        assert!(is_playback_reopen_request(""));
        assert!(!svc.should_refresh_on_playback_reopen_at(
            t0, "1.1.1.1", "src1", "Infuse", "HEAD", "bytes=0-"
        ));

        // 1st and 2nd reopens do not trigger
        assert!(!svc.should_refresh_on_playback_reopen_at(
            t0, "1.1.1.1", "src1", "Infuse", "GET", "bytes=0-"
        ));
        assert!(!svc.should_refresh_on_playback_reopen_at(
            t0 + Duration::from_secs(5),
            "1.1.1.1",
            "src1",
            "Infuse",
            "GET",
            ""
        ));
        // 3rd reopen within 30s triggers forced refresh
        assert!(svc.should_refresh_on_playback_reopen_at(
            t0 + Duration::from_secs(10),
            "1.1.1.1",
            "src1",
            "Infuse",
            "GET",
            "bytes=0-"
        ));

        // Inside 60s cooldown -> must NOT trigger even on 3 more reopens
        for step in [15, 20, 25] {
            assert!(!svc.should_refresh_on_playback_reopen_at(
                t0 + Duration::from_secs(step),
                "1.1.1.1",
                "src1",
                "Infuse",
                "GET",
                "bytes=0-"
            ));
        }

        // After 60s cooldown (t0 + 71s) -> 3 reopens trigger again
        let t_after = t0 + Duration::from_secs(71);
        assert!(!svc.should_refresh_on_playback_reopen_at(
            t_after, "1.1.1.1", "src1", "Infuse", "GET", "bytes=0-"
        ));
        assert!(!svc.should_refresh_on_playback_reopen_at(
            t_after + Duration::from_secs(2),
            "1.1.1.1",
            "src1",
            "Infuse",
            "GET",
            "bytes=0-"
        ));
        assert!(svc.should_refresh_on_playback_reopen_at(
            t_after + Duration::from_secs(4),
            "1.1.1.1",
            "src1",
            "Infuse",
            "GET",
            "bytes=0-"
        ));

        // Repeated non-zero Range 3x within 5s triggers refresh
        assert!(!svc.should_force_refresh_playback_at(
            t0,
            "1.1.1.1",
            "src2",
            "Infuse",
            "GET",
            "bytes=4096-8191"
        ));
        assert!(!svc.should_force_refresh_playback_at(
            t0 + Duration::from_secs(1),
            "1.1.1.1",
            "src2",
            "Infuse",
            "GET",
            "bytes=4096-8191"
        ));
        assert!(svc.should_force_refresh_playback_at(
            t0 + Duration::from_secs(2),
            "1.1.1.1",
            "src2",
            "Infuse",
            "GET",
            "bytes=4096-8191"
        ));
    }

    #[tokio::test]
    async fn detail_preheat_debounces_rapid_triggers_and_respects_miss_cache() {
        let svc = PlaybackStateService::new();
        let hits = Arc::new(AtomicUsize::new(0));

        for _ in 0..3 {
            let h = hits.clone();
            assert!(svc.schedule_detail_preheat(
                "10.0.0.1",
                "item-42",
                Some(Duration::from_millis(40)),
                move || async move {
                    h.fetch_add(1, Ordering::SeqCst);
                }
            ));
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "debounced 3 triggers into 1 execution"
        );

        svc.record_detail_preheat_miss("item-missing");
        assert!(svc.is_detail_preheat_missed("item-missing"));
        assert!(!svc.schedule_detail_preheat(
            "10.0.0.1",
            "item-missing",
            Some(Duration::from_millis(1)),
            || async {}
        ));
    }

    #[test]
    fn p2_playback_info_cdn_refresh_is_isolated_from_reopen_counter() {
        let svc = PlaybackStateService::new();
        let t0 = Instant::now();

        // Empty key never triggers
        assert!(!svc.should_refresh_playback_info_cdn_at(t0, "   "));

        // 3x PlaybackInfo requests within 5s triggers refresh
        let key = "src1|Infuse";
        assert!(!svc.should_refresh_playback_info_cdn_at(t0, key));
        assert!(!svc.should_refresh_playback_info_cdn_at(t0 + Duration::from_secs(2), key));
        assert!(svc.should_refresh_playback_info_cdn_at(t0 + Duration::from_secs(4), key));

        // Window expiry resets counter (>5s gap does not trigger)
        let t_gap = t0 + Duration::from_secs(10);
        assert!(!svc.should_refresh_playback_info_cdn_at(t_gap, key));
        assert!(!svc.should_refresh_playback_info_cdn_at(t_gap + Duration::from_secs(2), key));
        assert!(!svc.should_refresh_playback_info_cdn_at(t_gap + Duration::from_secs(6), key));

        // Isolation: PlaybackInfo hits must NOT increment or enter cooldown for reopen counter,
        // and reopen 60s cooldown must NOT block PlaybackInfo self-refresh.
        let t_iso = t0 + Duration::from_secs(30);
        // Trigger reopen cooldown on src1|Infuse
        assert!(!svc.should_refresh_on_playback_reopen_at(
            t_iso, "1.1.1.1", "src1", "Infuse", "GET", "bytes=0-"
        ));
        assert!(!svc.should_refresh_on_playback_reopen_at(
            t_iso + Duration::from_secs(1),
            "1.1.1.1",
            "src1",
            "Infuse",
            "GET",
            "bytes=0-"
        ));
        assert!(svc.should_refresh_on_playback_reopen_at(
            t_iso + Duration::from_secs(2),
            "1.1.1.1",
            "src1",
            "Infuse",
            "GET",
            "bytes=0-"
        ));

        // Reopen is now in 60s cooldown, but PlaybackInfo must still trigger independently
        assert!(!svc.should_refresh_playback_info_cdn_at(t_iso + Duration::from_secs(3), key));
        assert!(!svc.should_refresh_playback_info_cdn_at(t_iso + Duration::from_secs(4), key));
        assert!(svc.should_refresh_playback_info_cdn_at(t_iso + Duration::from_secs(5), key));

        // Conversely, 2 PlaybackInfo calls on src2 must not make a single reopen on src2 trigger
        assert!(!svc.should_refresh_playback_info_cdn_at(t_iso, "src2|Infuse"));
        assert!(
            !svc.should_refresh_playback_info_cdn_at(t_iso + Duration::from_secs(1), "src2|Infuse")
        );
        assert!(!svc.should_refresh_on_playback_reopen_at(
            t_iso + Duration::from_secs(2),
            "1.1.1.1",
            "src2",
            "Infuse",
            "GET",
            "bytes=0-"
        ));
    }
}
