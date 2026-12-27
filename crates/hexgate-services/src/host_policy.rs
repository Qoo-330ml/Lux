//! Per-storage host policy enforcement registry (`HostPolicyRegistry`):
//! - Parses per-storage policies from `PluginInstanceConfig` (`qps`, `max_concurrency`,
//!   `bound_emby_users`, `priority`, `stream_mode`, `cache_ttl_sec`).
//! - Enforces per-storage concurrency semaphore + QPS pacing via `acquire_permit(storage_id)`.
//! - Selects the best storage candidate for an Emby user via `select_storage_for_user(candidates, emby_user_id)`
//!   respecting `bound_emby_users` and `priority`.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use hexgate_core::config::PluginInstanceConfig;
use hexgate_core::{HexError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::filemanager::normalize_storage_id;

pub const DEFAULT_POLICY_CACHE_TTL_SEC: u64 = 60;

/// Host-enforced scheduling, concurrency, caching, and user-routing policy for one storage instance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StorageHostPolicy {
    pub storage_id: String,
    #[serde(default)]
    pub qps: f64,
    #[serde(default)]
    pub max_concurrency: usize,
    #[serde(default)]
    pub bound_emby_users: Vec<String>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub stream_mode: String,
    #[serde(default = "default_cache_ttl_sec")]
    pub cache_ttl_sec: u64,
    #[serde(default)]
    pub load_balance_enabled: bool,
    #[serde(default)]
    pub role: String,
}

fn default_cache_ttl_sec() -> u64 {
    DEFAULT_POLICY_CACHE_TTL_SEC
}

impl Default for StorageHostPolicy {
    fn default() -> Self {
        Self {
            storage_id: String::new(),
            qps: 0.0,
            max_concurrency: 0,
            bound_emby_users: Vec::new(),
            priority: 0,
            stream_mode: String::new(),
            cache_ttl_sec: DEFAULT_POLICY_CACHE_TTL_SEC,
            load_balance_enabled: false,
            role: String::new(),
        }
    }
}

impl StorageHostPolicy {
    /// Parse a `StorageHostPolicy` from a `PluginInstanceConfig`.
    pub fn from_plugin(inst: &PluginInstanceConfig) -> Self {
        let storage_id = primary_plugin_storage_id(inst);
        let extra_json = serde_json::to_value(&inst.extra).ok();
        let policy_extra_json = serde_json::to_value(&inst.host_policy.extra).ok();

        let mut max_concurrency = inst.host_policy.max_concurrent;
        if max_concurrency == 0 {
            max_concurrency = extract_u64_field(policy_extra_json.as_ref(), &["max_concurrency"])
                .or_else(|| {
                    extract_u64_field(extra_json.as_ref(), &["max_concurrency", "max_concurrent"])
                })
                .unwrap_or(0) as usize;
        }

        let cache_ttl_sec =
            extract_u64_field(policy_extra_json.as_ref(), &["cache_ttl_sec", "cache_ttl"])
                .or_else(|| {
                    extract_u64_field(extra_json.as_ref(), &["cache_ttl_sec", "cache_ttl"])
                })
                .filter(|&v| v > 0)
                .unwrap_or(DEFAULT_POLICY_CACHE_TTL_SEC);

        let mut seen = HashSet::new();
        let mut bound_emby_users = Vec::new();
        for u in &inst.host_policy.bound_emby_users {
            let id = u.id.trim();
            if !id.is_empty() && seen.insert(id.to_ascii_lowercase()) {
                bound_emby_users.push(id.to_owned());
            }
            let name = u.name.trim();
            if !name.is_empty() && seen.insert(name.to_ascii_lowercase()) {
                bound_emby_users.push(name.to_owned());
            }
        }

        Self {
            storage_id,
            qps: inst.host_policy.qps.max(0.0),
            max_concurrency,
            bound_emby_users,
            priority: inst.host_policy.priority,
            stream_mode: inst.stream_mode.trim().to_ascii_lowercase(),
            cache_ttl_sec,
            load_balance_enabled: inst.host_policy.load_balance_enabled,
            role: inst.host_policy.role.trim().to_ascii_lowercase(),
        }
    }

    pub fn is_bound_to_user(&self, emby_user_id: &str) -> bool {
        let target = emby_user_id.trim();
        if target.is_empty() {
            return false;
        }
        self.bound_emby_users
            .iter()
            .any(|u| u.trim().eq_ignore_ascii_case(target))
    }

    pub fn is_restricted_to_other_users(&self, emby_user_id: &str) -> bool {
        if self.bound_emby_users.is_empty() {
            return false;
        }
        !self.is_bound_to_user(emby_user_id)
    }
}

/// RAII permit enforcing per-storage concurrency limits. Releasing it frees the slot.
pub struct HostPolicyPermit {
    storage_id: String,
    _semaphore_permit: Option<OwnedSemaphorePermit>,
}

impl std::fmt::Debug for HostPolicyPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostPolicyPermit")
            .field("storage_id", &self.storage_id)
            .field("bounded", &self._semaphore_permit.is_some())
            .finish()
    }
}

impl HostPolicyPermit {
    pub fn storage_id(&self) -> &str {
        &self.storage_id
    }
}

struct StoragePolicyEntry {
    policy: StorageHostPolicy,
    semaphore: Option<Arc<Semaphore>>,
    next_allowed_at: Mutex<Instant>,
}

impl StoragePolicyEntry {
    fn new(policy: StorageHostPolicy) -> Self {
        let semaphore = if policy.max_concurrency > 0 {
            Some(Arc::new(Semaphore::new(policy.max_concurrency)))
        } else {
            None
        };
        Self {
            policy,
            semaphore,
            next_allowed_at: Mutex::new(Instant::now()),
        }
    }
}

/// Thread-safe registry storing per-storage policies, concurrency semaphores, and QPS pacers.
#[derive(Clone, Default)]
pub struct HostPolicyRegistry {
    entries: Arc<DashMap<String, Arc<StoragePolicyEntry>>>,
}

impl HostPolicyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Synchronize policies from configured `PluginInstanceConfig` entries.
    /// Enabled storage plugins are indexed by normalized name (and id alias when distinct).
    pub fn sync_from_plugins(&self, plugins: &[PluginInstanceConfig]) {
        let mut active_keys: HashSet<String> = HashSet::new();

        for inst in plugins {
            if !inst.enabled {
                continue;
            }
            let primary_key = canonical_key(&primary_plugin_storage_id(inst));
            if primary_key.is_empty() {
                continue;
            }
            let policy = StorageHostPolicy::from_plugin(inst);
            let entry = self.build_or_reuse_entry(&primary_key, policy);
            self.entries.insert(primary_key.clone(), entry.clone());
            active_keys.insert(primary_key.clone());

            let id_key = canonical_key(inst.id.trim());
            if !id_key.is_empty() && id_key != primary_key {
                self.entries.insert(id_key.clone(), entry);
                active_keys.insert(id_key);
            }
        }

        self.entries.retain(|k, _| active_keys.contains(k));
    }

    /// Insert or update a single storage policy directly.
    pub fn upsert_policy(&self, mut policy: StorageHostPolicy) {
        let key = canonical_key(&policy.storage_id);
        if key.is_empty() {
            return;
        }
        policy.storage_id = normalize_storage_id(&policy.storage_id).to_owned();
        let entry = self.build_or_reuse_entry(&key, policy);
        self.entries.insert(key, entry);
    }

    pub fn remove_policy(&self, storage_id: &str) {
        let key = canonical_key(storage_id);
        if !key.is_empty() {
            self.entries.remove(&key);
        }
    }

    pub fn get_policy(&self, storage_id: &str) -> Option<StorageHostPolicy> {
        let key = canonical_key(storage_id);
        self.entries.get(&key).map(|e| e.policy.clone())
    }

    pub fn cache_ttl_for(&self, storage_id: &str, fallback: Duration) -> Duration {
        self.get_policy(storage_id)
            .filter(|p| p.cache_ttl_sec > 0)
            .map(|p| Duration::from_secs(p.cache_ttl_sec))
            .unwrap_or(fallback)
    }

    pub fn list_policies(&self) -> Vec<StorageHostPolicy> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in self.entries.iter() {
            let sid = item.value().policy.storage_id.to_ascii_lowercase();
            if seen.insert(sid) {
                out.push(item.value().policy.clone());
            }
        }
        out.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.storage_id.cmp(&b.storage_id))
        });
        out
    }

    /// Acquire a per-storage permit enforcing both concurrency semaphore (`max_concurrency`)
    /// and smooth QPS pacing (`qps`). Returns immediately with an unbounded permit when no
    /// policy is registered for `storage_id`.
    pub async fn acquire_permit(&self, storage_id: &str) -> Result<HostPolicyPermit> {
        let norm = normalize_storage_id(storage_id).to_owned();
        let key = canonical_key(storage_id);
        let Some(entry) = self.entries.get(&key).map(|r| r.value().clone()) else {
            return Ok(HostPolicyPermit {
                storage_id: norm,
                _semaphore_permit: None,
            });
        };

        let sem_permit = if let Some(ref sem) = entry.semaphore {
            let p = sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| HexError::Other(format!("host policy semaphore closed for {norm}")))?;
            Some(p)
        } else {
            None
        };

        if entry.policy.qps > 0.0 {
            let interval = Duration::from_secs_f64(1.0 / entry.policy.qps);
            let wait_until = {
                let mut next_guard = entry.next_allowed_at.lock().await;
                let now = Instant::now();
                let scheduled = if *next_guard > now { *next_guard } else { now };
                *next_guard = scheduled + interval;
                scheduled
            };
            let now = Instant::now();
            if wait_until > now {
                tokio::time::sleep(wait_until - now).await;
            }
        }

        Ok(HostPolicyPermit {
            storage_id: norm,
            _semaphore_permit: sem_permit,
        })
    }

    /// Non-blocking variant of `acquire_permit` that fails fast with `HexError::RateLimited`
    /// when concurrency slots are exhausted.
    pub fn try_acquire_permit(&self, storage_id: &str) -> Result<HostPolicyPermit> {
        let norm = normalize_storage_id(storage_id).to_owned();
        let key = canonical_key(storage_id);
        let Some(entry) = self.entries.get(&key).map(|r| r.value().clone()) else {
            return Ok(HostPolicyPermit {
                storage_id: norm,
                _semaphore_permit: None,
            });
        };
        let sem_permit = if let Some(ref sem) = entry.semaphore {
            let p = sem.clone().try_acquire_owned().map_err(|_| {
                HexError::RateLimited(format!(
                    "storage '{norm}' reached max_concurrency ({})",
                    entry.policy.max_concurrency
                ))
            })?;
            Some(p)
        } else {
            None
        };
        Ok(HostPolicyPermit {
            storage_id: norm,
            _semaphore_permit: sem_permit,
        })
    }

    /// Select the highest-priority eligible storage from `candidates` for `emby_user_id`:
    /// 1. Candidates explicitly bound to `emby_user_id` take precedence over unbound/shared candidates.
    /// 2. Candidates bound exclusively to OTHER users are excluded.
    /// 3. Within the winning tier, higher `priority` wins (preserving original order on ties).
    pub fn select_storage_for_user(
        &self,
        candidates: &[String],
        emby_user_id: &str,
    ) -> Option<String> {
        if candidates.is_empty() {
            return None;
        }
        let user = emby_user_id.trim();
        let mut bound_matches: Vec<(i32, usize, String)> = Vec::new();
        let mut unbound_matches: Vec<(i32, usize, String)> = Vec::new();

        for (idx, raw) in candidates.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = canonical_key(trimmed);
            if let Some(entry) = self.entries.get(&key) {
                let policy = &entry.value().policy;
                if !policy.bound_emby_users.is_empty() {
                    if !user.is_empty() && policy.is_bound_to_user(user) {
                        bound_matches.push((policy.priority, idx, trimmed.to_owned()));
                    }
                    // Otherwise restricted to other users -> exclude
                } else {
                    unbound_matches.push((policy.priority, idx, trimmed.to_owned()));
                }
            } else {
                // No policy configured -> shared/unbound with default priority 0
                unbound_matches.push((0, idx, trimmed.to_owned()));
            }
        }

        let pool = if !bound_matches.is_empty() {
            &mut bound_matches
        } else {
            &mut unbound_matches
        };
        if pool.is_empty() {
            return None;
        }
        // Highest priority first; earliest index breaks ties.
        pool.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Some(pool[0].2.clone())
    }

    fn build_or_reuse_entry(
        &self,
        key: &str,
        policy: StorageHostPolicy,
    ) -> Arc<StoragePolicyEntry> {
        if let Some(existing) = self.entries.get(key)
            && existing.policy.max_concurrency == policy.max_concurrency
        {
            return Arc::new(StoragePolicyEntry {
                policy,
                semaphore: existing.semaphore.clone(),
                next_allowed_at: Mutex::new(Instant::now()),
            });
        }
        Arc::new(StoragePolicyEntry::new(policy))
    }
}

fn primary_plugin_storage_id(inst: &PluginInstanceConfig) -> String {
    let raw = if !inst.name.trim().is_empty() {
        inst.name.trim()
    } else {
        inst.id.trim()
    };
    normalize_storage_id(raw).to_owned()
}

fn canonical_key(storage_id: &str) -> String {
    normalize_storage_id(storage_id).to_ascii_lowercase()
}

fn extract_u64_field(obj: Option<&Value>, keys: &[&str]) -> Option<u64> {
    let map = obj?.as_object()?;
    for &k in keys {
        if let Some(v) = map.get(k) {
            if let Some(n) = v.as_u64() {
                return Some(n);
            }
            if let Some(n) = v.as_i64()
                && n >= 0
            {
                return Some(n as u64);
            }
            if let Some(f) = v.as_f64()
                && f >= 0.0
            {
                return Some(f as u64);
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.trim().parse::<u64>()
            {
                return Some(n);
            }
        }
    }
    None
}
