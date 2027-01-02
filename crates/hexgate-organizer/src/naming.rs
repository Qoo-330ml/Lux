use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{OnceLock, RwLock};

use hexgate_core::{
    CategoryPolicyConfig, CategoryRuleConfig, HexError, NamingPolicyConfig, OrganizerTaskConfig,
    Result, normalize_cloud_path,
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::parser::{MediaKind, ParsedMedia, should_archive_to_extras};
use crate::tmdb::TmdbMatch;

/// Go-compatible default movie template.
pub const DEFAULT_MOVIE_TEMPLATE: &str = "{title} ({year})/{title} ({year}){ext}";

/// Go-compatible default TV template (`Season 1`, NOT `Season 01`, to avoid Emby split libraries).
pub const DEFAULT_TV_TEMPLATE: &str =
    "{title} ({year})/Season {season}/{title} S{season:02}E{episode:02}{ext}";

/// Legacy Rust default template that used zero-padded `Season {season:02}`.
pub const LEGACY_RUST_TV_TEMPLATE: &str =
    "{title} ({year})/Season {season:02}/{title} S{season:02}E{episode:02}{ext}";

/// Default ordered Go naming fields when a caller requests all standard media tags.
pub const DEFAULT_MEDIA_TAG_FIELDS: &[&str] = &[
    "quality",
    "source",
    "release_type",
    "hdr",
    "video_codec",
    "audio_codec",
    "audio_channels",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetPathPlan {
    pub category: String,
    pub target_dir: String,
    pub target_name: String,
    pub target_path: String,
    pub is_extra: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryRuleEval {
    pub index: usize,
    pub name: String,
    pub folder: String,
    pub enabled: bool,
    pub is_fallback: bool,
    pub matched: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryMatchResult {
    pub index: usize,
    pub name: String,
    pub folder: String,
    pub is_fallback: bool,
    pub reasons: Vec<String>,
}

/// Sanitize a single filename/directory segment matching Go `safe115Name`:
/// - `:` -> ` -`
/// - `"` -> `'`
/// - `/` `\` `*` `?` `<` `>` `|` -> space
/// - strips control chars and collapses whitespace.
pub fn sanitize_filename(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            ':' => out.push_str(" -"),
            '"' => out.push('\''),
            '/' | '\\' | '*' | '?' | '<' | '>' | '|' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().all(|c| c == '.' || c.is_whitespace()) {
        return String::new();
    }
    collapsed
}

/// Sanitize a category folder path that may contain nested `/` segments (e.g. `动漫/国漫`).
/// Rejects empty, `.`, and `..` segments to prevent path traversal.
pub fn sanitize_category_path(input: &str) -> String {
    input
        .replace('\\', "/")
        .split('/')
        .map(sanitize_filename)
        .filter(|seg| !seg.is_empty() && seg != "." && seg != "..")
        .collect::<Vec<_>>()
        .join("/")
}

/// Backward-compatible alias for [`sanitize_filename`].
pub fn sanitize_segment(input: &str) -> String {
    sanitize_filename(input)
}

/// Format season directory name matching Go `seasonDirName` (`Season 1`, `Season 0` for specials).
pub fn season_dir_name(season: i32) -> String {
    season_dir_name_with_format(season, "season")
}

/// Format season directory name with configurable style (`"season"`, `"season_pad"`, `"s_pad"`).
pub fn season_dir_name_with_format(season: i32, format: &str) -> String {
    let s = if season < 0 { 1 } else { season };
    match format.trim().to_ascii_lowercase().as_str() {
        "season_pad" => format!("Season {s:02}"),
        "s_pad" => format!("S{s:02}"),
        _ => format!("Season {s}"),
    }
}

/// Format a TMDB ID directory tag according to user preference.
pub fn format_tmdb_id_tag(tmdb_id: i64, format: &str) -> String {
    if tmdb_id <= 0 {
        return String::new();
    }
    match format.trim().to_ascii_lowercase().as_str() {
        "tmdbid" => format!("{{tmdbid-{tmdb_id}}}"),
        "bracket" => format!("[tmdbid={tmdb_id}]"),
        _ => format!("{{tmdb-{tmdb_id}}}"),
    }
}

/// Format base media folder name matching Go `movieBaseName` (`Title (2024)` or `Title`).
pub fn movie_base_name(title: &str, year: Option<i32>) -> String {
    let safe = sanitize_filename(title);
    match year.filter(|&y| y > 0) {
        Some(y) if !safe.is_empty() => format!("{safe} ({y})"),
        _ => safe,
    }
}

/// Format work directory name honoring global [`NamingPolicyConfig`] options
/// (bilingual original title + optional TMDB ID tag).
pub fn work_dir_name_with_policy(
    title: &str,
    original_title: Option<&str>,
    year: Option<i32>,
    tmdb_id: Option<i64>,
    naming: &NamingPolicyConfig,
) -> String {
    let safe_title = sanitize_filename(title);
    if safe_title.is_empty() {
        return String::new();
    }
    let mut name = safe_title.clone();
    if naming.include_original_title
        && let Some(orig) = original_title
    {
        let safe_orig = sanitize_filename(orig);
        if !safe_orig.is_empty() && !safe_orig.eq_ignore_ascii_case(&safe_title) {
            name.push(' ');
            name.push_str(&safe_orig);
        }
    }
    if let Some(y) = year.filter(|&y| y > 0) {
        name.push_str(&format!(" ({y})"));
    }
    if naming.include_tmdb_id
        && let Some(tid) = tmdb_id.filter(|&id| id > 0)
    {
        let tag = format_tmdb_id_tag(tid, &naming.tmdb_id_format);
        if !tag.is_empty() {
            name.push(' ');
            name.push_str(&tag);
        }
    }
    name
}

/// Match a media item against an ordered [`CategoryPolicyConfig`] (movie or tv).
///
/// Unconditional catch-all rules (e.g., `未分类: {}` or `外语电影: {}`) are always evaluated
/// last as a fallback so a misplaced catch-all rule never shadows conditional rules.
pub fn match_category(tmdb: Option<&TmdbMatch>, policy: &CategoryPolicyConfig) -> Option<String> {
    match_category_with_media(tmdb, None, policy).map(|res| res.folder)
}

/// Match a media item using both TMDB metadata and parsed file metadata.
pub fn match_category_with_media(
    tmdb: Option<&TmdbMatch>,
    parsed: Option<&ParsedMedia>,
    policy: &CategoryPolicyConfig,
) -> Option<CategoryMatchResult> {
    evaluate_category_policy(tmdb, parsed, policy).0
}

/// Evaluate every rule in `policy`, returning the winning match (if any) plus a per-rule trace.
pub fn evaluate_category_policy(
    tmdb: Option<&TmdbMatch>,
    parsed: Option<&ParsedMedia>,
    policy: &CategoryPolicyConfig,
) -> (Option<CategoryMatchResult>, Vec<CategoryRuleEval>) {
    let mut fallback: Option<CategoryMatchResult> = None;
    let mut trace = Vec::with_capacity(policy.rules().len());
    let mut winner: Option<CategoryMatchResult> = None;

    for (idx, rule) in policy.rules().iter().enumerate() {
        let name = rule.name.trim();
        let raw_folder = rule.target_folder();
        if name.is_empty() && raw_folder.is_empty() {
            continue;
        }
        let folder = sanitize_category_path(raw_folder);
        if folder.is_empty() {
            continue;
        }
        if !rule.enabled {
            trace.push(CategoryRuleEval {
                index: idx,
                name: name.to_owned(),
                folder,
                enabled: false,
                is_fallback: !category_rule_has_condition(rule),
                matched: false,
                reason: "规则已禁用".to_owned(),
            });
            continue;
        }

        if !category_rule_has_condition(rule) {
            let is_first_fallback = fallback.is_none();
            if is_first_fallback {
                fallback = Some(CategoryMatchResult {
                    index: idx,
                    name: name.to_owned(),
                    folder: folder.clone(),
                    is_fallback: true,
                    reasons: vec!["无条件兜底规则".to_owned()],
                });
            }
            trace.push(CategoryRuleEval {
                index: idx,
                name: name.to_owned(),
                folder,
                enabled: true,
                is_fallback: true,
                matched: false,
                reason: if is_first_fallback {
                    "兜底规则（无条件，延后至末尾评估）".to_owned()
                } else {
                    "备用兜底规则（已有更靠前的兜底规则）".to_owned()
                },
            });
            continue;
        }

        if winner.is_some() {
            trace.push(CategoryRuleEval {
                index: idx,
                name: name.to_owned(),
                folder,
                enabled: true,
                is_fallback: false,
                matched: false,
                reason: "前序规则已命中，未继续评估".to_owned(),
            });
            continue;
        }

        match evaluate_category_rule(tmdb, parsed, rule) {
            Ok(reasons) => {
                trace.push(CategoryRuleEval {
                    index: idx,
                    name: name.to_owned(),
                    folder: folder.clone(),
                    enabled: true,
                    is_fallback: false,
                    matched: true,
                    reason: reasons.join("；"),
                });
                winner = Some(CategoryMatchResult {
                    index: idx,
                    name: name.to_owned(),
                    folder,
                    is_fallback: false,
                    reasons,
                });
            }
            Err(miss_reason) => {
                trace.push(CategoryRuleEval {
                    index: idx,
                    name: name.to_owned(),
                    folder,
                    enabled: true,
                    is_fallback: false,
                    matched: false,
                    reason: miss_reason,
                });
            }
        }
    }

    if winner.is_none()
        && let Some(fb) = fallback
    {
        if let Some(entry) = trace.iter_mut().find(|e| e.index == fb.index) {
            entry.matched = true;
            entry.reason = "所有条件规则均未命中，落入兜底分类".to_owned();
        }
        winner = Some(fb);
    }

    (winner, trace)
}

fn category_rule_has_condition(rule: &CategoryRuleConfig) -> bool {
    !rule.genre_ids.trim().is_empty()
        || !rule.original_language.trim().is_empty()
        || !rule.origin_country.trim().is_empty()
        || !rule.exclude_genre_ids.trim().is_empty()
        || !rule.exclude_original_language.trim().is_empty()
        || !rule.exclude_origin_country.trim().is_empty()
        || !rule.year.trim().is_empty()
        || !rule.vote_average_min.trim().is_empty()
        || !rule.vote_average_max.trim().is_empty()
        || !rule.resolution.trim().is_empty()
        || !rule.hdr.trim().is_empty()
        || !rule.release_type.trim().is_empty()
        || !rule.keywords.trim().is_empty()
        || rule.extra.contains_key("year")
}

pub fn category_policy_needs_tmdb_metadata(policy: &CategoryPolicyConfig) -> bool {
    policy.rules().iter().any(|rule| {
        rule.enabled
            && !rule.target_folder().is_empty()
            && (!rule.genre_ids.trim().is_empty()
                || !rule.original_language.trim().is_empty()
                || !rule.origin_country.trim().is_empty()
                || !rule.exclude_genre_ids.trim().is_empty()
                || !rule.exclude_original_language.trim().is_empty()
                || !rule.exclude_origin_country.trim().is_empty()
                || !rule.year.trim().is_empty()
                || !rule.vote_average_min.trim().is_empty()
                || !rule.vote_average_max.trim().is_empty()
                || !rule.extra.is_empty())
    })
}

/// Append matched category subfolder to `root` when a policy rule hits.
pub fn category_dest_path(
    root: &str,
    tmdb: Option<&TmdbMatch>,
    policy: &CategoryPolicyConfig,
) -> String {
    category_dest_path_with_media(root, tmdb, None, policy)
}

/// Append matched category subfolder (supporting nested `a/b` paths and file-level criteria) to `root`.
pub fn category_dest_path_with_media(
    root: &str,
    tmdb: Option<&TmdbMatch>,
    parsed: Option<&ParsedMedia>,
    policy: &CategoryPolicyConfig,
) -> String {
    let base = root.trim_end_matches('/');
    match match_category_with_media(tmdb, parsed, policy) {
        Some(res) if !res.folder.is_empty() => {
            let safe_cat = sanitize_category_path(&res.folder);
            if safe_cat.is_empty() {
                root.to_owned()
            } else if base.is_empty() {
                format!("/{safe_cat}")
            } else {
                format!("{base}/{safe_cat}")
            }
        }
        _ => root.to_owned(),
    }
}

fn evaluate_category_rule(
    tmdb: Option<&TmdbMatch>,
    parsed: Option<&ParsedMedia>,
    rule: &CategoryRuleConfig,
) -> std::result::Result<Vec<String>, String> {
    let mut reasons = Vec::new();

    if !rule.genre_ids.trim().is_empty() {
        let Some(m) = tmdb else {
            return Err("缺少 TMDB 元数据，无法校验类型".to_owned());
        };
        let want = split_rule_values(&rule.genre_ids);
        let have: Vec<String> = m
            .genre_ids
            .iter()
            .filter(|&&id| id > 0)
            .map(|id| id.to_string())
            .collect();
        if !intersects_fold(&have, &want) {
            return Err(format!("类型不匹配（期望 {}）", rule.genre_ids.trim()));
        }
        reasons.push(format!("类型命中 {}", rule.genre_ids.trim()));
    }

    if !rule.exclude_genre_ids.trim().is_empty() {
        let Some(m) = tmdb else {
            return Err("缺少 TMDB 元数据，无法校验排除类型".to_owned());
        };
        let banned = split_rule_values(&rule.exclude_genre_ids);
        let have: Vec<String> = m
            .genre_ids
            .iter()
            .filter(|&&id| id > 0)
            .map(|id| id.to_string())
            .collect();
        if intersects_fold(&have, &banned) {
            return Err(format!("命中排除类型 {}", rule.exclude_genre_ids.trim()));
        }
        reasons.push(format!("排除类型 {}", rule.exclude_genre_ids.trim()));
    }

    if !rule.original_language.trim().is_empty() {
        let Some(m) = tmdb else {
            return Err("缺少 TMDB 元数据，无法校验原始语言".to_owned());
        };
        let want = split_rule_values(&rule.original_language);
        if !contains_fold(&want, &m.original_language) {
            return Err(format!(
                "语言不匹配（实际 {}，期望 {}）",
                if m.original_language.is_empty() {
                    "空"
                } else {
                    m.original_language.as_str()
                },
                rule.original_language.trim()
            ));
        }
        reasons.push(format!("语言命中 {}", m.original_language));
    }

    if !rule.exclude_original_language.trim().is_empty() {
        let Some(m) = tmdb else {
            return Err("缺少 TMDB 元数据，无法校验排除语言".to_owned());
        };
        let banned = split_rule_values(&rule.exclude_original_language);
        if contains_fold(&banned, &m.original_language) {
            return Err(format!("命中排除语言 {}", m.original_language));
        }
        reasons.push(format!(
            "排除语言 {}",
            rule.exclude_original_language.trim()
        ));
    }

    if !rule.origin_country.trim().is_empty() {
        let Some(m) = tmdb else {
            return Err("缺少 TMDB 元数据，无法校验制片国家/地区".to_owned());
        };
        let want = split_rule_values(&rule.origin_country);
        if !intersects_fold(&m.origin_country, &want) {
            return Err(format!(
                "地区不匹配（实际 {}，期望 {}）",
                if m.origin_country.is_empty() {
                    "空".to_owned()
                } else {
                    m.origin_country.join(",")
                },
                rule.origin_country.trim()
            ));
        }
        reasons.push(format!("地区命中 {}", m.origin_country.join(",")));
    }

    if !rule.exclude_origin_country.trim().is_empty() {
        let Some(m) = tmdb else {
            return Err("缺少 TMDB 元数据，无法校验排除地区".to_owned());
        };
        let banned = split_rule_values(&rule.exclude_origin_country);
        if intersects_fold(&m.origin_country, &banned) {
            return Err(format!(
                "命中排除地区 {}",
                rule.exclude_origin_country.trim()
            ));
        }
        reasons.push(format!("排除地区 {}", rule.exclude_origin_country.trim()));
    }

    // Year / year range (first-class `rule.year` or legacy `rule.extra["year"]`)
    let effective_year_spec: Option<serde_json::Value> = if !rule.year.trim().is_empty() {
        Some(serde_json::Value::String(rule.year.trim().to_owned()))
    } else {
        rule.extra
            .get("year")
            .and_then(|v| serde_json::to_value(v).ok())
    };
    if let Some(year_val) = effective_year_spec {
        let media_year = tmdb
            .and_then(|m| m.year)
            .or_else(|| parsed.and_then(|p| p.year));
        let Some(my) = media_year else {
            return Err("缺少年份信息".to_owned());
        };
        if !matches_year_spec(my, &year_val) {
            return Err(format!("年份 {my} 不在条件范围内"));
        }
        reasons.push(format!("年份命中 {my}"));
    }

    // TMDB vote_average min/max
    let min_rating = parse_optional_f64(&rule.vote_average_min);
    let max_rating = parse_optional_f64(&rule.vote_average_max);
    if min_rating.is_some() || max_rating.is_some() {
        let Some(m) = tmdb else {
            return Err("缺少 TMDB 元数据，无法校验评分".to_owned());
        };
        if m.vote_average <= 0.0 {
            return Err("缺少有效 TMDB 评分".to_owned());
        }
        if let Some(lo) = min_rating
            && m.vote_average < lo
        {
            return Err(format!("评分 {:.1} 低于下限 {:.1}", m.vote_average, lo));
        }
        if let Some(hi) = max_rating
            && m.vote_average > hi
        {
            return Err(format!("评分 {:.1} 高于上限 {:.1}", m.vote_average, hi));
        }
        reasons.push(format!("评分命中 {:.1}", m.vote_average));
    }

    // Resolution condition
    if !rule.resolution.trim().is_empty() {
        let Some(p) = parsed else {
            return Err("缺少文件解析信息，无法校验分辨率".to_owned());
        };
        let actual = normalize_resolution_token(&p.resolution);
        let wants: Vec<String> = split_rule_values(&rule.resolution)
            .into_iter()
            .map(|s| normalize_resolution_token(&s))
            .collect();
        if actual.is_empty() || !wants.iter().any(|w| w == &actual) {
            return Err(format!(
                "分辨率不匹配（实际 {}，期望 {}）",
                if p.resolution.is_empty() {
                    "未知"
                } else {
                    p.resolution.as_str()
                },
                rule.resolution.trim()
            ));
        }
        reasons.push(format!("分辨率命中 {}", p.resolution));
    }

    // HDR condition
    if !rule.hdr.trim().is_empty() {
        let Some(p) = parsed else {
            return Err("缺少文件解析信息，无法校验 HDR".to_owned());
        };
        let mut have: Vec<String> = p.hdr_formats.clone();
        if have.is_empty() && !p.hdr.trim().is_empty() {
            have.push(p.hdr.trim().to_owned());
        }
        let wants = split_rule_values(&rule.hdr);
        let matched_hdr = wants.iter().any(|w| {
            let lw = w.to_ascii_lowercase();
            if lw == "any" || lw == "*" {
                !have.is_empty()
            } else if lw == "dv" || lw == "dolby vision" || lw == "dovi" {
                have.iter().any(|h| {
                    let lh = h.to_ascii_lowercase();
                    lh.contains("dolby vision") || lh == "dv" || lh.contains("dovi")
                })
            } else {
                have.iter().any(|h| h.to_ascii_lowercase().contains(&lw))
            }
        });
        if !matched_hdr {
            return Err(format!("HDR 不匹配（期望 {}）", rule.hdr.trim()));
        }
        reasons.push(format!("HDR 命中 {}", have.join("/")));
    }

    // Release type / source / edition condition
    if !rule.release_type.trim().is_empty() {
        let Some(p) = parsed else {
            return Err("缺少文件解析信息，无法校验版本/片源".to_owned());
        };
        let candidates = [
            p.release_type.as_str(),
            p.source.as_str(),
            p.edition.as_str(),
        ];
        let wants = split_rule_values(&rule.release_type);
        let hit = wants.iter().any(|w| {
            let lw = w.to_ascii_lowercase();
            candidates
                .iter()
                .any(|c| !c.trim().is_empty() && c.to_ascii_lowercase().contains(&lw))
        });
        if !hit {
            return Err(format!(
                "版本/片源不匹配（期望 {}）",
                rule.release_type.trim()
            ));
        }
        reasons.push(format!("版本/片源命中 {}", rule.release_type.trim()));
    }

    // Title / filename keywords or `/regex/`
    if !rule.keywords.trim().is_empty() {
        let mut haystacks: Vec<&str> = Vec::new();
        if let Some(m) = tmdb {
            if !m.title.trim().is_empty() {
                haystacks.push(m.title.as_str());
            }
            if !m.original_title.trim().is_empty() {
                haystacks.push(m.original_title.as_str());
            }
        }
        if let Some(p) = parsed {
            if !p.title.trim().is_empty() {
                haystacks.push(p.title.as_str());
            }
            if !p.raw_name.trim().is_empty() {
                haystacks.push(p.raw_name.as_str());
            }
            if !p.release_group.trim().is_empty() {
                haystacks.push(p.release_group.as_str());
            }
        }
        if haystacks.is_empty() {
            return Err("缺少标题或文件名，无法校验关键词".to_owned());
        }
        let tokens = split_rule_values(&rule.keywords);
        let matched_kw = tokens
            .iter()
            .find(|tok| matches_keyword_token(tok, &haystacks));
        let Some(kw) = matched_kw else {
            return Err(format!("关键词未命中（{}）", rule.keywords.trim()));
        };
        reasons.push(format!("关键词命中 {kw}"));
    }

    Ok(reasons)
}

fn parse_optional_f64(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
    }
}

fn normalize_resolution_token(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "4k" | "uhd" | "2160p" | "2160" => "2160p".to_owned(),
        "8k" | "4320p" | "4320" => "4320p".to_owned(),
        "2k" | "qhd" | "1440p" | "1440" => "1440p".to_owned(),
        "fhd" | "1080p" | "1080i" | "1080" => "1080p".to_owned(),
        "hd" | "720p" | "720" => "720p".to_owned(),
        "sd" | "576p" | "480p" => "480p".to_owned(),
        other => other.to_owned(),
    }
}

const MAX_KEYWORD_REGEX_CACHE_ENTRIES: usize = 2048;

fn cached_keyword_regex(pattern: &str) -> Option<Regex> {
    static CACHE: OnceLock<RwLock<HashMap<String, Option<Regex>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache.read()
        && let Some(cached) = guard.get(pattern)
    {
        return cached.clone();
    }
    let compiled = RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(1 << 18)
        .build()
        .ok();
    if let Ok(mut guard) = cache.write() {
        if guard.len() >= MAX_KEYWORD_REGEX_CACHE_ENTRIES && !guard.contains_key(pattern) {
            guard.clear();
        }
        guard.insert(pattern.to_owned(), compiled.clone());
    }
    compiled
}

fn matches_keyword_token(token: &str, haystacks: &[&str]) -> bool {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('/') && trimmed.len() >= 2 {
        let rest = &trimmed[1..];
        if let Some(last_slash) = rest.rfind('/') {
            let pattern = &rest[..last_slash];
            let flags = &rest[last_slash + 1..];
            let flags_valid = flags
                .chars()
                .all(|c| matches!(c, 'i' | 'I' | 'm' | 'M' | 's' | 'S'));
            if flags_valid && !pattern.is_empty() {
                return cached_keyword_regex(pattern)
                    .is_some_and(|re| haystacks.iter().any(|h| re.is_match(h)));
            }
        }
    }
    let needle = trimmed.to_lowercase();
    haystacks.iter().any(|h| h.to_lowercase().contains(&needle))
}

fn matches_year_spec(year: i32, val: &serde_json::Value) -> bool {
    if let Some(n) = val.as_i64() {
        return year as i64 == n;
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return true;
        }
        for part in trimmed.split([',', '，']) {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            if let Some(rest) = p.strip_prefix(">=") {
                if let Ok(lo) = rest.trim().parse::<i32>()
                    && year >= lo
                {
                    return true;
                }
            } else if let Some(rest) = p.strip_prefix("<=") {
                if let Ok(hi) = rest.trim().parse::<i32>()
                    && year <= hi
                {
                    return true;
                }
            } else if let Some((a, b)) = p.split_once("..").or_else(|| p.split_once('-')) {
                let lo = a.trim().parse::<i32>().unwrap_or(i32::MIN);
                let hi = b.trim().parse::<i32>().unwrap_or(i32::MAX);
                if year >= lo && year <= hi {
                    return true;
                }
            } else if let Ok(exact) = p.parse::<i32>()
                && year == exact
            {
                return true;
            }
        }
        return false;
    }
    true
}

fn split_rule_values(raw: &str) -> Vec<String> {
    raw.split([',', '，'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn contains_fold(values: &[String], target: &str) -> bool {
    let target = target.trim();
    if target.is_empty() {
        return false;
    }
    values.iter().any(|v| v.trim().eq_ignore_ascii_case(target))
}

fn intersects_fold(left: &[String], right: &[String]) -> bool {
    left.iter().any(|l| contains_fold(right, l))
}

// =============================================================================
// Go Field-Based Naming (13 Naming Fields + DDP 5.1 Merging)
// =============================================================================

/// Format movie filename matching Go `FormatMovieFileNameWithFields`.
pub fn format_movie_filename_with_fields(
    title: &str,
    year: Option<i32>,
    parsed: &ParsedMedia,
    ext: &str,
    fields: &[String],
) -> String {
    format_movie_filename_with_sep(title, year, parsed, ext, fields, " - ")
}

/// Format movie filename with a custom separator.
pub fn format_movie_filename_with_sep(
    title: &str,
    year: Option<i32>,
    parsed: &ParsedMedia,
    ext: &str,
    fields: &[String],
    sep: &str,
) -> String {
    let mut parts = vec![movie_base_name(title, year)];
    if !parsed.movie_part.is_empty() {
        parts.push(parsed.movie_part.clone());
    }
    parts.extend(media_tags_for_fields(parsed, fields));
    format!("{}{}", join_name_parts_with_sep(&parts, sep), ext)
}

/// Format TV episode filename matching Go `FormatEpisodeFileNameWithFields` (no year in filename).
pub fn format_episode_filename_with_fields(
    title: &str,
    parsed: &ParsedMedia,
    ext: &str,
    fields: &[String],
) -> String {
    format_episode_filename_with_opts(title, None, parsed, ext, fields, " - ", false)
}

/// Format TV episode filename with configurable separator and optional release year.
pub fn format_episode_filename_with_opts(
    title: &str,
    year: Option<i32>,
    parsed: &ParsedMedia,
    ext: &str,
    fields: &[String],
    sep: &str,
    include_year: bool,
) -> String {
    let season = parsed.season.unwrap_or(1).max(0);
    let episode = parsed.episode.unwrap_or(1).max(0);
    let ep_code = match parsed.episode_end.filter(|&end| end > episode) {
        Some(end) => format!("S{season:02}E{episode:02}-E{end:02}"),
        None => format!("S{season:02}E{episode:02}"),
    };
    let head = if include_year {
        movie_base_name(title, year)
    } else {
        sanitize_filename(title)
    };
    let mut parts = vec![head, ep_code];
    if parsed.keep_episode_part && parsed.episode_part_num > 0 {
        parts.push(format!("part{}", parsed.episode_part_num));
    }
    parts.extend(media_tags_for_fields(parsed, fields));
    format!("{}{}", join_name_parts_with_sep(&parts, sep), ext)
}

/// Format extras/variant filename inside `<show>/extras/` matching Go `FormatExtraFileNameWithFields`.
pub fn format_extra_filename_with_fields(
    title: &str,
    parsed: &ParsedMedia,
    ext: &str,
    fields: &[String],
) -> String {
    format_extra_filename_with_sep(title, parsed, ext, fields, " - ")
}

/// Format extras/variant filename with a custom separator.
pub fn format_extra_filename_with_sep(
    title: &str,
    parsed: &ParsedMedia,
    ext: &str,
    fields: &[String],
    sep: &str,
) -> String {
    let mut parts = vec![sanitize_filename(title)];
    let s = parsed.season.unwrap_or(0);
    let e = parsed.episode.unwrap_or(0);
    if s > 0 && (e > 0 || parsed.content_kind == crate::parser::CONTENT_KIND_PILOT) {
        parts.push(format!("S{s:02}E{e:02}"));
    } else if let Some(ref d) = parsed.air_date
        && !d.is_empty()
    {
        parts.push(d.clone());
    }

    let label = if !parsed.variant_label.trim().is_empty() {
        parsed.variant_label.trim().to_owned()
    } else if parsed.content_kind == crate::parser::CONTENT_KIND_PILOT {
        "先导片".to_owned()
    } else if !parsed.episode_suffix.is_empty() {
        parsed.episode_suffix.clone()
    } else {
        "Extra".to_owned()
    };
    parts.push(sanitize_filename(&label));

    let lower_label = label.to_ascii_lowercase();
    let label_has_numbered_code = lower_label.contains("extra")
        || lower_label.contains("special")
        || lower_label.contains("bonus")
        || lower_label.starts_with("ova")
        || lower_label.starts_with("oad")
        || lower_label.starts_with("sp");
    if parsed.episode_part_num > 0 && !label_has_numbered_code {
        parts.push(format!("part{}", parsed.episode_part_num));
    }
    parts.extend(media_tags_for_fields(parsed, fields));
    format!("{}{}", join_name_parts_with_sep(&parts, sep), ext)
}

/// Render selected media tags in configured order matching Go's 13 naming fields:
/// `quality`, `source`, `release_type`, `hdr`, `video_codec`, `audio_codec`, `audio_channels`,
/// `audio_language`, `subtitle`, `release_group`, `color_depth`, `frame_rate`, `custom`
/// (plus `effect`, `edition`, `part` extensions).
pub fn media_tags_for_fields(parsed: &ParsedMedia, fields: &[String]) -> Vec<String> {
    let mut tags = Vec::new();
    let mut audio_channels_consumed = false;

    for (i, field) in fields.iter().enumerate() {
        match field.trim().to_ascii_lowercase().as_str() {
            "quality" | "resolution" => push_non_empty(&mut tags, &parsed.resolution),
            "source" => push_non_empty(&mut tags, &parsed.source),
            "release_type" => push_non_empty(&mut tags, &parsed.release_type),
            "hdr" => {
                if !parsed.hdr_formats.is_empty() {
                    tags.extend(parsed.hdr_formats.iter().cloned());
                } else {
                    push_non_empty(&mut tags, &parsed.hdr);
                }
            }
            "effect" => push_non_empty(&mut tags, &parsed.effect),
            "edition" => push_non_empty(&mut tags, &parsed.edition),
            "part" => push_non_empty(&mut tags, &parsed.part),
            "video_codec" | "codec" => push_non_empty(&mut tags, &parsed.video_codec),
            "audio_codec" => {
                let next_is_ch = fields
                    .get(i + 1)
                    .is_some_and(|f| f.trim().eq_ignore_ascii_case("audio_channels"));
                if !parsed.audio_codecs.is_empty() {
                    for codec in &parsed.audio_codecs {
                        let (formatted, consumed) =
                            format_audio_codec_tag(codec, &parsed.audio_channels, next_is_ch);
                        push_non_empty(&mut tags, &formatted);
                        audio_channels_consumed |= consumed;
                    }
                } else {
                    push_non_empty(&mut tags, &parsed.audio_codec);
                }
            }
            "audio_channels" => {
                if !audio_channels_consumed {
                    push_non_empty(&mut tags, &parsed.audio_channels);
                }
            }
            "audio_language" => tags.extend(parsed.audio_languages.iter().cloned()),
            "subtitle" => tags.extend(parsed.subtitles.iter().cloned()),
            "release_group" => push_non_empty(&mut tags, &parsed.release_group),
            "color_depth" => push_non_empty(&mut tags, &parsed.color_depth),
            "frame_rate" => push_non_empty(&mut tags, &parsed.frame_rate),
            "custom" => tags.extend(parsed.custom_attrs.iter().cloned()),
            _ => {}
        }
    }

    let mut seen = HashSet::new();
    tags.into_iter()
        .filter(|t| !t.trim().is_empty() && seen.insert(t.clone()))
        .collect()
}

fn format_audio_codec_tag(codec: &str, channels: &str, include_channels: bool) -> (String, bool) {
    if !include_channels || channels.is_empty() {
        return (codec.to_owned(), false);
    }
    match codec {
        "DDP" | "DDP Atmos" => (format!("{codec} {channels}"), true),
        _ => (codec.to_owned(), false),
    }
}

fn push_non_empty(out: &mut Vec<String>, val: &str) {
    let trimmed = val.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_owned());
    }
}

pub fn join_name_parts(parts: &[String]) -> String {
    join_name_parts_with_sep(parts, " - ")
}

pub fn join_name_parts_with_sep(parts: &[String], sep: &str) -> String {
    let effective_sep = if sep.is_empty() { " - " } else { sep };
    parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(effective_sep)
}

// =============================================================================
// Template Rendering (All 13+ Go Variables + Empty Delimiter Cleanup)
// =============================================================================

/// Render a target cloud path from template + parsed metadata + optional TMDB match.
///
/// Defaults TV season folders to Go's `Season 1` (unpadded) when `template` is empty.
/// Supports all 20+ naming template variables and cleans residual empty brackets/delimiters.
pub fn render_target_path(
    base_dir: &str,
    template: &str,
    parsed: &ParsedMedia,
    tmdb: Option<&TmdbMatch>,
) -> String {
    render_target_path_with_context(
        base_dir,
        template,
        parsed,
        tmdb,
        None,
        &NamingPolicyConfig::default(),
    )
}

/// Render a target path with additional category and [`NamingPolicyConfig`] context.
pub fn render_target_path_with_context(
    base_dir: &str,
    template: &str,
    parsed: &ParsedMedia,
    tmdb: Option<&TmdbMatch>,
    category: Option<&str>,
    naming: &NamingPolicyConfig,
) -> String {
    let title = tmdb
        .map(|t| t.title.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed.title);
    let orig_title = tmdb
        .map(|t| t.original_title.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| (!parsed.alternate_title.is_empty()).then_some(parsed.alternate_title.as_str()))
        .unwrap_or(title);
    let year = tmdb
        .and_then(|t| t.year)
        .or(parsed.year)
        .filter(|&y| y > 0)
        .map(|y| y.to_string())
        .unwrap_or_default();
    let season = parsed.season.unwrap_or(1).max(0);
    let episode = parsed.episode.unwrap_or(1).max(0);
    let episode_end = parsed.episode_end.filter(|&end| end > episode);

    let is_tv = parsed.season.is_some()
        || parsed.episode.is_some()
        || matches!(parsed.kind, Some(MediaKind::Tv | MediaKind::Anime))
        || tmdb.is_some_and(|t| t.media_type.eq_ignore_ascii_case("tv"));

    let base_template = if template.trim().is_empty() {
        if is_tv {
            DEFAULT_TV_TEMPLATE
        } else {
            DEFAULT_MOVIE_TEMPLATE
        }
    } else {
        template
    };

    let effective_template_owned: String;
    let effective_template = if is_tv
        && parsed.keep_episode_part
        && parsed.episode_part_num > 0
        && !base_template.contains("{part}")
    {
        let part_suffix = format!(" - part{}", parsed.episode_part_num);
        if let Some(pos) = base_template.rfind("{ext}") {
            effective_template_owned = format!(
                "{}{}{}",
                &base_template[..pos],
                part_suffix,
                &base_template[pos..]
            );
        } else {
            effective_template_owned = format!("{base_template}{part_suffix}");
        }
        effective_template_owned.as_str()
    } else {
        base_template
    };

    let has_explicit_end = effective_template.contains("{episode_end");
    let episode_pad_str = match (episode_end, has_explicit_end) {
        (Some(end), false) => format!("{episode:02}-E{end:02}"),
        _ => format!("{episode:02}"),
    };
    let episode_raw_str = match (episode_end, has_explicit_end) {
        (Some(end), false) => format!("{episode}-E{end}"),
        _ => episode.to_string(),
    };
    let episode_end_pad = episode_end.map(|e| format!("{e:02}")).unwrap_or_default();
    let episode_end_raw = episode_end.map(|e| e.to_string()).unwrap_or_default();
    let episode_code = match episode_end {
        Some(end) => format!("S{season:02}E{episode:02}-E{end:02}"),
        None => format!("S{season:02}E{episode:02}"),
    };

    let hdr_str = if !parsed.hdr_formats.is_empty() {
        parsed.hdr_formats.join(" ")
    } else {
        parsed.hdr.clone()
    };
    let audio_lang_str = parsed.audio_languages.join(" ");
    let subtitle_str = parsed.subtitles.join(" ");
    let custom_str = parsed.custom_attrs.join(" ");
    let part_str = if !parsed.part.is_empty() {
        parsed.part.clone()
    } else if is_tv && parsed.keep_episode_part && parsed.episode_part_num > 0 {
        format!("part{}", parsed.episode_part_num)
    } else {
        String::new()
    };
    let tmdb_id_num = tmdb
        .map(|t| t.tmdb_id)
        .filter(|&id| id > 0)
        .or_else(|| parsed.tmdb_id_hint.filter(|&id| id > 0));
    let tmdb_id_str = tmdb_id_num.map(|id| id.to_string()).unwrap_or_default();
    let tmdb_tag_str = tmdb_id_num
        .map(|id| format_tmdb_id_tag(id, &naming.tmdb_id_format))
        .unwrap_or_default();
    let imdb_id_str = tmdb.map(|t| t.imdb_id.trim()).unwrap_or_default();
    let tvdb_id_str = tmdb
        .map(|t| t.tvdb_id)
        .filter(|&id| id > 0)
        .map(|id| id.to_string())
        .unwrap_or_default();
    let season_dir_str = season_dir_name_with_format(season, &naming.season_dir_format);
    let air_date_str = parsed.air_date.as_deref().unwrap_or_default();
    let tag_fields = if is_tv {
        &naming.tv_fields
    } else {
        &naming.movie_fields
    };
    let media_tags_str = join_name_parts_with_sep(
        &media_tags_for_fields(parsed, tag_fields),
        &naming.separator,
    );
    let safe_cat = category.map(sanitize_category_path).unwrap_or_default();

    let rendered = effective_template
        .replace("{title}", &sanitize_filename(title))
        .replace("{original_title}", &sanitize_filename(orig_title))
        .replace("{year}", &year)
        .replace("{tmdb_id}", &tmdb_id_str)
        .replace("{tmdb_tag}", &tmdb_tag_str)
        .replace("{imdb_id}", &sanitize_filename(imdb_id_str))
        .replace("{tvdb_id}", &tvdb_id_str)
        .replace("{category}", &safe_cat)
        .replace("{season_dir}", &season_dir_str)
        .replace("{season:02}", &format!("{season:02}"))
        .replace("{season}", &season.to_string())
        .replace("{episode_code}", &episode_code)
        .replace("{episode_end:02}", &episode_end_pad)
        .replace("{episode_end}", &episode_end_raw)
        .replace("{episode:02}", &episode_pad_str)
        .replace("{episode}", &episode_raw_str)
        .replace("{air_date}", &sanitize_filename(air_date_str))
        .replace("{media_tags}", &media_tags_str)
        .replace("{quality}", &parsed.resolution)
        .replace("{resolution}", &parsed.resolution)
        .replace("{source}", &parsed.source)
        .replace("{release_type}", &parsed.release_type)
        .replace("{video_codec}", &parsed.video_codec)
        .replace("{codec}", &parsed.video_codec)
        .replace("{audio_codec}", &parsed.audio_codec)
        .replace("{audio_channels}", &parsed.audio_channels)
        .replace("{audio_language}", &audio_lang_str)
        .replace("{subtitle}", &subtitle_str)
        .replace("{hdr}", &hdr_str)
        .replace("{effect}", &parsed.effect)
        .replace("{edition}", &parsed.edition)
        .replace("{release_group}", &sanitize_filename(&parsed.release_group))
        .replace("{color_depth}", &parsed.color_depth)
        .replace("{frame_rate}", &parsed.frame_rate)
        .replace("{part}", &part_str)
        .replace("{custom}", &custom_str)
        .replace("{ext}", &parsed.ext);

    let cleaned = cleanup_rendered_path(&rendered, &parsed.ext);
    let base = base_dir.trim_end_matches('/');
    normalize_cloud_path(&format!("{base}/{cleaned}"))
}

/// Remove empty brackets (`()`, `[]`, `【】`, `（）`), redundant ` - ` separators, and stray
/// whitespace per path segment while preserving the trailing extension.
pub fn cleanup_rendered_path(rendered: &str, ext: &str) -> String {
    let normalized = rendered.replace('\\', "/");
    let raw_segs: Vec<&str> = normalized
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().all(|c| c == '.' || c.is_whitespace()))
        .collect();
    let total = raw_segs.len();
    let segs: Vec<String> = raw_segs
        .into_iter()
        .enumerate()
        .map(|(idx, seg)| {
            let is_last = idx + 1 == total;
            if is_last && !ext.is_empty() && seg.ends_with(ext) {
                let stem = &seg[..seg.len() - ext.len()];
                let cleaned_stem = cleanup_segment_delimiters(stem);
                if cleaned_stem.is_empty()
                    || cleaned_stem.chars().all(|c| c == '.' || c.is_whitespace())
                {
                    String::new()
                } else {
                    format!("{cleaned_stem}{ext}")
                }
            } else {
                cleanup_segment_delimiters(seg)
            }
        })
        .filter(|s| !s.is_empty() && !s.chars().all(|c| c == '.' || c.is_whitespace()))
        .collect();
    segs.join("/")
}

fn cleanup_segment_delimiters(input: &str) -> String {
    let mut s = input.to_owned();
    loop {
        let before = s.clone();
        // Strip empty brackets / parens (including whitespace-only interiors)
        for empty in [
            "()", "( )", "[]", "[ ]", "【】", "【 】", "（）", "（ ）", "{}",
        ] {
            s = s.replace(empty, " ");
        }
        // Collapse whitespace
        s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        // Collapse repeated separators like "- -" or " - - "
        while s.contains("- -") {
            s = s.replace("- -", "-");
        }
        // Trim leading/trailing dangling dashes or dots
        s = s
            .trim()
            .trim_matches(|c: char| c == '-' || c == '–' || c.is_whitespace())
            .trim()
            .to_owned();
        // Normalize spaces around hyphens where a dangling empty side remained
        s = s.replace(" .", ".");
        if s == before {
            return s;
        }
    }
}

fn ensure_strictly_within_dest_root(
    dest_root: &str,
    target_path: &str,
    target_name: &str,
) -> Result<()> {
    let trimmed_name = target_name.trim();
    if trimmed_name.is_empty()
        || trimmed_name == "."
        || trimmed_name == ".."
        || trimmed_name.contains('/')
        || trimmed_name.contains('\\')
        || trimmed_name.chars().all(|c| c == '.' || c.is_whitespace())
    {
        return Err(HexError::InvalidInput(format!(
            "invalid resolved target filename: {target_name:?}"
        )));
    }
    let norm_root = normalize_cloud_path(dest_root);
    let norm_target = normalize_cloud_path(target_path);
    let within = if norm_root == "/" {
        norm_target != "/" && norm_target.starts_with('/')
    } else {
        norm_target
            .strip_prefix(&norm_root)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    };
    if !within {
        return Err(HexError::InvalidInput(format!(
            "resolved target path {norm_target:?} escapes destination root {norm_root:?}"
        )));
    }
    Ok(())
}

fn task_uses_custom_fields(task: &OrganizerTaskConfig, is_tv: bool) -> bool {
    match task.naming_mode.trim().to_ascii_lowercase().as_str() {
        "global" => false,
        "custom" => true,
        _ => {
            if is_tv {
                !task.tv_naming_fields.is_empty()
            } else {
                !task.movie_naming_fields.is_empty()
            }
        }
    }
}

/// Resolve full canonical destination path for an [`OrganizerTaskConfig`] + [`CategoryPolicyConfig`]
/// using default global naming settings.
pub fn resolve_task_target_path(
    task: &OrganizerTaskConfig,
    movie_policy: &CategoryPolicyConfig,
    tv_policy: &CategoryPolicyConfig,
    media_type: &str,
    parsed: &ParsedMedia,
    tmdb: Option<&TmdbMatch>,
    file_name: &str,
) -> Result<TargetPathPlan> {
    resolve_task_target_path_with_naming(
        task,
        &NamingPolicyConfig::default(),
        movie_policy,
        tv_policy,
        media_type,
        parsed,
        tmdb,
        file_name,
    )
}

/// Resolve full canonical destination path honoring both global [`NamingPolicyConfig`]
/// (fields or template mode, separator, season directory format, TMDB ID tag, bilingual folder)
/// and per-task custom overrides.
#[allow(clippy::too_many_arguments)]
pub fn resolve_task_target_path_with_naming(
    task: &OrganizerTaskConfig,
    naming: &NamingPolicyConfig,
    movie_policy: &CategoryPolicyConfig,
    tv_policy: &CategoryPolicyConfig,
    media_type: &str,
    parsed: &ParsedMedia,
    tmdb: Option<&TmdbMatch>,
    file_name: &str,
) -> Result<TargetPathPlan> {
    let is_tv = media_type.eq_ignore_ascii_case("tv")
        || (media_type.is_empty() && matches!(parsed.kind, Some(MediaKind::Tv | MediaKind::Anime)));

    let dest_root = if is_tv {
        task.tv_dest_path.trim()
    } else {
        task.movie_dest_path.trim()
    };
    if dest_root.is_empty() {
        return Err(HexError::Config(format!(
            "organizer task '{}' has no destination path for {}",
            task.name,
            if is_tv { "tv" } else { "movie" }
        )));
    }

    let policy = if is_tv { tv_policy } else { movie_policy };
    let title = tmdb
        .map(|t| t.title.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed.title);
    let original_title = tmdb
        .map(|t| t.original_title.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (!parsed.alternate_title.is_empty()).then_some(parsed.alternate_title.as_str())
        });
    let year = tmdb.and_then(|t| t.year).or(parsed.year);
    let tmdb_id = tmdb
        .map(|t| t.tmdb_id)
        .filter(|&id| id > 0)
        .or_else(|| parsed.tmdb_id_hint.filter(|&id| id > 0));
    let work_dir = work_dir_name_with_policy(title, original_title, year, tmdb_id, naming);
    if work_dir.is_empty() {
        return Err(HexError::InvalidInput(
            "cannot format empty media title".into(),
        ));
    }

    let cat_match = match_category_with_media(tmdb, Some(parsed), policy);
    let category = cat_match
        .as_ref()
        .map(|m| m.folder.clone())
        .unwrap_or_default();
    let category_root = category_dest_path_with_media(dest_root, tmdb, Some(parsed), policy);
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_else(|| parsed.ext.clone());

    let use_custom = task_uses_custom_fields(task, is_tv);
    let is_extra = is_tv && should_archive_to_extras(parsed, file_name);

    // Global template mode (when task doesn't override with custom fields)
    if !use_custom && naming.mode.trim().eq_ignore_ascii_case("template") {
        let custom_tpl = if is_tv {
            if is_extra && !naming.tv_extra_template.trim().is_empty() {
                Some(naming.tv_extra_template.as_str())
            } else if !is_extra && !naming.tv_template.trim().is_empty() {
                Some(naming.tv_template.as_str())
            } else {
                None
            }
        } else if !naming.movie_template.trim().is_empty() {
            Some(naming.movie_template.as_str())
        } else {
            None
        };

        if let Some(tpl) = custom_tpl {
            let mut parsed_with_ext = parsed.clone();
            parsed_with_ext.ext = ext.clone();
            let full = render_target_path_with_context(
                &category_root,
                tpl,
                &parsed_with_ext,
                tmdb,
                Some(&category),
                naming,
            );
            let p = Path::new(&full);
            let target_name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(file_name)
                .to_owned();
            let target_dir = normalize_cloud_path(
                &p.parent()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_else(|| category_root.clone()),
            );
            let target_path = normalize_cloud_path(&full);
            ensure_strictly_within_dest_root(dest_root, &target_path, &target_name)?;
            return Ok(TargetPathPlan {
                category,
                target_dir,
                target_name,
                target_path,
                is_extra,
            });
        }
    }

    let fields = if use_custom {
        if is_tv {
            &task.tv_naming_fields
        } else {
            &task.movie_naming_fields
        }
    } else if is_tv {
        &naming.tv_fields
    } else {
        &naming.movie_fields
    };
    let sep = if naming.separator.is_empty() {
        " - "
    } else {
        naming.separator.as_str()
    };

    let (target_dir, target_name) = if is_tv {
        let show_dir = format!("{}/{work_dir}", category_root.trim_end_matches('/'));
        if is_extra {
            let extras_folder = sanitize_category_path(&naming.extras_dir_name);
            let extras_folder = if extras_folder.is_empty() {
                "extras".to_owned()
            } else {
                extras_folder
            };
            let dir = format!("{show_dir}/{extras_folder}");
            let name = format_extra_filename_with_sep(title, parsed, &ext, fields, sep);
            (dir, name)
        } else {
            let s = parsed.season.unwrap_or(1);
            let dir = format!(
                "{show_dir}/{}",
                season_dir_name_with_format(s, &naming.season_dir_format)
            );
            let name = format_episode_filename_with_opts(
                title,
                year,
                parsed,
                &ext,
                fields,
                sep,
                naming.tv_filename_include_year,
            );
            (dir, name)
        }
    } else {
        let dir = format!("{}/{work_dir}", category_root.trim_end_matches('/'));
        let name = format_movie_filename_with_sep(title, year, parsed, &ext, fields, sep);
        (dir, name)
    };

    let target_dir = normalize_cloud_path(&target_dir);
    let target_path = normalize_cloud_path(&format!("{target_dir}/{target_name}"));
    ensure_strictly_within_dest_root(dest_root, &target_path, &target_name)?;
    Ok(TargetPathPlan {
        category,
        target_dir,
        target_name,
        target_path,
        is_extra,
    })
}

/// Normalize legacy `Season {season:02}` default template into Go's `Season {season}`.
pub fn normalize_default_tv_template(template: &str) -> &str {
    let trimmed = template.trim();
    if trimmed.is_empty() || trimmed == LEGACY_RUST_TV_TEMPLATE {
        DEFAULT_TV_TEMPLATE
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_media_filename;
    use hexgate_core::{default_movie_policy, default_tv_policy};

    #[test]
    fn sanitize_matches_go_safe115_name() {
        assert_eq!(sanitize_filename("Dune: Part Two"), "Dune - Part Two");
        assert_eq!(
            sanitize_filename("Spider-Man: \"Home\""),
            "Spider-Man - 'Home'"
        );
        assert_eq!(sanitize_filename("A/B\\C*D?E<F>G|H"), "A B C D E F G H");
    }

    #[test]
    fn default_tv_template_uses_go_unpadded_season_and_cleans_empty_delimiters() {
        let p = parse_media_filename("Severance.S02E05.1080p.WEB-DL.H.264.DDP5.1-NTb.mkv");
        let tm = TmdbMatch {
            tmdb_id: 95396,
            title: "人生切割术".into(),
            original_title: "Severance".into(),
            year: Some(2022),
            media_type: "tv".into(),
            ..Default::default()
        };

        // Default empty template -> Go `Season 2`
        let default_path = render_target_path("/Media/TV", "", &p, Some(&tm));
        assert_eq!(
            default_path,
            "/Media/TV/人生切割术 (2022)/Season 2/人生切割术 S02E05.mkv"
        );

        // Explicit `{season:02}` template still honored
        let explicit_path = render_target_path(
            "/Media/TV",
            "{title} ({year})/Season {season:02}/{title} S{season:02}E{episode:02}{ext}",
            &p,
            Some(&tm),
        );
        assert_eq!(
            explicit_path,
            "/Media/TV/人生切割术 (2022)/Season 02/人生切割术 S02E05.mkv"
        );

        // Empty fields cleanup: empty `[]`, `()`, trailing ` - `
        let bare = parse_media_filename("Inception.mkv");
        let cleaned = render_target_path(
            "/Media/Movies",
            "{title} ({year}) [{edition}]/{title} - {quality} - {hdr} - [{release_group}]{ext}",
            &bare,
            None,
        );
        assert_eq!(cleaned, "/Media/Movies/Inception/Inception.mkv");
    }

    #[test]
    fn matches_category_policy_and_formats_13_go_fields() {
        let movie_policy = default_movie_policy();
        let tv_policy = default_tv_policy();

        let anime_movie = TmdbMatch {
            tmdb_id: 129,
            title: "千与千寻".into(),
            year: Some(2001),
            media_type: "movie".into(),
            genre_ids: vec![16, 10751],
            original_language: "ja".into(),
            origin_country: vec!["JP".into()],
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&anime_movie), &movie_policy).as_deref(),
            Some("日本动画电影")
        );
        assert_eq!(
            match_category(Some(&anime_movie), &hexgate_core::classic_movie_policy()).as_deref(),
            Some("动画电影")
        );

        let cn_movie = TmdbMatch {
            tmdb_id: 1,
            title: "流浪地球2".into(),
            year: Some(2023),
            media_type: "movie".into(),
            genre_ids: vec![878],
            original_language: "zh".into(),
            origin_country: vec!["CN".into()],
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&cn_movie), &movie_policy).as_deref(),
            Some("华语电影")
        );

        let variety = TmdbMatch {
            tmdb_id: 2,
            title: "再见爱人".into(),
            year: Some(2021),
            media_type: "tv".into(),
            genre_ids: vec![10764],
            origin_country: vec!["CN".into()],
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&variety), &tv_policy).as_deref(),
            Some("综艺")
        );

        let p = parse_media_filename(
            "Severance.S02E05.2160p.WEB-DL.DV.HEVC.10bit.60fps.DDP5.1.CHS-NTb.mkv",
        );
        let fields: Vec<String> = [
            "quality",
            "source",
            "hdr",
            "video_codec",
            "audio_codec",
            "audio_channels",
            "color_depth",
            "frame_rate",
            "subtitle",
            "release_group",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let formatted = format_episode_filename_with_fields("人生切割术", &p, ".mkv", &fields);
        assert!(formatted.contains("DDP 5.1"), "got: {formatted}");
        assert!(
            !formatted.contains("DDP 5.1 - 5.1"),
            "channels should not duplicate: {formatted}"
        );
        assert!(formatted.contains("10-bit") && formatted.contains("60fps"));
    }

    #[test]
    fn default_tv_template_appends_part_number_for_variety_split_episodes() {
        let mut p1 = parse_media_filename("再见爱人.第4季.20241107.第03期上.1080p.mp4");
        p1.season = Some(4);
        p1.episode = Some(3);
        p1.keep_episode_part = true;
        p1.episode_part_num = 1;

        let mut p2 = parse_media_filename("再见爱人.第4季.20241107.第03期下.1080p.mp4");
        p2.season = Some(4);
        p2.episode = Some(3);
        p2.keep_episode_part = true;
        p2.episode_part_num = 2;

        let tm = TmdbMatch {
            tmdb_id: 2,
            title: "再见爱人".into(),
            original_title: "再见爱人".into(),
            year: Some(2021),
            media_type: "tv".into(),
            ..Default::default()
        };

        let out1 = render_target_path("/Media/TV", "", &p1, Some(&tm));
        let out2 = render_target_path("/Media/TV", "", &p2, Some(&tm));
        assert_eq!(
            out1,
            "/Media/TV/再见爱人 (2021)/Season 4/再见爱人 S04E03 - part1.mp4"
        );
        assert_eq!(
            out2,
            "/Media/TV/再见爱人 (2021)/Season 4/再见爱人 S04E03 - part2.mp4"
        );
        assert_ne!(out1, out2);

        // Explicit `{part}` template must NOT duplicate `part1`
        let explicit = render_target_path(
            "/Media/TV",
            "{title} ({year})/Season {season}/{title} S{season:02}E{episode:02} - {part}{ext}",
            &p1,
            Some(&tm),
        );
        assert_eq!(
            explicit,
            "/Media/TV/再见爱人 (2021)/Season 4/再见爱人 S04E03 - part1.mp4"
        );

        // When `keep_episode_part` is false, default TV template omits part suffix
        p1.keep_episode_part = false;
        let without_part = render_target_path("/Media/TV", "", &p1, Some(&tm));
        assert_eq!(
            without_part,
            "/Media/TV/再见爱人 (2021)/Season 4/再见爱人 S04E03.mp4"
        );
    }

    #[test]
    fn match_category_defers_unconditional_catch_all_rules() {
        // Even if `未分类: {}` appears before `欧美剧` and `综艺`, conditional rules still win.
        let scrambled = CategoryPolicyConfig(vec![
            hexgate_core::config::CategoryRuleConfig {
                name: "国漫".into(),
                genre_ids: "16".into(),
                origin_country: "CN,TW,HK".into(),
                ..Default::default()
            },
            hexgate_core::config::CategoryRuleConfig {
                name: "未分类".into(),
                ..Default::default()
            },
            hexgate_core::config::CategoryRuleConfig {
                name: "欧美剧".into(),
                origin_country: "US,GB".into(),
                ..Default::default()
            },
        ]);

        let us_show = TmdbMatch {
            tmdb_id: 100,
            title: "Severance".into(),
            media_type: "tv".into(),
            origin_country: vec!["US".into()],
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&us_show), &scrambled).as_deref(),
            Some("欧美剧")
        );

        let cn_anime = TmdbMatch {
            tmdb_id: 297921,
            title: "雪中悍刀行".into(),
            media_type: "tv".into(),
            genre_ids: vec![16, 10759, 18],
            original_language: "zh".into(),
            origin_country: vec!["CN".into()],
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&cn_anime), &default_tv_policy()).as_deref(),
            Some("国漫")
        );

        // Truly unmatched item still falls back to `未分类`
        let unknown = TmdbMatch {
            tmdb_id: 999,
            title: "Unknown".into(),
            media_type: "tv".into(),
            origin_country: vec!["BR".into()],
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&unknown), &scrambled).as_deref(),
            Some("未分类")
        );
    }

    #[test]
    fn fine_policy_distinguishes_hk_tw_from_cn_and_splits_regions() {
        let tv_policy = default_tv_policy();

        // Pure HK show -> 港台剧
        let hk = TmdbMatch {
            tmdb_id: 10,
            title: "新闻女王".into(),
            media_type: "tv".into(),
            origin_country: vec!["HK".into()],
            original_language: "cn".into(),
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&hk), &tv_policy).as_deref(),
            Some("港台剧")
        );

        // CN+HK co-production -> excluded from 港台剧 (exclude_origin_country: CN), matches 国产剧
        let cn_hk = TmdbMatch {
            tmdb_id: 11,
            title: "繁花".into(),
            media_type: "tv".into(),
            origin_country: vec!["CN".into(), "HK".into()],
            original_language: "zh".into(),
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&cn_hk), &tv_policy).as_deref(),
            Some("国产剧")
        );

        // US / GB / FR / JP / KR / TH
        for (country, expected) in [
            ("US", "美剧"),
            ("GB", "英剧"),
            ("FR", "欧洲剧"),
            ("JP", "日剧"),
            ("KR", "韩剧"),
            ("TH", "东南亚剧"),
        ] {
            let show = TmdbMatch {
                tmdb_id: 20,
                title: "Test".into(),
                media_type: "tv".into(),
                origin_country: vec![country.into()],
                ..Default::default()
            };
            assert_eq!(
                match_category(Some(&show), &tv_policy).as_deref(),
                Some(expected),
                "country={country}"
            );
        }

        // US animation -> 欧美动画
        let us_anim = TmdbMatch {
            tmdb_id: 30,
            title: "双城之战".into(),
            media_type: "tv".into(),
            genre_ids: vec![16, 10759],
            origin_country: vec!["US".into()],
            ..Default::default()
        };
        assert_eq!(
            match_category(Some(&us_anim), &tv_policy).as_deref(),
            Some("欧美动画")
        );
    }

    #[test]
    fn advanced_category_conditions_and_nested_folder_trace() {
        let policy = CategoryPolicyConfig(vec![
            hexgate_core::config::CategoryRuleConfig {
                name: "已禁用规则".into(),
                enabled: false,
                resolution: "2160p".into(),
                ..Default::default()
            },
            hexgate_core::config::CategoryRuleConfig {
                name: "4K 杜比精选".into(),
                folder: "精选/4K杜比/../高分".into(), // `..` must be stripped safely
                resolution: "4K".into(),
                hdr: "dv".into(),
                vote_average_min: "8.0".into(),
                year: "2020-2026".into(),
                keywords: "/dune|沙丘/i".into(),
                ..Default::default()
            },
            hexgate_core::config::CategoryRuleConfig {
                name: "经典高分老片".into(),
                folder: "电影/经典".into(),
                year: "..2000".into(),
                vote_average_min: "8.5".into(),
                exclude_genre_ids: "16".into(),
                ..Default::default()
            },
            hexgate_core::config::CategoryRuleConfig {
                name: "未分类".into(),
                ..Default::default()
            },
        ]);

        let parsed_4k = parse_media_filename("Dune.Part.Two.2024.2160p.WEB-DL.DV.HEVC.mkv");
        let dune = TmdbMatch {
            tmdb_id: 693134,
            title: "沙丘2".into(),
            original_title: "Dune: Part Two".into(),
            year: Some(2024),
            media_type: "movie".into(),
            vote_average: 8.3,
            ..Default::default()
        };
        let (matched, trace) = evaluate_category_policy(Some(&dune), Some(&parsed_4k), &policy);
        assert_eq!(
            matched.as_ref().map(|m| m.folder.as_str()),
            Some("精选/4K杜比/高分")
        );
        assert_eq!(trace.len(), 4);
        assert!(!trace[0].enabled && !trace[0].matched);
        assert!(trace[1].matched);
        assert_eq!(trace[1].folder, "精选/4K杜比/高分");
        assert_eq!(
            category_dest_path_with_media("/Media/Movies", Some(&dune), Some(&parsed_4k), &policy),
            "/Media/Movies/精选/4K杜比/高分"
        );

        // Nested preset splits 4K movies into `4K电影`
        let nested_res = match_category_with_media(
            Some(&dune),
            Some(&parsed_4k),
            &hexgate_core::nested_movie_policy(),
        )
        .unwrap();
        assert_eq!(nested_res.folder, "4K电影");
    }

    #[test]
    fn global_naming_policy_fields_and_template_and_task_inheritance() {
        let parsed = parse_media_filename("Severance.S02E05.2160p.WEB-DL.DV.HEVC.DDP5.1-NTb.mkv");
        let tmdb = TmdbMatch {
            tmdb_id: 95396,
            title: "人生切割术".into(),
            original_title: "Severance".into(),
            year: Some(2022),
            media_type: "tv".into(),
            origin_country: vec!["US".into()],
            ..Default::default()
        };
        let tv_policy = default_tv_policy();
        let movie_policy = default_movie_policy();

        // 1. Global fields mode with TMDB tag, Season 02, bilingual title, custom separator & TV year
        let naming = NamingPolicyConfig {
            mode: "fields".into(),
            separator: ".".into(),
            season_dir_format: "season_pad".into(),
            include_tmdb_id: true,
            tmdb_id_format: "tmdbid".into(),
            include_original_title: true,
            tv_filename_include_year: true,
            extras_dir_name: "Extras".into(),
            tv_fields: vec!["quality".into(), "hdr".into(), "video_codec".into()],
            ..Default::default()
        };
        let task_global = OrganizerTaskConfig {
            name: "t1".into(),
            tv_dest_path: "/Media/TV".into(),
            naming_mode: "global".into(),
            tv_naming_fields: vec!["source".into()], // ignored when naming_mode == "global"
            ..Default::default()
        };
        let plan = resolve_task_target_path_with_naming(
            &task_global,
            &naming,
            &movie_policy,
            &tv_policy,
            "tv",
            &parsed,
            Some(&tmdb),
            "Severance.S02E05.2160p.WEB-DL.DV.HEVC.DDP5.1-NTb.mkv",
        )
        .unwrap();
        assert_eq!(plan.category, "美剧");
        assert_eq!(
            plan.target_path,
            "/Media/TV/美剧/人生切割术 Severance (2022) {tmdbid-95396}/Season 02/人生切割术 (2022).S02E05.2160p.Dolby Vision.HEVC.mkv"
        );

        // 2. Legacy task with non-empty tv_naming_fields and empty naming_mode preserves custom fields
        let task_legacy = OrganizerTaskConfig {
            name: "t2".into(),
            tv_dest_path: "/Media/TV".into(),
            naming_mode: String::new(),
            tv_naming_fields: vec!["source".into()],
            ..Default::default()
        };
        let legacy_plan = resolve_task_target_path_with_naming(
            &task_legacy,
            &naming,
            &movie_policy,
            &tv_policy,
            "tv",
            &parsed,
            Some(&tmdb),
            "Severance.S02E05.2160p.WEB-DL.DV.HEVC.DDP5.1-NTb.mkv",
        )
        .unwrap();
        assert_eq!(
            legacy_plan.target_name,
            "人生切割术 (2022).S02E05.WEB-DL.mkv"
        );

        // 3. Global template mode with {tmdb_tag}, {season_dir}, {episode_code}, {media_tags}
        let tpl_naming = NamingPolicyConfig {
            mode: "template".into(),
            season_dir_format: "s_pad".into(),
            include_tmdb_id: true,
            tmdb_id_format: "tmdb".into(),
            tv_fields: vec!["quality".into(), "video_codec".into()],
            tv_template: "{title} ({year}) {tmdb_tag}/{season_dir}/{title} - {episode_code} [{media_tags}]{ext}".into(),
            ..Default::default()
        };
        let tpl_plan = resolve_task_target_path_with_naming(
            &task_global,
            &tpl_naming,
            &movie_policy,
            &tv_policy,
            "tv",
            &parsed,
            Some(&tmdb),
            "Severance.S02E05.2160p.WEB-DL.DV.HEVC.DDP5.1-NTb.mkv",
        )
        .unwrap();
        assert_eq!(
            tpl_plan.target_path,
            "/Media/TV/美剧/人生切割术 (2022) {tmdb-95396}/S02/人生切割术 - S02E05 [2160p - HEVC].mkv"
        );
    }

    #[test]
    fn f29_prevents_dot_dot_and_destination_root_escape() {
        assert_eq!(sanitize_filename("."), "");
        assert_eq!(sanitize_filename(".."), "");
        assert_eq!(sanitize_filename("..."), "");
        assert_eq!(sanitize_filename(" . . "), "");
        assert_eq!(sanitize_filename("Mr. Robot"), "Mr. Robot");

        assert_eq!(cleanup_rendered_path("../../etc/passwd", ""), "etc/passwd");
        assert_eq!(
            cleanup_rendered_path("show/./../Season 1/ep.mkv", ".mkv"),
            "show/Season 1/ep.mkv"
        );
        assert_eq!(cleanup_rendered_path("../.../..mkv", ".mkv"), "");

        let movie_policy = CategoryPolicyConfig(Vec::new());
        let tv_policy = CategoryPolicyConfig(Vec::new());
        let task = OrganizerTaskConfig {
            name: "escape-test".into(),
            movie_dest_path: "/Media/Movies".into(),
            tv_dest_path: "/Media/TV".into(),
            naming_mode: "global".into(),
            ..Default::default()
        };

        // Title consisting solely of ".." must be rejected (empty work_dir)
        let mut bad_parsed = parse_media_filename("movie.mkv");
        bad_parsed.title = "..".into();
        bad_parsed.year = None;
        let err = resolve_task_target_path_with_naming(
            &task,
            &NamingPolicyConfig::default(),
            &movie_policy,
            &tv_policy,
            "movie",
            &bad_parsed,
            None,
            "movie.mkv",
        )
        .unwrap_err();
        assert!(matches!(err, HexError::InvalidInput(_)));

        // Template with `../../` segments cannot escape configured destination root
        let evil_naming = NamingPolicyConfig {
            mode: "template".into(),
            movie_template: "../../escape/{title}/{title}{ext}".into(),
            ..Default::default()
        };
        let good_parsed = parse_media_filename("Dune.2024.2160p.mkv");
        let plan = resolve_task_target_path_with_naming(
            &task,
            &evil_naming,
            &movie_policy,
            &tv_policy,
            "movie",
            &good_parsed,
            None,
            "Dune.2024.2160p.mkv",
        )
        .unwrap();
        assert!(
            plan.target_path.starts_with("/Media/Movies/"),
            "target path must remain strictly inside destination root, got: {}",
            plan.target_path
        );

        // Direct containment guard rejects sibling prefix / root equality / escaping path
        assert!(
            ensure_strictly_within_dest_root(
                "/Media/Movies",
                "/Media/Movies2/Dune.mkv",
                "Dune.mkv"
            )
            .is_err()
        );
        assert!(
            ensure_strictly_within_dest_root("/Media/Movies", "/Media/Movies", "Movies").is_err()
        );
        assert!(
            ensure_strictly_within_dest_root("/Media/Movies", "/Media/Movies/..", "..").is_err()
        );
    }
}
