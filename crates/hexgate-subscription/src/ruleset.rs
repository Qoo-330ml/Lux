//! Level-2 RuleSet hard-filter & preference scoring engine
//! (aligned with Go `internal/subscription/matcher/quality_rules.go`).
//!
//! All hard filters run BEFORE scoring and emit explicit rejection reasons:
//! - `exclude_dv_p5` (Dolby Vision Profile 5 without HDR10 compatibility layer)
//! - resolution whitelist & blacklist
//! - source tier & video codec whitelists
//! - strict HDR whitelist (no implication expansion on filter; implication expansion on ranking/upgrade only)
//! - subtitle / audio language requirements
//! - release group whitelist & blacklist
//! - keyword include & exclude
//! - PT-specific `min_seeders`, `free_only` (`download_factor == 0.0`), `exclude_hr`
//! - movie / per-episode file size lower & upper bounds

use std::collections::HashSet;

use hexgate_core::{HexError, Result};
use hexgate_db::{Store, SubscriptionRuleSetRow};
use serde::{Deserialize, Serialize};

use crate::identity::{CandidateIdentityInput, MediaIdentity, ParsedCandidate, canonical_hdr};

pub const SNAPSHOT_VERSION: i32 = 1;

/// Scope matching criteria (AND across populated dimensions, any-of within each dimension).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuleScope {
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default)]
    pub origin_countries: Vec<String>,
    #[serde(default)]
    pub genre_ids: Vec<i32>,
}

/// RuleSet hard-filtering & preference specification.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuleSetSpec {
    #[serde(default)]
    pub resolutions: Vec<String>,
    #[serde(default)]
    pub exclude_resolutions: Vec<String>,
    #[serde(default)]
    pub source_tiers: Vec<String>,
    #[serde(default)]
    pub video_codecs: Vec<String>,
    #[serde(default)]
    pub hdr_allowed: Vec<String>,
    #[serde(default)]
    pub exclude_dv_p5: bool,
    #[serde(default)]
    pub subtitle_languages: Vec<String>,
    #[serde(default)]
    pub audio_languages: Vec<String>,
    #[serde(default)]
    pub include_groups: Vec<String>,
    #[serde(default)]
    pub exclude_groups: Vec<String>,
    #[serde(default)]
    pub include_keywords: Vec<String>,
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    #[serde(default)]
    pub min_seeders: i32,
    #[serde(default)]
    pub min_size_gb: f64,
    #[serde(default)]
    pub max_size_gb: f64,
    #[serde(default)]
    pub movie_min_size_gb: f64,
    #[serde(default)]
    pub movie_max_size_gb: f64,
    #[serde(default)]
    pub episode_min_size_gb: f64,
    #[serde(default)]
    pub episode_max_size_gb: f64,
    #[serde(default)]
    pub free_only: bool,
    #[serde(default)]
    pub exclude_hr: bool,
    #[serde(default)]
    pub delivery_order: Vec<String>,
}

/// Decoded rule set candidate ready for scope selection and Level-2 evaluation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuleSetCandidate {
    pub id: i64,
    pub name: String,
    pub is_default: bool,
    pub priority: i64,
    pub scope: RuleScope,
    pub spec: RuleSetSpec,
    pub upgrade_enabled: bool,
    pub upgrade_ladder: Vec<String>,
    #[serde(default)]
    pub cutoff: Option<QualitySnapshot>,
}

/// Output of Level-2 rule evaluation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuleVerdict {
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reject_reason: String,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub quality_score: f64,
    #[serde(default)]
    pub source_bonus: f64,
}

/// Full-key quality snapshot (never serializes to `{}` sentinel).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualitySnapshot {
    #[serde(rename = "v", default)]
    pub version: i32,
    #[serde(default)]
    pub resolution: String,
    #[serde(default)]
    pub source_tier: String,
    #[serde(default)]
    pub hdr: Vec<String>,
    #[serde(default)]
    pub video_codec: String,
    #[serde(default)]
    pub release_group: String,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub subtitle_languages: Vec<String>,
    #[serde(default)]
    pub audio_languages: Vec<String>,
}

impl QualitySnapshot {
    pub fn marshal_full_json(&self) -> Result<String> {
        let mut copy = self.clone();
        copy.version = SNAPSHOT_VERSION;
        serde_json::to_string(&copy)
            .map_err(|e| HexError::Other(format!("marshal quality snapshot: {e}")))
    }
}

pub fn resolution_rank(res: &str) -> i32 {
    match res.trim().to_ascii_lowercase().as_str() {
        "480p" => 1,
        "720p" => 2,
        "1080p" => 3,
        "2160p" | "4k" => 4,
        _ => 0,
    }
}

pub fn source_tier_rank(tier: &str) -> i32 {
    match tier.trim().to_ascii_lowercase().as_str() {
        "tv" | "hdtv" => 1,
        "rip" | "webrip" | "bdrip" => 2,
        "web-dl" | "webdl" => 3,
        "blu-ray" | "bluray" => 4,
        "remux" => 5,
        _ => 0,
    }
}

pub fn codec_rank(codec: &str) -> i32 {
    match codec.trim().to_ascii_lowercase().as_str() {
        "av1" | "hevc" => 3,
        "avc" => 2,
        "" => 0,
        _ => 1,
    }
}

pub fn snapshot_from_parsed(p: &ParsedCandidate) -> QualitySnapshot {
    QualitySnapshot {
        version: SNAPSHOT_VERSION,
        resolution: p.resolution.clone(),
        source_tier: p.source_tier.clone(),
        hdr: p.hdr_formats.clone(),
        video_codec: p.video_codec.clone(),
        release_group: p.release_group.clone(),
        platforms: p.platforms.clone(),
        subtitle_languages: p.subtitle_languages.clone(),
        audio_languages: p.audio_languages.clone(),
    }
}

/// Strictly decodes a persisted `SubscriptionRuleSetRow` (fails closed on invalid JSON).
pub fn decode_rule_set_row(row: &SubscriptionRuleSetRow) -> Result<RuleSetCandidate> {
    let scope: RuleScope = if row.match_rules_json.trim().is_empty() {
        RuleScope::default()
    } else {
        serde_json::from_str(&row.match_rules_json).map_err(|e| {
            HexError::InvalidInput(format!(
                "rule_set #{} invalid match_rules_json: {e}",
                row.id
            ))
        })?
    };
    let spec: RuleSetSpec = if row.spec_json.trim().is_empty() {
        RuleSetSpec::default()
    } else {
        serde_json::from_str(&row.spec_json).map_err(|e| {
            HexError::InvalidInput(format!("rule_set #{} invalid spec_json: {e}", row.id))
        })?
    };
    let upgrade_ladder: Vec<String> = if row.upgrade_ladder_json.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&row.upgrade_ladder_json).map_err(|e| {
            HexError::InvalidInput(format!(
                "rule_set #{} invalid upgrade_ladder_json: {e}",
                row.id
            ))
        })?
    };
    let cutoff: Option<QualitySnapshot> = {
        let trimmed = row.cutoff_json.trim();
        if trimmed.is_empty() || trimmed == "{}" || trimmed == "null" {
            None
        } else {
            let snap: QualitySnapshot = serde_json::from_str(trimmed).map_err(|e| {
                HexError::InvalidInput(format!("rule_set #{} invalid cutoff_json: {e}", row.id))
            })?;
            if snap.resolution.is_empty() && snap.source_tier.is_empty() && snap.hdr.is_empty() {
                None
            } else {
                Some(snap)
            }
        }
    };
    Ok(RuleSetCandidate {
        id: row.id,
        name: row.name.clone(),
        is_default: row.is_default,
        priority: row.priority,
        scope,
        spec,
        upgrade_enabled: row.upgrade_enabled,
        upgrade_ladder,
        cutoff,
    })
}

/// Loads and strictly decodes all `subscription_rule_sets` from SQLite.
pub async fn load_rule_sets(store: &Store) -> Result<Vec<RuleSetCandidate>> {
    let rows = store.list_subscription_rule_sets().await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(decode_rule_set_row(row)?);
    }
    Ok(out)
}

/// Loads a single rule set by ID and strictly decodes it.
pub async fn load_rule_set_by_id(store: &Store, id: i64) -> Result<Option<RuleSetCandidate>> {
    match store.get_subscription_rule_set(id).await? {
        Some(row) => Ok(Some(decode_rule_set_row(&row)?)),
        None => Ok(None),
    }
}

/// Selects the most specific matching rule set (multi-condition AND, any-of inside each).
pub fn pick_rule_set<'a>(
    media: &MediaIdentity,
    rules: &'a [RuleSetCandidate],
) -> Option<(&'a RuleSetCandidate, usize)> {
    let mut best: Option<&RuleSetCandidate> = None;
    let mut best_spec = 0_usize;
    let mut has_best = false;
    let mut best_prio = i64::MIN;
    let mut fallback: Option<&RuleSetCandidate> = None;

    for r in rules {
        if r.is_default && fallback.is_none() {
            fallback = Some(r);
        }
        let Some(spec) = scope_matches(media, &r.scope) else {
            continue;
        };
        if !has_best || spec > best_spec || (spec == best_spec && r.priority > best_prio) {
            best = Some(r);
            best_spec = spec;
            best_prio = r.priority;
            has_best = true;
        }
    }
    if let Some(b) = best {
        Some((b, best_spec))
    } else {
        fallback.map(|f| (f, 0))
    }
}

fn scope_matches(media: &MediaIdentity, scope: &RuleScope) -> Option<usize> {
    let mut spec = 0_usize;
    if !scope.kinds.is_empty() {
        if !contains_fold(&scope.kinds, &media.kind) {
            return None;
        }
        spec += 1;
    }
    if !scope.origin_countries.is_empty() {
        if !intersects_fold(&scope.origin_countries, &media.origin_countries) {
            return None;
        }
        spec += 1;
    }
    if !scope.genre_ids.is_empty() {
        if !scope.genre_ids.iter().any(|g| media.genre_ids.contains(g)) {
            return None;
        }
        spec += 1;
    }
    Some(spec)
}

/// Declared HDR set for strict whitelist filtering (`{"SDR"}` when empty).
pub fn hdr_values(tags: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for t in tags {
        let c = canonical_hdr(t);
        if !c.is_empty() {
            out.insert(c);
        }
    }
    if out.is_empty() {
        out.insert("SDR".to_owned());
    }
    out
}

/// Expands implied base-layer HDR formats (`DV` -> `HDR10`, `HDR10+` -> `HDR10`) ONLY for ranking/upgrade.
pub fn hdr_effective_values(tags: &[String], allowed: &[String]) -> HashSet<String> {
    let mut vals = hdr_values(tags);
    let accepted: HashSet<String> = allowed.iter().map(|a| canonical_hdr(a)).collect();
    let accept_all = accepted.is_empty();
    let current: Vec<String> = vals.iter().cloned().collect();
    for tag in current {
        if accept_all || accepted.contains(&tag) {
            match tag.as_str() {
                "DV" | "HDR10+" => {
                    vals.insert("HDR10".to_owned());
                }
                _ => {}
            }
        }
    }
    vals
}

fn is_pt_torrent_source(source_kind: &str) -> bool {
    matches!(
        source_kind.trim().to_ascii_lowercase().as_str(),
        "torrent" | "pt"
    )
}

/// Evaluates Level-2 hard filters and preference scoring (generic size bounds).
pub fn evaluate_rule_set(
    cand: &CandidateIdentityInput,
    parsed: &ParsedCandidate,
    spec: &RuleSetSpec,
) -> RuleVerdict {
    evaluate_rule_set_for_media("", cand, parsed, spec)
}

/// Evaluates Level-2 hard filters and preference scoring with optional media-kind size bounds (`"movie"` vs `"tv"`).
pub fn evaluate_rule_set_for_media(
    media_kind: &str,
    cand: &CandidateIdentityInput,
    parsed: &ParsedCandidate,
    spec: &RuleSetSpec,
) -> RuleVerdict {
    // 1. Exclude Dolby Vision Profile 5 (no HDR10 compatibility layer).
    if spec.exclude_dv_p5 && parsed.is_dv_p5 {
        return RuleVerdict {
            reject_reason: "excluded:dv_p5".to_owned(),
            ..Default::default()
        };
    }

    // 2. Resolution blacklist & whitelist.
    if !spec.exclude_resolutions.is_empty()
        && !parsed.resolution.is_empty()
        && contains_fold(&spec.exclude_resolutions, &parsed.resolution)
    {
        return RuleVerdict {
            reject_reason: format!("resolution_excluded:{}", parsed.resolution),
            ..Default::default()
        };
    }
    if !spec.resolutions.is_empty()
        && (parsed.resolution.is_empty() || !contains_fold(&spec.resolutions, &parsed.resolution))
    {
        return RuleVerdict {
            reject_reason: format!("resolution_not_allowed:{}", parsed.resolution),
            ..Default::default()
        };
    }

    // 3. Source tier whitelist.
    if !spec.source_tiers.is_empty()
        && (parsed.source_tier.is_empty()
            || !contains_fold(&spec.source_tiers, &parsed.source_tier))
    {
        return RuleVerdict {
            reject_reason: format!("source_tier_not_allowed:{}", parsed.source_tier),
            ..Default::default()
        };
    }

    // 4. Video codec whitelist.
    if !spec.video_codecs.is_empty()
        && (parsed.video_codec.is_empty()
            || !contains_fold(&spec.video_codecs, &parsed.video_codec))
    {
        return RuleVerdict {
            reject_reason: format!("codec_not_allowed:{}", parsed.video_codec),
            ..Default::default()
        };
    }

    // 5. HDR strict whitelist: ALL declared tags must be inside `hdr_allowed`.
    if !spec.hdr_allowed.is_empty() {
        let allowed: HashSet<String> = spec.hdr_allowed.iter().map(|h| canonical_hdr(h)).collect();
        for tag in hdr_values(&parsed.hdr_formats) {
            if !allowed.contains(&tag) {
                return RuleVerdict {
                    reject_reason: format!("hdr_not_allowed:{tag}"),
                    ..Default::default()
                };
            }
        }
    }

    // 6. Subtitle & audio language requirements.
    if !spec.subtitle_languages.is_empty()
        && !intersects_fold(&spec.subtitle_languages, &parsed.subtitle_languages)
    {
        return RuleVerdict {
            reject_reason: "subtitle_language_missing".to_owned(),
            ..Default::default()
        };
    }
    if !spec.audio_languages.is_empty()
        && !intersects_fold(&spec.audio_languages, &parsed.audio_languages)
    {
        return RuleVerdict {
            reject_reason: "audio_language_missing".to_owned(),
            ..Default::default()
        };
    }

    // 7. Release group include / exclude.
    if !spec.include_groups.is_empty()
        && !contains_fold(&spec.include_groups, &parsed.release_group)
    {
        return RuleVerdict {
            reject_reason: "release_group_not_included".to_owned(),
            ..Default::default()
        };
    }
    if !spec.exclude_groups.is_empty()
        && !parsed.release_group.is_empty()
        && contains_fold(&spec.exclude_groups, &parsed.release_group)
    {
        return RuleVerdict {
            reject_reason: "release_group_excluded".to_owned(),
            ..Default::default()
        };
    }

    // 8. Keyword include / exclude.
    let combined_lower = format!("{} {}", cand.title, cand.subtitle).to_ascii_lowercase();
    for raw_kw in &spec.include_keywords {
        let kw = raw_kw.trim().to_ascii_lowercase();
        if !kw.is_empty() && !combined_lower.contains(&kw) {
            return RuleVerdict {
                reject_reason: format!("keyword_missing:{kw}"),
                ..Default::default()
            };
        }
    }
    for raw_kw in &spec.exclude_keywords {
        let kw = raw_kw.trim().to_ascii_lowercase();
        if !kw.is_empty() && combined_lower.contains(&kw) {
            return RuleVerdict {
                reject_reason: format!("keyword_excluded:{kw}"),
                ..Default::default()
            };
        }
    }

    // 9. PT-specific hard constraints: min_seeders, free_only (download_factor == 0.0), exclude_hr.
    let is_pt = is_pt_torrent_source(&cand.source_kind);
    if spec.min_seeders > 0 && is_pt && cand.seeders.is_none_or(|s| s < spec.min_seeders) {
        return RuleVerdict {
            reject_reason: "seeders_below_min".to_owned(),
            ..Default::default()
        };
    }
    if spec.free_only && is_pt {
        match cand.download_factor {
            Some(f) if f <= 0.0 => {}
            _ => {
                return RuleVerdict {
                    reject_reason: "not_free_promo".to_owned(),
                    ..Default::default()
                };
            }
        }
    }
    if spec.exclude_hr && is_pt && cand.hit_and_run == Some(true) {
        return RuleVerdict {
            reject_reason: "excluded:hit_and_run".to_owned(),
            ..Default::default()
        };
    }

    // 10. File size lower & upper bounds (supports generic and movie/per-episode bounds).
    if cand.size_bytes > 0 {
        let raw_gb = (cand.size_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
        let is_movie = media_kind.eq_ignore_ascii_case("movie");
        let is_tv = media_kind.eq_ignore_ascii_case("tv");

        let is_unknown_count_season_pack = is_tv
            && parsed.is_season_pack
            && parsed.episodes.is_empty()
            && parsed.max_episode_hint <= 1;
        let effective_gb = if is_tv && parsed.episodes.len() > 1 {
            raw_gb / (parsed.episodes.len() as f64)
        } else if is_tv
            && parsed.is_season_pack
            && parsed.episodes.is_empty()
            && parsed.max_episode_hint > 1
        {
            raw_gb / (parsed.max_episode_hint as f64)
        } else {
            raw_gb
        };

        let min_gb = if is_movie && spec.movie_min_size_gb > 0.0 {
            spec.movie_min_size_gb
        } else if is_tv && spec.episode_min_size_gb > 0.0 {
            spec.episode_min_size_gb
        } else {
            spec.min_size_gb
        };
        let max_gb = if is_movie && spec.movie_max_size_gb > 0.0 {
            spec.movie_max_size_gb
        } else if is_tv && spec.episode_max_size_gb > 0.0 {
            if is_unknown_count_season_pack {
                0.0
            } else {
                spec.episode_max_size_gb
            }
        } else {
            spec.max_size_gb
        };

        if min_gb > 0.0 && effective_gb < min_gb {
            return RuleVerdict {
                reject_reason: "size_below_min".to_owned(),
                ..Default::default()
            };
        }
        if max_gb > 0.0 && effective_gb > max_gb {
            return RuleVerdict {
                reject_reason: "size_above_max".to_owned(),
                ..Default::default()
            };
        }
    }

    // 11. Preference scoring (resolution + source + HDR with implication expansion + codec + zh sub + delivery priority).
    let mut q_score = 0.0_f64;
    q_score += pref_score(
        &parsed.resolution,
        &spec.resolutions,
        resolution_rank(&parsed.resolution),
        40.0,
    );
    q_score += pref_score(
        &parsed.source_tier,
        &spec.source_tiers,
        source_tier_rank(&parsed.source_tier),
        30.0,
    );
    q_score += hdr_rank_score(&parsed.hdr_formats, &spec.hdr_allowed);
    q_score += pref_score(
        &parsed.video_codec,
        &spec.video_codecs,
        codec_rank(&parsed.video_codec),
        8.0,
    );
    if contains_fold(&parsed.subtitle_languages, "zh") {
        q_score += 6.0;
    }

    let src_bonus = delivery_bonus(&cand.source_kind, &spec.delivery_order);
    RuleVerdict {
        accepted: true,
        reject_reason: String::new(),
        score: q_score + src_bonus,
        quality_score: q_score,
        source_bonus: src_bonus,
    }
}

/// Checks whether `incoming` strictly upgrades `current` along `ladder` (default `["resolution", "source"]`),
/// using HDR implication expansion so DV/HDR10+ never causes pointless churn against HDR10.
pub fn is_rule_upgrade(
    incoming: &QualitySnapshot,
    current: &QualitySnapshot,
    spec: &RuleSetSpec,
    ladder: &[String],
) -> bool {
    if current.version <= 0 {
        return false;
    }
    let default_ladder = ["resolution".to_owned(), "source".to_owned()];
    let dims: &[String] = if ladder.is_empty() {
        &default_ladder
    } else {
        ladder
    };
    for raw_dim in dims {
        match raw_dim.trim().to_ascii_lowercase().as_str() {
            "resolution" => {
                if current.resolution.trim().is_empty() {
                    return false;
                }
                let inc = dim_rank(
                    &incoming.resolution,
                    &spec.resolutions,
                    resolution_rank(&incoming.resolution),
                );
                let cur = dim_rank(
                    &current.resolution,
                    &spec.resolutions,
                    resolution_rank(&current.resolution),
                );
                if inc != cur {
                    return inc > cur;
                }
            }
            "source" | "source_tier" => {
                if current.source_tier.trim().is_empty() {
                    return false;
                }
                let inc = dim_rank(
                    &incoming.source_tier,
                    &spec.source_tiers,
                    source_tier_rank(&incoming.source_tier),
                );
                let cur = dim_rank(
                    &current.source_tier,
                    &spec.source_tiers,
                    source_tier_rank(&current.source_tier),
                );
                if inc != cur {
                    return inc > cur;
                }
            }
            "hdr" => {
                let inc = hdr_rank_score(&incoming.hdr, &spec.hdr_allowed);
                let cur = hdr_rank_score(&current.hdr, &spec.hdr_allowed);
                if (inc - cur).abs() > f64::EPSILON {
                    return inc > cur;
                }
            }
            "video_codec" | "codec" => {
                let inc = dim_rank(
                    &incoming.video_codec,
                    &spec.video_codecs,
                    codec_rank(&incoming.video_codec),
                );
                let cur = dim_rank(
                    &current.video_codec,
                    &spec.video_codecs,
                    codec_rank(&current.video_codec),
                );
                if inc != cur {
                    return inc > cur;
                }
            }
            _ => {}
        }
    }
    false
}

/// Reports whether `current` has reached the maximum achievable rank across every dimension in `ladder`.
pub fn rule_upgrade_cutoff_reached(
    current: &QualitySnapshot,
    spec: &RuleSetSpec,
    ladder: &[String],
) -> bool {
    if current.version <= 0 {
        return false;
    }
    let default_ladder = ["resolution".to_owned(), "source".to_owned()];
    let dims: &[String] = if ladder.is_empty() {
        &default_ladder
    } else {
        ladder
    };
    for raw_dim in dims {
        match raw_dim.trim().to_ascii_lowercase().as_str() {
            "resolution" => {
                let cur = dim_rank(
                    &current.resolution,
                    &spec.resolutions,
                    resolution_rank(&current.resolution),
                );
                let max_r = spec
                    .resolutions
                    .first()
                    .map(|top| dim_rank(top, &spec.resolutions, resolution_rank(top)))
                    .unwrap_or(4);
                if cur < max_r {
                    return false;
                }
            }
            "source" | "source_tier" => {
                let cur = dim_rank(
                    &current.source_tier,
                    &spec.source_tiers,
                    source_tier_rank(&current.source_tier),
                );
                let max_r = spec
                    .source_tiers
                    .first()
                    .map(|top| dim_rank(top, &spec.source_tiers, source_tier_rank(top)))
                    .unwrap_or(5);
                if cur < max_r {
                    return false;
                }
            }
            "hdr" => {
                let cur = hdr_rank_score(&current.hdr, &spec.hdr_allowed);
                let count = if spec.hdr_allowed.is_empty() {
                    5
                } else {
                    spec.hdr_allowed.len()
                };
                if cur < (count as f64) * 4.0 {
                    return false;
                }
            }
            "video_codec" | "codec" => {
                let cur = dim_rank(
                    &current.video_codec,
                    &spec.video_codecs,
                    codec_rank(&current.video_codec),
                );
                let max_r = spec
                    .video_codecs
                    .first()
                    .map(|top| dim_rank(top, &spec.video_codecs, codec_rank(top)))
                    .unwrap_or(3);
                if cur < max_r {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn dim_rank(val: &str, preferred: &[String], fallback: i32) -> i32 {
    let val = val.trim();
    if val.is_empty() {
        return 0;
    }
    if !preferred.is_empty()
        && let Some(pos) = preferred
            .iter()
            .position(|p| p.trim().eq_ignore_ascii_case(val))
    {
        return ((preferred.len() - pos) as i32) * 10;
    }
    fallback
}

fn hdr_rank_score(tags: &[String], allowed: &[String]) -> f64 {
    let eff = hdr_effective_values(tags, allowed);
    let default_order = [
        "DV".to_owned(),
        "HDR10+".to_owned(),
        "HDR10".to_owned(),
        "HLG".to_owned(),
        "SDR".to_owned(),
    ];
    let order: &[String] = if allowed.is_empty() {
        &default_order
    } else {
        allowed
    };
    for (i, pref) in order.iter().enumerate() {
        if eff.contains(&canonical_hdr(pref)) {
            return ((order.len() - i) as f64) * 4.0;
        }
    }
    0.0
}

fn pref_score(val: &str, order: &[String], fallback_rank: i32, weight: f64) -> f64 {
    if val.is_empty() {
        return 0.0;
    }
    if !order.is_empty()
        && let Some(pos) = order.iter().position(|item| item.eq_ignore_ascii_case(val))
    {
        return weight * ((order.len() - pos) as f64) / (order.len() as f64);
    }
    (fallback_rank as f64) * (weight / 5.0)
}

fn delivery_bonus(source_kind: &str, order: &[String]) -> f64 {
    let method = match source_kind.trim().to_ascii_lowercase().as_str() {
        "hexpool" | "hexpool_rapid" => "hexpool_rapid",
        "pinned_share" => "pinned_share",
        "cloud_share" | "115_share" | "pansou" | "dian115" | "tg" => "cloud_share",
        "magnet" | "ed2k" => "cloud_offline",
        _ => "pt_upload",
    };
    let default_order = [
        "cloud_share".to_owned(),
        "hexpool_rapid".to_owned(),
        "cloud_offline".to_owned(),
        "pt_upload".to_owned(),
    ];
    let eff_order: &[String] = if order.is_empty() {
        &default_order
    } else {
        order
    };
    if let Some(pos) = eff_order
        .iter()
        .position(|m| m.trim().eq_ignore_ascii_case(method))
    {
        ((eff_order.len() - pos) as f64) * 15.0
    } else {
        0.0
    }
}

pub(crate) fn contains_fold(slice: &[String], target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return false;
    }
    slice.iter().any(|s| s.trim().eq_ignore_ascii_case(t))
}

pub(crate) fn intersects_fold(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| contains_fold(b, x))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::parse_candidate;

    #[test]
    fn hard_filters_dv_p5_hr_free_seeders_and_size_bounds() {
        let spec = RuleSetSpec {
            resolutions: vec!["2160p".into(), "1080p".into()],
            exclude_resolutions: vec!["720p".into()],
            video_codecs: vec!["hevc".into()],
            hdr_allowed: vec!["HDR10".into(), "DV".into(), "SDR".into()],
            exclude_dv_p5: true,
            subtitle_languages: vec!["zh".into()],
            exclude_groups: vec!["BadGrp".into()],
            exclude_keywords: vec!["camrip".into()],
            min_seeders: 5,
            free_only: true,
            exclude_hr: true,
            movie_min_size_gb: 5.0,
            movie_max_size_gb: 60.0,
            episode_min_size_gb: 0.5,
            episode_max_size_gb: 8.0,
            ..Default::default()
        };

        let base = CandidateIdentityInput {
            fingerprint: "fp1".into(),
            source_kind: "torrent".into(),
            title: "Dune.2024.2160p.WEB-DL.DV.HEVC.中字-GoodGrp".into(),
            size_bytes: 20 * 1024 * 1024 * 1024,
            seeders: Some(15),
            download_factor: Some(0.0),
            hit_and_run: Some(false),
            ..Default::default()
        };
        let ok = evaluate_rule_set_for_media("movie", &base, &parse_candidate(&base), &spec);
        assert!(ok.accepted, "expected accepted, got {:?}", ok);

        // DV P5 rejected
        let mut dv5 = base.clone();
        dv5.title = "Dune.2024.2160p.WEB-DL.DV.P5.HEVC.中字-GoodGrp".into();
        let v = evaluate_rule_set_for_media("movie", &dv5, &parse_candidate(&dv5), &spec);
        assert!(!v.accepted && v.reject_reason == "excluded:dv_p5");

        // H&R rejected
        let mut hr = base.clone();
        hr.hit_and_run = Some(true);
        let v = evaluate_rule_set_for_media("movie", &hr, &parse_candidate(&hr), &spec);
        assert!(!v.accepted && v.reject_reason == "excluded:hit_and_run");

        // Non-free rejected when free_only = true
        let mut paid = base.clone();
        paid.download_factor = Some(0.5);
        let v = evaluate_rule_set_for_media("movie", &paid, &parse_candidate(&paid), &spec);
        assert!(!v.accepted && v.reject_reason == "not_free_promo");

        // Low seeders rejected
        let mut low_s = base.clone();
        low_s.seeders = Some(2);
        let v = evaluate_rule_set_for_media("movie", &low_s, &parse_candidate(&low_s), &spec);
        assert!(!v.accepted && v.reject_reason == "seeders_below_min");

        // Size out of movie range rejected
        let mut tiny = base.clone();
        tiny.size_bytes = 2 * 1024 * 1024 * 1024;
        let v = evaluate_rule_set_for_media("movie", &tiny, &parse_candidate(&tiny), &spec);
        assert!(!v.accepted && v.reject_reason == "size_below_min");

        let mut huge = base.clone();
        huge.size_bytes = 90 * 1024 * 1024 * 1024;
        let v = evaluate_rule_set_for_media("movie", &huge, &parse_candidate(&huge), &spec);
        assert!(!v.accepted && v.reject_reason == "size_above_max");

        // Excluded release group rejected
        let mut bad_grp = base.clone();
        bad_grp.title = "Dune.2024.2160p.WEB-DL.DV.HEVC.中字-BadGrp".into();
        let v = evaluate_rule_set_for_media("movie", &bad_grp, &parse_candidate(&bad_grp), &spec);
        assert!(!v.accepted && v.reject_reason == "release_group_excluded");

        // Excluded keyword rejected
        let mut bad_kw = base.clone();
        bad_kw.subtitle = "CAMRIP 抢先版 中字".into();
        let v = evaluate_rule_set_for_media("movie", &bad_kw, &parse_candidate(&bad_kw), &spec);
        assert!(!v.accepted && v.reject_reason == "keyword_excluded:camrip");
    }

    #[test]
    fn hdr_strict_filter_vs_ranking_implication_and_scope_specificity() {
        let spec_no_dv = RuleSetSpec {
            hdr_allowed: vec!["HDR10".into(), "SDR".into()],
            ..Default::default()
        };
        let dv_hdr10 = CandidateIdentityInput {
            title: "Movie.2025.2160p.WEB-DL.DV.HDR10.HEVC-GRP".into(),
            ..Default::default()
        };
        let v = evaluate_rule_set(&dv_hdr10, &parse_candidate(&dv_hdr10), &spec_no_dv);
        assert!(!v.accepted);
        assert_eq!(v.reject_reason, "hdr_not_allowed:DV");

        let spec_both = RuleSetSpec {
            hdr_allowed: vec!["HDR10".into(), "DV".into(), "SDR".into()],
            exclude_dv_p5: true,
            ..Default::default()
        };
        let only_dv = CandidateIdentityInput {
            title: "Movie.2025.2160p.WEB-DL.DV.HEVC-GRP".into(),
            ..Default::default()
        };
        let only_hdr10 = CandidateIdentityInput {
            title: "Movie.2025.2160p.WEB-DL.HDR10.HEVC-GRP".into(),
            ..Default::default()
        };
        let v_dv = evaluate_rule_set(&only_dv, &parse_candidate(&only_dv), &spec_both);
        let v_hdr = evaluate_rule_set(&only_hdr10, &parse_candidate(&only_hdr10), &spec_both);
        assert!(v_dv.accepted && v_hdr.accepted);
        assert!((v_dv.quality_score - v_hdr.quality_score).abs() < f64::EPSILON);

        let rules = vec![
            RuleSetCandidate {
                id: 1,
                name: "default".into(),
                is_default: true,
                priority: 10,
                ..Default::default()
            },
            RuleSetCandidate {
                id: 2,
                name: "all-tv".into(),
                priority: 20,
                scope: RuleScope {
                    kinds: vec!["tv".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
            RuleSetCandidate {
                id: 3,
                name: "jp-anime".into(),
                priority: 15,
                scope: RuleScope {
                    kinds: vec!["tv".into()],
                    origin_countries: vec!["JP".into()],
                    genre_ids: vec![16],
                },
                ..Default::default()
            },
        ];
        let anime = MediaIdentity {
            kind: "tv".into(),
            origin_countries: vec!["JP".into()],
            genre_ids: vec![16, 18],
            ..Default::default()
        };
        let (picked, specificity) = pick_rule_set(&anime, &rules).unwrap();
        assert_eq!(picked.id, 3);
        assert_eq!(specificity, 3);
    }

    #[tokio::test]
    async fn loads_rule_sets_from_db_and_evaluates_upgrade_ladder_and_cutoff() {
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let store = db.store();
        let spec = RuleSetSpec {
            resolutions: vec!["2160p".into(), "1080p".into()],
            source_tiers: vec!["remux".into(), "web-dl".into()],
            exclude_dv_p5: true,
            exclude_hr: true,
            ..Default::default()
        };
        let id = store
            .save_subscription_rule_set(&SubscriptionRuleSetRow {
                id: 0,
                name: "4K-Strict".into(),
                is_default: true,
                priority: 100,
                match_rules_json: r#"{"kinds":["movie"]}"#.into(),
                spec_json: serde_json::to_string(&spec).unwrap(),
                upgrade_enabled: true,
                upgrade_ladder_json: r#"["resolution","source"]"#.into(),
                cutoff_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let loaded = load_rule_sets(&store).await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, id);
        assert!(loaded[0].spec.exclude_dv_p5);
        assert!(loaded[0].spec.exclude_hr);

        let cur = QualitySnapshot {
            version: 1,
            resolution: "1080p".into(),
            source_tier: "web-dl".into(),
            ..Default::default()
        };
        let inc = QualitySnapshot {
            version: 1,
            resolution: "2160p".into(),
            source_tier: "remux".into(),
            ..Default::default()
        };
        assert!(is_rule_upgrade(
            &inc,
            &cur,
            &loaded[0].spec,
            &loaded[0].upgrade_ladder
        ));
        assert!(!rule_upgrade_cutoff_reached(
            &cur,
            &loaded[0].spec,
            &loaded[0].upgrade_ladder
        ));
        assert!(rule_upgrade_cutoff_reached(
            &inc,
            &loaded[0].spec,
            &loaded[0].upgrade_ladder
        ));
    }
}
