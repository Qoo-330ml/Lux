//! Bounded, short-lived cache primitives shared by the request authentication and media access
//! caches.
//!
//! The Web session resolver, the Emby token resolver and [`crate::application::access`] all repeat
//! the same small database reads on every request. The TTL below removes those round trips for
//! back-to-back requests (a browser opens many connections per page).
//!
//! The cache only stores values and timestamps. What makes a value trustworthy is the snapshot the
//! caller captured *before* its read and stores inside the value: each consumer validates its own
//! epoch type on every hit ([`crate::storage::AuthCacheEpochs`] for principals,
//! [`crate::storage::AccessChangeEpochs`] for access answers), so this module never has to know how
//! a write invalidates a cache.
//!
//! Secrets and decisions are never cached here. The cached payload is data (a session row, a user, a
//! device identity, a restriction policy) and every request still evaluates the rule tables and the
//! address the access-IP resolver produced.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    application::user_access_rules::{
        IpBlacklistEvaluationError, MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST,
    },
    network::{IpCidr, normalize_mapped_ipv4},
};

/// Upper bound on cached parsed CIDR rules.
const PARSED_IP_CIDR_CACHE_MAX_ENTRIES: usize = 2_048;

/// How long an entry may be reused. Short enough that a missed invalidation would still self-heal
/// quickly; the epoch snapshots are what make revocations immediate.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(5);

/// Upper bound for one cache; pruning drops expired entries first and only clears the whole map
/// when a burst fills it faster than the TTL drains it.
pub(crate) const CACHE_MAX_ENTRIES: usize = 4_096;

/// A cached value and the moment it was stored.
pub(crate) struct ExpiringCacheEntry<V> {
    value: Arc<V>,
    stored_at: Instant,
}

impl<V> Clone for ExpiringCacheEntry<V> {
    fn clone(&self) -> Self {
        Self {
            value: Arc::clone(&self.value),
            stored_at: self.stored_at,
        }
    }
}

impl<V> ExpiringCacheEntry<V> {
    pub(crate) fn value(&self) -> Arc<V> {
        Arc::clone(&self.value)
    }
}

/// Cache key to [`ExpiringCacheEntry`] map with a TTL and a hard entry bound.
pub(crate) struct ExpiringCache<V> {
    entries: Mutex<HashMap<Vec<u8>, ExpiringCacheEntry<V>>>,
}

impl<V> Default for ExpiringCache<V> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<V> ExpiringCache<V> {
    /// Returns the entry for `key` when it is younger than [`CACHE_TTL`].
    ///
    /// This only enforces the age bound; the caller must still compare the snapshot it stored with
    /// the value against its own invalidation epochs.
    pub(crate) fn lookup(&self, key: &[u8], now: Instant) -> Option<ExpiringCacheEntry<V>> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry = entries.get(key)?;
        (now.saturating_duration_since(entry.stored_at) < CACHE_TTL).then(|| entry.clone())
    }

    /// Inserts or replaces `key`.
    pub(crate) fn store(&self, key: Vec<u8>, value: V, now: Instant) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if entries.len() >= CACHE_MAX_ENTRIES {
            entries.retain(|_, entry| now.saturating_duration_since(entry.stored_at) < CACHE_TTL);
            if entries.len() >= CACHE_MAX_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(
            key,
            ExpiringCacheEntry {
                value: Arc::new(value),
                stored_at: now,
            },
        );
    }

    /// Removes `key` if present.
    pub(crate) fn remove(&self, key: &[u8]) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        entries.remove(key);
    }
}

/// Bounded cache of parsed [`IpCidr`] values keyed by their stored rule string.
///
/// The blacklist rule rows themselves are still fetched per request so raw-SQL test fixtures and
/// external rule updates are never served stale; this cache avoids reparsing every stored CIDR
/// string on every authenticated request while preserving exact fail-closed validation.
#[derive(Debug, Default)]
pub(crate) struct ParsedIpCidrCache {
    entries: Mutex<HashMap<String, IpCidr>>,
}

impl ParsedIpCidrCache {
    pub(crate) fn matches_address<'a, I>(
        &self,
        address: IpAddr,
        rules: I,
    ) -> Result<bool, IpBlacklistEvaluationError>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let address = normalize_mapped_ipv4(address);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut count = 0usize;
        let mut matched = false;
        for rule in rules {
            count = count.saturating_add(1);
            if count > MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST {
                return Err(IpBlacklistEvaluationError::TooManyRules);
            }
            let cidr = if let Some(cached) = entries.get(rule) {
                *cached
            } else {
                let parsed = IpCidr::parse(rule)
                    .map_err(|_| IpBlacklistEvaluationError::InvalidStoredRule)?;
                if entries.len() >= PARSED_IP_CIDR_CACHE_MAX_ENTRIES {
                    entries.clear();
                }
                entries.insert(rule.to_owned(), parsed);
                parsed
            };
            if !matched && cidr.contains(address) {
                matched = true;
            }
        }
        Ok(matched)
    }

    /// Parses and validates every stored CIDR string in `rules` (failing closed on overflow or any
    /// malformed rule), reusing cached parsed [`IpCidr`] entries.
    pub(crate) fn parse_rules<'a, I>(
        &self,
        rules: I,
    ) -> Result<Arc<[IpCidr]>, IpBlacklistEvaluationError>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut parsed_list = Vec::new();
        for rule in rules {
            if parsed_list.len() >= MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST {
                return Err(IpBlacklistEvaluationError::TooManyRules);
            }
            let cidr = if let Some(cached) = entries.get(rule) {
                *cached
            } else {
                let parsed = IpCidr::parse(rule)
                    .map_err(|_| IpBlacklistEvaluationError::InvalidStoredRule)?;
                if entries.len() >= PARSED_IP_CIDR_CACHE_MAX_ENTRIES {
                    entries.clear();
                }
                entries.insert(rule.to_owned(), parsed);
                parsed
            };
            parsed_list.push(cidr);
        }
        Ok(parsed_list.into())
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// Cached rule snapshot for one `(user_id, normalized_device_id, normalized_client_name)` tuple.
///
/// IP allow/deny decisions are NEVER stored here: only the pre-parsed CIDR list (or fail-closed
/// evaluation error) and the static device/client match flag are cached under `rules_epoch`. Every
/// request still evaluates its live `client_ip` against `ip_rules`.
pub(crate) struct CachedAccessRuleSnapshot {
    rules_epoch: u64,
    ip_rules: Result<Arc<[IpCidr]>, IpBlacklistEvaluationError>,
    pub(crate) device_or_client_matched: bool,
}

impl CachedAccessRuleSnapshot {
    pub(crate) fn ip_rules(&self) -> Result<&Arc<[IpCidr]>, IpBlacklistEvaluationError> {
        self.ip_rules.as_ref().map_err(|err| *err)
    }
}

/// Short-TTL (`CACHE_TTL = 5s`), `AuthCacheEpochs::rules`-gated cache of parsed access blacklist
/// rule snapshots keyed by `(user_id, normalized_device_id, normalized_client_name)`.
pub(crate) struct AccessRuleSnapshotCache {
    entries: ExpiringCache<CachedAccessRuleSnapshot>,
    parsed_cidrs: Arc<ParsedIpCidrCache>,
}

impl Default for AccessRuleSnapshotCache {
    fn default() -> Self {
        Self {
            entries: ExpiringCache::default(),
            parsed_cidrs: Arc::new(ParsedIpCidrCache::default()),
        }
    }
}

impl AccessRuleSnapshotCache {
    pub(crate) fn with_parsed_cidrs(parsed_cidrs: Arc<ParsedIpCidrCache>) -> Self {
        Self {
            entries: ExpiringCache::default(),
            parsed_cidrs,
        }
    }

    pub(crate) fn lookup(
        &self,
        user_id: &str,
        normalized_device_id: Option<&str>,
        normalized_client_name: Option<&str>,
        current_rules_epoch: u64,
    ) -> Option<Arc<CachedAccessRuleSnapshot>> {
        let key =
            access_rule_snapshot_cache_key(user_id, normalized_device_id, normalized_client_name);
        let entry = self.entries.lookup(&key, Instant::now())?;
        let snapshot = entry.value();
        (snapshot.rules_epoch == current_rules_epoch).then_some(snapshot)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn store_raw(
        &self,
        user_id: &str,
        normalized_device_id: Option<&str>,
        normalized_client_name: Option<&str>,
        snapshot_rules_epoch: u64,
        current_rules_epoch: u64,
        raw_ip_rules: &[String],
        device_or_client_matched: bool,
    ) -> Arc<CachedAccessRuleSnapshot> {
        let ip_rules = if raw_ip_rules.len() > MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST {
            Err(IpBlacklistEvaluationError::TooManyRules)
        } else {
            self.parsed_cidrs
                .parse_rules(raw_ip_rules.iter().map(String::as_str))
        };
        let value = CachedAccessRuleSnapshot {
            rules_epoch: snapshot_rules_epoch,
            ip_rules,
            device_or_client_matched,
        };
        if snapshot_rules_epoch == current_rules_epoch {
            let key = access_rule_snapshot_cache_key(
                user_id,
                normalized_device_id,
                normalized_client_name,
            );
            self.entries.store(key.clone(), value, Instant::now());
            if let Some(entry) = self.entries.lookup(&key, Instant::now()) {
                return entry.value();
            }
            // Fallback if lookup races with an immediate eviction.
            let ip_rules = if raw_ip_rules.len() > MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST {
                Err(IpBlacklistEvaluationError::TooManyRules)
            } else {
                self.parsed_cidrs
                    .parse_rules(raw_ip_rules.iter().map(String::as_str))
            };
            return Arc::new(CachedAccessRuleSnapshot {
                rules_epoch: snapshot_rules_epoch,
                ip_rules,
                device_or_client_matched,
            });
        }
        Arc::new(value)
    }
}

fn access_rule_snapshot_cache_key(
    user_id: &str,
    normalized_device_id: Option<&str>,
    normalized_client_name: Option<&str>,
) -> Vec<u8> {
    let dev_bytes = normalized_device_id.map(str::as_bytes);
    let client_bytes = normalized_client_name.map(str::as_bytes);
    let cap = 4
        + user_id.len()
        + 1
        + dev_bytes.map_or(0, |b| 4 + b.len())
        + 1
        + client_bytes.map_or(0, |b| 4 + b.len());
    let mut key = Vec::with_capacity(cap);
    key.extend_from_slice(&(user_id.len() as u32).to_le_bytes());
    key.extend_from_slice(user_id.as_bytes());
    match dev_bytes {
        Some(bytes) => {
            key.push(1);
            key.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            key.extend_from_slice(bytes);
        }
        None => key.push(0),
    }
    match client_bytes {
        Some(bytes) => {
            key.push(1);
            key.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            key.extend_from_slice(bytes);
        }
        None => key.push(0),
    }
    key
}

/// Evaluates a live client address against a pre-parsed CIDR slice (normalizing IPv4-mapped IPv6).
pub(crate) fn ip_cidrs_match_address(cidrs: &[IpCidr], address: IpAddr) -> bool {
    let normalized = normalize_mapped_ipv4(address);
    cidrs.iter().any(|cidr| cidr.contains(normalized))
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use super::{
        CACHE_MAX_ENTRIES, CACHE_TTL, ExpiringCache, PARSED_IP_CIDR_CACHE_MAX_ENTRIES,
        ParsedIpCidrCache,
    };
    use crate::application::user_access_rules::{
        IpBlacklistEvaluationError, MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST,
    };

    #[test]
    fn entries_are_reused_until_the_ttl_expires() {
        let cache: ExpiringCache<u32> = ExpiringCache::default();
        let now = Instant::now();
        cache.store(b"token".to_vec(), 7, now);

        let hit = cache
            .lookup(b"token", now + Duration::from_secs(1))
            .expect("entry within the TTL");
        assert_eq!(*hit.value(), 7);

        assert!(
            cache.lookup(b"token", now + CACHE_TTL).is_none(),
            "an entry at the TTL boundary must be reloaded"
        );
    }

    #[test]
    fn filling_the_cache_beyond_its_bound_drops_old_entries() {
        let cache: ExpiringCache<u32> = ExpiringCache::default();
        let now = Instant::now();
        for index in 0..=CACHE_MAX_ENTRIES {
            let key = format!("token-{index}").into_bytes();
            cache.store(key, 1, now);
        }

        let entries = cache.entries.lock().expect("cache lock");
        assert!(
            entries.len() <= CACHE_MAX_ENTRIES,
            "the cache must stay bounded"
        );
        assert!(
            !entries.contains_key(b"token-0".as_slice()),
            "the oldest entry is dropped once the cache is full"
        );
    }

    #[test]
    fn lookups_share_one_cached_value() {
        let cache: ExpiringCache<Vec<u8>> = ExpiringCache::default();
        let now = Instant::now();
        cache.store(b"token".to_vec(), vec![1, 2, 3], now);

        let first = cache.lookup(b"token", now).expect("entry");
        let second = cache.lookup(b"token", now).expect("entry");
        assert_eq!(*first.value(), vec![1, 2, 3]);
        assert!(Arc::ptr_eq(&first.value(), &second.value()));
    }

    #[test]
    fn parsed_ip_cidr_cache_reuses_parsed_entries_and_fails_closed() {
        let cache = ParsedIpCidrCache::default();
        let blocked_ip = "192.0.2.42".parse().expect("valid IP");
        let allowed_ip = "198.51.100.7".parse().expect("valid IP");
        let rules = ["192.0.2.0/24", "2001:db8::/32"];

        assert_eq!(cache.matches_address(blocked_ip, rules), Ok(true));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.matches_address(allowed_ip, rules), Ok(false));
        assert_eq!(cache.len(), 2);

        // An invalid rule still fails closed even after an earlier rule matched.
        assert_eq!(
            cache.matches_address(blocked_ip, ["192.0.2.0/24", "not-a-cidr"]),
            Err(IpBlacklistEvaluationError::InvalidStoredRule)
        );
        assert_eq!(cache.len(), 2, "invalid CIDR entries must not be cached");

        let too_many = std::iter::repeat_n(
            "192.0.2.0/24",
            MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST + 1,
        );
        assert_eq!(
            cache.matches_address(allowed_ip, too_many),
            Err(IpBlacklistEvaluationError::TooManyRules)
        );
    }

    #[test]
    fn parsed_ip_cidr_cache_stays_bounded() {
        let cache = ParsedIpCidrCache::default();
        let ip = "198.51.100.1".parse().expect("valid IP");
        for index in 0..=PARSED_IP_CIDR_CACHE_MAX_ENTRIES {
            let cidr = format!("10.{}.{}.0/24", (index / 256) % 256, index % 256);
            assert_eq!(cache.matches_address(ip, [cidr.as_str()]), Ok(false));
        }
        assert!(cache.len() <= PARSED_IP_CIDR_CACHE_MAX_ENTRIES);
    }

    #[test]
    fn access_rule_snapshot_cache_gates_on_rules_epoch_and_evaluates_live_ip() {
        let cache = super::AccessRuleSnapshotCache::default();
        let raw_rules = vec!["192.0.2.0/24".to_owned()];

        let stored = cache.store_raw(
            "u1",
            Some("dev-1"),
            Some("lux web"),
            1,
            1,
            &raw_rules,
            false,
        );
        let hit = cache
            .lookup("u1", Some("dev-1"), Some("lux web"), 1)
            .expect("snapshot hit at matching rules epoch");
        assert!(Arc::ptr_eq(&stored, &hit));
        assert!(!hit.device_or_client_matched);
        let cidrs = hit.ip_rules().expect("parsed cidrs");
        assert!(super::ip_cidrs_match_address(
            cidrs,
            "192.0.2.99".parse().expect("ip")
        ));
        assert!(!super::ip_cidrs_match_address(
            cidrs,
            "198.51.100.10".parse().expect("ip")
        ));

        // Bumping rules epoch invalidates immediately.
        assert!(
            cache
                .lookup("u1", Some("dev-1"), Some("lux web"), 2)
                .is_none()
        );

        // Overflow and invalid rules fail closed and remain cached as errors under the epoch.
        let invalid = cache.store_raw(
            "u2",
            None,
            Some("lux web"),
            2,
            2,
            &["not-a-cidr".to_owned()],
            false,
        );
        assert_eq!(
            invalid.ip_rules().err(),
            Some(IpBlacklistEvaluationError::InvalidStoredRule)
        );
        let too_many: Vec<String> = (0..=MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST)
            .map(|i| format!("10.0.{}.{}/32", (i / 256) % 256, i % 256))
            .collect();
        let overflow = cache.store_raw("u3", None, None, 2, 2, &too_many, false);
        assert_eq!(
            overflow.ip_rules().err(),
            Some(IpBlacklistEvaluationError::TooManyRules)
        );
    }
}
