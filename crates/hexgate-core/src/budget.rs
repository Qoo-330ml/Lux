use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::error::{HexError, Result};

pub const DEFAULT_DAILY_BUDGET: u64 = 0;
pub const BACKGROUND_BUDGET_CUTOFF_RATIO: f64 = 0.70;

const COOLDOWN_DURATIONS_SECS: [u64; 4] = [60, 300, 900, 1800];
const BACKGROUND_YIELD_POLL_MS: u64 = 10;
const BACKGROUND_YIELD_MAX_SECS: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestPriority {
    /// Interactive 302 playback or explicit user actions. Always prioritized.
    Foreground,
    /// Background STRM scan, upload, organizer, or subscription jobs.
    /// Automatically yields at 70% daily budget and during 405/429 cooldowns.
    Background,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetSnapshot {
    pub account_name: String,
    pub date: String,
    pub used: u64,
    pub daily_budget: u64,
    pub background_limit: u64,
    pub cooldown_until: Option<DateTime<Utc>>,
    pub rate_limit_strikes: u32,
    pub background_blocked: bool,
}

struct AccountBudgetState {
    account_name: String,
    date_key: String,
    used: u64,
    daily_budget: u64,
    cooldown_until: Option<DateTime<Utc>>,
    last_rate_limit_at: Option<DateTime<Utc>>,
    rate_limit_strikes: u32,
}

impl AccountBudgetState {
    fn new(account_name: String) -> Self {
        Self {
            account_name,
            date_key: today_key(),
            used: 0,
            daily_budget: DEFAULT_DAILY_BUDGET,
            cooldown_until: None,
            last_rate_limit_at: None,
            rate_limit_strikes: 0,
        }
    }

    fn roll_day_if_needed(&mut self) {
        let today = today_key();
        if self.date_key != today {
            self.date_key = today;
            self.used = 0;
        }
    }

    fn background_limit(&self) -> u64 {
        if self.daily_budget == 0 {
            0
        } else {
            ((self.daily_budget as f64) * BACKGROUND_BUDGET_CUTOFF_RATIO)
                .floor()
                .max(1.0) as u64
        }
    }

    fn clear_stale_strikes_if_quiet(&mut self, now: DateTime<Utc>) {
        let in_cooldown = self.cooldown_until.is_some_and(|t| t > now);
        if !in_cooldown
            && let Some(last) = self.last_rate_limit_at
            && now.signed_duration_since(last).num_hours() >= 2
        {
            self.rate_limit_strikes = 0;
        }
    }

    fn snapshot(&mut self) -> BudgetSnapshot {
        self.roll_day_if_needed();
        let now = Utc::now();
        self.clear_stale_strikes_if_quiet(now);
        let in_cooldown = self.cooldown_until.is_some_and(|t| t > now);
        let bg_limit = self.background_limit();
        let budget_blocked = bg_limit > 0 && self.used >= bg_limit;
        BudgetSnapshot {
            account_name: self.account_name.clone(),
            date: self.date_key.clone(),
            used: self.used,
            daily_budget: self.daily_budget,
            background_limit: bg_limit,
            cooldown_until: if in_cooldown {
                self.cooldown_until
            } else {
                None
            },
            rate_limit_strikes: self.rate_limit_strikes,
            background_blocked: in_cooldown || budget_blocked,
        }
    }
}

/// Shared per-account 115 API budget & risk-control cooldown tracker.
#[derive(Clone, Default)]
pub struct AccountBudgetRegistry {
    items: Arc<DashMap<String, Arc<Mutex<AccountBudgetState>>>>,
    aliases: Arc<DashMap<String, String>>,
}

impl AccountBudgetRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_alias(&self, slot_name: &str, quota_key: &str) {
        let trimmed_slot = slot_name.trim();
        let slot = trimmed_slot.to_ascii_lowercase();
        let key = quota_key.trim().to_owned();
        if slot.is_empty() || key.is_empty() || slot.eq_ignore_ascii_case(&key) {
            return;
        }
        self.aliases.insert(slot.clone(), key.clone());

        // Migrate any pre-existing state recorded under the slot name into the canonical quota_key bucket.
        let mut orphan_states = Vec::new();
        for candidate in [trimmed_slot.to_owned(), slot] {
            if !candidate.eq_ignore_ascii_case(&key)
                && let Some((_, removed)) = self.items.remove(&candidate)
            {
                orphan_states.push(removed);
            }
        }
        if orphan_states.is_empty() {
            return;
        }

        let target = self
            .items
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(AccountBudgetState::new(key.clone()))))
            .clone();
        let mut target_guard = target.lock();
        target_guard.roll_day_if_needed();
        for orphan in orphan_states {
            let mut old_guard = orphan.lock();
            old_guard.roll_day_if_needed();
            if old_guard.date_key == target_guard.date_key {
                target_guard.used = target_guard.used.saturating_add(old_guard.used);
            }
            if target_guard.daily_budget == 0 && old_guard.daily_budget > 0 {
                target_guard.daily_budget = old_guard.daily_budget;
            }
            if let Some(old_until) = old_guard.cooldown_until
                && target_guard.cooldown_until.is_none_or(|t| old_until > t)
            {
                target_guard.cooldown_until = Some(old_until);
            }
            if let Some(old_last) = old_guard.last_rate_limit_at
                && target_guard.last_rate_limit_at.is_none_or(|t| old_last > t)
            {
                target_guard.last_rate_limit_at = Some(old_last);
            }
            target_guard.rate_limit_strikes = target_guard
                .rate_limit_strikes
                .max(old_guard.rate_limit_strikes);
        }
    }

    pub fn resolve_key(&self, account_name: &str) -> String {
        let trimmed = account_name.trim();
        if trimmed.is_empty() {
            return "_default".to_owned();
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(mapped) = self.aliases.get(&lower) {
            return mapped.value().clone();
        }
        trimmed.to_owned()
    }

    fn entry(&self, account_name: &str) -> Arc<Mutex<AccountBudgetState>> {
        let key = self.resolve_key(account_name);
        self.items
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(AccountBudgetState::new(key))))
            .clone()
    }

    pub fn set_daily_budget(&self, account_name: &str, daily_budget: u64) {
        let state = self.entry(account_name);
        let mut guard = state.lock();
        guard.daily_budget = daily_budget;
    }

    /// Check budget & cooldown and record 1 API call if allowed.
    pub fn acquire(&self, account_name: &str, priority: RequestPriority) -> Result<()> {
        let state = self.entry(account_name);
        let mut guard = state.lock();
        guard.roll_day_if_needed();
        let now = Utc::now();

        if priority == RequestPriority::Background {
            if let Some(until) = guard.cooldown_until
                && until > now
            {
                return Err(HexError::RateLimitCooldown {
                    account: guard.account_name.clone(),
                    until: until.to_rfc3339(),
                });
            }
            let bg_limit = guard.background_limit();
            if bg_limit > 0 && guard.used >= bg_limit {
                return Err(HexError::DailyBudgetExceeded {
                    account: guard.account_name.clone(),
                    used: guard.used,
                    limit: bg_limit,
                });
            }
        }

        guard.used += 1;
        Ok(())
    }

    /// Record a 405/429 rate-limit strike and enter progressive cooldown (1m -> 5m -> 15m -> 30m).
    pub fn record_rate_limit(&self, account_name: &str) -> DateTime<Utc> {
        let state = self.entry(account_name);
        let mut guard = state.lock();
        let now = Utc::now();

        // Reset escalation if last strike was > 2 hours ago.
        if let Some(last) = guard.last_rate_limit_at
            && now.signed_duration_since(last).num_hours() >= 2
        {
            guard.rate_limit_strikes = 0;
        }
        guard.last_rate_limit_at = Some(now);
        let idx = (guard.rate_limit_strikes as usize).min(COOLDOWN_DURATIONS_SECS.len() - 1);
        guard.rate_limit_strikes = guard.rate_limit_strikes.saturating_add(1);
        let until = now + chrono::Duration::seconds(COOLDOWN_DURATIONS_SECS[idx] as i64);
        guard.cooldown_until = Some(until);
        until
    }

    pub fn snapshot(&self, account_name: &str) -> BudgetSnapshot {
        let state = self.entry(account_name);
        let mut guard = state.lock();
        guard.snapshot()
    }

    pub fn list_snapshots(&self) -> Vec<BudgetSnapshot> {
        self.items
            .iter()
            .map(|entry| entry.value().lock().snapshot())
            .collect()
    }
}

/// Simple, accurate async QPS pacer (no external rate-limit crate needed).
#[derive(Clone)]
pub struct ApiPacer {
    min_interval: Duration,
    next_allowed: Arc<AsyncMutex<Instant>>,
}

impl ApiPacer {
    pub fn new(qps: f64) -> Self {
        let interval = if qps <= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(1.0 / qps)
        };
        Self {
            min_interval: interval,
            next_allowed: Arc::new(AsyncMutex::new(Instant::now())),
        }
    }

    pub async fn wait(&self) {
        if self.min_interval.is_zero() {
            return;
        }
        let mut guard = self.next_allowed.lock().await;
        let now = Instant::now();
        if *guard > now {
            let sleep_dur = *guard - now;
            *guard += self.min_interval;
            drop(guard);
            tokio::time::sleep(sleep_dur).await;
        } else {
            *guard = now + self.min_interval;
        }
    }
}

/// Priority-aware async QPS pacer matching Go `limiter.go`:
/// - Single combined QPS bucket shared across all sibling sessions of the same 115 UID
/// - `RequestPriority::Background` automatically yields (10ms poll, up to 5s) while any
///   `RequestPriority::Foreground` (302 playback / interactive) request is waiting.
#[derive(Clone)]
pub struct PriorityPacer {
    min_interval_nanos: Arc<AtomicU64>,
    next_allowed: Arc<AsyncMutex<Instant>>,
    high_waiters: Arc<AtomicUsize>,
}

struct HighWaiterGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for HighWaiterGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

impl PriorityPacer {
    pub fn new(qps: f64) -> Self {
        Self {
            min_interval_nanos: Arc::new(AtomicU64::new(qps_to_interval_nanos(qps))),
            next_allowed: Arc::new(AsyncMutex::new(Instant::now())),
            high_waiters: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn set_qps(&self, qps: f64) {
        self.min_interval_nanos
            .store(qps_to_interval_nanos(qps), Ordering::Release);
    }

    pub fn qps(&self) -> f64 {
        let nanos = self.min_interval_nanos.load(Ordering::Acquire);
        if nanos == 0 {
            0.0
        } else {
            1_000_000_000.0 / (nanos as f64)
        }
    }

    pub fn high_waiters(&self) -> usize {
        self.high_waiters.load(Ordering::Acquire)
    }

    pub async fn wait(&self, priority: RequestPriority) {
        let nanos = self.min_interval_nanos.load(Ordering::Acquire);
        if nanos == 0 {
            return;
        }
        let min_interval = Duration::from_nanos(nanos);

        let _fg_guard = if priority == RequestPriority::Foreground {
            self.high_waiters.fetch_add(1, Ordering::AcqRel);
            Some(HighWaiterGuard {
                counter: self.high_waiters.clone(),
            })
        } else {
            let yield_start = Instant::now();
            while self.high_waiters.load(Ordering::Acquire) > 0
                && yield_start.elapsed() < Duration::from_secs(BACKGROUND_YIELD_MAX_SECS)
            {
                tokio::time::sleep(Duration::from_millis(BACKGROUND_YIELD_POLL_MS)).await;
            }
            None
        };

        let mut guard = self.next_allowed.lock().await;
        let now = Instant::now();
        if *guard > now {
            let sleep_dur = *guard - now;
            *guard += min_interval;
            drop(guard);
            tokio::time::sleep(sleep_dur).await;
        } else {
            *guard = now + min_interval;
        }
    }
}

fn qps_to_interval_nanos(qps: f64) -> u64 {
    if qps <= 0.0 || !qps.is_finite() {
        0
    } else {
        Duration::from_secs_f64(1.0 / qps)
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }
}

/// Process-wide / pool-wide registry of UID-shared `PriorityPacer`s so sibling cookies
/// belonging to the same 115 account share a single combined QPS limit.
#[derive(Clone, Default)]
pub struct SharedPacerRegistry {
    pacers: Arc<DashMap<String, PriorityPacer>>,
}

impl SharedPacerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_or_create(&self, key: &str, qps: f64) -> PriorityPacer {
        let canonical = {
            let trimmed = key.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                "_default".to_owned()
            } else {
                trimmed
            }
        };
        if let Some(existing) = self.pacers.get(&canonical) {
            let pacer = existing.value().clone();
            if qps > 0.0 {
                pacer.set_qps(qps);
            }
            return pacer;
        }
        self.pacers
            .entry(canonical)
            .or_insert_with(|| PriorityPacer::new(qps))
            .value()
            .clone()
    }

    pub fn len(&self) -> usize {
        self.pacers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pacers.is_empty()
    }
}

fn today_key() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_cuts_off_at_70_percent_while_foreground_passes() {
        let reg = AccountBudgetRegistry::new();
        reg.register_alias("main", "uid:1001");
        reg.set_daily_budget("main", 10);

        for _ in 0..7 {
            reg.acquire("main", RequestPriority::Background).unwrap();
        }
        // 8th background request hits 70% cutoff
        assert!(matches!(
            reg.acquire("uid:1001", RequestPriority::Background),
            Err(HexError::DailyBudgetExceeded { .. })
        ));
        // Foreground playback request still succeeds
        reg.acquire("main", RequestPriority::Foreground).unwrap();
    }

    #[test]
    fn daily_budget_one_enforces_background_cutoff_instead_of_unlimited() {
        let reg = AccountBudgetRegistry::new();
        reg.set_daily_budget("tiny", 1);
        assert_eq!(reg.snapshot("tiny").background_limit, 1);
        reg.acquire("tiny", RequestPriority::Background).unwrap();
        assert!(matches!(
            reg.acquire("tiny", RequestPriority::Background),
            Err(HexError::DailyBudgetExceeded { limit: 1, .. })
        ));
    }

    #[test]
    fn register_alias_migrates_existing_usage_and_cooldown_to_canonical_uid() {
        let reg = AccountBudgetRegistry::new();
        reg.set_daily_budget("slot-a", 10);
        reg.acquire("slot-a", RequestPriority::Background).unwrap();
        reg.acquire("slot-a", RequestPriority::Background).unwrap();
        reg.record_rate_limit("slot-a");

        reg.register_alias("slot-a", "uid:999");
        let snap = reg.snapshot("uid:999");
        assert_eq!(snap.used, 2);
        assert_eq!(snap.daily_budget, 10);
        assert_eq!(snap.rate_limit_strikes, 1);
        assert!(snap.background_blocked);
        assert!(matches!(
            reg.acquire("slot-a", RequestPriority::Background),
            Err(HexError::RateLimitCooldown { .. })
        ));
    }

    #[test]
    fn rate_limit_blocks_background_requests() {
        let reg = AccountBudgetRegistry::new();
        reg.record_rate_limit("acc1");
        assert!(matches!(
            reg.acquire("acc1", RequestPriority::Background),
            Err(HexError::RateLimitCooldown { .. })
        ));
        reg.acquire("acc1", RequestPriority::Foreground).unwrap();
    }

    #[tokio::test]
    async fn shared_pacer_registry_shares_bucket_and_prioritizes_foreground() {
        let registry = SharedPacerRegistry::new();
        let p1 = registry.get_or_create("uid:1001", 20.0);
        let p2 = registry.get_or_create("UID:1001", 20.0);
        assert_eq!(registry.len(), 1);
        // Simulate a foreground waiter holding high_waiters
        p1.high_waiters.fetch_add(1, Ordering::AcqRel);
        let bg_task = tokio::spawn({
            let p2 = p2.clone();
            async move {
                let start = Instant::now();
                p2.wait(RequestPriority::Background).await;
                start.elapsed()
            }
        });
        tokio::time::sleep(Duration::from_millis(45)).await;
        p1.high_waiters.fetch_sub(1, Ordering::AcqRel);
        let waited = bg_task.await.unwrap();
        assert!(waited >= Duration::from_millis(35));
    }
}
