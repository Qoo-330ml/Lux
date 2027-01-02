//! SmartWaiting engine, optimistic-lock `smart_subscription_memory`, season release-group stickiness,
//! historical backfill bypass, and statistical `predict_release` arrival window
//! (aligned with Go `internal/subscription/matcher/smart.go` & `internal/subscription/smart_waiting.go`).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, TimeZone, Utc};
use hexgate_core::{HexError, Result};
use hexgate_db::{
    SmartSubscriptionMemoryRow, Store, SubscriptionWantedItemRow, is_smart_memory_conflict,
    parse_compat_timestamp,
};
use serde::{Deserialize, Serialize};

use crate::identity::{CandidateIdentityInput, MediaIdentity, ParsedCandidate};
use crate::ruleset::{
    QualitySnapshot, contains_fold, intersects_fold, resolution_rank, source_tier_rank,
};

pub const DEFAULT_IMPORT_LEAD_MINUTES: i64 = 10;
pub const MIN_IMPORT_LEAD_MINUTES: i64 = 2;
pub const MAX_IMPORT_LEAD_MINUTES: i64 = 60;
pub const EPISODE_BACKFILL_SKIP_DAYS: i64 = 7;
pub const MOVIE_BACKFILL_SKIP_DAYS: i64 = 30;
pub const DEFAULT_EPISODE_RAW_WAIT_HOURS: i32 = 4;
pub const DEFAULT_MOVIE_RAW_WAIT_HOURS: i32 = 12;

/// Smart selection & waiting policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartPolicy {
    #[serde(default = "default_target_resolution")]
    pub target_resolution: String,
    #[serde(default = "default_target_source")]
    pub target_source: String,
    #[serde(default)]
    pub strict_resolution: bool,
    #[serde(default = "default_true")]
    pub allow_upgrade: bool,
    #[serde(default = "default_watchable_languages")]
    pub watchable_languages: Vec<String>,
    #[serde(default = "default_movie_wait_hours")]
    pub movie_wait_hours: i32,
    #[serde(default = "default_episode_wait_hours")]
    pub episode_wait_hours: i32,
    #[serde(default = "default_true")]
    pub exclude_dv_p5: bool,
}

fn default_target_resolution() -> String {
    "2160p".to_owned()
}
fn default_target_source() -> String {
    "web-dl".to_owned()
}
fn default_true() -> bool {
    true
}
fn default_watchable_languages() -> Vec<String> {
    vec!["zh".to_owned()]
}
fn default_movie_wait_hours() -> i32 {
    DEFAULT_MOVIE_RAW_WAIT_HOURS
}
fn default_episode_wait_hours() -> i32 {
    DEFAULT_EPISODE_RAW_WAIT_HOURS
}

impl Default for SmartPolicy {
    fn default() -> Self {
        Self {
            target_resolution: default_target_resolution(),
            target_source: default_target_source(),
            strict_resolution: false,
            allow_upgrade: true,
            watchable_languages: default_watchable_languages(),
            movie_wait_hours: default_movie_wait_hours(),
            episode_wait_hours: default_episode_wait_hours(),
            exclude_dv_p5: true,
        }
    }
}

/// User-visible learned preference stored inside `smart_subscription_memory.habits_json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartHabit {
    pub id: String,
    pub scope_label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country: String,
    #[serde(default)]
    pub genre_id: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolution: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_tier: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_at: String,
}

/// Decoded singleton view of `smart_subscription_memory`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartMemoryView {
    pub watchable_languages: Vec<String>,
    pub defaults: SmartPolicy,
    pub habits: Vec<SmartHabit>,
    pub revision: i64,
}

/// Single historical episode arrival fact used by `predict_release`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseFact {
    pub episode: i32,
    pub series_key: String,
    /// `[resolution_rank, source_rank]`
    pub quality: [i32; 2],
    pub published_at: DateTime<Utc>,
    pub observed_at: DateTime<Utc>,
}

/// Statistical arrival window predicted from earlier episodes of the same show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleasePrediction {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub episodes: Vec<i32>,
    pub lag_seconds: f64,
    pub series_key: String,
    /// `"target_quality"` | `"following"`
    pub purpose: String,
    pub mature_samples: usize,
    pub on_time_samples: usize,
}

/// Persisted smart-waiting, upgrade, and multi-part state for a wanted item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WantedSelectionState {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_until: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_import_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub best_candidate_title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub best_candidate_quality: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub best_series_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prediction: Option<ReleasePrediction>,

    // Wash / upgrade metadata (old file untouched until new STRM verifies healthy)
    #[serde(default)]
    pub upgrade_pending: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upgrade_from_storage_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upgrade_from_file_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade_from_quality: Option<QualitySnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade_target_quality: Option<QualitySnapshot>,
    #[serde(default)]
    pub pending_deletion_id: i64,

    // Multi-part variety tracking (never triggers OverwriteExisting or deletion of earlier parts)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fulfilled_parts: Vec<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_part_nums: Vec<i32>,
    #[serde(default)]
    pub part_followup_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_window_until: Option<DateTime<Utc>>,

    // Locked release-group series key & current quality snapshot for stickiness/upgrades
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub locked_series_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_quality: Option<QualitySnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_attempt_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_job_id: Option<i64>,
}

impl WantedSelectionState {
    pub fn is_effectively_empty(&self) -> bool {
        self.phase.is_empty()
            && self.anchor_at.is_none()
            && self.wait_until.is_none()
            && self.expected_import_at.is_none()
            && self.reason.is_empty()
            && self.prediction.is_none()
            && !self.upgrade_pending
            && self.pending_deletion_id == 0
            && self.fulfilled_parts.is_empty()
            && self.active_part_nums.is_empty()
            && !self.part_followup_pending
            && self.part_window_until.is_none()
            && self.locked_series_key.is_empty()
            && self.current_quality.is_none()
            && self.active_attempt_id.is_none()
            && self.pipeline_job_id.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmartWaitAction {
    Dispatch,
    Waiting,
    AwaitingSubtitles,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartWaitDecision {
    pub action: SmartWaitAction,
    pub state: Option<WantedSelectionState>,
}

// =============================================================================
// Pure Smart-Mode Matching & Statistical Prediction
// =============================================================================

pub fn quality_vector(res: &str, src_tier: &str) -> Option<(i32, i32)> {
    let r = resolution_rank(res);
    let s = source_tier_rank(src_tier);
    if r <= 0 || s <= 0 { None } else { Some((r, s)) }
}

pub fn target_met(res: &str, src_tier: &str, policy: &SmartPolicy) -> bool {
    let Some((r, s)) = quality_vector(res, src_tier) else {
        return false;
    };
    let Some((tr, ts)) = quality_vector(&policy.target_resolution, &policy.target_source) else {
        return false;
    };
    r >= tr && s >= ts
}

fn normalize_lang_base(code: &str) -> String {
    let c = code.trim().to_ascii_lowercase();
    let base = c.split(['-', '_']).next().unwrap_or(&c);
    match base {
        "cmn" | "yue" | "zho" | "chi" => "zh".to_owned(),
        "eng" => "en".to_owned(),
        "jpn" => "ja".to_owned(),
        "kor" => "ko".to_owned(),
        other => other.to_owned(),
    }
}

/// Reports whether a candidate is watchable for the user's languages:
/// if the media's original language is already watchable, no subtitle is required;
/// otherwise the candidate MUST declare a readable subtitle or audio language.
pub fn watchable(
    media: &MediaIdentity,
    parsed: &ParsedCandidate,
    watchable_langs: &[String],
) -> bool {
    if watchable_langs.is_empty() {
        return true;
    }
    if !media.original_language.trim().is_empty()
        && contains_fold(
            watchable_langs,
            &normalize_lang_base(&media.original_language),
        )
    {
        return true;
    }
    intersects_fold(watchable_langs, &parsed.subtitle_languages)
        || intersects_fold(watchable_langs, &parsed.audio_languages)
}

/// Identifies a release series (`group|res|source_rank[|codec|platforms]`) for same-season stickiness.
pub fn series_key(parsed: &ParsedCandidate) -> String {
    let Some((_, s)) = quality_vector(&parsed.resolution, &parsed.source_tier) else {
        return String::new();
    };
    let grp = parsed.release_group.trim().to_ascii_lowercase();
    if grp.is_empty() {
        return String::new();
    }
    let base = format!("{}|{}|{}", grp, parsed.resolution.to_ascii_lowercase(), s);
    let codec = parsed.video_codec.trim().to_ascii_lowercase();
    let mut platforms = parsed.platforms.clone();
    platforms.sort();
    if !codec.is_empty() || !platforms.is_empty() {
        format!("{base}|{codec}|{}", platforms.join(","))
    } else {
        base
    }
}

/// Checks baseline smart-mode admission (at least 1080p & rip+, <= target res, not DV P5 if excluded).
pub fn smart_eligible(
    cand: &CandidateIdentityInput,
    parsed: &ParsedCandidate,
    policy: &SmartPolicy,
) -> std::result::Result<(), &'static str> {
    if policy.exclude_dv_p5 && parsed.is_dv_p5 {
        return Err("excluded:dv_p5");
    }
    let Some((r, s)) = quality_vector(&parsed.resolution, &parsed.source_tier) else {
        return Err("below_smart_baseline");
    };
    if r < resolution_rank("1080p") || s < source_tier_rank("rip") {
        return Err("below_smart_baseline");
    }
    let tr = resolution_rank(&policy.target_resolution);
    if tr > 0 && r > tr {
        return Err("above_target_resolution");
    }
    if policy.strict_resolution
        && !parsed
            .resolution
            .eq_ignore_ascii_case(&policy.target_resolution)
    {
        return Err("strict_resolution_mismatch");
    }
    if matches!(
        cand.source_kind.trim().to_ascii_lowercase().as_str(),
        "torrent" | "pt"
    ) && cand.seeders.is_some_and(|n| n <= 0)
    {
        return Err("zero_seeders");
    }
    Ok(())
}

/// Checks whether `incoming` strictly upgrades `current` without downgrading watchable media to raw.
pub fn is_smart_upgrade(
    media: &MediaIdentity,
    incoming: &QualitySnapshot,
    current: &QualitySnapshot,
    policy: &SmartPolicy,
) -> bool {
    if !policy.allow_upgrade || target_met(&current.resolution, &current.source_tier, policy) {
        return false;
    }
    let cur_parsed = ParsedCandidate {
        subtitle_languages: current.subtitle_languages.clone(),
        audio_languages: current.audio_languages.clone(),
        ..Default::default()
    };
    let inc_parsed = ParsedCandidate {
        subtitle_languages: incoming.subtitle_languages.clone(),
        audio_languages: incoming.audio_languages.clone(),
        ..Default::default()
    };
    if watchable(media, &cur_parsed, &policy.watchable_languages)
        && !watchable(media, &inc_parsed, &policy.watchable_languages)
    {
        return false;
    }
    let Some((nr, ns)) = quality_vector(&incoming.resolution, &incoming.source_tier) else {
        return false;
    };
    let Some((cr, cs)) = quality_vector(&current.resolution, &current.source_tier) else {
        return false;
    };
    nr >= cr && ns >= cs && (nr > cr || ns > cs)
}

/// Linearly-weighted median (weights `1, 2, ..., n` so newer episodes weigh more).
pub fn weighted_median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut pairs: Vec<(f64, f64)> = values
        .iter()
        .enumerate()
        .map(|(i, &v)| (v, (i + 1) as f64))
        .collect();
    let total: f64 = pairs.iter().map(|(_, w)| *w).sum();
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let half = total / 2.0;
    let mut acc = 0.0;
    for &(val, w) in &pairs {
        acc += w;
        if acc >= half {
            return val;
        }
    }
    pairs.last().map(|p| p.0).unwrap_or(0.0)
}

/// Predicts target-quality / followed-group arrival window from historical single-episode lags
/// (recent 8 eps, >=3 samples, weighted median + radius in `[1800s, 10800s]`, mature hit rate >= 80%,
/// not missing last 2 mature episodes).
pub fn predict_release(
    history: &[ReleaseFact],
    policy: &SmartPolicy,
    episode: i32,
    anchor: DateTime<Utc>,
    now: DateTime<Utc>,
    following_series: &str,
    best_quality: [i32; 2],
) -> Option<ReleasePrediction> {
    let min_valid = Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).unwrap();
    let mut first: BTreeMap<i32, DateTime<Utc>> = BTreeMap::new();
    let mut arrivals: BTreeMap<String, BTreeMap<i32, DateTime<Utc>>> = BTreeMap::new();
    let mut qualities: BTreeMap<String, [i32; 2]> = BTreeMap::new();

    for f in history {
        if f.episode >= episode
            || f.observed_at > now
            || f.published_at < min_valid
            || f.published_at > now
        {
            continue;
        }
        first
            .entry(f.episode)
            .and_modify(|prev| {
                if f.published_at < *prev {
                    *prev = f.published_at;
                }
            })
            .or_insert(f.published_at);

        if !f.series_key.is_empty() {
            arrivals
                .entry(f.series_key.clone())
                .or_default()
                .entry(f.episode)
                .and_modify(|prev| {
                    if f.published_at < *prev {
                        *prev = f.published_at;
                    }
                })
                .or_insert(f.published_at);
            qualities.insert(f.series_key.clone(), f.quality);
        }
    }

    if first.is_empty() {
        return None;
    }
    let all_eps: Vec<i32> = first.keys().copied().collect();
    let recent: &[i32] = if all_eps.len() > 8 {
        &all_eps[all_eps.len() - 8..]
    } else {
        &all_eps
    };

    let target_res = resolution_rank(&policy.target_resolution);
    let target_src = source_tier_rank(&policy.target_source);

    let mut preds = Vec::new();
    for (key, rels) in &arrivals {
        let q = qualities.get(key).copied().unwrap_or([0, 0]);
        let is_target = q[0] >= target_res && q[1] >= target_src;
        if !is_target
            && (key != following_series
                || q[0] < best_quality[0]
                || (q[0] == best_quality[0] && q[1] < best_quality[1]))
        {
            continue;
        }
        let samples: Vec<i32> = recent
            .iter()
            .copied()
            .filter(|ep| rels.contains_key(ep))
            .collect();
        if samples.len() < 3 {
            continue;
        }
        let lags: Vec<f64> = samples
            .iter()
            .map(|ep| (rels[ep] - first[ep]).num_milliseconds() as f64 / 1000.0)
            .collect();
        let center = weighted_median(&lags);
        let mut max_err = 0.0_f64;
        for i in 2..lags.len() {
            let e = (lags[i] - weighted_median(&lags[..i])).abs();
            if e > max_err {
                max_err = e;
            }
        }
        let radius = max_err.max(1800.0);
        if radius > 10800.0 {
            continue;
        }
        let upper = center + radius;
        let mature: Vec<i32> = recent
            .iter()
            .copied()
            .filter(|ep| ((now - first[ep]).num_milliseconds() as f64 / 1000.0) >= upper)
            .collect();
        if mature.is_empty() {
            continue;
        }
        let mut hit_set = BTreeSet::new();
        for &ep in &mature {
            if let Some(&t) = rels.get(&ep)
                && ((t - first[&ep]).num_milliseconds() as f64 / 1000.0) <= upper
            {
                hit_set.insert(ep);
            }
        }
        let hits = hit_set.len();
        if (hits as f64) / (mature.len() as f64) < 0.8 {
            continue;
        }
        if mature.len() >= 2
            && !hit_set.contains(&mature[mature.len() - 1])
            && !hit_set.contains(&mature[mature.len() - 2])
        {
            continue;
        }
        let purpose = if is_target {
            "target_quality".to_owned()
        } else {
            "following".to_owned()
        };
        let start_offset = (center - radius).max(0.0);
        preds.push(ReleasePrediction {
            start: anchor + ChronoDuration::milliseconds((start_offset * 1000.0) as i64),
            end: anchor + ChronoDuration::milliseconds((upper * 1000.0) as i64),
            episodes: samples,
            lag_seconds: center,
            series_key: key.clone(),
            purpose,
            mature_samples: mature.len(),
            on_time_samples: hits,
        });
    }

    if preds.is_empty() {
        return None;
    }
    preds.sort_by(|a, b| {
        let a_tgt = a.purpose == "target_quality";
        let b_tgt = b.purpose == "target_quality";
        b_tgt
            .cmp(&a_tgt)
            .then_with(|| b.episodes.len().cmp(&a.episodes.len()))
            .then_with(|| a.end.cmp(&b.end))
            .then_with(|| a.series_key.cmp(&b.series_key))
    });
    preds.into_iter().next()
}

/// Reports whether an episode (>7d old) or movie (>30d old) is historical backfill that should bypass waiting.
pub fn is_backfill_release(kind: &str, air_date: &str, now: DateTime<Utc>) -> bool {
    let trimmed = air_date.trim();
    let Some(date_str) = trimmed.get(..10) else {
        return false;
    };
    let Ok(aired) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
        return false;
    };
    let aired_end = aired.and_hms_opt(0, 0, 0).unwrap().and_utc() + ChronoDuration::days(1);
    let threshold = if kind.eq_ignore_ascii_case("movie") {
        ChronoDuration::days(MOVIE_BACKFILL_SKIP_DAYS)
    } else {
        ChronoDuration::days(EPISODE_BACKFILL_SKIP_DAYS)
    };
    now - aired_end > threshold
}

/// Derives median `(fulfilled_at - grabbed_at)` clamped to `[2m, 60m]` (default `10m`).
pub fn estimate_import_lead_time(all_wanted: &[SubscriptionWantedItemRow]) -> ChronoDuration {
    let mut samples: Vec<i64> = Vec::new();
    for w in all_wanted {
        let (Some(g), Some(f)) = (
            w.grabbed_at.as_deref().and_then(parse_compat_timestamp),
            w.fulfilled_at.as_deref().and_then(parse_compat_timestamp),
        ) else {
            continue;
        };
        let secs = (f - g).num_seconds();
        if secs > 0 && secs <= 24 * 3600 {
            samples.push(secs);
        }
    }
    if samples.is_empty() {
        return ChronoDuration::minutes(DEFAULT_IMPORT_LEAD_MINUTES);
    }
    samples.sort_unstable();
    let med = samples[samples.len() / 2];
    ChronoDuration::seconds(med.clamp(MIN_IMPORT_LEAD_MINUTES * 60, MAX_IMPORT_LEAD_MINUTES * 60))
}

/// Returns the most recently locked `series_key` in the same season for release-group & quality stickiness.
pub fn season_locked_series_key(
    season_number: i64,
    unit_keys: &[(i64, i64, String)], // (season_number, episode_number, locked_series_key)
) -> String {
    let mut best_ep = -1_i64;
    let mut best_key = String::new();
    for (s, ep, key) in unit_keys {
        let trimmed = key.trim();
        if *s == season_number && !trimmed.is_empty() && *ep >= best_ep {
            best_ep = *ep;
            best_key = trimmed.to_owned();
        }
    }
    best_key
}

/// Evaluates whether a wanted unit in smart mode should dispatch now, wait for subtitles (`awaiting_subtitles`),
/// or wait for target quality / same-season locked group (`waiting`).
#[allow(clippy::too_many_arguments)]
pub fn evaluate_smart_wait_decision(
    kind: &str,
    episode_number: i32,
    air_date: &str,
    prev_state: Option<&WantedSelectionState>,
    best_watchable: Option<(&CandidateIdentityInput, &ParsedCandidate)>,
    best_raw_title: &str,
    policy: &SmartPolicy,
    history: &[ReleaseFact],
    locked_series: &str,
    import_lead: ChronoDuration,
    now: DateTime<Utc>,
    force_immediate: bool,
) -> SmartWaitDecision {
    // Guard 1: Foreign raw release appeared, no watchable (subtitled/dubbed) candidate yet.
    let Some((best_cand, best_parsed)) = best_watchable else {
        if best_raw_title.trim().is_empty() {
            return SmartWaitDecision {
                action: SmartWaitAction::Dispatch,
                state: None,
            };
        }
        let anchor = prev_state
            .filter(|p| p.phase == "awaiting_subtitles")
            .and_then(|p| p.anchor_at)
            .unwrap_or(now);
        let wait_hrs = if kind.eq_ignore_ascii_case("movie") {
            if policy.movie_wait_hours > 0 {
                policy.movie_wait_hours
            } else {
                DEFAULT_MOVIE_RAW_WAIT_HOURS
            }
        } else if policy.episode_wait_hours > 0 {
            policy.episode_wait_hours
        } else {
            DEFAULT_EPISODE_RAW_WAIT_HOURS
        };
        let deadline = anchor + ChronoDuration::hours(i64::from(wait_hrs));
        let exp_import = deadline + import_lead;
        return SmartWaitDecision {
            action: SmartWaitAction::AwaitingSubtitles,
            state: Some(WantedSelectionState {
                phase: "awaiting_subtitles".to_owned(),
                anchor_at: Some(anchor),
                wait_until: Some(deadline),
                expected_import_at: Some(exp_import),
                reason: format!(
                    "已出现外语生肉（{}），等待含目标字幕/配音版本",
                    truncate_label(best_raw_title, 48)
                ),
                best_candidate_title: best_raw_title.to_owned(),
                ..Default::default()
            }),
        };
    };

    if force_immediate {
        return SmartWaitDecision {
            action: SmartWaitAction::Dispatch,
            state: None,
        };
    }

    // Target quality met -> dispatch immediately.
    if target_met(&best_parsed.resolution, &best_parsed.source_tier, policy) {
        return SmartWaitDecision {
            action: SmartWaitAction::Dispatch,
            state: None,
        };
    }

    // Same-season release-group stickiness -> dispatch immediately.
    let best_key = series_key(best_parsed);
    if !locked_series.is_empty() && !best_key.is_empty() && best_key == locked_series {
        return SmartWaitDecision {
            action: SmartWaitAction::Dispatch,
            state: None,
        };
    }

    // Historical backfill bypass (>7d for TV, >30d for movies).
    if is_backfill_release(kind, air_date, now) {
        return SmartWaitDecision {
            action: SmartWaitAction::Dispatch,
            state: None,
        };
    }

    let wait_hrs = if kind.eq_ignore_ascii_case("movie") {
        policy.movie_wait_hours
    } else {
        policy.episode_wait_hours
    };
    if wait_hrs <= 0 {
        return SmartWaitDecision {
            action: SmartWaitAction::Dispatch,
            state: None,
        };
    }

    let anchor = prev_state
        .filter(|p| p.phase == "waiting")
        .and_then(|p| p.anchor_at)
        .unwrap_or(now);
    let default_deadline = anchor + ChronoDuration::hours(i64::from(wait_hrs));
    let mut effective_deadline = default_deadline;

    let (r, s) =
        quality_vector(&best_parsed.resolution, &best_parsed.source_tier).unwrap_or((0, 0));
    let pred = if kind.eq_ignore_ascii_case("tv") && episode_number > 0 && !history.is_empty() {
        let p = predict_release(
            history,
            policy,
            episode_number,
            anchor,
            now,
            locked_series,
            [r, s],
        );
        if let Some(ref pv) = p
            && pv.end < effective_deadline
        {
            effective_deadline = pv.end;
        }
        p
    } else {
        None
    };

    if now >= effective_deadline {
        return SmartWaitDecision {
            action: SmartWaitAction::Dispatch,
            state: None,
        };
    }

    let exp_import = effective_deadline + import_lead;
    let best_qual = format!(
        "{} {}",
        best_parsed.resolution,
        best_parsed.source_tier.to_ascii_uppercase()
    )
    .trim()
    .to_owned();
    let reason = if let Some(ref pv) = pred {
        let purpose = if pv.purpose == "following" {
            "同季跟组"
        } else {
            "目标画质"
        };
        format!(
            "历史规律预测{}将于 {}–{} 发布（{}/{} 集准时），暂候最优源",
            purpose,
            pv.start.format("%H:%M"),
            pv.end.format("%H:%M"),
            pv.on_time_samples,
            pv.mature_samples
        )
    } else {
        format!(
            "当前最优可看源为 {}，等待目标 {} {}（默认预算至 {}）",
            best_qual,
            policy.target_resolution,
            policy.target_source.to_ascii_uppercase(),
            effective_deadline.format("%m-%d %H:%M")
        )
    };

    SmartWaitDecision {
        action: SmartWaitAction::Waiting,
        state: Some(WantedSelectionState {
            phase: "waiting".to_owned(),
            anchor_at: Some(anchor),
            wait_until: Some(effective_deadline),
            expected_import_at: Some(exp_import),
            reason,
            best_candidate_title: best_cand.title.clone(),
            best_candidate_quality: best_qual,
            best_series_key: best_key,
            prediction: pred,
            ..Default::default()
        }),
    }
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_owned()
    } else {
        let prefix: String = trimmed.chars().take(max_chars).collect();
        format!("{prefix}…")
    }
}

// =============================================================================
// Optimistic-Lock Smart Memory Persistence (Stage 1B `update_smart_memory_optimistic`)
// =============================================================================

pub fn decode_smart_memory_row(row: &SmartSubscriptionMemoryRow) -> SmartMemoryView {
    let watchable_languages: Vec<String> = serde_json::from_str(&row.watchable_languages_json)
        .ok()
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec!["zh".to_owned(), "en".to_owned()]);
    let mut defaults: SmartPolicy = serde_json::from_str(&row.defaults_json).unwrap_or_default();
    if defaults.target_resolution.trim().is_empty() {
        defaults.target_resolution = default_target_resolution();
    }
    if defaults.target_source.trim().is_empty() {
        defaults.target_source = default_target_source();
    }
    defaults.watchable_languages = watchable_languages.clone();

    let habits: Vec<SmartHabit> = serde_json::from_str(&row.habits_json).unwrap_or_default();
    SmartMemoryView {
        watchable_languages,
        defaults,
        habits,
        revision: row.revision,
    }
}

pub async fn load_smart_memory(store: &Store) -> Result<SmartMemoryView> {
    let row = store.get_smart_memory().await?;
    Ok(decode_smart_memory_row(&row))
}

/// Single-shot optimistic-lock save (returns conflict error when `view.revision` is stale).
pub async fn save_smart_memory_optimistic(
    store: &Store,
    view: &SmartMemoryView,
) -> Result<SmartMemoryView> {
    let langs_json = serde_json::to_string(&view.watchable_languages)
        .map_err(|e| HexError::Other(format!("encode watchable_languages: {e}")))?;
    let defaults_json = serde_json::to_string(&view.defaults)
        .map_err(|e| HexError::Other(format!("encode smart defaults: {e}")))?;
    let habits_json = serde_json::to_string(&view.habits)
        .map_err(|e| HexError::Other(format!("encode smart habits: {e}")))?;
    let updated = store
        .update_smart_memory_optimistic(view.revision, &langs_json, &defaults_json, &habits_json)
        .await?;
    Ok(decode_smart_memory_row(&updated))
}

/// Optimistic-lock read-modify-write loop with automatic conflict retry.
pub async fn update_smart_memory_with_retry<F>(
    store: &Store,
    max_retries: usize,
    mut mutate: F,
) -> Result<SmartMemoryView>
where
    F: FnMut(&mut SmartMemoryView),
{
    let attempts = max_retries.max(1);
    let mut last_err = None;
    for _ in 0..attempts {
        let mut current = load_smart_memory(store).await?;
        mutate(&mut current);
        match save_smart_memory_optimistic(store, &current).await {
            Ok(saved) => return Ok(saved),
            Err(err) if is_smart_memory_conflict(&err) => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        HexError::InvalidInput("smart subscription memory revision conflict".into())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::parse_candidate;
    use hexgate_db::Database;

    #[test]
    fn predicts_release_window_and_enforces_stickiness_and_backfill() {
        let base = Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap();
        let now = base + ChronoDuration::days(30);
        let mut history = Vec::new();
        for ep in 1..=5 {
            let t0 = base + ChronoDuration::days(i64::from(ep * 7));
            history.push(ReleaseFact {
                episode: ep,
                series_key: "fast|1080p|3".into(),
                quality: [3, 3],
                published_at: t0,
                observed_at: t0 + ChronoDuration::minutes(5),
            });
            history.push(ReleaseFact {
                episode: ep,
                series_key: "hq|2160p|3".into(),
                quality: [4, 3],
                published_at: t0 + ChronoDuration::hours(1),
                observed_at: t0 + ChronoDuration::minutes(65),
            });
        }
        let policy = SmartPolicy::default();
        let anchor = now - ChronoDuration::minutes(10);
        let pred = predict_release(&history, &policy, 6, anchor, now, "", [3, 3]).unwrap();
        assert_eq!(pred.purpose, "target_quality");
        assert_eq!(pred.series_key, "hq|2160p|3");
        assert!((pred.lag_seconds - 3600.0).abs() < 10.0);

        // Fresh episode with sub-target 1080p waits for predicted 2160p window
        let cand_1080 = CandidateIdentityInput {
            title: "Show.S01E06.1080p.WEB-DL.H265.中字-FastGrp".into(),
            ..Default::default()
        };
        let parsed_1080 = parse_candidate(&cand_1080);
        let d_wait = evaluate_smart_wait_decision(
            "tv",
            6,
            "2026-10-30",
            None,
            Some((&cand_1080, &parsed_1080)),
            "",
            &policy,
            &history,
            "",
            ChronoDuration::minutes(10),
            now,
            false,
        );
        assert_eq!(d_wait.action, SmartWaitAction::Waiting);
        assert!(d_wait.state.unwrap().prediction.is_some());

        // Same-season locked release group dispatches immediately (stickiness)
        let sk = series_key(&parsed_1080);
        let d_sticky = evaluate_smart_wait_decision(
            "tv",
            6,
            "2026-10-30",
            None,
            Some((&cand_1080, &parsed_1080)),
            "",
            &policy,
            &history,
            &sk,
            ChronoDuration::minutes(10),
            now,
            false,
        );
        assert_eq!(d_sticky.action, SmartWaitAction::Dispatch);

        // Historical backfill (>7d old episode) bypasses wait
        let d_backfill = evaluate_smart_wait_decision(
            "tv",
            6,
            "2026-09-01",
            None,
            Some((&cand_1080, &parsed_1080)),
            "",
            &policy,
            &history,
            "",
            ChronoDuration::minutes(10),
            now,
            false,
        );
        assert_eq!(d_backfill.action, SmartWaitAction::Dispatch);

        // Foreign raw release triggers awaiting_subtitles
        let d_sub = evaluate_smart_wait_decision(
            "tv",
            6,
            "2026-10-30",
            None,
            None,
            "Show.S01E06.2160p.WEB-DL.RAW-GRP",
            &policy,
            &history,
            "",
            ChronoDuration::minutes(10),
            now,
            false,
        );
        assert_eq!(d_sub.action, SmartWaitAction::AwaitingSubtitles);
        assert_eq!(d_sub.state.unwrap().phase, "awaiting_subtitles");
    }

    #[tokio::test]
    async fn smart_memory_optimistic_lock_detects_conflict_and_retries() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let initial = load_smart_memory(&store).await.unwrap();
        let mut stale = initial.clone();
        stale.watchable_languages = vec!["zh".into()];

        let mut fresh = initial.clone();
        fresh.watchable_languages = vec!["zh".into(), "en".into(), "ja".into()];
        let saved = save_smart_memory_optimistic(&store, &fresh).await.unwrap();
        assert_eq!(saved.revision, initial.revision + 1);

        // Stale writer MUST fail with conflict error
        let err = save_smart_memory_optimistic(&store, &stale)
            .await
            .unwrap_err();
        assert!(is_smart_memory_conflict(&err));

        // Retry helper succeeds cleanly and increments revision again
        let retried = update_smart_memory_with_retry(&store, 3, |m| {
            m.habits.push(SmartHabit {
                id: "h1".into(),
                scope_label: "日漫".into(),
                kind: "tv".into(),
                country: "JP".into(),
                genre_id: 16,
                resolution: "1080p".into(),
                source_tier: "web-dl".into(),
                updated_at: Utc::now().to_rfc3339(),
            });
        })
        .await
        .unwrap();
        assert_eq!(retried.revision, saved.revision + 1);
        assert_eq!(retried.habits.len(), 1);
    }

    #[test]
    fn smart_upgrade_never_downgrades_watchable_to_unsubtitled_raw_4k() {
        let policy = SmartPolicy::default();
        let foreign = MediaIdentity {
            kind: "movie".into(),
            original_language: "en".into(),
            ..Default::default()
        };
        let raw_4k = parse_candidate(&CandidateIdentityInput {
            title: "Movie.2025.2160p.WEB-DL.HEVC-GRP".into(),
            ..Default::default()
        });
        let sub_1080 = parse_candidate(&CandidateIdentityInput {
            title: "Movie.2025.1080p.WEB-DL.HEVC-GRP".into(),
            subtitle: "官方中字".into(),
            ..Default::default()
        });
        let sub_4k = parse_candidate(&CandidateIdentityInput {
            title: "Movie.2025.2160p.WEB-DL.HEVC.中字-GRP".into(),
            ..Default::default()
        });

        assert!(!watchable(&foreign, &raw_4k, &policy.watchable_languages));
        assert!(watchable(&foreign, &sub_1080, &policy.watchable_languages));
        assert!(!is_smart_upgrade(
            &foreign,
            &crate::ruleset::snapshot_from_parsed(&raw_4k),
            &crate::ruleset::snapshot_from_parsed(&sub_1080),
            &policy
        ));
        assert!(is_smart_upgrade(
            &foreign,
            &crate::ruleset::snapshot_from_parsed(&sub_4k),
            &crate::ruleset::snapshot_from_parsed(&sub_1080),
            &policy
        ));
    }
}
