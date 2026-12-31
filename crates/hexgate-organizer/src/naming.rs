use std::collections::HashSet;
use std::path::Path;

use hexgate_core::{
    normalize_cloud_path, CategoryPolicyConfig, CategoryRuleConfig, HexError, OrganizerTaskConfig,
    Result,
};
use serde::{Deserialize, Serialize};

use crate::parser::{should_archive_to_extras, MediaKind, ParsedMedia};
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
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Backward-compatible alias for [`sanitize_filename`].
pub fn sanitize_segment(input: &str) -> String {
    sanitize_filename(input)
}

/// Format season directory name matching Go `seasonDirName` (`Season 1`, `Season 0` for specials).
pub fn season_dir_name(season: i32) -> String {
    let s = if season < 0 { 1 } else { season };
    format!("Season {s}")
}

/// Format base media folder name matching Go `movieBaseName` (`Title (2024)` or `Title`).
pub fn movie_base_name(title: &str, year: Option<i32>) -> String {
    let safe = sanitize_filename(title);
    match year.filter(|&y| y > 0) {
        Some(y) if !safe.is_empty() => format!("{safe} ({y})"),
        _ => safe,
    }
}

/// Match a media item against an ordered [`CategoryPolicyConfig`] (movie or tv).
///
/// Supports Go's `genre_ids`, `original_language`, `origin_country`, plus optional
/// `year` / `year_min` / `year_max` constraints stored in `rule.extra`.
///
/// Unconditional catch-all rules (e.g., `未分类: {}` or `外语电影: {}`) are always evaluated
/// last as a fallback so a misplaced catch-all rule never shadows conditional rules.
pub fn match_category(tmdb: Option<&TmdbMatch>, policy: &CategoryPolicyConfig) -> Option<String> {
    let mut fallback: Option<String> = None;
    for rule in policy.rules() {
        let name = rule.name.trim();
        if name.is_empty() {
            continue;
        }
        if !category_rule_has_condition(rule) {
            if fallback.is_none() {
                fallback = Some(name.to_owned());
            }
            continue;
        }
        if category_rule_matches(tmdb, rule) {
            return Some(name.to_owned());
        }
    }
    fallback
}

fn category_rule_has_condition(rule: &CategoryRuleConfig) -> bool {
    !rule.genre_ids.trim().is_empty()
        || !rule.original_language.trim().is_empty()
        || !rule.origin_country.trim().is_empty()
        || rule.extra.contains_key("year")
}

pub fn category_policy_needs_tmdb_metadata(policy: &CategoryPolicyConfig) -> bool {
    policy.rules().iter().any(|rule| {
        !rule.name.trim().is_empty()
            && (!rule.genre_ids.trim().is_empty()
                || !rule.original_language.trim().is_empty()
                || !rule.origin_country.trim().is_empty()
                || !rule.extra.is_empty())
    })
}

/// Append matched category subfolder to `root` when a policy rule hits.
pub fn category_dest_path(
    root: &str,
    tmdb: Option<&TmdbMatch>,
    policy: &CategoryPolicyConfig,
) -> String {
    let base = root.trim_end_matches('/');
    match match_category(tmdb, policy) {
        Some(cat) if !cat.is_empty() => {
            let safe_cat = sanitize_filename(&cat);
            if base.is_empty() {
                format!("/{safe_cat}")
            } else {
                format!("{base}/{safe_cat}")
            }
        }
        _ => root.to_owned(),
    }
}

fn category_rule_matches(tmdb: Option<&TmdbMatch>, rule: &CategoryRuleConfig) -> bool {
    let mut has_condition = false;

    if !rule.genre_ids.trim().is_empty() {
        has_condition = true;
        let Some(m) = tmdb else {
            return false;
        };
        let want = split_rule_values(&rule.genre_ids);
        let have: Vec<String> = m
            .genre_ids
            .iter()
            .filter(|&&id| id > 0)
            .map(|id| id.to_string())
            .collect();
        if !intersects_fold(&have, &want) {
            return false;
        }
    }

    if !rule.original_language.trim().is_empty() {
        has_condition = true;
        let Some(m) = tmdb else {
            return false;
        };
        let want = split_rule_values(&rule.original_language);
        if !contains_fold(&want, &m.original_language) {
            return false;
        }
    }

    if !rule.origin_country.trim().is_empty() {
        has_condition = true;
        let Some(m) = tmdb else {
            return false;
        };
        let want = split_rule_values(&rule.origin_country);
        if !intersects_fold(&m.origin_country, &want) {
            return false;
        }
    }

    // Optional year / year range in rule.extra
    if let Some(year_val) = rule.extra.get("year")
        && let Ok(json_val) = serde_json::to_value(year_val)
    {
        has_condition = true;
        let Some(m) = tmdb else {
            return false;
        };
        let Some(my) = m.year else {
            return false;
        };
        if !matches_year_spec(my, &json_val) {
            return false;
        }
    }

    !has_condition || tmdb.is_some()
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
        for part in trimmed.split(',') {
            let p = part.trim();
            if let Some((a, b)) = p.split_once('-') {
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
    raw.split(',')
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
    let mut parts = vec![movie_base_name(title, year)];
    if !parsed.movie_part.is_empty() {
        parts.push(parsed.movie_part.clone());
    }
    parts.extend(media_tags_for_fields(parsed, fields));
    format!("{}{}", join_name_parts(&parts), ext)
}

/// Format TV episode filename matching Go `FormatEpisodeFileNameWithFields` (no year in filename).
pub fn format_episode_filename_with_fields(
    title: &str,
    parsed: &ParsedMedia,
    ext: &str,
    fields: &[String],
) -> String {
    let season = parsed.season.unwrap_or(1).max(0);
    let episode = parsed.episode.unwrap_or(1).max(0);
    let ep_code = match parsed.episode_end.filter(|&end| end > episode) {
        Some(end) => format!("S{season:02}E{episode:02}-E{end:02}"),
        None => format!("S{season:02}E{episode:02}"),
    };
    let mut parts = vec![sanitize_filename(title), ep_code];
    if parsed.keep_episode_part && parsed.episode_part_num > 0 {
        parts.push(format!("part{}", parsed.episode_part_num));
    }
    parts.extend(media_tags_for_fields(parsed, fields));
    format!("{}{}", join_name_parts(&parts), ext)
}

/// Format extras/variant filename inside `<show>/extras/` matching Go `FormatExtraFileNameWithFields`.
pub fn format_extra_filename_with_fields(
    title: &str,
    parsed: &ParsedMedia,
    ext: &str,
    fields: &[String],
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
    format!("{}{}", join_name_parts(&parts), ext)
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
    parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" - ")
}

// =============================================================================
// Template Rendering (All 13+ Go Variables + Empty Delimiter Cleanup)
// =============================================================================

/// Render a target cloud path from template + parsed metadata + optional TMDB match.
///
/// Defaults TV season folders to Go's `Season 1` (unpadded) when `template` is empty.
/// Supports all 13+ naming template variables and cleans residual empty brackets/delimiters.
pub fn render_target_path(
    base_dir: &str,
    template: &str,
    parsed: &ParsedMedia,
    tmdb: Option<&TmdbMatch>,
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

    let rendered = effective_template
        .replace("{title}", &sanitize_filename(title))
        .replace("{original_title}", &sanitize_filename(orig_title))
        .replace("{year}", &year)
        .replace("{season:02}", &format!("{season:02}"))
        .replace("{season}", &season.to_string())
        .replace("{episode_end:02}", &episode_end_pad)
        .replace("{episode_end}", &episode_end_raw)
        .replace("{episode:02}", &episode_pad_str)
        .replace("{episode}", &episode_raw_str)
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
        .filter(|s| !s.is_empty())
        .collect();
    let total = raw_segs.len();
    let segs: Vec<String> = raw_segs
        .into_iter()
        .enumerate()
        .map(|(idx, seg)| {
            let is_last = idx + 1 == total;
            if is_last && !ext.is_empty() && seg.ends_with(ext) {
                let stem = &seg[..seg.len() - ext.len()];
                format!("{}{}", cleanup_segment_delimiters(stem), ext)
            } else {
                cleanup_segment_delimiters(seg)
            }
        })
        .filter(|s| !s.is_empty())
        .collect();
    segs.join("/")
}

fn cleanup_segment_delimiters(input: &str) -> String {
    let mut s = input.to_owned();
    loop {
        let before = s.clone();
        // Strip empty brackets / parens (including whitespace-only interiors)
        for empty in ["()", "( )", "[]", "[ ]", "【】", "【 】", "（）", "（ ）", "{}"] {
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

/// Resolve full canonical destination path for an [`OrganizerTaskConfig`] + [`CategoryPolicyConfig`]
/// using Go's exact directory layout (`<dest>/<category>/<Title (Year)>/Season <N>/<filename>`).
pub fn resolve_task_target_path(
    task: &OrganizerTaskConfig,
    movie_policy: &CategoryPolicyConfig,
    tv_policy: &CategoryPolicyConfig,
    media_type: &str,
    parsed: &ParsedMedia,
    tmdb: Option<&TmdbMatch>,
    file_name: &str,
) -> Result<TargetPathPlan> {
    let is_tv = media_type.eq_ignore_ascii_case("tv")
        || (media_type.is_empty()
            && matches!(parsed.kind, Some(MediaKind::Tv | MediaKind::Anime)));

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
    let year = tmdb.and_then(|t| t.year).or(parsed.year);
    let base_name = movie_base_name(title, year);
    if base_name.is_empty() {
        return Err(HexError::InvalidInput("cannot format empty media title".into()));
    }

    let category = match_category(tmdb, policy).unwrap_or_default();
    let category_root = category_dest_path(dest_root, tmdb, policy);
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_else(|| parsed.ext.clone());

    let (target_dir, target_name, is_extra) = if is_tv {
        let show_dir = format!("{}/{base_name}", category_root.trim_end_matches('/'));
        if should_archive_to_extras(parsed, file_name) {
            let dir = format!("{show_dir}/extras");
            let name = format_extra_filename_with_fields(title, parsed, &ext, &task.tv_naming_fields);
            (dir, name, true)
        } else {
            let s = parsed.season.unwrap_or(1);
            let dir = format!("{show_dir}/{}", season_dir_name(s));
            let name =
                format_episode_filename_with_fields(title, parsed, &ext, &task.tv_naming_fields);
            (dir, name, false)
        }
    } else {
        let dir = format!("{}/{base_name}", category_root.trim_end_matches('/'));
        let name =
            format_movie_filename_with_fields(title, year, parsed, &ext, &task.movie_naming_fields);
        (dir, name, false)
    };

    let target_dir = normalize_cloud_path(&target_dir);
    let target_path = normalize_cloud_path(&format!("{target_dir}/{target_name}"));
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
        assert_eq!(sanitize_filename("Spider-Man: \"Home\""), "Spider-Man - 'Home'");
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
        assert!(!formatted.contains("DDP 5.1 - 5.1"), "channels should not duplicate: {formatted}");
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
}
