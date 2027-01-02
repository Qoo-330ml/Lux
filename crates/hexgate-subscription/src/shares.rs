//! Pinned share tracking, variety multi-part episode follow-up (`上/中/下/加更/Part1..3`),
//! and persistent 7-day `subscription_share_list_cache` & `subscription_share_skips` integration.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::LazyLock;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use hexgate_core::{HexError, Result};
use hexgate_db::{
    MediaSeasonRow, ResourceCandidateRow, Store, SubscriptionActivityRow, SubscriptionAttemptRow,
    SubscriptionShareListCacheRow, SubscriptionWantedItemRow,
};
use hexgate_organizer::parser::{is_ignored_sample_or_extra, is_video_file};
use hexgate_organizer::variety::map_absolute_episode;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::identity::{
    CandidateIdentityInput, MediaIdentity, match_candidate_identity,
    match_candidate_to_pending_units, parse_candidate, prepare_media_identity,
};
use crate::scorer::CandidateInput;
use crate::smart::WantedSelectionState;

pub const SHARE_LIST_CACHE_TTL_DAYS: i64 = 7;
pub const SHARE_LIST_NEGATIVE_TTL_HOURS: i64 = 24;
pub const SHARE_SKIP_TTL_DAYS: i64 = 7;
pub const STATIC_PINNED_RECHECK_HOURS: i64 = 12;
pub const DEFAULT_PART_FOLLOWUP_WINDOW_DAYS: i64 = 7;
pub const MAX_TRACKED_EPISODE_PARTS: usize = 3;

const SUB_META_USER_KEY: &str = "__subscription_meta__";

static RE_115_SHARE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:115(?:cdn)?\.com|anxia\.com)/s/([a-z0-9_-]+)(?:[/?#]|$)").unwrap()
});

static RE_PART_CN_UPPER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[（(\[【\s._-]|第\d+[集期话])(?:上集|上篇|上期|上)(?:[）)\]】\s._-]|$)")
        .unwrap()
});
static RE_PART_CN_MID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[（(\[【\s._-]|第\d+[集期话])(?:中集|中篇|中期|中)(?:[）)\]】\s._-]|$)")
        .unwrap()
});
static RE_PART_CN_LOWER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[（(\[【\s._-]|第\d+[集期话])(?:下集|下篇|下期|下)(?:[）)\]】\s._-]|$)")
        .unwrap()
});
static RE_PART_JIAGENG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:加更版?|加长版?)").unwrap());
static RE_PART_ASCII: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:part|pt)[\s._-]*([1-9])(?:$|[\s._\-\]\)])").unwrap()
});

/// A long-running cloud share link pinned to a subscription for incremental tracking.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedShare {
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub receive_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// `"active"` | `"backup"` | `"expired"` | `"banned"`
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_checked_at: String,
    #[serde(default)]
    pub last_file_count: usize,
}

/// One file entry returned when listing a cloud share.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareFileEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub size: i64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareListFetchStatus {
    Ok {
        title: String,
        entries: Vec<ShareFileEntry>,
    },
    Expired,
    Banned,
    TransientError(String),
}

#[derive(Debug, Clone)]
pub struct CachedShareList {
    pub share_code: String,
    pub status: String,
    pub share_title: String,
    pub entries: Vec<ShareFileEntry>,
    pub expires_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareTransferRequest {
    pub storage_id: String,
    pub share_url: String,
    pub receive_code: String,
    pub provider: String,
    pub file_ids: Vec<String>,
    pub file_names: Vec<String>,
    pub subscription_id: i64,
    pub tmdb_id: i64,
    pub media_type: String,
    pub canonical_title: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareTransferOutcome {
    pub remote_path: String,
    pub pipeline_job_id: Option<i64>,
    pub transferred_files: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareWatchReport {
    pub subscription_id: i64,
    pub checked_shares: usize,
    pub cache_hits: usize,
    pub skipped_by_skip_table: usize,
    pub transferred_units: usize,
    pub expired_shares: usize,
    pub warnings: Vec<String>,
}

/// Combined result of pinned-share watching + variety multi-part follow-up planning
/// (designed for `scheduler.rs` and `POST /api/subscriptions/:id/share-watch-now`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareAndPartWatchReport {
    pub share_report: ShareWatchReport,
    pub part_followup_plans: Vec<PartFollowupPlan>,
}

/// Backend trait for listing files inside a cloud share link.
#[async_trait]
pub trait ShareListFetcher: Send + Sync {
    async fn list_share_files(
        &self,
        storage_id: &str,
        share_url: &str,
        receive_code: &str,
    ) -> Result<ShareListFetchStatus>;
}

/// Backend trait for transferring selected file IDs from a cloud share link.
#[async_trait]
pub trait ShareTransferBackend: Send + Sync {
    async fn transfer_share(&self, req: &ShareTransferRequest) -> Result<ShareTransferOutcome>;
}

// =============================================================================
// 115 Share Code & Persistent 7-Day Cache / Skip Table
// =============================================================================

/// Extracts canonical lowercase 115 `share_code` from `115.com` / `115cdn.com` / `anxia.com` URLs.
pub fn extract_115_share_code(raw_url: &str) -> Option<String> {
    RE_115_SHARE_CODE
        .captures(raw_url.trim())
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// Builds stable unit keys (`"movie"`, `"s1e5"`, ...) for `subscription_share_skips`.
pub fn wanted_unit_keys(media_kind: &str, units: &[SubscriptionWantedItemRow]) -> Vec<String> {
    if units.is_empty() {
        return Vec::new();
    }
    if media_kind.trim().eq_ignore_ascii_case("movie") {
        return vec!["movie".to_owned()];
    }
    let mut set = BTreeSet::new();
    for u in units {
        if u.season_number > 0 || u.episode_number > 0 {
            set.insert(format!("s{}e{}", u.season_number, u.episode_number));
        } else {
            set.insert(format!("unit:{}", u.id));
        }
    }
    set.into_iter().collect()
}

/// Persistent 7-day share list cache + per-subscription share skip manager backed by Stage 1B tables.
#[derive(Clone)]
pub struct ShareCacheManager {
    store: Store,
}

impl ShareCacheManager {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn load_cached_share_list(
        &self,
        share_code: &str,
    ) -> Result<Option<CachedShareList>> {
        let Some(row) = self.store.get_share_list_cache(share_code).await? else {
            return Ok(None);
        };
        let status = row.status.trim().to_ascii_lowercase();
        let entries = if status == "ok" {
            match row.entries_gzip.as_deref() {
                Some(bytes) if !bytes.is_empty() => {
                    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
                        let mut decoder = GzDecoder::new(bytes);
                        let mut plain = Vec::new();
                        if decoder.read_to_end(&mut plain).is_ok() {
                            serde_json::from_slice::<Vec<ShareFileEntry>>(&plain)
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    } else {
                        // Backward compatibility with legacy uncompressed Rust JSON blobs.
                        serde_json::from_slice::<Vec<ShareFileEntry>>(bytes).unwrap_or_default()
                    }
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        Ok(Some(CachedShareList {
            share_code: row.share_code,
            status,
            share_title: row.share_title,
            entries,
            expires_at: row.expires_at,
        }))
    }

    pub async fn save_share_list_cache(
        &self,
        share_code: &str,
        provider: &str,
        status: &ShareListFetchStatus,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let code = share_code.trim().to_ascii_lowercase();
        if code.is_empty() {
            return Ok(());
        }
        let prov = if provider.trim().is_empty() {
            "115".to_owned()
        } else {
            provider.trim().to_ascii_lowercase()
        };
        let row = match status {
            ShareListFetchStatus::Ok { title, entries } => {
                let raw_json = serde_json::to_vec(entries)
                    .map_err(|e| HexError::Other(format!("encode share entries: {e}")))?;
                let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                encoder
                    .write_all(&raw_json)
                    .map_err(|e| HexError::Other(format!("gzip share entries: {e}")))?;
                let compressed = encoder
                    .finish()
                    .map_err(|e| HexError::Other(format!("finish gzip share entries: {e}")))?;
                SubscriptionShareListCacheRow {
                    share_code: code,
                    provider: prov,
                    status: "ok".to_owned(),
                    share_title: title.clone(),
                    entries_gzip: Some(compressed),
                    expires_at: (now + ChronoDuration::days(SHARE_LIST_CACHE_TTL_DAYS))
                        .to_rfc3339(),
                    updated_at: now.to_rfc3339(),
                }
            }
            ShareListFetchStatus::Expired => SubscriptionShareListCacheRow {
                share_code: code,
                provider: prov,
                status: "expired".to_owned(),
                share_title: String::new(),
                entries_gzip: None,
                expires_at: (now + ChronoDuration::hours(SHARE_LIST_NEGATIVE_TTL_HOURS))
                    .to_rfc3339(),
                updated_at: now.to_rfc3339(),
            },
            ShareListFetchStatus::Banned => SubscriptionShareListCacheRow {
                share_code: code,
                provider: prov,
                status: "banned".to_owned(),
                share_title: String::new(),
                entries_gzip: None,
                expires_at: (now + ChronoDuration::hours(SHARE_LIST_NEGATIVE_TTL_HOURS))
                    .to_rfc3339(),
                updated_at: now.to_rfc3339(),
            },
            ShareListFetchStatus::TransientError(_) => return Ok(()),
        };
        self.store.upsert_share_list_cache(&row).await
    }

    /// Returns `true` iff every unit key in `unit_keys` has already been scanned & recorded as no-match
    /// for `(subscription_id, share_code)` within the 7-day skip TTL.
    pub async fn is_share_skipped_for_units(
        &self,
        subscription_id: i64,
        share_code: &str,
        unit_keys: &[String],
    ) -> Result<bool> {
        if subscription_id <= 0 || share_code.trim().is_empty() || unit_keys.is_empty() {
            return Ok(false);
        }
        let Some(row) = self
            .store
            .get_share_skip(subscription_id, share_code)
            .await?
        else {
            return Ok(false);
        };
        let checked: Vec<String> =
            serde_json::from_str(&row.checked_units_json).unwrap_or_default();
        if checked.is_empty() {
            return Ok(false);
        }
        let checked_set: HashSet<String> = checked
            .into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        Ok(unit_keys
            .iter()
            .all(|k| checked_set.contains(&k.trim().to_ascii_lowercase())))
    }

    pub async fn record_share_no_match_skip(
        &self,
        subscription_id: i64,
        share_code: &str,
        unit_keys: &[String],
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.record_share_cooldown_skip(
            subscription_id,
            share_code,
            unit_keys,
            now,
            ChronoDuration::days(SHARE_SKIP_TTL_DAYS),
        )
        .await
    }

    pub async fn record_share_cooldown_skip(
        &self,
        subscription_id: i64,
        share_code: &str,
        unit_keys: &[String],
        now: DateTime<Utc>,
        ttl: ChronoDuration,
    ) -> Result<()> {
        if subscription_id <= 0 || share_code.trim().is_empty() || unit_keys.is_empty() {
            return Ok(());
        }
        let expires_at = (now + ttl).to_rfc3339();
        self.store
            .merge_share_skip_units(subscription_id, share_code, unit_keys, &expires_at)
            .await
    }

    pub async fn prune_expired(&self) -> Result<(u64, u64)> {
        let lists = self.store.prune_expired_share_list_cache().await?;
        let skips = self.store.prune_expired_share_skips().await?;
        Ok((lists, skips))
    }
}

// =============================================================================
// Pinned Shares Persistence & Incremental Watch
// =============================================================================

pub async fn save_pinned_shares(
    store: &Store,
    subscription_id: i64,
    shares: &[PinnedShare],
) -> Result<()> {
    let json = serde_json::to_string(shares)
        .map_err(|e| HexError::Other(format!("encode pinned shares: {e}")))?;
    store
        .put_user_preference(
            SUB_META_USER_KEY,
            &format!("sub:{subscription_id}:pinned_shares"),
            &json,
        )
        .await
}

pub async fn load_pinned_shares(store: &Store, subscription_id: i64) -> Result<Vec<PinnedShare>> {
    let Some(pref) = store
        .get_user_preference(
            SUB_META_USER_KEY,
            &format!("sub:{subscription_id}:pinned_shares"),
        )
        .await?
    else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str(&pref.value_json).unwrap_or_default())
}

/// Matches video entries inside a share to pending wanted items, excluding samples/trailers/extras.
///
/// Preserves distinct variety/split-episode parts (`part_num >= 1`, e.g. `上/中/下`, `Part1/Part2`)
/// per unit when no whole-episode file (`part_num == 0`) exists, prefers a whole-episode file over
/// split parts for the same unit, and skips already-satisfied parts during follow-up.
pub fn match_share_files_to_wanted(
    media_kind: &str,
    entries: &[ShareFileEntry],
    pending: &[SubscriptionWantedItemRow],
    seasons: &[MediaSeasonRow],
) -> (Vec<String>, Vec<SubscriptionWantedItemRow>) {
    let empty: HashMap<i64, Vec<i32>> = HashMap::new();
    match_share_files_to_wanted_with_satisfied_parts(media_kind, entries, pending, seasons, &empty)
}

/// Variant of [`match_share_files_to_wanted`] accepting explicit `satisfied_parts_by_wanted`
/// (e.g. from `WantedSelectionState.fulfilled_parts`) so multi-part follow-up skips parts
/// already satisfied on disk/cloud while keeping all missing sibling parts.
pub fn match_share_files_to_wanted_with_satisfied_parts(
    media_kind: &str,
    entries: &[ShareFileEntry],
    pending: &[SubscriptionWantedItemRow],
    seasons: &[MediaSeasonRow],
    satisfied_parts_by_wanted: &HashMap<i64, Vec<i32>>,
) -> (Vec<String>, Vec<SubscriptionWantedItemRow>) {
    if pending.is_empty() || entries.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if media_kind.eq_ignore_ascii_case("movie") {
        let best = entries
            .iter()
            .filter(|e| !e.is_dir && is_video_file(&e.name) && !is_ignored_sample_or_extra(&e.name))
            .max_by_key(|e| e.size);
        return match best {
            Some(e) => (vec![e.id.clone()], pending.to_vec()),
            None => (Vec::new(), Vec::new()),
        };
    }

    let mut pending_map: HashMap<(i32, i32), SubscriptionWantedItemRow> =
        HashMap::with_capacity(pending.len());
    let mut seasons_seen = HashSet::new();
    let mut single_season = 0_i32;
    let default_part_opts = PartFollowupOptions::default();
    let mut effective_satisfied: HashMap<i64, Vec<i32>> = HashMap::new();
    for w in pending {
        pending_map.insert((w.season_number as i32, w.episode_number as i32), w.clone());
        seasons_seen.insert(w.season_number as i32);
        single_season = w.season_number as i32;

        let mut parts = satisfied_parts_by_wanted
            .get(&w.id)
            .cloned()
            .unwrap_or_default();
        if w.status.eq_ignore_ascii_case("fulfilled")
            && !w.current_file_path.trim().is_empty()
            && let Some(p) =
                detect_episode_part_from_title(&w.current_file_path, &default_part_opts)
        {
            parts = merge_unique_parts(&parts, &[p]);
        }
        if !parts.is_empty() {
            effective_satisfied.insert(w.id, parts);
        }
    }
    if seasons_seen.len() != 1 {
        single_season = 0;
    }

    let season_ep_counts: Vec<(i32, i32)> = seasons
        .iter()
        .filter(|s| s.season_number > 0 && s.episode_count > 0)
        .map(|s| (s.season_number as i32, s.episode_count as i32))
        .collect();

    let mut best_by_unit_part: HashMap<(i64, i32), (&ShareFileEntry, SubscriptionWantedItemRow)> =
        HashMap::new();
    for e in entries {
        if e.is_dir || !is_video_file(&e.name) || is_ignored_sample_or_extra(&e.name) {
            continue;
        }
        let target_str = if e.path.trim().is_empty() {
            &e.name
        } else {
            &e.path
        };
        let parsed = parse_candidate(&CandidateIdentityInput {
            title: target_str.clone(),
            ..Default::default()
        });
        if parsed.is_variety_extra || parsed.episodes.is_empty() {
            continue;
        }
        let part_num = if parsed.episode_part_num > 0 {
            parsed.episode_part_num
        } else {
            detect_episode_part_from_title(target_str, &default_part_opts).unwrap_or(0)
        };
        let mut sn = parsed.season;
        if !parsed.season_explicit && sn <= 0 {
            sn = if single_season > 0 { single_season } else { 1 };
        }
        for &ep in &parsed.episodes {
            let (mapped_s, mapped_e) = if parsed.season_explicit && sn == 0 {
                (0, ep)
            } else {
                map_absolute_episode(sn, ep, parsed.season_explicit, &season_ep_counts)
            };
            let matched = pending_map
                .get(&(mapped_s, mapped_e))
                .or_else(|| pending_map.get(&(sn, ep)));
            if let Some(u) = matched {
                if part_num > 0
                    && let Some(sat) = effective_satisfied.get(&u.id)
                    && has_part_num(sat, part_num)
                {
                    continue;
                }
                best_by_unit_part
                    .entry((u.id, part_num))
                    .and_modify(|(prev, _)| {
                        if e.size > prev.size {
                            *prev = e;
                        }
                    })
                    .or_insert((e, u.clone()));
            }
        }
    }

    // If a unit has a whole-episode file (`part_num == 0`), prefer it over split parts (`part_num > 0`).
    let units_with_whole: HashSet<i64> = best_by_unit_part
        .keys()
        .filter_map(|&(uid, pnum)| (pnum == 0).then_some(uid))
        .collect();

    let mut retained: Vec<(i32, &ShareFileEntry, SubscriptionWantedItemRow)> = best_by_unit_part
        .into_iter()
        .filter_map(|((uid, pnum), (entry, unit))| {
            if pnum > 0 && units_with_whole.contains(&uid) {
                None
            } else {
                Some((pnum, entry, unit))
            }
        })
        .collect();
    retained.sort_by_key(|(pnum, _, u)| (u.season_number, u.episode_number, *pnum, u.id));

    let mut file_ids = Vec::new();
    let mut seen_fids = HashSet::new();
    let mut matched_units = Vec::new();
    let mut seen_uids = HashSet::new();
    for (_, entry, unit) in retained {
        if seen_fids.insert(entry.id.clone()) {
            file_ids.push(entry.id.clone());
        }
        if seen_uids.insert(unit.id) {
            matched_units.push(unit);
        }
    }
    (file_ids, matched_units)
}

/// Watches pinned shares bound to a subscription, honoring 7-day list cache & 7-day skip table.
#[derive(Clone)]
pub struct PinnedShareWatcher {
    store: Store,
    cache: ShareCacheManager,
}

impl PinnedShareWatcher {
    pub fn new(store: Store) -> Self {
        let cache = ShareCacheManager::new(store.clone());
        Self { store, cache }
    }

    pub async fn watch_subscription_pinned_shares(
        &self,
        subscription_id: i64,
        fetcher: &dyn ShareListFetcher,
        transfer: &dyn ShareTransferBackend,
        force_check: bool,
        now: DateTime<Utc>,
    ) -> Result<ShareWatchReport> {
        let mut report = ShareWatchReport {
            subscription_id,
            ..Default::default()
        };
        let Some(sub) = self.store.get_subscription(subscription_id).await? else {
            return Ok(report);
        };
        if sub.status == "paused" {
            return Ok(report);
        }
        let Some(media) = self.store.get_media_item(sub.media_item_id).await? else {
            return Ok(report);
        };
        let seasons = self.store.list_media_seasons(media.id).await?;
        let mut shares = load_pinned_shares(&self.store, subscription_id).await?;
        if shares.is_empty() {
            return Ok(report);
        }

        let mut pending: Vec<SubscriptionWantedItemRow> = self
            .store
            .list_wanted_items(subscription_id)
            .await?
            .into_iter()
            .filter(|w| {
                w.in_scope
                    && matches!(
                        w.status.as_str(),
                        "wanted" | "waiting" | "awaiting_subtitles"
                    )
            })
            .collect();
        if pending.is_empty() {
            return Ok(report);
        }

        let mut shares_changed = false;
        let now_str = now.to_rfc3339();
        let storage_id = if sub.target_storage_id.trim().is_empty() {
            "115".to_owned()
        } else {
            sub.target_storage_id.trim().to_owned()
        };

        // D3-P1-4: Collect blacklisted pinned-share attempts per `(share_key, wanted_id)` so a
        // failed/SNAPSHOT_MISSING transfer never loops every 30 minutes while keeping sibling
        // non-blacklisted episodes in the same multi-episode share eligible.
        let mut blacklisted_share_units: HashMap<String, HashSet<i64>> = HashMap::new();
        let mut blacklisted_whole_shares: HashSet<String> = HashSet::new();
        for att in self
            .store
            .list_subscription_attempts(subscription_id, 200)
            .await?
        {
            if !att.blacklisted {
                continue;
            }
            if att.delivery_method != "pinned_share"
                && !att.candidate_fingerprint.trim().starts_with("pinned:")
            {
                continue;
            }
            let Some(key) = extract_pinned_fingerprint_key(&att.candidate_fingerprint) else {
                continue;
            };
            let unit_ids: Vec<i64> = serde_json::from_str(&att.units_json).unwrap_or_default();
            if unit_ids.is_empty() {
                blacklisted_whole_shares.insert(key);
            } else {
                blacklisted_share_units
                    .entry(key)
                    .or_default()
                    .extend(unit_ids);
            }
        }

        for sh in &mut shares {
            if pending.is_empty() {
                break;
            }
            if sh.status == "expired" || sh.status == "banned" {
                continue;
            }
            let share_code = extract_115_share_code(&sh.url).unwrap_or_default();
            let share_key = normalize_pinned_share_key(&share_code, &sh.url);
            if blacklisted_whole_shares.contains(&share_key) {
                continue;
            }
            let blacklisted_units = blacklisted_share_units.get(&share_key);
            let eligible_pending: Vec<SubscriptionWantedItemRow> = pending
                .iter()
                .filter(|w| !blacklisted_units.is_some_and(|set| set.contains(&w.id)))
                .cloned()
                .collect();
            if eligible_pending.is_empty() {
                continue;
            }
            let unit_keys = wanted_unit_keys(&media.kind, &eligible_pending);

            let recheck_due = !sh.last_checked_at.trim().is_empty()
                && hexgate_db::parse_compat_timestamp(&sh.last_checked_at)
                    .is_some_and(|t| now - t >= ChronoDuration::hours(STATIC_PINNED_RECHECK_HOURS));

            // 1. Check skip table before making any remote list call (bypassed on force_check
            //    or once the 12h pinned-share recheck interval elapses so ongoing shows never
            //    freeze for 7 days).
            if !force_check
                && !recheck_due
                && !share_code.is_empty()
                && self
                    .cache
                    .is_share_skipped_for_units(subscription_id, &share_code, &unit_keys)
                    .await?
            {
                report.skipped_by_skip_table += 1;
                continue;
            }

            // 2. Check 7-day share list cache (bypassed on force_check or after 12h static recheck).
            let mut entries_opt: Option<Vec<ShareFileEntry>> = None;
            if !force_check
                && !recheck_due
                && !share_code.is_empty()
                && let Some(cached) = self.cache.load_cached_share_list(&share_code).await?
            {
                report.cache_hits += 1;
                match cached.status.as_str() {
                    "expired" | "banned" => {
                        sh.status = cached.status;
                        sh.last_checked_at = now_str.clone();
                        shares_changed = true;
                        report.expired_shares += 1;
                        continue;
                    }
                    "ok" => {
                        entries_opt = Some(cached.entries);
                    }
                    _ => {}
                }
            }

            // 3. Live fetch when cache missed or recheck due.
            let entries = match entries_opt {
                Some(e) => e,
                None => {
                    report.checked_shares += 1;
                    let status = fetcher
                        .list_share_files(&storage_id, &sh.url, &sh.receive_code)
                        .await?;
                    if !share_code.is_empty() {
                        self.cache
                            .save_share_list_cache(&share_code, &sh.provider, &status, now)
                            .await?;
                    }
                    sh.last_checked_at = now_str.clone();
                    shares_changed = true;
                    match status {
                        ShareListFetchStatus::Ok { entries, .. } => {
                            sh.status = "active".to_owned();
                            sh.last_file_count = entries.len();
                            entries
                        }
                        ShareListFetchStatus::Expired => {
                            sh.status = "expired".to_owned();
                            report.expired_shares += 1;
                            let _ = self
                                .store
                                .record_subscription_activity(&SubscriptionActivityRow {
                                    subscription_id,
                                    event_type: "pinned_share_invalid".into(),
                                    dedupe_key: format!("pinned_dead:{subscription_id}:{}", sh.url),
                                    summary: format!("固定分享链已失效（expired）: {}", sh.url),
                                    ..Default::default()
                                })
                                .await;
                            continue;
                        }
                        ShareListFetchStatus::Banned => {
                            sh.status = "banned".to_owned();
                            report.expired_shares += 1;
                            let _ = self
                                .store
                                .record_subscription_activity(&SubscriptionActivityRow {
                                    subscription_id,
                                    event_type: "pinned_share_invalid".into(),
                                    dedupe_key: format!("pinned_dead:{subscription_id}:{}", sh.url),
                                    summary: format!("固定分享链已封禁（banned）: {}", sh.url),
                                    ..Default::default()
                                })
                                .await;
                            continue;
                        }
                        ShareListFetchStatus::TransientError(msg) => {
                            report
                                .warnings
                                .push(format!("{} 列举失败: {}", sh.url, msg));
                            continue;
                        }
                    }
                }
            };

            let mut satisfied_parts: HashMap<i64, Vec<i32>> = HashMap::new();
            for w in &eligible_pending {
                match crate::orchestrator::load_wanted_selection_state(&self.store, w.id).await {
                    Ok(Some(st)) if !st.fulfilled_parts.is_empty() => {
                        satisfied_parts.insert(w.id, st.fulfilled_parts);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        report
                            .warnings
                            .push(format!("读取单元 #{} 选源状态失败: {err}", w.id));
                    }
                }
            }
            let (selected_fids, matched_units) = match_share_files_to_wanted_with_satisfied_parts(
                &media.kind,
                &entries,
                &eligible_pending,
                &seasons,
                &satisfied_parts,
            );
            if selected_fids.is_empty() || matched_units.is_empty() {
                if !share_code.is_empty() {
                    self.cache
                        .record_share_no_match_skip(subscription_id, &share_code, &unit_keys, now)
                        .await?;
                }
                continue;
            }

            let wanted_ids: Vec<i64> = matched_units.iter().map(|u| u.id).collect();
            let claimed_ids = self
                .store
                .claim_wanted_items(
                    &wanted_ids,
                    &["wanted", "waiting", "awaiting_subtitles"],
                    "grabbed",
                )
                .await?;
            if claimed_ids.is_empty() {
                continue;
            }

            let selected_names: Vec<String> = entries
                .iter()
                .filter(|e| selected_fids.contains(&e.id))
                .map(|e| e.name.clone())
                .collect();
            let attempt_id = self
                .store
                .create_subscription_attempt(&SubscriptionAttemptRow {
                    subscription_id,
                    candidate_fingerprint: format!(
                        "pinned:{}",
                        if share_code.is_empty() {
                            sh.url.as_str()
                        } else {
                            share_code.as_str()
                        }
                    ),
                    units_json: serde_json::to_string(&claimed_ids).unwrap_or_else(|_| "[]".into()),
                    delivery_method: "pinned_share".into(),
                    owned_by_hexgate: true,
                    target_storage_id: storage_id.clone(),
                    selected_files_json: serde_json::to_string(&selected_fids)
                        .unwrap_or_else(|_| "[]".into()),
                    status: "submitting".into(),
                    ..Default::default()
                })
                .await?;

            let transfer_req = ShareTransferRequest {
                storage_id: storage_id.clone(),
                share_url: sh.url.clone(),
                receive_code: sh.receive_code.clone(),
                provider: if sh.provider.is_empty() {
                    "115".into()
                } else {
                    sh.provider.clone()
                },
                file_ids: selected_fids.clone(),
                file_names: selected_names,
                subscription_id,
                tmdb_id: media.tmdb_id,
                media_type: media.kind.clone(),
                canonical_title: media.title.clone(),
            };

            match transfer.transfer_share(&transfer_req).await {
                Ok(outcome) => {
                    if let Some(mut att) = self.store.get_subscription_attempt(attempt_id).await? {
                        att.status = "imported".into();
                        att.remote_path = outcome.remote_path.clone();
                        att.pipeline_job_id = outcome.pipeline_job_id;
                        self.store.save_subscription_attempt(&att).await?;
                    }
                    let next_status = if outcome.pipeline_job_id.is_some() {
                        "organizing"
                    } else {
                        "fulfilled"
                    };
                    for mut u in matched_units
                        .into_iter()
                        .filter(|u| claimed_ids.contains(&u.id))
                    {
                        u.status = next_status.to_owned();
                        u.current_storage_id = storage_id.clone();
                        if !outcome.remote_path.is_empty() {
                            u.current_file_path = outcome.remote_path.clone();
                        }
                        if next_status == "fulfilled" {
                            u.fulfilled_at = Some(now_str.clone());
                        }
                        self.store.upsert_wanted_item(&u).await?;
                        if outcome.pipeline_job_id.is_some() {
                            let mut sel =
                                crate::orchestrator::load_wanted_selection_state(&self.store, u.id)
                                    .await?
                                    .unwrap_or_default();
                            sel.active_attempt_id = Some(attempt_id);
                            sel.pipeline_job_id = outcome.pipeline_job_id;
                            crate::orchestrator::save_wanted_selection_state(
                                &self.store,
                                u.id,
                                Some(&sel),
                            )
                            .await?;
                        }
                    }
                    report.transferred_units += claimed_ids.len();
                    let _ = self
                        .store
                        .record_subscription_activity(&SubscriptionActivityRow {
                            subscription_id,
                            event_type: "pinned_share_transferred".into(),
                            summary: format!(
                                "固定分享增量秒存 {} 集（精准选集 {} 个文件）",
                                claimed_ids.len(),
                                selected_fids.len()
                            ),
                            ..Default::default()
                        })
                        .await;
                    pending.retain(|p| !claimed_ids.contains(&p.id));
                }
                Err(e) => {
                    if let Ok(Some(mut att)) = self.store.get_subscription_attempt(attempt_id).await
                    {
                        att.status = "failed".into();
                        att.failure_reason = e.to_string();
                        if let Err(save_err) = self.store.save_subscription_attempt(&att).await {
                            report.warnings.push(format!(
                                "保存固定分享失败尝试 #{attempt_id} 失败: {save_err}"
                            ));
                        }
                    }
                    for mut u in matched_units
                        .into_iter()
                        .filter(|u| claimed_ids.contains(&u.id))
                    {
                        u.status = "wanted".into();
                        if let Err(up_err) = self.store.upsert_wanted_item(&u).await {
                            report
                                .warnings
                                .push(format!("回滚固定分享单元 #{} 失败: {up_err}", u.id));
                        }
                    }
                    report
                        .warnings
                        .push(format!("固定分享转存失败({}): {e}", sh.url));
                }
            }
        }

        if shares_changed {
            save_pinned_shares(&self.store, subscription_id, &shares).await?;
        }
        Ok(report)
    }

    /// Sweep all active subscriptions' pinned shares in one batch (callable from `scheduler.rs`).
    pub async fn watch_all_active_subscriptions(
        &self,
        fetcher: &dyn ShareListFetcher,
        transfer: &dyn ShareTransferBackend,
        force_check: bool,
        now: DateTime<Utc>,
    ) -> Result<Vec<ShareWatchReport>> {
        let subs = self.store.list_subscriptions().await?;
        let mut reports = Vec::new();
        for sub in subs.into_iter().filter(|s| s.status == "active") {
            let rep = self
                .watch_subscription_pinned_shares(sub.id, fetcher, transfer, force_check, now)
                .await?;
            reports.push(rep);
        }
        Ok(reports)
    }

    /// Scan a subscription's fulfilled units with open multi-part follow-up windows (`Part1/2/3/加更`)
    /// against discovered candidates (or recent DB candidates when `candidates` is empty).
    pub async fn scan_part_followup_for_subscription(
        &self,
        subscription_id: i64,
        candidates: &[ResourceCandidateRow],
        opts: &PartFollowupOptions,
        now: DateTime<Utc>,
    ) -> Result<Vec<PartFollowupPlan>> {
        let Some(sub) = self.store.get_subscription(subscription_id).await? else {
            return Ok(Vec::new());
        };
        if sub.status == "paused" {
            return Ok(Vec::new());
        }
        let Some(media) = self.store.get_media_item(sub.media_item_id).await? else {
            return Ok(Vec::new());
        };
        if !media.kind.eq_ignore_ascii_case("tv") {
            return Ok(Vec::new());
        }
        let seasons = self.store.list_media_seasons(media.id).await?;
        let wanted = self.store.list_wanted_items(subscription_id).await?;
        let mut fulfilled_units = Vec::new();
        for w in wanted {
            if !w.in_scope || w.status != "fulfilled" {
                continue;
            }
            if let Some(st) =
                crate::orchestrator::load_wanted_selection_state(&self.store, w.id).await?
                && has_active_part_followup_window(&w.status, Some(&st), now)
            {
                fulfilled_units.push((w, st));
            }
        }
        if fulfilled_units.is_empty() {
            return Ok(Vec::new());
        }

        let loaded_cands: Vec<ResourceCandidateRow>;
        let cand_slice = if candidates.is_empty() {
            loaded_cands = self
                .store
                .list_candidates_for_media(
                    &hexgate_db::MediaCandidateFilter {
                        tmdb_id: media.tmdb_id,
                        imdb_id: media.imdb_id.clone(),
                        douban_id: media.douban_id.clone(),
                        titles: vec![media.title.clone(), media.original_title.clone()],
                        now_iso: Some(now.to_rfc3339()),
                    },
                    200,
                )
                .await?;
            &loaded_cands
        } else {
            candidates
        };
        let filtered_cands = filter_candidates_for_subscription(&sub.source_ids_json, cand_slice);
        if filtered_cands.is_empty() {
            return Ok(Vec::new());
        }

        let mut ident = MediaIdentity::from_media_row(&media, &seasons);
        let engine = crate::engine::SubscriptionEngine::new(self.store.clone());
        if let Ok(meta) = engine.load_media_identity_meta(media.id).await {
            if !meta.original_language.is_empty() {
                ident.original_language = meta.original_language;
            }
            if !meta.origin_countries.is_empty() {
                ident.origin_countries = meta.origin_countries;
            }
            if !meta.genre_ids.is_empty() {
                ident.genre_ids = meta.genre_ids;
            }
            if !meta.aliases.is_empty() {
                ident.aliases.extend(meta.aliases);
            }
            if !meta.identity_twins.is_empty() {
                ident.identity_twins = meta.identity_twins;
            }
        }

        let (blacklisted_fps, blacklisted_keys) = self
            .store
            .list_blacklisted_keys_for_subscription(subscription_id)
            .await?;
        let (delivered_fps, _delivered_hashes) = self
            .store
            .list_delivered_keys_for_subscription(subscription_id)
            .await?;
        let filtered_cands: Vec<ResourceCandidateRow> = filtered_cands
            .into_iter()
            .filter(|c| {
                !crate::orchestrator::is_candidate_blacklisted(
                    &c.fingerprint,
                    &c.info_hash,
                    &c.download_url,
                    &blacklisted_fps,
                    &blacklisted_keys,
                )
            })
            .collect();

        Ok(plan_part_followup_candidates(
            &ident,
            &seasons,
            &fulfilled_units,
            &filtered_cands,
            &blacklisted_fps,
            &delivered_fps,
            opts,
            now,
        ))
    }

    /// Unified entrypoint for `/share-watch-now` and `scheduler.rs`: watches pinned shares AND
    /// computes pending variety multi-part follow-up plans in a single call.
    #[allow(clippy::too_many_arguments)]
    pub async fn watch_and_plan_part_followup(
        &self,
        subscription_id: i64,
        fetcher: &dyn ShareListFetcher,
        transfer: &dyn ShareTransferBackend,
        candidates: &[ResourceCandidateRow],
        opts: &PartFollowupOptions,
        force_check: bool,
        now: DateTime<Utc>,
    ) -> Result<ShareAndPartWatchReport> {
        let share_report = self
            .watch_subscription_pinned_shares(subscription_id, fetcher, transfer, force_check, now)
            .await?;
        let part_followup_plans = self
            .scan_part_followup_for_subscription(subscription_id, candidates, opts, now)
            .await?;
        Ok(ShareAndPartWatchReport {
            share_report,
            part_followup_plans,
        })
    }
}

// =============================================================================
// Subscription Source Whitelist Filtering (Go `filterCandidatesForSubscription`)
// =============================================================================

/// Restricts candidates to sources bound in `sub.source_ids_json` when an explicit non-empty
/// whitelist is configured (including explicit allow/deny handling for HexPool candidates).
pub fn filter_candidates_for_subscription(
    source_ids_json: &str,
    candidates: &[ResourceCandidateRow],
) -> Vec<ResourceCandidateRow> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let bound: Vec<String> = serde_json::from_str::<Vec<String>>(source_ids_json.trim())
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if bound.is_empty() {
        return candidates.to_vec();
    }

    let allow_hexpool = bound.iter().any(|s| s == "hexpool" || s == "hexpool_rapid");
    let allowed_ids: HashSet<&str> = bound.iter().map(String::as_str).collect();

    let mut out = Vec::with_capacity(candidates.len());
    for cand in candidates {
        let src_id = cand.source_instance_id.trim().to_ascii_lowercase();
        let src_kind = cand.source_kind.trim().to_ascii_lowercase();
        let prov = cand.provider.trim().to_ascii_lowercase();

        let is_hexpool = src_id == "hexpool"
            || src_id == "hexpool_rapid"
            || src_kind == "hexpool"
            || src_kind == "hexpool_rapid"
            || prov == "hexpool"
            || prov == "hexpool_rapid";
        if is_hexpool {
            if allow_hexpool || (!src_id.is_empty() && allowed_ids.contains(src_id.as_str())) {
                out.push(cand.clone());
            }
            continue;
        }
        if !src_id.is_empty() {
            if allowed_ids.contains(src_id.as_str()) {
                out.push(cand.clone());
            }
            continue;
        }
        if !prov.is_empty() && allowed_ids.contains(prov.as_str()) {
            out.push(cand.clone());
        }
    }
    out
}

// =============================================================================
// Variety Multi-Part Follow-Up (`上/中/下/加更/Part1..3`)
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartFollowupOptions {
    /// When `true`, `加更`/`加更版` is tracked as part 4 alongside `上/中/下` (parts 1..3).
    #[serde(default)]
    pub include_jiageng: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartFollowupPlan {
    pub wanted_id: i64,
    pub season_number: i64,
    pub episode_number: i64,
    pub missing_part_num: i32,
    pub fulfilled_parts: Vec<i32>,
    pub candidate_fingerprint: String,
    pub candidate_title: String,
    /// All non-blacklisted, non-delivered candidate fingerprints matching this
    /// `(wanted_id, missing_part_num)` without truncating at the first match.
    #[serde(default)]
    pub candidate_fingerprints: Vec<String>,
    /// Complete candidate set matching this `(wanted_id, missing_part_num)` for downstream
    /// unified source filtering, rule/smart evaluation, delivery routing, and failover.
    #[serde(default)]
    pub candidates: Vec<CandidateInput>,
}

/// Detects variety / split-episode part index (`上`=1, `中`=2, `下`=3, optional `加更`=4, `Part1..9`).
pub fn detect_episode_part_from_title(title: &str, opts: &PartFollowupOptions) -> Option<i32> {
    let parsed = parse_candidate(&CandidateIdentityInput {
        title: title.to_owned(),
        ..Default::default()
    });
    if parsed.episode_part_num > 0 {
        return Some(parsed.episode_part_num);
    }
    if let Some(cap) = RE_PART_ASCII.captures(title)
        && let Some(m) = cap.get(1)
        && let Ok(n) = m.as_str().parse::<i32>()
    {
        return Some(n);
    }
    if RE_PART_CN_UPPER.is_match(title) {
        return Some(1);
    }
    if RE_PART_CN_MID.is_match(title) {
        return Some(2);
    }
    if RE_PART_CN_LOWER.is_match(title) {
        return Some(3);
    }
    if opts.include_jiageng && RE_PART_JIAGENG.is_match(title) {
        return Some(4);
    }
    None
}

pub fn merge_unique_parts(existing: &[i32], incoming: &[i32]) -> Vec<i32> {
    let mut set = BTreeSet::new();
    for &p in existing.iter().chain(incoming.iter()) {
        if p > 0 {
            set.insert(p);
        }
    }
    set.into_iter().collect()
}

pub fn has_part_num(parts: &[i32], target: i32) -> bool {
    target > 0 && parts.contains(&target)
}

pub fn format_part_list_label(parts: &[i32]) -> String {
    parts
        .iter()
        .map(|p| format!("Part{p}"))
        .collect::<Vec<_>>()
        .join("/")
}

pub fn has_active_part_followup_window(
    status: &str,
    sel: Option<&WantedSelectionState>,
    now: DateTime<Utc>,
) -> bool {
    if status != "fulfilled" {
        return false;
    }
    let Some(s) = sel else {
        return false;
    };
    if s.fulfilled_parts.is_empty() {
        return false;
    }
    s.part_window_until.is_some_and(|until| until > now)
}

/// Merges `active_part_nums` + any part extracted from `organized_path` into `fulfilled_parts`,
/// opening/extending the 7-day follow-up window until all parts are gathered.
pub fn commit_part_state_on_fulfilled(
    sel: Option<&WantedSelectionState>,
    organized_path: &str,
    now: DateTime<Utc>,
    opts: &PartFollowupOptions,
) -> Option<WantedSelectionState> {
    let extra_parts: Vec<i32> = if !organized_path.trim().is_empty() {
        detect_episode_part_from_title(organized_path, opts)
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    let incoming = match sel {
        Some(s) => merge_unique_parts(&s.active_part_nums, &extra_parts),
        None => extra_parts,
    };

    if !incoming.is_empty() {
        let mut next = sel.cloned().unwrap_or_default();
        next.fulfilled_parts = merge_unique_parts(&next.fulfilled_parts, &incoming);
        next.active_part_nums.clear();
        next.part_followup_pending = false;
        next.active_attempt_id = None;
        next.pipeline_job_id = None;
        next.phase.clear();
        next.anchor_at = None;
        next.wait_until = None;
        next.expected_import_at = None;
        next.best_candidate_title.clear();
        next.best_candidate_quality.clear();
        next.best_series_key.clear();
        next.prediction = None;

        let max_parts = if opts.include_jiageng {
            MAX_TRACKED_EPISODE_PARTS + 1
        } else {
            MAX_TRACKED_EPISODE_PARTS
        };
        if next.fulfilled_parts.len() < max_parts {
            next.part_window_until =
                Some(now + ChronoDuration::days(DEFAULT_PART_FOLLOWUP_WINDOW_DAYS));
            if !next.upgrade_pending && next.pending_deletion_id == 0 {
                next.reason = format!(
                    "已收齐分片 {}，等待同集其余分片",
                    format_part_list_label(&next.fulfilled_parts)
                );
            }
        } else {
            next.part_window_until = None;
            if !next.upgrade_pending && next.pending_deletion_id == 0 {
                next.reason = format!(
                    "已收齐分片 {}",
                    format_part_list_label(&next.fulfilled_parts)
                );
            }
        }
        return Some(next);
    }

    // Full non-part episode delivered: clear transient delivery/wait fields and preserve
    // only quality/upgrade/pending-deletion/stickiness metadata.
    if let Some(s) = sel {
        let mut next = s.clone();
        next.fulfilled_parts.clear();
        next.active_part_nums.clear();
        next.part_followup_pending = false;
        next.part_window_until = None;
        next.active_attempt_id = None;
        next.pipeline_job_id = None;
        next.phase.clear();
        next.anchor_at = None;
        next.wait_until = None;
        next.expected_import_at = None;
        next.best_candidate_title.clear();
        next.best_candidate_quality.clear();
        next.best_series_key.clear();
        next.prediction = None;
        if !next.upgrade_pending && next.pending_deletion_id == 0 {
            next.reason.clear();
        }
        if !next.is_effectively_empty() {
            return Some(next);
        }
    }
    None
}

/// Zero-loss rollback when a follow-up part fails: restores earlier `fulfilled_parts` & window intact.
pub fn revert_part_followup_state(sel: &WantedSelectionState) -> Option<WantedSelectionState> {
    if !sel.part_followup_pending {
        return None;
    }
    let parts = merge_unique_parts(&[], &sel.fulfilled_parts);
    if parts.is_empty() {
        return None;
    }
    Some(WantedSelectionState {
        fulfilled_parts: parts.clone(),
        part_window_until: sel.part_window_until,
        reason: format!(
            "已收齐分片 {}，等待同集其余分片",
            format_part_list_label(&parts)
        ),
        locked_series_key: sel.locked_series_key.clone(),
        current_quality: sel.current_quality.clone(),
        ..Default::default()
    })
}

/// Plans missing variety sibling parts (e.g. `Part2`/`中`/`下`/`加更`) for partially fulfilled episodes
/// within the active follow-up window without duplicating already-fulfilled parts or overwriting earlier files.
#[allow(clippy::too_many_arguments)]
pub fn plan_part_followup_candidates(
    media: &MediaIdentity,
    seasons: &[MediaSeasonRow],
    fulfilled_units: &[(SubscriptionWantedItemRow, WantedSelectionState)],
    candidates: &[ResourceCandidateRow],
    blacklisted_fps: &HashSet<String>,
    delivered_fps: &HashSet<String>,
    opts: &PartFollowupOptions,
    now: DateTime<Utc>,
) -> Vec<PartFollowupPlan> {
    if !media.kind.eq_ignore_ascii_case("tv") || fulfilled_units.is_empty() || candidates.is_empty()
    {
        return Vec::new();
    }

    let mut active_units = Vec::new();
    let mut parts_by_unit: HashMap<i64, Vec<i32>> = HashMap::new();
    for (u, st) in fulfilled_units {
        if has_active_part_followup_window(&u.status, Some(st), now) {
            parts_by_unit.insert(u.id, merge_unique_parts(&[], &st.fulfilled_parts));
            active_units.push(u.clone());
        }
    }
    if active_units.is_empty() {
        return Vec::new();
    }

    let prepared = prepare_media_identity(media.clone());
    let mut plans: Vec<PartFollowupPlan> = Vec::new();
    let mut plan_index_by_key: HashMap<(i64, i32), usize> = HashMap::new();
    let mut seen_fps_by_key: HashMap<(i64, i32), HashSet<String>> = HashMap::new();

    for cand in candidates {
        if blacklisted_fps.contains(&cand.fingerprint) || delivered_fps.contains(&cand.fingerprint)
        {
            continue;
        }
        let combined = format!("{} {}", cand.title, cand.subtitle);
        let Some(part_num) = detect_episode_part_from_title(&combined, opts) else {
            continue;
        };
        let cand_in = CandidateIdentityInput::from(cand);
        let mut parsed = parse_candidate(&cand_in);
        // When `include_jiageng` is opted in, allow jiageng part 4 to pass L1 extra guard.
        if opts.include_jiageng && part_num == 4 {
            parsed.is_variety_extra = false;
            parsed.episode_part_num = 4;
        }
        if parsed.is_season_pack {
            continue;
        }
        let id_match = match_candidate_identity(&prepared.media, &cand_in, &parsed);
        if !id_match.matched || id_match.id_conflict {
            continue;
        }
        let matched = match_candidate_to_pending_units(
            now,
            &media.kind,
            media.year,
            &cand_in,
            &parsed,
            &id_match,
            seasons,
            &active_units,
        );
        for u in matched {
            let fulfilled = parts_by_unit.get(&u.id).cloned().unwrap_or_default();
            if has_part_num(&fulfilled, part_num) {
                continue;
            }
            let key = (u.id, part_num);
            let fp_trimmed = cand.fingerprint.trim().to_owned();
            if !fp_trimmed.is_empty() && !seen_fps_by_key.entry(key).or_default().insert(fp_trimmed)
            {
                continue;
            }
            let cand_input = CandidateInput::from(cand);
            if let Some(&idx) = plan_index_by_key.get(&key) {
                let plan = &mut plans[idx];
                plan.candidate_fingerprints.push(cand.fingerprint.clone());
                plan.candidates.push(cand_input);
            } else {
                let idx = plans.len();
                plan_index_by_key.insert(key, idx);
                plans.push(PartFollowupPlan {
                    wanted_id: u.id,
                    season_number: u.season_number,
                    episode_number: u.episode_number,
                    missing_part_num: part_num,
                    fulfilled_parts: fulfilled,
                    candidate_fingerprint: cand.fingerprint.clone(),
                    candidate_title: cand.title.clone(),
                    candidate_fingerprints: vec![cand.fingerprint.clone()],
                    candidates: vec![cand_input],
                });
            }
        }
    }

    plans.sort_by_key(|p| (p.season_number, p.episode_number, p.missing_part_num));
    plans
}

fn normalize_pinned_share_key(share_code: &str, share_url: &str) -> String {
    let code = share_code.trim().to_ascii_lowercase();
    if !code.is_empty() {
        code
    } else {
        share_url.trim().to_ascii_lowercase()
    }
}

fn extract_pinned_fingerprint_key(fingerprint: &str) -> Option<String> {
    let rest = fingerprint.trim().strip_prefix("pinned:")?.trim();
    if rest.is_empty() {
        return None;
    }
    extract_115_share_code(rest).or_else(|| Some(rest.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_db::{Database, MediaItemRow, SubscriptionRow};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockShareBackend {
        fetch_calls: AtomicUsize,
        transfer_calls: AtomicUsize,
        status: ShareListFetchStatus,
    }

    #[async_trait]
    impl ShareListFetcher for MockShareBackend {
        async fn list_share_files(
            &self,
            _storage_id: &str,
            _share_url: &str,
            _receive_code: &str,
        ) -> Result<ShareListFetchStatus> {
            self.fetch_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.status.clone())
        }
    }

    #[async_trait]
    impl ShareTransferBackend for MockShareBackend {
        async fn transfer_share(&self, req: &ShareTransferRequest) -> Result<ShareTransferOutcome> {
            self.transfer_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ShareTransferOutcome {
                remote_path: format!("/Inbox/{}", req.canonical_title),
                pipeline_job_id: Some(77),
                transferred_files: req.file_ids.len(),
            })
        }
    }

    #[tokio::test]
    async fn pinned_share_watch_uses_7_day_cache_and_skip_table() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95396,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Severance".into(),
                original_title: "Severance".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-02-18".into(),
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
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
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

        for ep in 1..=2 {
            store
                .upsert_wanted_item(&SubscriptionWantedItemRow {
                    id: 0,
                    subscription_id: sub_id,
                    media_item_id: media_id,
                    kind: "tv".into(),
                    season_number: 1,
                    episode_number: ep,
                    in_scope: true,
                    air_date: "2022-02-18".into(),
                    status: "wanted".into(),
                    search_attempts: 0,
                    current_file_path: String::new(),
                    current_storage_id: String::new(),
                    active_info_hash: String::new(),
                    emby_synced: false,
                    grabbed_at: None,
                    fulfilled_at: None,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }

        // Pin two shares: first has no matching episodes (should be skipped on 2nd tick), second has S01E01.
        save_pinned_shares(
            &store,
            sub_id,
            &[PinnedShare {
                url: "https://115cdn.com/s/sw_nomatch?password=abcd".into(),
                receive_code: "abcd".into(),
                provider: "115".into(),
                status: "active".into(),
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let nomatch_backend = MockShareBackend {
            fetch_calls: AtomicUsize::new(0),
            transfer_calls: AtomicUsize::new(0),
            status: ShareListFetchStatus::Ok {
                title: "Other Show".into(),
                entries: vec![ShareFileEntry {
                    id: "f99".into(),
                    name: "Other.Show.S03E09.1080p.mkv".into(),
                    path: "Other.Show.S03E09.1080p.mkv".into(),
                    size: 2_000_000_000,
                    is_dir: false,
                }],
            },
        };
        let watcher = PinnedShareWatcher::new(store.clone());
        let now = Utc::now();

        let r1 = watcher
            .watch_subscription_pinned_shares(
                sub_id,
                &nomatch_backend,
                &nomatch_backend,
                false,
                now,
            )
            .await
            .unwrap();
        assert_eq!(r1.checked_shares, 1);
        assert_eq!(r1.transferred_units, 0);

        // Second pass must hit 7-day skip table -> 0 live fetches!
        let r2 = watcher
            .watch_subscription_pinned_shares(
                sub_id,
                &nomatch_backend,
                &nomatch_backend,
                false,
                now + ChronoDuration::minutes(30),
            )
            .await
            .unwrap();
        assert_eq!(r2.skipped_by_skip_table, 1);
        assert_eq!(nomatch_backend.fetch_calls.load(Ordering::SeqCst), 1);

        // Now pin a matching share with S01E01 -> transfers S01E01 and creates attempt!
        save_pinned_shares(
            &store,
            sub_id,
            &[PinnedShare {
                url: "https://115cdn.com/s/sw_good123?password=wxyz".into(),
                receive_code: "wxyz".into(),
                provider: "115".into(),
                status: "active".into(),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        let match_backend = MockShareBackend {
            fetch_calls: AtomicUsize::new(0),
            transfer_calls: AtomicUsize::new(0),
            status: ShareListFetchStatus::Ok {
                title: "Severance S01".into(),
                entries: vec![ShareFileEntry {
                    id: "f1".into(),
                    name: "Severance.S01E01.2160p.WEB-DL.mkv".into(),
                    path: "Severance.S01E01.2160p.WEB-DL.mkv".into(),
                    size: 4_000_000_000,
                    is_dir: false,
                }],
            },
        };
        let r3 = watcher
            .watch_subscription_pinned_shares(sub_id, &match_backend, &match_backend, false, now)
            .await
            .unwrap();
        assert_eq!(r3.transferred_units, 1);
        assert_eq!(match_backend.transfer_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn variety_part_followup_catches_missing_mid_lower_and_jiageng_parts() {
        let now = Utc::now();
        let media = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 777001,
            title: "大侦探".into(),
            year: 2024,
            ..Default::default()
        };
        let opts = PartFollowupOptions {
            include_jiageng: true,
        };
        let st1 = commit_part_state_on_fulfilled(None, "大侦探.S09E01(上).2160p.mkv", now, &opts)
            .unwrap();
        assert_eq!(st1.fulfilled_parts, vec![1]);
        assert!(st1.part_window_until.is_some());

        let wanted = SubscriptionWantedItemRow {
            id: 10,
            subscription_id: 1,
            media_item_id: 1,
            kind: "tv".into(),
            season_number: 9,
            episode_number: 1,
            in_scope: true,
            air_date: "2024-03-01".into(),
            status: "fulfilled".into(),
            search_attempts: 1,
            current_file_path: "/tv/大侦探/Season 9/S09E01.Part1.mkv".into(),
            current_storage_id: "115".into(),
            active_info_hash: String::new(),
            emby_synced: true,
            grabbed_at: None,
            fulfilled_at: Some(now.to_rfc3339()),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let candidates = vec![
            ResourceCandidateRow {
                fingerprint: "fp-up".into(),
                source_kind: "cloud_share".into(),
                title: "大侦探.S09E01(上).2160p.WEB-DL.mkv".into(),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-down".into(),
                source_kind: "cloud_share".into(),
                title: "大侦探.S09E01(下).2160p.WEB-DL.mkv".into(),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-jiageng".into(),
                source_kind: "cloud_share".into(),
                title: "大侦探.S09E01.加更版.2160p.WEB-DL.mkv".into(),
                ..Default::default()
            },
        ];

        let plans = plan_part_followup_candidates(
            &media,
            &[],
            &[(wanted, st1)],
            &candidates,
            &HashSet::new(),
            &HashSet::new(),
            &opts,
            now + ChronoDuration::hours(2),
        );
        // Part 1 already fulfilled -> skipped; Part 3 (下) and Part 4 (加更) planned!
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].missing_part_num, 3);
        assert_eq!(plans[1].missing_part_num, 4);
    }

    #[tokio::test]
    async fn watcher_entrypoint_runs_pinned_shares_and_part_followup_together() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 777001,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "大侦探".into(),
                original_title: "大侦探".into(),
                year: 2024,
                status: "Returning Series".into(),
                release_date: "2024-03-01".into(),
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
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[9]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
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

        // Ep1 already fulfilled Part1 with active follow-up window; Ep2 still wanted
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 9,
                episode_number: 1,
                in_scope: true,
                air_date: "2024-03-01".into(),
                status: "fulfilled".into(),
                search_attempts: 1,
                current_file_path: "/tv/大侦探/Season 9/S09E01(上).mkv".into(),
                current_storage_id: "115-main".into(),
                active_info_hash: String::new(),
                emby_synced: true,
                grabbed_at: None,
                fulfilled_at: Some(now.to_rfc3339()),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 9,
                episode_number: 2,
                in_scope: true,
                air_date: "2024-03-08".into(),
                status: "wanted".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let wanted = store.list_wanted_items(sub_id).await.unwrap();
        let e1_id = wanted.iter().find(|w| w.episode_number == 1).unwrap().id;
        let e2_id = wanted.iter().find(|w| w.episode_number == 2).unwrap().id;
        let opts = PartFollowupOptions {
            include_jiageng: true,
        };
        let st1 = commit_part_state_on_fulfilled(None, "大侦探.S09E01(上).2160p.mkv", now, &opts)
            .unwrap();
        crate::orchestrator::save_wanted_selection_state(&store, e1_id, Some(&st1))
            .await
            .unwrap();

        save_pinned_shares(
            &store,
            sub_id,
            &[PinnedShare {
                url: "https://115cdn.com/s/sw_variety9?password=abcd".into(),
                receive_code: "abcd".into(),
                provider: "115".into(),
                status: "active".into(),
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let backend = MockShareBackend {
            fetch_calls: AtomicUsize::new(0),
            transfer_calls: AtomicUsize::new(0),
            status: ShareListFetchStatus::Ok {
                title: "大侦探 S09".into(),
                entries: vec![ShareFileEntry {
                    id: "f2".into(),
                    name: "大侦探.S09E02.2160p.WEB-DL.mkv".into(),
                    path: "大侦探.S09E02.2160p.WEB-DL.mkv".into(),
                    size: 3_000_000_000,
                    is_dir: false,
                }],
            },
        };
        let candidates = vec![ResourceCandidateRow {
            fingerprint: "fp-e1-down".into(),
            source_kind: "cloud_share".into(),
            title: "大侦探.S09E01(下).2160p.WEB-DL.mkv".into(),
            ..Default::default()
        }];

        let watcher = PinnedShareWatcher::new(store.clone());
        let combined = watcher
            .watch_and_plan_part_followup(
                sub_id,
                &backend,
                &backend,
                &candidates,
                &opts,
                true,
                now + ChronoDuration::hours(1),
            )
            .await
            .unwrap();
        assert_eq!(combined.share_report.transferred_units, 1);
        assert_eq!(combined.part_followup_plans.len(), 1);
        assert_eq!(combined.part_followup_plans[0].missing_part_num, 3);

        // Verify pinned share transfer persisted `pipeline_job_id` in WantedSelectionState for Ep2!
        let e2_sel = crate::orchestrator::load_wanted_selection_state(&store, e2_id)
            .await
            .unwrap()
            .expect("pinned share transfer must persist WantedSelectionState");
        assert_eq!(e2_sel.pipeline_job_id, Some(77));
    }

    #[tokio::test]
    async fn share_cache_manager_round_trips_gzip_and_reads_legacy_uncompressed_json() {
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let mgr = ShareCacheManager::new(store.clone());
        let now = Utc::now();

        let entries = vec![ShareFileEntry {
            id: "f100".into(),
            name: "Severance.S02E01.2160p.WEB-DL.mkv".into(),
            path: "/Severance/Severance.S02E01.2160p.WEB-DL.mkv".into(),
            size: 4_500_000_000,
            is_dir: false,
        }];

        // 1. Writing through ShareCacheManager MUST store gzip-compressed bytes (0x1f 0x8b magic)
        mgr.save_share_list_cache(
            "sw_gzip_ok",
            "115",
            &ShareListFetchStatus::Ok {
                title: "Severance S02".into(),
                entries: entries.clone(),
            },
            now,
        )
        .await
        .unwrap();

        let raw_row = store
            .get_share_list_cache("sw_gzip_ok")
            .await
            .unwrap()
            .expect("cached row should exist");
        let raw_bytes = raw_row
            .entries_gzip
            .as_deref()
            .expect("entries_gzip must be populated");
        assert!(
            raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b,
            "entries_gzip must be gzip compressed"
        );

        let loaded = mgr
            .load_cached_share_list("sw_gzip_ok")
            .await
            .unwrap()
            .expect("cached share list should load");
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].id, "f100");
        assert_eq!(loaded.entries[0].name, "Severance.S02E01.2160p.WEB-DL.mkv");

        // 2. Legacy uncompressed JSON blobs written by older Rust builds MUST remain readable
        let legacy_json = serde_json::to_vec(&entries).unwrap();
        store
            .upsert_share_list_cache(&SubscriptionShareListCacheRow {
                share_code: "sw_legacy_json".into(),
                provider: "115".into(),
                status: "ok".into(),
                share_title: "Legacy Row".into(),
                entries_gzip: Some(legacy_json),
                expires_at: (now + ChronoDuration::days(7)).to_rfc3339(),
                updated_at: now.to_rfc3339(),
            })
            .await
            .unwrap();

        let loaded_legacy = mgr
            .load_cached_share_list("sw_legacy_json")
            .await
            .unwrap()
            .expect("legacy uncompressed row should still load");
        assert_eq!(loaded_legacy.entries.len(), 1);
        assert_eq!(loaded_legacy.entries[0].id, "f100");
    }

    #[test]
    fn plan_part_followup_candidates_preserves_all_candidates_for_same_wanted_and_part() {
        let now = Utc::now();
        let media = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 888001,
            title: "大侦探".into(),
            original_title: "大侦探".into(),
            year: 2024,
            ..Default::default()
        };
        let opts = PartFollowupOptions {
            include_jiageng: true,
        };
        let st1 = commit_part_state_on_fulfilled(None, "大侦探.S09E01(上).2160p.mkv", now, &opts)
            .unwrap();
        let wanted = SubscriptionWantedItemRow {
            id: 42,
            subscription_id: 7,
            media_item_id: 99,
            kind: "tv".into(),
            season_number: 9,
            episode_number: 1,
            in_scope: true,
            air_date: "2024-03-01".into(),
            status: "fulfilled".into(),
            search_attempts: 1,
            current_file_path: "/tv/大侦探/Season 9/大侦探 S09E01 - part1.mkv".into(),
            current_storage_id: "115-main".into(),
            active_info_hash: String::new(),
            emby_synced: true,
            grabbed_at: None,
            fulfilled_at: Some(now.to_rfc3339()),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let candidates = vec![
            ResourceCandidateRow {
                fingerprint: "fp-down-1".into(),
                source_instance_id: "src-a".into(),
                source_kind: "cloud_share".into(),
                title: "大侦探.S09E01(下).1080p.WEB-DL.mkv".into(),
                download_url: "https://115cdn.com/s/swdown1".into(),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-down-2".into(),
                source_instance_id: "src-b".into(),
                source_kind: "cloud_share".into(),
                title: "大侦探.S09E01(下).2160p.WEB-DL.mkv".into(),
                download_url: "https://115cdn.com/s/swdown2".into(),
                ..Default::default()
            },
            // Duplicate fingerprint should be deduplicated
            ResourceCandidateRow {
                fingerprint: "fp-down-2".into(),
                source_instance_id: "src-b".into(),
                source_kind: "cloud_share".into(),
                title: "大侦探.S09E01(下).2160p.WEB-DL.mkv".into(),
                download_url: "https://115cdn.com/s/swdown2".into(),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-down-3".into(),
                source_instance_id: "src-c".into(),
                source_kind: "pt".into(),
                title: "大侦探.S09E01(下).2160p.HDR.WEB-DL.mkv".into(),
                download_url: "https://pt.example.com/download.php?id=3".into(),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-down-blacklisted".into(),
                source_instance_id: "src-bad".into(),
                source_kind: "cloud_share".into(),
                title: "大侦探.S09E01(下).720p.mkv".into(),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-down-delivered".into(),
                source_instance_id: "src-old".into(),
                source_kind: "cloud_share".into(),
                title: "大侦探.S09E01(下).1080p.mkv".into(),
                ..Default::default()
            },
        ];

        let blacklisted: HashSet<String> = ["fp-down-blacklisted".to_owned()].into_iter().collect();
        let delivered: HashSet<String> = ["fp-down-delivered".to_owned()].into_iter().collect();

        let plans = plan_part_followup_candidates(
            &media,
            &[],
            &[(wanted, st1)],
            &candidates,
            &blacklisted,
            &delivered,
            &opts,
            now + ChronoDuration::hours(2),
        );
        assert_eq!(plans.len(), 1);
        let plan = &plans[0];
        assert_eq!(plan.wanted_id, 42);
        assert_eq!(plan.missing_part_num, 3);
        // Backwards-compatible primary candidate fields
        assert_eq!(plan.candidate_fingerprint, "fp-down-1");
        assert_eq!(plan.candidate_title, "大侦探.S09E01(下).1080p.WEB-DL.mkv");
        // Full candidate set preserved without truncation!
        assert_eq!(
            plan.candidate_fingerprints,
            vec!["fp-down-1", "fp-down-2", "fp-down-3"]
        );
        assert_eq!(plan.candidates.len(), 3);
        assert_eq!(plan.candidates[0].source_instance_id, "src-a");
        assert_eq!(plan.candidates[1].source_instance_id, "src-b");
        assert_eq!(plan.candidates[2].source_instance_id, "src-c");
    }

    #[test]
    fn match_share_files_to_wanted_keeps_multi_parts_prefers_whole_and_skips_satisfied_parts() {
        let wanted_e1 = SubscriptionWantedItemRow {
            id: 101,
            subscription_id: 1,
            media_item_id: 1,
            kind: "tv".into(),
            season_number: 9,
            episode_number: 1,
            in_scope: true,
            air_date: "2024-03-01".into(),
            status: "wanted".into(),
            search_attempts: 0,
            current_file_path: String::new(),
            current_storage_id: String::new(),
            active_info_hash: String::new(),
            emby_synced: false,
            grabbed_at: None,
            fulfilled_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        };

        // 1. Same share has S09E01(上) in two qualities + S09E01(下) -> keeps best (上) AND (下), dedupes unit
        let split_entries = vec![
            ShareFileEntry {
                id: "f-up-1080".into(),
                name: "大侦探.S09E01(上).1080p.mkv".into(),
                path: "/大侦探/大侦探.S09E01(上).1080p.mkv".into(),
                size: 2_000_000_000,
                is_dir: false,
            },
            ShareFileEntry {
                id: "f-up-2160".into(),
                name: "大侦探.S09E01(上).2160p.mkv".into(),
                path: "/大侦探/大侦探.S09E01(上).2160p.mkv".into(),
                size: 4_500_000_000,
                is_dir: false,
            },
            ShareFileEntry {
                id: "f-down-2160".into(),
                name: "大侦探.S09E01(下).2160p.mkv".into(),
                path: "/大侦探/大侦探.S09E01(下).2160p.mkv".into(),
                size: 3_200_000_000,
                is_dir: false,
            },
        ];
        let (fids, units) = match_share_files_to_wanted(
            "tv",
            &split_entries,
            std::slice::from_ref(&wanted_e1),
            &[],
        );
        assert_eq!(fids, vec!["f-up-2160", "f-down-2160"]);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].id, 101);

        // 2. Same share also contains a whole episode (part_num == 0) -> prefers whole episode over split parts
        let mut with_whole = split_entries.clone();
        with_whole.push(ShareFileEntry {
            id: "f-whole".into(),
            name: "大侦探.S09E01.2160p.mkv".into(),
            path: "/大侦探/大侦探.S09E01.2160p.mkv".into(),
            size: 3_000_000_000, // even if smaller than sum or single part, whole episode wins
            is_dir: false,
        });
        let (whole_fids, whole_units) =
            match_share_files_to_wanted("tv", &with_whole, std::slice::from_ref(&wanted_e1), &[]);
        assert_eq!(whole_fids, vec!["f-whole"]);
        assert_eq!(whole_units.len(), 1);

        // 3. Part follow-up with explicit satisfied_parts=[1] -> skips (上) and returns only (下)
        let mut satisfied = HashMap::new();
        satisfied.insert(101_i64, vec![1]);
        let (followup_fids, followup_units) = match_share_files_to_wanted_with_satisfied_parts(
            "tv",
            &split_entries,
            std::slice::from_ref(&wanted_e1),
            &[],
            &satisfied,
        );
        assert_eq!(followup_fids, vec!["f-down-2160"]);
        assert_eq!(followup_units.len(), 1);

        // 4. Part follow-up via fulfilled wanted row carrying current_file_path of (上) -> also skips (上)
        let mut fulfilled_e1 = wanted_e1.clone();
        fulfilled_e1.status = "fulfilled".into();
        fulfilled_e1.current_file_path = "/tv/大侦探/Season 9/大侦探.S09E01(上).2160p.mkv".into();
        let (inferred_fids, inferred_units) = match_share_files_to_wanted(
            "tv",
            &split_entries,
            std::slice::from_ref(&fulfilled_e1),
            &[],
        );
        assert_eq!(inferred_fids, vec!["f-down-2160"]);
        assert_eq!(inferred_units.len(), 1);
    }

    #[tokio::test]
    async fn scan_part_followup_filters_unbound_sources_and_hexpool_by_source_ids_json() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 777009,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "大侦探".into(),
                original_title: "大侦探".into(),
                year: 2024,
                status: "Returning Series".into(),
                release_date: "2024-03-01".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // Subscription bound strictly to `["dian115-main"]` (excludes `tg-other` and `hexpool`)
        let sub_bound = store
            .create_subscription(&SubscriptionRow {
                id: 0,
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[9]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
                organizer_task_index: Some(0),
                strm_task_indexes_json: "[0]".into(),
                upgrade_enabled: false,
                source_ids_json: r#"["dian115-main"]"#.into(),
                downloader_id: String::new(),
                last_activity_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_bound,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 9,
                episode_number: 1,
                in_scope: true,
                air_date: "2024-03-01".into(),
                status: "fulfilled".into(),
                search_attempts: 1,
                current_file_path: "/tv/大侦探/Season 9/大侦探.S09E01(上).mkv".into(),
                current_storage_id: "115-main".into(),
                active_info_hash: String::new(),
                emby_synced: true,
                grabbed_at: None,
                fulfilled_at: Some(now.to_rfc3339()),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let opts = PartFollowupOptions {
            include_jiageng: true,
        };
        let e1_id = store.list_wanted_items(sub_bound).await.unwrap()[0].id;
        let st1 = commit_part_state_on_fulfilled(None, "大侦探.S09E01(上).2160p.mkv", now, &opts)
            .unwrap();
        crate::orchestrator::save_wanted_selection_state(&store, e1_id, Some(&st1))
            .await
            .unwrap();

        // Persist 3 candidates in DB: bound `dian115-main`, unbound `tg-other`, and `hexpool`
        let db_cands = vec![
            ResourceCandidateRow {
                fingerprint: "fp-bound-dian".into(),
                source_instance_id: "dian115-main".into(),
                source_kind: "cloud_share".into(),
                provider: "115".into(),
                tmdb_id: 777009,
                title: "大侦探.S09E01(下).2160p.WEB-DL.mkv".into(),
                download_url: "https://115cdn.com/s/swbound".into(),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "fp-unbound-tg".into(),
                source_instance_id: "tg-other".into(),
                source_kind: "cloud_share".into(),
                provider: "115".into(),
                tmdb_id: 777009,
                title: "大侦探.S09E01(下).2160p.TG.mkv".into(),
                download_url: "https://115cdn.com/s/swtg".into(),
                ..Default::default()
            },
            ResourceCandidateRow {
                fingerprint: "hexpool:0123456789abcdef0123456789abcdef01234567".into(),
                source_instance_id: "hexpool".into(),
                source_kind: "hexpool_rapid".into(),
                provider: "hexpool".into(),
                tmdb_id: 777009,
                title: "大侦探.S09E01(下).2160p.HexPool.mkv".into(),
                download_url: "hexpool:0123456789abcdef0123456789abcdef01234567".into(),
                ..Default::default()
            },
        ];
        for c in &db_cands {
            store.upsert_resource_candidate(c).await.unwrap();
        }

        let watcher = PinnedShareWatcher::new(store.clone());

        // 1. DB-loaded scan (`candidates = &[]`) MUST keep ONLY `dian115-main`
        let db_plans = watcher
            .scan_part_followup_for_subscription(
                sub_bound,
                &[],
                &opts,
                now + ChronoDuration::hours(1),
            )
            .await
            .unwrap();
        assert_eq!(db_plans.len(), 1);
        assert_eq!(db_plans[0].candidate_fingerprints, vec!["fp-bound-dian"]);

        // 2. Explicitly-passed `candidates` MUST also filter out unbound & hexpool candidates
        let ext_plans = watcher
            .scan_part_followup_for_subscription(
                sub_bound,
                &db_cands,
                &opts,
                now + ChronoDuration::hours(1),
            )
            .await
            .unwrap();
        assert_eq!(ext_plans.len(), 1);
        assert_eq!(ext_plans[0].candidate_fingerprints, vec!["fp-bound-dian"]);

        // 3. Direct helper check: explicitly adding `"hexpool"` allows HexPool while still blocking `tg-other`
        let with_hp =
            filter_candidates_for_subscription(r#"["dian115-main","hexpool"]"#, &db_cands);
        let fps: Vec<&str> = with_hp.iter().map(|c| c.fingerprint.as_str()).collect();
        assert_eq!(
            fps,
            vec![
                "fp-bound-dian",
                "hexpool:0123456789abcdef0123456789abcdef01234567"
            ]
        );
    }

    #[tokio::test]
    async fn wave27_pinned_share_watcher_skips_blacklisted_unit_without_blocking_sibling_episodes()
    {
        use crate::orchestrator::{
            PipelineJobInspection, PostDeliveryOrchestrator, WashCleanupBackend,
            WashDeletionRequest,
        };
        use hexgate_core::SubscriptionConfig;
        use std::sync::Mutex;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store().clone();
        let now = Utc::now();

        let media_id = store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 95429,
                imdb_id: String::new(),
                douban_id: String::new(),
                title: "Pinned Blacklist Show".into(),
                original_title: "Pinned Blacklist Show".into(),
                year: 2024,
                status: "Returning Series".into(),
                release_date: "2024-03-01".into(),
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
                media_item_id: media_id,
                status: "active".into(),
                selection_mode: "smart".into(),
                rule_set_id: None,
                seasons_json: "[1]".into(),
                follow_future: true,
                target_storage_id: "115-main".into(),
                playback_storage_id: "115-main".into(),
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

        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 1,
                in_scope: true,
                air_date: "2024-03-01".into(),
                status: "wanted".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        store
            .upsert_wanted_item(&SubscriptionWantedItemRow {
                id: 0,
                subscription_id: sub_id,
                media_item_id: media_id,
                kind: "tv".into(),
                season_number: 1,
                episode_number: 2,
                in_scope: true,
                air_date: "2024-03-08".into(),
                status: "wanted".into(),
                search_attempts: 0,
                current_file_path: String::new(),
                current_storage_id: String::new(),
                active_info_hash: String::new(),
                emby_synced: false,
                grabbed_at: None,
                fulfilled_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let wanted_items = store.list_wanted_items(sub_id).await.unwrap();
        let e1_id = wanted_items
            .iter()
            .find(|w| w.episode_number == 1)
            .unwrap()
            .id;
        let e2_id = wanted_items
            .iter()
            .find(|w| w.episode_number == 2)
            .unwrap()
            .id;

        // Bind a multi-episode pinned share.
        save_pinned_shares(
            &store,
            sub_id,
            &[PinnedShare {
                url: "https://115cdn.com/s/sw_multi_w27?password=abcd".into(),
                receive_code: "abcd".into(),
                provider: "115".into(),
                status: "active".into(),
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        // Simulate E01 having been transferred earlier from `sw_multi_w27` into organizing state
        // with a pipeline job that entered `needs_review` due to `snapshot_id=0` (SNAPSHOT_MISSING).
        let failed_att_id = store
            .create_subscription_attempt(&SubscriptionAttemptRow {
                subscription_id: sub_id,
                candidate_fingerprint: "pinned:sw_multi_w27".into(),
                units_json: serde_json::to_string(&vec![e1_id]).unwrap(),
                delivery_method: "pinned_share".into(),
                owned_by_hexgate: true,
                target_storage_id: "115-main".into(),
                selected_files_json: r#"["f-e01"]"#.into(),
                pipeline_job_id: Some(9027),
                status: "imported".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut e1_org = store.get_wanted_item(e1_id).await.unwrap().unwrap();
        e1_org.status = "organizing".into();
        e1_org.current_storage_id = "115-main".into();
        e1_org.current_file_path = "/Inbox/Pinned Blacklist Show".into();
        store.upsert_wanted_item(&e1_org).await.unwrap();
        crate::orchestrator::save_wanted_selection_state(
            &store,
            e1_id,
            Some(&WantedSelectionState {
                active_attempt_id: Some(failed_att_id),
                pipeline_job_id: Some(9027),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

        struct NeedsReviewSnapshotMissingBackend;
        #[async_trait]
        impl WashCleanupBackend for NeedsReviewSnapshotMissingBackend {
            async fn inspect_pipeline_job(&self, _job_id: i64) -> Result<PipelineJobInspection> {
                Ok(PipelineJobInspection {
                    status: "needs_review".into(),
                    used_organizer: true,
                    organized_files: Vec::new(),
                    error_code: "SNAPSHOT_MISSING".into(),
                    error_message: "SNAPSHOT_MISSING: snapshot_id=0".into(),
                })
            }
            async fn enqueue_wash_deletion(&self, _req: &WashDeletionRequest) -> Result<i64> {
                Ok(0)
            }
        }

        let orch = PostDeliveryOrchestrator::new(store.clone(), SubscriptionConfig::default());
        let poll_rep = orch
            .poll_organizing_wanted(&NeedsReviewSnapshotMissingBackend, now)
            .await
            .unwrap();
        assert_eq!(poll_rep.normal_reverted, 1);

        let att_after_rollback = store
            .get_subscription_attempt(failed_att_id)
            .await
            .unwrap()
            .unwrap();
        assert!(att_after_rollback.blacklisted);
        assert_eq!(
            store.get_wanted_item(e1_id).await.unwrap().unwrap().status,
            "wanted"
        );
        // Rollback must only record `s1e1` in `subscription_share_skips`, NOT `s1e2`.
        let skip_cache = ShareCacheManager::new(store.clone());
        assert!(
            skip_cache
                .is_share_skipped_for_units(sub_id, "sw_multi_w27", &["s1e1".to_owned()])
                .await
                .unwrap()
        );
        assert!(
            !skip_cache
                .is_share_skipped_for_units(sub_id, "sw_multi_w27", &["s1e2".to_owned()])
                .await
                .unwrap()
        );

        struct RecordingShareBackend {
            entries_by_url: HashMap<String, Vec<ShareFileEntry>>,
            fetch_urls: Mutex<Vec<String>>,
            transferred: Mutex<Vec<(String, Vec<String>)>>,
        }
        #[async_trait]
        impl ShareListFetcher for RecordingShareBackend {
            async fn list_share_files(
                &self,
                _storage_id: &str,
                share_url: &str,
                _receive_code: &str,
            ) -> Result<ShareListFetchStatus> {
                self.fetch_urls.lock().unwrap().push(share_url.to_owned());
                let entries = self
                    .entries_by_url
                    .get(share_url)
                    .cloned()
                    .unwrap_or_default();
                Ok(ShareListFetchStatus::Ok {
                    title: "Pinned Blacklist Show S01".into(),
                    entries,
                })
            }
        }
        #[async_trait]
        impl ShareTransferBackend for RecordingShareBackend {
            async fn transfer_share(
                &self,
                req: &ShareTransferRequest,
            ) -> Result<ShareTransferOutcome> {
                self.transferred
                    .lock()
                    .unwrap()
                    .push((req.share_url.clone(), req.file_ids.clone()));
                Ok(ShareTransferOutcome {
                    remote_path: format!("/Inbox/{}", req.canonical_title),
                    pipeline_job_id: Some(9028),
                    transferred_files: req.file_ids.len(),
                })
            }
        }

        let mut entries_by_url = HashMap::new();
        entries_by_url.insert(
            "https://115cdn.com/s/sw_multi_w27?password=abcd".into(),
            vec![
                ShareFileEntry {
                    id: "f-e01".into(),
                    name: "Pinned.Blacklist.Show.S01E01.2160p.WEB-DL.mkv".into(),
                    path: "Pinned.Blacklist.Show.S01E01.2160p.WEB-DL.mkv".into(),
                    size: 4_000_000_000,
                    is_dir: false,
                },
                ShareFileEntry {
                    id: "f-e02".into(),
                    name: "Pinned.Blacklist.Show.S01E02.2160p.WEB-DL.mkv".into(),
                    path: "Pinned.Blacklist.Show.S01E02.2160p.WEB-DL.mkv".into(),
                    size: 4_000_000_000,
                    is_dir: false,
                },
            ],
        );
        entries_by_url.insert(
            "https://115cdn.com/s/sw_backup_w27?password=efgh".into(),
            vec![ShareFileEntry {
                id: "f-backup-e01".into(),
                name: "Pinned.Blacklist.Show.S01E01.2160p.WEB-DL.mkv".into(),
                path: "Pinned.Blacklist.Show.S01E01.2160p.WEB-DL.mkv".into(),
                size: 4_200_000_000,
                is_dir: false,
            }],
        );
        let backend = RecordingShareBackend {
            entries_by_url,
            fetch_urls: Mutex::new(Vec::new()),
            transferred: Mutex::new(Vec::new()),
        };

        let watcher = PinnedShareWatcher::new(store.clone());

        // Pass 1: Both E01 (blacklisted on sw_multi_w27) and E02 (clean) are wanted.
        // Watcher MUST skip E01 and transfer ONLY E02 from sw_multi_w27!
        let r1 = watcher
            .watch_subscription_pinned_shares(
                sub_id,
                &backend,
                &backend,
                false,
                now + ChronoDuration::minutes(30),
            )
            .await
            .unwrap();
        assert_eq!(r1.transferred_units, 1);
        assert_eq!(
            *backend.transferred.lock().unwrap(),
            vec![(
                "https://115cdn.com/s/sw_multi_w27?password=abcd".into(),
                vec!["f-e02".into()]
            )]
        );
        assert_eq!(
            store.get_wanted_item(e1_id).await.unwrap().unwrap().status,
            "wanted"
        );
        assert_eq!(
            store.get_wanted_item(e2_id).await.unwrap().unwrap().status,
            "organizing"
        );

        // Pass 2 (even with force_check = true and 30 days later after skip TTL expiry):
        // Only E01 remains pending -> sw_multi_w27 MUST NOT be listed or transferred again!
        backend.fetch_urls.lock().unwrap().clear();
        backend.transferred.lock().unwrap().clear();
        let r2 = watcher
            .watch_subscription_pinned_shares(
                sub_id,
                &backend,
                &backend,
                true,
                now + ChronoDuration::days(30),
            )
            .await
            .unwrap();
        assert_eq!(r2.checked_shares, 0);
        assert_eq!(r2.transferred_units, 0);
        assert!(backend.fetch_urls.lock().unwrap().is_empty());
        assert!(backend.transferred.lock().unwrap().is_empty());

        // Pass 3: Pinning a different backup share `sw_backup_w27` MUST still allow E01 to transfer.
        save_pinned_shares(
            &store,
            sub_id,
            &[
                PinnedShare {
                    url: "https://115cdn.com/s/sw_multi_w27?password=abcd".into(),
                    receive_code: "abcd".into(),
                    provider: "115".into(),
                    status: "active".into(),
                    ..Default::default()
                },
                PinnedShare {
                    url: "https://115cdn.com/s/sw_backup_w27?password=efgh".into(),
                    receive_code: "efgh".into(),
                    provider: "115".into(),
                    status: "active".into(),
                    ..Default::default()
                },
            ],
        )
        .await
        .unwrap();
        let r3 = watcher
            .watch_subscription_pinned_shares(
                sub_id,
                &backend,
                &backend,
                false,
                now + ChronoDuration::days(30) + ChronoDuration::minutes(30),
            )
            .await
            .unwrap();
        assert_eq!(r3.transferred_units, 1);
        assert_eq!(
            *backend.transferred.lock().unwrap(),
            vec![(
                "https://115cdn.com/s/sw_backup_w27?password=efgh".into(),
                vec!["f-backup-e01".into()]
            )]
        );
    }
}
