//! Go 4-tier variety episode alignment & cross-season absolute episode remapping
//! (aligned with Go `variety_align.go` + `parser.go`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use chrono::{Duration as ChronoDuration, NaiveDate};
use regex::Regex;

use crate::parser::{
    CONTENT_KIND_EXTRA, CONTENT_KIND_MAIN, CONTENT_KIND_PILOT, CONTENT_KIND_SAMPLE, ParsedMedia,
    cjk_part_to_num, parse_episode_part_number, re_pilot_keyword, should_skip_episode,
};
use crate::tmdb::{TmdbEpisodeInfo, TmdbMatch, TmdbSeasonSummary, parse_year_str};

fn re_tmdb_split_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:[(（\[【]\s*(?:上|中|下)(?:集|篇|部)?\s*[)）\]】])|(?:第\s*\d{1,4}\s*[期集话]\s*(?:上|中|下))|(?:^|[\s._\-/])(?:上|中|下)(?:集|篇|部)?(?:$|[\s._\-/])|(?:^|[\s._\-(（\[])(?:part|pt)[\s._-]*(\d{1,2}|[ivxlcdm]+)(?:$|[\s._\-)）\]])",
        )
        .unwrap()
    })
}

fn re_tmdb_period() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"第\s*(\d{1,4})\s*[期集话]").unwrap())
}

fn re_tmdb_cjk_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?:[(（\[【]\s*(上|中|下)(?:集|篇|部)?\s*[)）\]】])|(?:第\s*\d{1,4}\s*[期集话]\s*(上|中|下))|(?:^|[\s._\-:：/])(上|中|下)(?:集|篇|部)?(?:$|[\s._\-:：/])",
        )
        .unwrap()
    })
}

fn re_tmdb_latin_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-(（\[])(?:part|pt)[\s._-]*(\d{1,2}|[ivxlcdm]+)(?:$|[\s._\-)）\]])",
        )
        .unwrap()
    })
}

fn re_tmdb_explicit_sp() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(?:sp\b|special|特别篇|特別篇|特番|スペシャル)").unwrap())
}

fn re_trailing_season_num() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?:[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]|\s)(\d{1,2})$").unwrap()
    })
}

/// Reports whether a TMDB match belongs to variety/reality/talk/news genres (10764, 10767, 10763).
pub fn is_variety_match(tmdb: &TmdbMatch) -> bool {
    tmdb.genre_ids
        .iter()
        .any(|&g| matches!(g, 10764 | 10767 | 10763))
}

/// Reports whether an episode batch benefits from lazy-loading TMDB season episode lists.
pub fn needs_variety_tmdb_profile(tmdb: &TmdbMatch, episodes: &[ParsedMedia]) -> bool {
    if tmdb.tmdb_id <= 0 || tmdb.media_type.eq_ignore_ascii_case("movie") {
        return false;
    }
    if is_variety_match(tmdb) {
        for ep in episodes {
            if !ep.episode_part.is_empty()
                || ep.air_date.is_some()
                || ep.content_kind == CONTENT_KIND_PILOT
                || ep.content_kind == CONTENT_KIND_EXTRA
                || ep.episode.unwrap_or(0) == 0
            {
                return true;
            }
        }
    }
    episodes.iter().any(|ep| {
        ep.episode_part == "part"
            || ep.air_date.is_some()
            || ep.content_kind == CONTENT_KIND_PILOT
            || ep.content_kind == CONTENT_KIND_EXTRA
    })
}

/// Map an absolute episode number across TMDB seasons (e.g. ep 25 with S1=24, S2=23 -> `(2, 1)`).
///
/// `season_episodes` is a list of `(season_number, episode_count)` pairs (only positive seasons
/// and counts are considered). Preserves explicit season when the episode fits within that season.
pub fn map_absolute_episode(
    src_season: i32,
    src_episode: i32,
    has_explicit_season: bool,
    season_episodes: &[(i32, i32)],
) -> (i32, i32) {
    if src_episode <= 0 || season_episodes.is_empty() {
        return (src_season, src_episode);
    }
    let mut ordered: Vec<(i32, i32)> = season_episodes
        .iter()
        .copied()
        .filter(|&(s, c)| s > 0 && c > 0)
        .collect();
    ordered.sort_by_key(|&(s, _)| s);
    if ordered.is_empty() {
        return (src_season, src_episode);
    }

    if has_explicit_season
        && src_season > 0
        && let Some(&(_, cnt)) = ordered.iter().find(|&&(s, _)| s == src_season)
        && src_episode <= cnt
    {
        return (src_season, src_episode);
    }

    let (first_season, first_count) = ordered[0];
    if (src_season <= first_season || !has_explicit_season) && src_episode > first_count {
        let mut rem = src_episode;
        for &(s_num, cnt) in &ordered {
            if rem <= cnt {
                return (s_num, rem);
            }
            rem -= cnt;
        }
    }

    (src_season, src_episode)
}

pub fn fold_absolute_episode_for_match(
    src_season: i32,
    src_episode: i32,
    seasons: &[TmdbSeasonSummary],
) -> Option<(i32, i32)> {
    if src_episode <= 0 || src_season > 1 {
        return None;
    }
    let mut regular = tmdb_regular_seasons(seasons);
    if regular.len() < 2 {
        return None;
    }
    regular.sort_by_key(|s| s.number);
    if regular[0].number != 1 || src_episode <= regular[0].episode_count {
        return None;
    }
    let mut rem = src_episode;
    for s in regular {
        if rem <= s.episode_count {
            return Some((s.number, rem));
        }
        rem -= s.episode_count;
    }
    None
}

/// Normalize episode sequence without TMDB metadata (dense part flattening).
pub fn normalize_episode_sequence(episodes: &[ParsedMedia]) -> Vec<ParsedMedia> {
    let mut normalized = episodes.to_vec();
    if normalized.is_empty() {
        return normalized;
    }

    let mut indexes: Vec<usize> = (0..normalized.len()).collect();
    indexes.sort_by(|&a, &b| {
        let l = &normalized[a];
        let r = &normalized[b];
        l.title
            .cmp(&r.title)
            .then_with(|| l.year.cmp(&r.year))
            .then_with(|| l.season.cmp(&r.season))
            .then_with(|| l.episode.cmp(&r.episode))
            .then_with(|| episode_segment_position(l).cmp(&episode_segment_position(r)))
    });

    let mut offset_by_series: HashMap<String, i32> = HashMap::new();
    let mut i = 0;
    while i < indexes.len() {
        let key = episode_sequence_key(&normalized[indexes[i]]);
        let ep = normalized[indexes[i]].episode.unwrap_or(0);
        let mut j = i + 1;
        while j < indexes.len() {
            let next = &normalized[indexes[j]];
            if episode_sequence_key(next) != key || next.episode.unwrap_or(0) != ep {
                break;
            }
            j += 1;
        }

        let mut main_group: Vec<usize> = indexes[i..j]
            .iter()
            .copied()
            .filter(|&idx| !should_skip_episode(&normalized[idx]))
            .collect();

        let offset = *offset_by_series.get(&key).unwrap_or(&0);
        let mut max_pos = 0;
        if main_group.len() > 1 {
            main_group.sort_by_key(|&idx| normalized[idx].episode_part_num);
            for (rank, &idx) in main_group.iter().enumerate() {
                let r = rank as i32;
                if ep > 0 {
                    normalized[idx].episode = Some(ep + offset + r);
                }
                normalized[idx].episode_suffix.clear();
                if r > max_pos {
                    max_pos = r;
                }
            }
        } else if let Some(&idx) = main_group.first() {
            if ep > 0 {
                normalized[idx].episode = Some(ep + offset);
            }
            normalized[idx].episode_suffix.clear();
        }
        *offset_by_series.entry(key).or_insert(0) += max_pos;
        i = j;
    }

    normalized
}

/// Apply Go's 4-tier variety & TV episode alignment against a TMDB match.
pub fn normalize_episode_sequence_for_match(
    episodes: &[ParsedMedia],
    tmdb: Option<&TmdbMatch>,
) -> Vec<ParsedMedia> {
    if episodes.is_empty() {
        return Vec::new();
    }
    let Some(m) = tmdb.filter(|m| !m.seasons.is_empty()) else {
        return normalize_episode_sequence(episodes);
    };

    let mut normalized = align_episodes_with_match(episodes, m);

    // Single-regular-season tail batch offset (Go `NormalizeEpisodeSequenceForMatch`)
    let regular = tmdb_regular_seasons(&m.seasons);
    if regular.len() != 1 || regular[0].episode_count <= 0 {
        return normalized;
    }
    let target = &regular[0];

    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, parsed) in normalized.iter().enumerate() {
        if parsed.season.unwrap_or(0) <= 0
            || parsed.episode.unwrap_or(0) <= 0
            || should_skip_episode(parsed)
        {
            continue;
        }
        groups
            .entry(episode_sequence_key(parsed))
            .or_default()
            .push(i);
    }

    for idxs in groups.values() {
        if idxs.is_empty() {
            continue;
        }
        let src_season = normalized[idxs[0]].season.unwrap_or(0);
        if src_season <= target.number {
            continue;
        }
        let mut max_ep = 0;
        let mut seen = HashSet::new();
        for &idx in idxs {
            let e = normalized[idx].episode.unwrap_or(0);
            seen.insert(e);
            if e > max_ep {
                max_ep = e;
            }
        }
        if !is_complete_episode_batch(&seen, max_ep, target.episode_count) {
            continue;
        }
        let offset = target.episode_count - max_ep;
        for &idx in idxs {
            normalized[idx].season = Some(target.number);
            let cur = normalized[idx].episode.unwrap_or(0);
            shift_episode_number(&mut normalized[idx], cur + offset);
        }
    }

    normalized
}

/// Core 4-tier alignment engine (Go `alignEpisodesWithMatch`):
/// - Tier 1 (P1): Broadcast `air_date` direct match (±1 day tolerance)
/// - Tier 2 (P2): Period (`第N期`/`EPxx`) + TMDB episode title anchor match
/// - Tier 3 (P3): Batch cardinality & TMDB season profile (Multi-Part stacking vs Flatten sequential)
/// - Tier 4 (P4): Sequel season inference, cross-season absolute folding, fuzzy air-date/SP promotion
pub fn align_episodes_with_match(episodes: &[ParsedMedia], tmdb: &TmdbMatch) -> Vec<ParsedMedia> {
    let mut normalized = episodes.to_vec();
    if normalized.is_empty() {
        return normalized;
    }

    let date_idx = ShowAirDateIndex::build(&tmdb.seasons);

    // 1. Pre-pass: year-season mapping, air-date season reverse lookup, SP promotion, sequel season inference, absolute folding
    for ep in &mut normalized {
        if ep.content_kind == CONTENT_KIND_SAMPLE {
            ep.archive_to_extras = false;
        } else if ep.content_kind == CONTENT_KIND_EXTRA || should_skip_episode(ep) {
            ep.archive_to_extras = true;
        }

        let s_val = ep.season.unwrap_or(0);
        let e_val = ep.episode.unwrap_or(0);
        if (1900..=2200).contains(&s_val) {
            if let Some(target) = tmdb_season_for_year(&tmdb.seasons, s_val) {
                ep.season = Some(target.number);
            }
        } else if !ep.season_explicit
            && let Some(y) = ep.year.filter(|&y| (1900..=2200).contains(&y))
            && (e_val > 0
                || ep.content_kind == CONTENT_KIND_EXTRA
                || ep.content_kind == CONTENT_KIND_PILOT)
            && let Some(target) = tmdb_season_for_year(&tmdb.seasons, y)
            && target.number > 0
        {
            ep.season = Some(target.number);
            ep.season_explicit = true;
        }

        if let Some(ref d) = ep.air_date.clone()
            && !d.is_empty()
            && (!ep.season_explicit || ep.season.unwrap_or(0) <= 0)
        {
            if let Some(found_s) = date_idx.find_season_by_air_date(d) {
                ep.season = Some(found_s);
                ep.season_explicit = true;
            } else if let Some(y) = parse_year_str(d)
                && let Some(target) = tmdb_season_for_year(&tmdb.seasons, y)
            {
                ep.season = Some(target.number);
                ep.season_explicit = true;
            }
        }

        // Promote explicit dated SP when TMDB lists it as a regular episode
        if ep.content_kind == CONTENT_KIND_EXTRA
            && ep.episode_part == "special"
            && ep.episode.unwrap_or(0) == 0
            && let Some(ref d) = ep.air_date.clone()
            && let Some((sn, en)) = date_idx.find_explicit_sp_by_air_date(ep.season.unwrap_or(0), d)
        {
            ep.season = Some(sn);
            ep.season_explicit = true;
            ep.episode = Some(en);
            ep.content_kind = CONTENT_KIND_MAIN.to_owned();
            ep.episode_part.clear();
            ep.episode_suffix.clear();
            ep.variant_label.clear();
            ep.archive_to_extras = false;
        }

        // Sequel trailing digit in title (e.g. `庆余年2.EP18` -> S02E18)
        if !ep.season_explicit
            && (ep.episode.unwrap_or(0) > 0
                || ep.content_kind == CONTENT_KIND_EXTRA
                || ep.content_kind == CONTENT_KIND_PILOT)
            && let Some(inferred_s) =
                infer_sequel_season_from_title(&ep.title, ep.episode.unwrap_or(0), tmdb)
        {
            ep.season = Some(inferred_s);
            ep.season_explicit = true;
        }

        // Cross-season absolute episode folding (e.g. ep 25 -> S02E01)
        if !ep.season_explicit
            && ep.episode.unwrap_or(0) > 0
            && ep.air_date.is_none()
            && ep.episode_part.is_empty()
            && let Some((fs, fe)) = fold_absolute_episode_for_match(
                ep.season.unwrap_or(1),
                ep.episode.unwrap_or(0),
                &tmdb.seasons,
            )
        {
            let delta = fe - ep.episode.unwrap_or(0);
            ep.season = Some(fs);
            ep.episode = Some(fe);
            if let Some(end) = ep.episode_end {
                ep.episode_end = Some(end + delta);
            }
        }
    }

    // 2. Group main + pilot items by season (extras get optional air-date episode fill only)
    let mut season_groups: HashMap<i32, Vec<usize>> = HashMap::new();
    for (i, ep) in normalized.iter_mut().enumerate() {
        let is_extra = ep.content_kind == CONTENT_KIND_EXTRA || should_skip_episode(ep);
        if is_extra {
            if ep.episode.unwrap_or(0) <= 0
                && let Some(ref d) = ep.air_date.clone()
                && let Some((sn, en)) =
                    date_idx.find_single_episode_by_air_date(ep.season.unwrap_or(0), d)
            {
                if ep.season.unwrap_or(0) <= 0 {
                    ep.season = Some(sn);
                }
                ep.episode = Some(en);
            }
            continue;
        }
        let s = ep.season.unwrap_or(1);
        season_groups.entry(s).or_default().push(i);
    }

    let mut season_order: Vec<i32> = season_groups.keys().copied().collect();
    season_order.sort_unstable();

    for s_num in season_order {
        let idxs = &season_groups[&s_num];
        let prof = analyze_season_profile(tmdb, s_num);
        align_season_group(&mut normalized, idxs, s_num, &prof);
    }

    normalized
}

// =============================================================================
// Internal Profile & Alignment Helpers
// =============================================================================

struct SeasonAirDateIndex {
    season_number: i32,
    episodes: Vec<TmdbEpisodeInfo>,
    by_date: HashMap<String, Vec<TmdbEpisodeInfo>>,
}

impl SeasonAirDateIndex {
    fn build(season_number: i32, episodes: &[TmdbEpisodeInfo]) -> Self {
        let mut by_date: HashMap<String, Vec<TmdbEpisodeInfo>> = HashMap::new();
        for ep in episodes {
            if !ep.air_date.is_empty() {
                by_date
                    .entry(ep.air_date.clone())
                    .or_default()
                    .push(ep.clone());
            }
        }
        Self {
            season_number,
            episodes: episodes.to_vec(),
            by_date,
        }
    }

    fn match_date(&self, air_date: &str) -> Vec<TmdbEpisodeInfo> {
        if self.by_date.is_empty() || air_date.is_empty() {
            return Vec::new();
        }
        if let Some(exact) = self.by_date.get(air_date) {
            return exact.clone();
        }
        let Ok(target) = NaiveDate::parse_from_str(air_date, "%Y-%m-%d") else {
            return Vec::new();
        };
        let prev = (target - ChronoDuration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let next = (target + ChronoDuration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        match (self.by_date.get(&prev), self.by_date.get(&next)) {
            (None, None) => Vec::new(),
            (Some(p), None) => p.clone(),
            (None, Some(n)) => n.clone(),
            (Some(_), Some(_)) => self
                .episodes
                .iter()
                .filter(|ep| ep.air_date == prev || ep.air_date == next)
                .cloned()
                .collect(),
        }
    }
}

struct ShowAirDateIndex {
    seasons: Vec<SeasonAirDateIndex>,
    by_season: HashMap<i32, usize>,
}

impl ShowAirDateIndex {
    fn build(seasons: &[TmdbSeasonSummary]) -> Self {
        let mut list = Vec::new();
        let mut by_season = HashMap::new();
        for s in seasons {
            if s.episodes.is_empty() {
                continue;
            }
            by_season.insert(s.number, list.len());
            list.push(SeasonAirDateIndex::build(s.number, &s.episodes));
        }
        Self {
            seasons: list,
            by_season,
        }
    }

    fn find_season_by_air_date(&self, air_date: &str) -> Option<i32> {
        for s in &self.seasons {
            if s.season_number > 0 && !s.match_date(air_date).is_empty() {
                return Some(s.season_number);
            }
        }
        None
    }

    fn find_single_episode_by_air_date(
        &self,
        preferred_season: i32,
        air_date: &str,
    ) -> Option<(i32, i32)> {
        if preferred_season > 0
            && let Some(&pos) = self.by_season.get(&preferred_season)
            && let Some(first) = self.seasons[pos].match_date(air_date).first()
        {
            return Some((self.seasons[pos].season_number, first.episode_number));
        }
        for s in &self.seasons {
            if s.season_number > 0
                && let Some(first) = s.match_date(air_date).first()
            {
                return Some((s.season_number, first.episode_number));
            }
        }
        None
    }

    fn find_explicit_sp_by_air_date(
        &self,
        preferred_season: i32,
        air_date: &str,
    ) -> Option<(i32, i32)> {
        let check = |s: &SeasonAirDateIndex| -> Option<(i32, i32)> {
            if s.season_number <= 0 {
                return None;
            }
            let matched = s.match_date(air_date);
            if matched.len() == 1 && re_tmdb_explicit_sp().is_match(&matched[0].name) {
                return Some((s.season_number, matched[0].episode_number));
            }
            None
        };
        if preferred_season > 0
            && let Some(&pos) = self.by_season.get(&preferred_season)
            && let Some(hit) = check(&self.seasons[pos])
        {
            return Some(hit);
        }
        for s in &self.seasons {
            if let Some(hit) = check(s) {
                return Some(hit);
            }
        }
        None
    }
}

struct VarietySeasonProfile {
    has_episodes: bool,
    episode_count: i32,
    tmdb_splits_parts: bool,
    is_weekly_whole_ep: bool,
    tmdb_pilot_is_e01: bool,
    special_pilot_ep: i32,
    episodes: Vec<TmdbEpisodeInfo>,
    air_date_idx: Option<SeasonAirDateIndex>,
}

fn analyze_season_profile(tmdb: &TmdbMatch, season_num: i32) -> VarietySeasonProfile {
    let target = tmdb.seasons.iter().find(|s| s.number == season_num);
    let specials = tmdb.seasons.iter().find(|s| s.number == 0);

    let mut prof = VarietySeasonProfile {
        has_episodes: false,
        episode_count: 0,
        tmdb_splits_parts: false,
        is_weekly_whole_ep: false,
        tmdb_pilot_is_e01: false,
        special_pilot_ep: 0,
        episodes: Vec::new(),
        air_date_idx: None,
    };

    if let Some(t) = target {
        prof.has_episodes = !t.episodes.is_empty();
        prof.episode_count = if t.episode_count > 0 {
            t.episode_count
        } else {
            t.episodes.len() as i32
        };
        prof.episodes = t.episodes.clone();
        if prof.has_episodes {
            prof.air_date_idx = Some(SeasonAirDateIndex::build(season_num, &t.episodes));
        }
    }

    if let Some(sp_season) = specials
        && !sp_season.episodes.is_empty()
    {
        let season_year = target
            .map(|t| {
                if t.air_date_year > 0 {
                    t.air_date_year
                } else {
                    t.episodes
                        .first()
                        .and_then(|e| parse_year_str(&e.air_date))
                        .unwrap_or(0)
                }
            })
            .unwrap_or(0);
        for sp in &sp_season.episodes {
            if !re_pilot_keyword().is_match(&sp.name) {
                continue;
            }
            let sp_year = parse_year_str(&sp.air_date).unwrap_or(0);
            if season_year == 0 || sp_year == 0 || (sp_year - season_year).abs() <= 1 {
                prof.special_pilot_ep = sp.episode_number;
                break;
            }
        }
    }

    if !prof.has_episodes {
        return prof;
    }

    let mut split_title_count = 0usize;
    let mut air_date_counts: HashMap<&str, usize> = HashMap::new();
    let mut parsed_dates: Vec<NaiveDate> = Vec::new();
    for (i, ep) in prof.episodes.iter().enumerate() {
        if i == 0 && ep.episode_number == 1 && re_pilot_keyword().is_match(&ep.name) {
            prof.tmdb_pilot_is_e01 = true;
        }
        if re_tmdb_split_part().is_match(&ep.name) {
            split_title_count += 1;
        }
        if !ep.air_date.is_empty() {
            *air_date_counts.entry(ep.air_date.as_str()).or_insert(0) += 1;
            if let Ok(d) = NaiveDate::parse_from_str(&ep.air_date, "%Y-%m-%d") {
                parsed_dates.push(d);
            }
        }
    }
    let multi_same_day = air_date_counts.values().filter(|&&c| c >= 2).count();
    if split_title_count >= 2
        || multi_same_day >= 2
        || (prof.episodes.len() <= 4 && (split_title_count >= 1 || multi_same_day >= 1))
    {
        prof.tmdb_splits_parts = true;
    }

    if !prof.tmdb_splits_parts && parsed_dates.len() >= 2 {
        parsed_dates.sort_unstable();
        let mut total_days = 0.0_f64;
        let mut gaps = 0usize;
        for w in parsed_dates.windows(2) {
            let diff = (w[1] - w[0]).num_days() as f64;
            if (0.0..=30.0).contains(&diff) {
                total_days += diff;
                gaps += 1;
            }
        }
        if gaps > 0 && (total_days / gaps as f64) >= 5.0 {
            prof.is_weekly_whole_ep = true;
        }
    }

    prof
}

fn align_season_group(
    normalized: &mut [ParsedMedia],
    idxs: &[usize],
    season_num: i32,
    prof: &VarietySeasonProfile,
) {
    if idxs.is_empty() {
        return;
    }

    let mut pilot_idxs = Vec::new();
    let mut main_idxs = Vec::with_capacity(idxs.len());
    for &idx in idxs {
        let ep = &normalized[idx];
        if ep.content_kind == CONTENT_KIND_PILOT
            || (ep.episode.unwrap_or(0) == 0 && ep.air_date.is_none())
        {
            pilot_idxs.push(idx);
        } else {
            main_idxs.push(idx);
        }
    }

    let mut anchored = HashSet::new();

    // === P1: Broadcast AirDate direct match ===
    if prof.has_episodes
        && let Some(ref date_idx) = prof.air_date_idx
    {
        let mut by_date: HashMap<String, Vec<usize>> = HashMap::new();
        let mut date_keys = Vec::new();
        for &idx in &main_idxs {
            if let Some(ref d) = normalized[idx].air_date
                && !d.is_empty()
            {
                if !by_date.contains_key(d) {
                    date_keys.push(d.clone());
                }
                by_date.entry(d.clone()).or_default().push(idx);
            }
        }
        for d in date_keys {
            let mut group = by_date.remove(&d).unwrap_or_default();
            let day_eps = date_idx.match_date(&d);
            if day_eps.is_empty() {
                continue;
            }
            sort_part_indices(normalized, &mut group);
            if day_eps.len() >= 2 && group.len() <= day_eps.len() {
                for (rank, &idx) in group.iter().enumerate() {
                    let mut target_ep = day_eps[rank].episode_number;
                    if group.len() == 1
                        && normalized[idx].episode_part == "part"
                        && normalized[idx].episode_part_num >= 1
                        && let Some(matched_ep) =
                            match_part_in_tmdb_slice(&day_eps, normalized[idx].episode_part_num)
                    {
                        target_ep = matched_ep;
                    }
                    normalized[idx].episode = Some(target_ep);
                    normalized[idx].episode_suffix.clear();
                    normalized[idx].keep_episode_part = false;
                    anchored.insert(idx);
                }
            } else if day_eps.len() == 1 {
                let is_multi = group.len() > 1;
                for (rank, &idx) in group.iter().enumerate() {
                    shift_episode_number(&mut normalized[idx], day_eps[0].episode_number);
                    if is_multi {
                        let p = (rank + 1) as i32;
                        normalized[idx].keep_episode_part = true;
                        normalized[idx].episode_part = "part".to_owned();
                        normalized[idx].episode_part_num = p;
                        normalized[idx].episode_suffix = format!("Part{p}");
                    } else if normalized[idx].episode_part == "part"
                        && normalized[idx].episode_part_num > 0
                    {
                        normalized[idx].keep_episode_part = true;
                        normalized[idx].episode_suffix =
                            format!("Part{}", normalized[idx].episode_part_num);
                    }
                    anchored.insert(idx);
                }
            }
        }
    }

    // === P2: Period + TMDB Episode Title anchor match ===
    if prof.has_episodes {
        let mut by_src_ep: HashMap<i32, Vec<usize>> = HashMap::new();
        for &idx in &main_idxs {
            if anchored.contains(&idx) {
                continue;
            }
            let e = normalized[idx].episode.unwrap_or(0);
            if e > 0 {
                by_src_ep.entry(e).or_default().push(idx);
            }
        }
        let mut src_eps: Vec<i32> = by_src_ep.keys().copied().collect();
        src_eps.sort_unstable();
        for src_ep in src_eps {
            let mut group = by_src_ep.remove(&src_ep).unwrap_or_default();
            let matched = match_tmdb_episodes_by_period_title(&prof.episodes, src_ep);
            if matched.is_empty() {
                continue;
            }
            sort_part_indices(normalized, &mut group);
            if matched.len() >= 2 {
                let mut targets = Vec::with_capacity(group.len());
                let mut all_ok = true;
                for (rank, &idx) in group.iter().enumerate() {
                    let p_num = normalized[idx].episode_part_num;
                    if let Some(ep_num) = match_part_in_tmdb_slice(&matched, p_num) {
                        targets.push(ep_num);
                    } else if group.len() == matched.len() {
                        targets.push(matched[rank].episode_number);
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok {
                    for (rank, &idx) in group.iter().enumerate() {
                        normalized[idx].episode = Some(targets[rank]);
                        normalized[idx].episode_suffix.clear();
                        normalized[idx].keep_episode_part = false;
                        anchored.insert(idx);
                    }
                }
            } else if matched.len() == 1 && !prof.tmdb_splits_parts {
                let is_multi = group.len() > 1;
                for (rank, &idx) in group.iter().enumerate() {
                    shift_episode_number(&mut normalized[idx], matched[0].episode_number);
                    if is_multi {
                        let p = (rank + 1) as i32;
                        normalized[idx].keep_episode_part = true;
                        normalized[idx].episode_part = "part".to_owned();
                        normalized[idx].episode_part_num = p;
                        normalized[idx].episode_suffix = format!("Part{p}");
                    } else if normalized[idx].episode_part == "part"
                        && normalized[idx].episode_part_num > 0
                    {
                        normalized[idx].keep_episode_part = true;
                        normalized[idx].episode_suffix =
                            format!("Part{}", normalized[idx].episode_part_num);
                    }
                    anchored.insert(idx);
                }
            }
        }
    }

    // === P3 & P4: Unanchored main items -> Multi-Part stacking vs Flatten sequential ===
    let remaining: Vec<usize> = main_idxs
        .iter()
        .copied()
        .filter(|idx| !anchored.contains(idx))
        .collect();

    if !remaining.is_empty() {
        let mut has_parts = false;
        let mut unique_periods = HashSet::new();
        let mut ep_counts: HashMap<i32, usize> = HashMap::new();
        for &idx in &remaining {
            let e = normalized[idx].episode.unwrap_or(0);
            if e > 0 {
                unique_periods.insert(e);
                let c = ep_counts.entry(e).or_insert(0);
                *c += 1;
                if *c > 1 {
                    has_parts = true;
                }
            }
            if normalized[idx].episode_part == "part" && normalized[idx].episode_part_num > 0 {
                has_parts = true;
            }
        }
        if has_parts {
            if decide_multi_part_mode(unique_periods.len() as i32, remaining.len() as i32, prof) {
                apply_multi_part_stacking(normalized, &remaining);
            } else {
                apply_flatten_sequential(normalized, &remaining);
            }
        }
    }

    // === Pilot (`先导片` / `E00`) alignment ===
    if !pilot_idxs.is_empty() {
        sort_part_indices(normalized, &mut pilot_idxs);
        if prof.tmdb_pilot_is_e01 {
            let min_unanchored = remaining
                .iter()
                .filter_map(|&idx| normalized[idx].episode)
                .filter(|&e| e > 0)
                .min()
                .unwrap_or(0);
            if min_unanchored == 1 {
                for &idx in &remaining {
                    if let Some(e) = normalized[idx].episode.filter(|&e| e > 0) {
                        shift_episode_number(&mut normalized[idx], e + 1);
                    }
                }
            }
            for (rank, &idx) in pilot_idxs.iter().enumerate() {
                normalized[idx].season = Some(season_num);
                normalized[idx].episode = Some(1);
                apply_pilot_part_flags(&mut normalized[idx], pilot_idxs.len(), rank);
            }
        } else if prof.special_pilot_ep > 0 {
            for (rank, &idx) in pilot_idxs.iter().enumerate() {
                normalized[idx].season = Some(0);
                normalized[idx].season_explicit = true;
                normalized[idx].episode = Some(prof.special_pilot_ep);
                apply_pilot_part_flags(&mut normalized[idx], pilot_idxs.len(), rank);
            }
        } else if prof.has_episodes {
            for (rank, &idx) in pilot_idxs.iter().enumerate() {
                normalized[idx].archive_to_extras = true;
                if pilot_idxs.len() > 1 {
                    normalized[idx].episode_part_num = (rank + 1) as i32;
                }
            }
        }
    }
}

fn apply_pilot_part_flags(ep: &mut ParsedMedia, pilot_count: usize, rank: usize) {
    if pilot_count > 1 {
        let p = (rank + 1) as i32;
        ep.keep_episode_part = true;
        ep.episode_part = "part".to_owned();
        ep.episode_part_num = p;
        ep.episode_suffix = format!("Part{p}");
    } else if ep.episode_part == "part" && ep.episode_part_num > 0 {
        ep.keep_episode_part = true;
        ep.episode_suffix = format!("Part{}", ep.episode_part_num);
    } else {
        ep.episode_suffix.clear();
        ep.keep_episode_part = false;
    }
}

fn decide_multi_part_mode(
    unique_periods: i32,
    total_parts: i32,
    prof: &VarietySeasonProfile,
) -> bool {
    if prof.tmdb_splits_parts {
        return false;
    }
    if total_parts == 1 {
        return true;
    }
    if prof.has_episodes {
        if prof.episode_count > 0 && total_parts > prof.episode_count {
            return true;
        }
        if prof.episode_count > 0
            && unique_periods > 0
            && (unique_periods - prof.episode_count).abs()
                < (total_parts - prof.episode_count).abs()
        {
            return true;
        }
        if prof.is_weekly_whole_ep {
            return true;
        }
    } else if prof.episode_count > 0
        && unique_periods > 0
        && total_parts > prof.episode_count
        && (unique_periods - prof.episode_count).abs() < (total_parts - prof.episode_count).abs()
    {
        return true;
    }
    false
}

fn apply_multi_part_stacking(normalized: &mut [ParsedMedia], idxs: &[usize]) {
    let mut by_ep: HashMap<i32, Vec<usize>> = HashMap::new();
    for &idx in idxs {
        let e = normalized[idx].episode.unwrap_or(0);
        if e > 0 {
            by_ep.entry(e).or_default().push(idx);
        }
    }
    for mut group in by_ep.into_values() {
        if group.len() == 1 {
            let idx = group[0];
            if normalized[idx].episode_part == "part" && normalized[idx].episode_part_num > 0 {
                normalized[idx].keep_episode_part = true;
                normalized[idx].episode_suffix =
                    format!("Part{}", normalized[idx].episode_part_num);
            }
            continue;
        }
        sort_part_indices(normalized, &mut group);
        for (rank, &idx) in group.iter().enumerate() {
            let p = (rank + 1) as i32;
            normalized[idx].keep_episode_part = true;
            normalized[idx].episode_part = "part".to_owned();
            normalized[idx].episode_part_num = p;
            normalized[idx].episode_suffix = format!("Part{p}");
        }
    }
}

fn apply_flatten_sequential(normalized: &mut [ParsedMedia], idxs: &[usize]) {
    let mut sorted = idxs.to_vec();
    sorted.sort_by(|&a, &b| {
        normalized[a]
            .episode
            .cmp(&normalized[b].episode)
            .then_with(|| {
                normalized[a]
                    .episode_part_num
                    .cmp(&normalized[b].episode_part_num)
            })
    });

    let mut offset = 0;
    let mut i = 0;
    while i < sorted.len() {
        let ep_num = normalized[sorted[i]].episode.unwrap_or(0);
        if ep_num <= 0 {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < sorted.len() && normalized[sorted[j]].episode.unwrap_or(0) == ep_num {
            j += 1;
        }
        let group = &sorted[i..j];
        if group.len() > 1 {
            for (rank, &idx) in group.iter().enumerate() {
                normalized[idx].episode = Some(ep_num + offset + rank as i32);
                normalized[idx].episode_suffix.clear();
                normalized[idx].keep_episode_part = false;
            }
            offset += (group.len() as i32) - 1;
        } else {
            let idx = group[0];
            shift_episode_number(&mut normalized[idx], ep_num + offset);
            normalized[idx].episode_suffix.clear();
            normalized[idx].keep_episode_part = false;
        }
        i = j;
    }
}

fn shift_episode_number(ep: &mut ParsedMedia, new_ep: i32) {
    if let (Some(old), Some(end)) = (ep.episode, ep.episode_end)
        && old > 0
        && end > old
    {
        ep.episode_end = Some(new_ep + (end - old));
    }
    ep.episode = Some(new_ep);
}

fn sort_part_indices(normalized: &[ParsedMedia], group: &mut [usize]) {
    group.sort_by_key(|&idx| normalized[idx].episode_part_num);
}

fn match_tmdb_episodes_by_period_title(
    episodes: &[TmdbEpisodeInfo],
    period: i32,
) -> Vec<TmdbEpisodeInfo> {
    if period <= 0 {
        return Vec::new();
    }
    episodes
        .iter()
        .filter(|ep| {
            re_tmdb_period()
                .captures(&ep.name)
                .and_then(|c| c[1].parse::<i32>().ok())
                == Some(period)
        })
        .cloned()
        .collect()
}

fn extract_tmdb_title_part_num(name: &str) -> i32 {
    if let Some(caps) = re_tmdb_cjk_part().captures(name) {
        for i in 1..=3 {
            if let Some(m) = caps.get(i) {
                let n = cjk_part_to_num(m.as_str());
                if n > 0 {
                    return n;
                }
            }
        }
    }
    if let Some(caps) = re_tmdb_latin_part().captures(name) {
        let n = parse_episode_part_number(&caps[1]);
        if n > 0 {
            return n;
        }
    }
    0
}

fn match_part_in_tmdb_slice(matched: &[TmdbEpisodeInfo], part_num: i32) -> Option<i32> {
    if matched.is_empty() || part_num <= 0 {
        return None;
    }
    for ep in matched {
        if extract_tmdb_title_part_num(&ep.name) == part_num {
            return Some(ep.episode_number);
        }
    }
    if part_num == 3 && matched.len() == 2 {
        return Some(matched[1].episode_number);
    }
    if (1..=matched.len() as i32).contains(&part_num) {
        return Some(matched[(part_num - 1) as usize].episode_number);
    }
    None
}

fn infer_sequel_season_from_title(
    parsed_title: &str,
    episode: i32,
    tmdb: &TmdbMatch,
) -> Option<i32> {
    if tmdb.seasons.is_empty() {
        return None;
    }
    let caps = re_trailing_season_num().captures(parsed_title.trim())?;
    let num_str = &caps[1];
    let n = num_str.parse::<i32>().ok()?;
    if !(2..=30).contains(&n) {
        return None;
    }
    if tmdb.title.trim().ends_with(num_str) {
        return None;
    }
    for s in &tmdb.seasons {
        if s.number == n {
            if s.episode_count > 0 && episode > s.episode_count {
                return None;
            }
            return Some(n);
        }
    }
    None
}

pub(crate) fn tmdb_season_for_year(
    seasons: &[TmdbSeasonSummary],
    year: i32,
) -> Option<&TmdbSeasonSummary> {
    let ys = year.to_string();
    seasons
        .iter()
        .find(|s| s.number > 0 && s.name.trim() == ys)
        .or_else(|| {
            seasons
                .iter()
                .find(|s| s.number > 0 && s.air_date_year == year)
        })
}

fn tmdb_regular_seasons(seasons: &[TmdbSeasonSummary]) -> Vec<TmdbSeasonSummary> {
    seasons
        .iter()
        .filter(|s| s.number > 0 && s.episode_count > 0)
        .cloned()
        .collect()
}

fn is_complete_episode_batch(seen: &HashSet<i32>, max_ep: i32, target_episode_count: i32) -> bool {
    if max_ep < 10 || max_ep >= target_episode_count || seen.len() != max_ep as usize {
        return false;
    }
    (1..=max_ep).all(|e| seen.contains(&e))
}

fn episode_sequence_key(parsed: &ParsedMedia) -> String {
    format!(
        "{}\0{}\0{}",
        parsed.title.to_lowercase(),
        parsed.year.unwrap_or(0),
        parsed.season.unwrap_or(0)
    )
}

fn episode_segment_position(parsed: &ParsedMedia) -> i32 {
    if parsed.episode_part == "part" && parsed.episode_part_num > 1 {
        parsed.episode_part_num - 1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_media_filename;

    #[test]
    fn maps_absolute_episodes_across_seasons() {
        let seasons = vec![(1, 24), (2, 23), (3, 12)];
        assert_eq!(map_absolute_episode(1, 25, false, &seasons), (2, 1));
        assert_eq!(map_absolute_episode(1, 48, false, &seasons), (3, 1));
        assert_eq!(map_absolute_episode(1, 12, true, &seasons), (1, 12));
    }

    #[test]
    fn aligns_variety_air_date_multipart_extras_and_sequel_season() {
        let tmdb = TmdbMatch {
            tmdb_id: 200001,
            title: "再见爱人".into(),
            media_type: "tv".into(),
            genre_ids: vec![10764],
            seasons: vec![TmdbSeasonSummary {
                number: 4,
                name: "第 4 季".into(),
                air_date_year: 2024,
                episode_count: 12,
                episodes: vec![TmdbEpisodeInfo {
                    season_number: 4,
                    episode_number: 3,
                    name: "第3期".into(),
                    air_date: "2024-11-07".into(),
                }],
            }],
            ..Default::default()
        };

        let eps = vec![
            parse_media_filename("再见爱人.第4季.20241107.第03期上.1080p.mp4"),
            parse_media_filename("再见爱人.第4季.20241107.第03期下.1080p.mp4"),
            parse_media_filename("再见爱人.第4季.20241107.第03期.会员加更.1080p.mp4"),
        ];
        let aligned = normalize_episode_sequence_for_match(&eps, Some(&tmdb));
        assert_eq!(aligned[0].season, Some(4));
        assert_eq!(aligned[0].episode, Some(3));
        assert!(aligned[0].keep_episode_part);
        assert_eq!(aligned[0].episode_part_num, 1);

        assert_eq!(aligned[1].season, Some(4));
        assert_eq!(aligned[1].episode, Some(3));
        assert!(aligned[1].keep_episode_part);
        assert_eq!(aligned[1].episode_part_num, 2);

        assert!(aligned[2].archive_to_extras);
        assert_eq!(aligned[2].variant_label, "会员Plus");

        // Tier 4: Sequel title season inference
        let qyn = TmdbMatch {
            tmdb_id: 99999,
            title: "庆余年".into(),
            media_type: "tv".into(),
            seasons: vec![
                TmdbSeasonSummary {
                    number: 1,
                    episode_count: 46,
                    ..Default::default()
                },
                TmdbSeasonSummary {
                    number: 2,
                    episode_count: 36,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let ep_qyn = parse_media_filename("庆余年2.EP18.2160p.mp4");
        let aligned_qyn = normalize_episode_sequence_for_match(&[ep_qyn], Some(&qyn));
        assert_eq!(aligned_qyn[0].season, Some(2));
        assert_eq!(aligned_qyn[0].episode, Some(18));
    }

    #[test]
    fn aligns_all_4_variety_tiers_including_split_day_title_anchor_and_pilot_shift() {
        // Tier 1 & Tier 2: TMDB splits each period into two episodes (same air_date & "第3期上"/"第3期下")
        let split_show = TmdbMatch {
            tmdb_id: 200002,
            title: "种地吧".into(),
            media_type: "tv".into(),
            genre_ids: vec![10764],
            seasons: vec![TmdbSeasonSummary {
                number: 1,
                episode_count: 4,
                episodes: vec![
                    TmdbEpisodeInfo {
                        season_number: 1,
                        episode_number: 1,
                        name: "先导片：少年出发".into(),
                        air_date: "2023-02-01".into(),
                    },
                    TmdbEpisodeInfo {
                        season_number: 1,
                        episode_number: 2,
                        name: "第1期上".into(),
                        air_date: "2023-02-04".into(),
                    },
                    TmdbEpisodeInfo {
                        season_number: 1,
                        episode_number: 3,
                        name: "第1期下".into(),
                        air_date: "2023-02-04".into(),
                    },
                    TmdbEpisodeInfo {
                        season_number: 1,
                        episode_number: 4,
                        name: "第2期".into(),
                        air_date: "2023-02-11".into(),
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };

        let batch = vec![
            parse_media_filename("种地吧.第1季.先导片.1080p.mp4"),
            parse_media_filename("种地吧.第1季.第1期上.1080p.mp4"),
            parse_media_filename("种地吧.第1季.第1期下.1080p.mp4"),
            // ±1 day air date match (2023-02-12 vs 2023-02-11)
            parse_media_filename("种地吧.第1季.20230212.1080p.mp4"),
        ];
        let aligned = normalize_episode_sequence_for_match(&batch, Some(&split_show));
        assert_eq!(aligned[0].episode, Some(1)); // Pilot becomes E01
        assert_eq!(aligned[1].episode, Some(2)); // 第1期上 -> E02
        assert_eq!(aligned[2].episode, Some(3)); // 第1期下 -> E03
        assert!(!aligned[1].keep_episode_part);
        assert_eq!(aligned[3].episode, Some(4)); // ±1 day air-date -> E04
    }
}
