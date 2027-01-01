use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use chrono::{Datelike, NaiveDate, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

pub const CONTENT_KIND_MAIN: &str = "main";
pub const CONTENT_KIND_PILOT: &str = "pilot";
pub const CONTENT_KIND_EXTRA: &str = "extra";
pub const CONTENT_KIND_SAMPLE: &str = "sample";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Movie,
    Tv,
    Anime,
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParsedMedia {
    pub raw_name: String,
    pub ext: String,
    pub kind: Option<MediaKind>,
    pub title: String,
    pub year: Option<i32>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub episode_end: Option<i32>,
    pub air_date: Option<String>,
    pub resolution: String,
    pub source: String,
    pub video_codec: String,
    pub hdr: String,
    pub audio_codec: String,
    pub release_group: String,
    pub has_chinese_sub: bool,
    // Extended Go-parity metadata fields (all defaulted for backward compatibility)
    #[serde(default)]
    pub alternate_title: String,
    #[serde(default)]
    pub tmdb_id_hint: Option<i64>,
    #[serde(default)]
    pub season_explicit: bool,
    #[serde(default)]
    pub is_season_pack: bool,
    #[serde(default)]
    pub episode_suffix: String,
    #[serde(default)]
    pub episode_part: String,
    #[serde(default)]
    pub episode_part_num: i32,
    #[serde(default)]
    pub content_kind: String,
    #[serde(default)]
    pub variant_label: String,
    #[serde(default)]
    pub keep_episode_part: bool,
    #[serde(default)]
    pub archive_to_extras: bool,
    #[serde(default)]
    pub movie_part: String,
    #[serde(default)]
    pub release_type: String,
    #[serde(default)]
    pub hdr_formats: Vec<String>,
    #[serde(default)]
    pub audio_codecs: Vec<String>,
    #[serde(default)]
    pub audio_channels: String,
    #[serde(default)]
    pub audio_languages: Vec<String>,
    #[serde(default)]
    pub subtitles: Vec<String>,
    #[serde(default)]
    pub color_depth: String,
    #[serde(default)]
    pub frame_rate: String,
    #[serde(default)]
    pub effect: String,
    #[serde(default)]
    pub edition: String,
    #[serde(default)]
    pub part: String,
    #[serde(default)]
    pub custom_attrs: Vec<String>,
}

// =============================================================================
// Video / Sidecar / Sample / Generic Container Directory Classification
// =============================================================================

pub const DEFAULT_VIDEO_EXTS: &[&str] = &[
    ".mkv", ".mp4", ".avi", ".mov", ".wmv", ".flv", ".m4v", ".ts", ".m2ts", ".rmvb", ".rm",
    ".webm", ".mpg", ".mpeg", ".vob", ".iso", ".ogm", ".divx", ".3gp", ".asf", ".f4v", ".strm",
];

pub const DEFAULT_SIDECAR_EXTS: &[&str] = &[
    ".srt", ".ass", ".ssa", ".sup", ".sub", ".idx", ".vtt", ".smi", ".lrc", ".nfo", ".jpg",
    ".jpeg", ".png", ".webp", ".tbn", ".bmp",
];

pub const DEFAULT_SUBTITLE_EXTS: &[&str] = &[
    ".srt", ".ass", ".ssa", ".sup", ".sub", ".idx", ".vtt", ".smi",
];

const KNOWN_MEDIA_EXTS: &[&str] = &[
    ".mkv", ".mp4", ".avi", ".ts", ".m2ts", ".mov", ".wmv", ".flv", ".rmvb", ".rm", ".webm",
    ".m4v", ".mpg", ".mpeg", ".vob", ".iso", ".strm", ".bdmv", ".ogm", ".divx", ".srt", ".ass",
    ".ssa", ".sup", ".sub", ".vtt", ".idx", ".nfo", ".torrent",
];

/// 120+ generic container / bucket / disc / quality / NAS directory names that must be
/// descended into rather than treated as a specific media title.
const GENERIC_CONTAINER_DIRS: &[&str] = &[
    // English media categories & library buckets
    "movie",
    "movies",
    "film",
    "films",
    "cinema",
    "cinemas",
    "feature",
    "features",
    "tv",
    "tvs",
    "tvshow",
    "tvshows",
    "tvseries",
    "series",
    "show",
    "shows",
    "drama",
    "dramas",
    "anime",
    "animes",
    "animation",
    "animations",
    "cartoon",
    "cartoons",
    "donghua",
    "variety",
    "documentary",
    "documentaries",
    "doc",
    "docs",
    "short",
    "shorts",
    "kids",
    "children",
    "child",
    "family",
    "concert",
    "concerts",
    "music",
    "mv",
    "sport",
    "sports",
    "video",
    "videos",
    "media",
    "library",
    "mediacenter",
    "collection",
    "collections",
    "pack",
    "packs",
    // Downloads / staging / inbox / transfer buckets
    "download",
    "downloads",
    "downloading",
    "complete",
    "completed",
    "finished",
    "incoming",
    "inbox",
    "unsorted",
    "unorganized",
    "organize",
    "organizer",
    "temp",
    "tmp",
    "staging",
    "transfer",
    "transfers",
    "share",
    "shares",
    "shared",
    "cloud",
    "public",
    "private",
    "pt",
    "bt",
    "torrent",
    "torrents",
    "rss",
    "seed",
    "seeding",
    "qbittorrent",
    "transmission",
    "aria2",
    "all",
    "other",
    "others",
    "misc",
    "unknown",
    "new",
    "latest",
    "daily",
    "weekly",
    "archive",
    "archives",
    // Disc & Blu-ray / DVD / extras / subtitles folders
    "bdmv",
    "stream",
    "certificate",
    "playlist",
    "clipinf",
    "backup",
    "auxdata",
    "jar",
    "meta",
    "bdjo",
    "video_ts",
    "audio_ts",
    "disc",
    "discs",
    "disk",
    "disks",
    "cd1",
    "cd2",
    "cd3",
    "specials",
    "special",
    "sp",
    "ova",
    "oad",
    "extras",
    "extra",
    "bonus",
    "featurettes",
    "behindthescenes",
    "deletedscenes",
    "interviews",
    "scenes",
    "trailers",
    "trailer",
    "samples",
    "sample",
    "subs",
    "sub",
    "subtitle",
    "subtitles",
    "scans",
    "ost",
    "soundtrack",
    // Quality / resolution / codec folders
    "4k",
    "8k",
    "uhd",
    "hd",
    "fhd",
    "sd",
    "1080p",
    "2160p",
    "720p",
    "480p",
    "remux",
    "bluray",
    "bdrip",
    "webdl",
    "webrip",
    "hdtv",
    "hdr",
    "hdr10",
    "dv",
    "dovi",
    "dolbyvision",
    "hevc",
    "h265",
    "h264",
    "x265",
    "x264",
    "3d",
    "imax",
    // Chinese media categories & download/transfer buckets
    "电影",
    "影片",
    "外语电影",
    "华语电影",
    "国产电影",
    "欧美电影",
    "日韩电影",
    "亚洲电影",
    "动画电影",
    "日本动画电影",
    "华语动画电影",
    "欧美动画电影",
    "其他动画电影",
    "纪录电影",
    "4K电影",
    "院线电影",
    "剧集",
    "电视剧",
    "连续剧",
    "国产剧",
    "大陆剧",
    "内地剧",
    "港剧",
    "台剧",
    "港台剧",
    "韩剧",
    "日剧",
    "日韩剧",
    "美剧",
    "英剧",
    "欧洲剧",
    "欧美剧",
    "泰剧",
    "东南亚剧",
    "海外剧",
    "外语剧",
    "4K剧集",
    "短剧",
    "网剧",
    "动画",
    "动漫",
    "番剧",
    "日番",
    "国番",
    "国漫",
    "日漫",
    "欧美动画",
    "其他动画",
    "新番",
    "儿童",
    "少儿",
    "亲子",
    "综艺",
    "纪录片",
    "记录片",
    "纪实",
    "体育",
    "演唱会",
    "音乐",
    "其他",
    "其它",
    "未分类",
    "待整理",
    "网盘转存",
    "转存",
    "收件箱",
    "hexgate收件箱",
    "下载",
    "已完成",
    "视频",
    "影视",
    "影音",
    "资源",
    "每日更新",
    "最新",
    "高清",
    "合集",
    "字幕",
    "花絮",
    "特典",
];

fn generic_container_dir_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| GENERIC_CONTAINER_DIRS.iter().copied().collect())
}

pub fn is_generic_container_dir(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_season_directory_name(trimmed) {
        return true;
    }
    let lower = trimmed.to_lowercase();
    let set = generic_container_dir_set();
    if set.contains(lower.as_str()) {
        return true;
    }
    let compact: String = lower
        .chars()
        .filter(|c| !matches!(c, ' ' | '_' | '-' | '.'))
        .collect();
    if set.contains(compact.as_str()) {
        return true;
    }
    // Disc folder names like "Disc 1", "Disk 2", "BDMV", "CD 1"
    re_disc_dir().is_match(trimmed)
}

pub fn should_ignore_local_entry_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "@eadir"
            | "#recycle"
            | "@recycle"
            | "$recycle.bin"
            | "system volume information"
            | "thumbs.db"
    )
}

pub fn normalize_extension_set(exts: &[String]) -> HashSet<String> {
    exts.iter()
        .filter_map(|raw| {
            let trimmed = raw.trim().to_ascii_lowercase();
            let stripped = trimmed.trim_start_matches('.');
            if stripped.is_empty() {
                None
            } else {
                Some(format!(".{stripped}"))
            }
        })
        .collect()
}

const DEFAULT_NON_SUBTITLE_SIDECAR_EXTS: &[&str] =
    &[".nfo", ".jpg", ".jpeg", ".png", ".webp", ".tbn", ".bmp"];

pub fn is_video_file(name: &str) -> bool {
    let ext = lowercase_ext(name);
    !ext.is_empty() && DEFAULT_VIDEO_EXTS.contains(&ext.as_str())
}

pub fn is_video_file_with_exts(name: &str, exts: &HashSet<String>) -> bool {
    if exts.is_empty() {
        return is_video_file(name);
    }
    let ext = lowercase_ext(name);
    !ext.is_empty() && exts.contains(&ext)
}

pub fn is_sidecar_file(name: &str) -> bool {
    let ext = lowercase_ext(name);
    !ext.is_empty() && DEFAULT_SIDECAR_EXTS.contains(&ext.as_str())
}

pub fn is_sidecar_file_with_subtitle_exts(name: &str, subtitle_exts: &HashSet<String>) -> bool {
    if subtitle_exts.is_empty() {
        return is_sidecar_file(name);
    }
    let ext = lowercase_ext(name);
    !ext.is_empty()
        && (subtitle_exts.contains(&ext)
            || DEFAULT_NON_SUBTITLE_SIDECAR_EXTS.contains(&ext.as_str()))
}

pub fn is_subtitle_file(name: &str) -> bool {
    let ext = lowercase_ext(name);
    !ext.is_empty() && DEFAULT_SUBTITLE_EXTS.contains(&ext.as_str())
}

pub fn is_subtitle_file_with_exts(name: &str, exts: &HashSet<String>) -> bool {
    if exts.is_empty() {
        return is_subtitle_file(name);
    }
    let ext = lowercase_ext(name);
    !ext.is_empty() && exts.contains(&ext)
}

fn strip_ext_case_insensitive<'a>(name: &'a str, lower_ext: &str) -> &'a str {
    if lower_ext.is_empty() || name.len() < lower_ext.len() {
        return name;
    }
    let split = name.len() - lower_ext.len();
    if name.is_char_boundary(split) && name[split..].eq_ignore_ascii_case(lower_ext) {
        &name[..split]
    } else {
        name
    }
}

/// Returns true for samples, trailers, teasers, featurettes, NCOP/NCED, PV/CM, BD menus,
/// and non-video files that should not be blindly organized as main media.
pub fn is_ignored_sample_or_extra(name: &str) -> bool {
    let base = file_basename(name);
    if base.is_empty() {
        return true;
    }
    let ext = lowercase_ext(base);
    if !ext.is_empty() && !DEFAULT_VIDEO_EXTS.contains(&ext.as_str()) {
        return true;
    }
    let stem = strip_ext_case_insensitive(base, &ext).trim();
    if stem.is_empty() {
        return true;
    }
    re_extra_or_sample_video().is_match(stem) || re_hard_skip_sample().is_match(stem)
}

/// Returns true ONLY for hard samples/trailers/NCOP/NCED/PV/CM/menus that must always be
/// skipped completely (never archived into `extras/`).
pub fn is_hard_sample_or_trailer(name: &str) -> bool {
    let base = file_basename(name);
    let stem = match base.rfind('.') {
        Some(idx) if idx > 0 => base[..idx].trim(),
        _ => base.trim(),
    };
    if stem.is_empty() {
        return false;
    }
    re_hard_skip_sample().is_match(stem)
}

pub fn is_extra_or_sample_video(name: &str) -> bool {
    let base = file_basename(name);
    let ext = lowercase_ext(base);
    let stripped = strip_ext_case_insensitive(base, &ext);
    let stem = if stripped.len() < base.len() {
        stripped
    } else {
        base.rsplit_once('.').map(|(s, _)| s).unwrap_or(base)
    }
    .trim();
    if stem.is_empty() {
        return false;
    }
    re_extra_or_sample_video().is_match(stem)
}

pub fn should_skip_episode(parsed: &ParsedMedia) -> bool {
    if parsed.content_kind == CONTENT_KIND_EXTRA || parsed.content_kind == CONTENT_KIND_SAMPLE {
        return true;
    }
    matches!(
        parsed.episode_part.as_str(),
        "extra" | "special" | "bonus" | "sample"
    )
}

pub fn should_archive_to_extras(parsed: &ParsedMedia, file_name: &str) -> bool {
    if parsed.content_kind == CONTENT_KIND_SAMPLE || is_hard_sample_or_trailer(file_name) {
        return false;
    }
    if parsed.archive_to_extras || parsed.content_kind == CONTENT_KIND_EXTRA {
        return true;
    }
    matches!(parsed.episode_part.as_str(), "extra" | "special" | "bonus")
}

pub fn is_episode_name(name: &str) -> bool {
    let parsed = parse_media_filename(name);
    is_parsed_episode(&parsed, name)
}

pub fn is_parsed_episode(parsed: &ParsedMedia, name: &str) -> bool {
    if parsed.episode.unwrap_or(0) > 0 {
        return true;
    }
    if parsed.air_date.as_deref().is_some_and(|d| !d.is_empty()) {
        return true;
    }
    if parsed.content_kind == CONTENT_KIND_PILOT {
        return true;
    }
    parsed.season.unwrap_or(0) > 0 && has_explicit_episode_marker(name)
}

// =============================================================================
// Compiled Regexes (All RE2-compatible)
// =============================================================================

fn re_disc_dir() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^(?:disc|disk|cd)[\s._-]*\d{1,2}$").unwrap())
}

fn re_tmdb_tag() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:\{tmdb(?:id)?[-=:]?(\d+)\}|\[tmdb(?:id)?[-=:]?(\d+)\])").unwrap()
    })
}

fn re_year() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").unwrap())
}

fn re_season_episode() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^a-zA-Z0-9])(?:s|season[\s._-]*)(\d{1,4})[\s._-]*(?:e|ep|episode[\s._-]*)(\d{1,4})")
            .unwrap()
    })
}

fn re_season_episode_no_e() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(?:s|season[\s._-]*)(\d{1,4})[\s._-]+(\d{1,3})(?:v\d)?(?:[\s._\-\]\)）】]|$)",
        )
        .unwrap()
    })
}

fn re_season_x_episode() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(（【])(\d{1,2})x(\d{2,3})(?:[\s._\-\[\]\(\)（）【】x]|$)")
            .unwrap()
    })
}

fn re_multi_episode_tail() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)^(?:\s*[-~～&+]\s*)?(?:e|ep)(\d{1,3})(?:[\s._\-\[\]\(\)（）【】&+]|$)")
            .unwrap()
    })
}

fn re_multi_episode_bare_tail() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^(?:\s*[-~～]\s*)(\d{2,3})(?:[\s._\-\[\]\(\)（）【】]|$)").unwrap()
    })
}

fn re_multi_episode_x_tail() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^x(\d{2,3})(?:[\s._\-\[\]\(\)（）【】x]|$)").unwrap())
}

fn re_season_only() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(（【])(?:s|season[\s._-]*)(\d{1,4})(?:[\s._\-\]\)）】]|$)")
            .unwrap()
    })
}

fn re_ordinal_season() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(\d{1,2})(?:st|nd|rd|th)[\s._-]+season(?:[\s._\-\]\)）】]|$)",
        )
        .unwrap()
    })
}

fn re_explicit_episode() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(?:(ep|episode)[\s._-]*(\d{1,4})|(e)[\s._-]*(\d{1,4}))(?:v\d)?(?:[\s._\-\[\]\(\)（）【】]|$)",
        )
        .unwrap()
    })
}

fn find_explicit_episode(s: &str) -> Option<(usize, usize, i32)> {
    let max_year = Utc::now().year() + 2;
    for caps in re_explicit_episode().captures_iter(s) {
        let full = caps.get(0)?;
        if let Some(num_m) = caps.get(2) {
            if let Ok(ep) = num_m.as_str().parse::<i32>() {
                return Some((full.start(), full.end(), ep));
            }
            continue;
        }
        if let (Some(e_m), Some(num_m)) = (caps.get(3), caps.get(4)) {
            let Ok(ep) = num_m.as_str().parse::<i32>() else {
                continue;
            };
            let has_sep_after_e = num_m.start() > e_m.end();
            let preceded_by_alpha_hyphen = e_m.start() >= 2
                && s[..e_m.start()].ends_with('-')
                && s[..e_m.start() - 1]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphabetic());
            let is_four_digit_year = num_m.as_str().len() == 4 && (1900..=max_year).contains(&ep);
            if has_sep_after_e && (is_four_digit_year || preceded_by_alpha_hyphen) {
                continue;
            }
            if preceded_by_alpha_hyphen && is_four_digit_year {
                continue;
            }
            return Some((full.start(), full.end(), ep));
        }
    }
    None
}

fn re_cjk_season_episode() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"第\s*(\d{1,4}|[一二三四五六七八九十两兩]{1,3})\s*[季期].*?第\s*(\d{1,4}|[一二三四五六七八九十两兩]{1,3})\s*[集话話回]")
            .unwrap()
    })
}

fn re_cjk_season_episode_rev() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(\d{1,4})\s*[集话話].*?(\d{1,4})\s*[季期]").unwrap())
}

fn re_cjk_strict_season_only() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"第\s*(\d{1,4})\s*季").unwrap())
}

fn re_cjk_strict_num_season() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"第\s*([一二三四五六七八九十两兩]{1,3})\s*季").unwrap())
}

fn re_cjk_period_num() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"第\s*(\d{1,4})\s*期").unwrap())
}

fn re_cjk_period_cn() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"第\s*([一二三四五六七八九十两兩]{1,3})\s*期").unwrap())
}

fn re_cjk_episode_range() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"第\s*(\d{1,4})\s*[-~～至]\s*(\d{1,4})\s*[集话話]").unwrap())
}

fn re_cjk_episode() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"第\s*(\d{1,4})\s*[集话話回]").unwrap())
}

fn re_cjk_num_episode() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"第\s*([一二三四五六七八九十两兩]{1,3})\s*[集话話回]").unwrap())
}

fn re_cjk_total_or_range_ep() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?:全|共|更至|更新至|至|[-~～])\s*\d{1,4}\s*[集话話]").unwrap())
}

fn re_cjk_bare_episode() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(\d{1,3})\s*[集话話]").unwrap())
}

fn re_season_dir_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:s|season|saison|staffel|temporada|stagione|시즌|シーズン)[\s._-]*(\d{1,4})$",
        )
        .unwrap()
    })
}

fn re_season_dir_prefix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:s|season|saison|staffel|temporada|stagione|시즌|シーズン)[\s._-]*(\d{1,4})[\s._\-\(\[（【]+(.+)$",
        )
        .unwrap()
    })
}

fn re_cn_season_dir_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^第\s*(\d{1,4})\s*[季期]$").unwrap())
}

fn re_cn_season_dir_prefix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^第\s*(\d{1,4})\s*[季期][\s._\-\(\[（【]+(.+)$").unwrap())
}

fn re_cn_num_season_dir_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^第\s*([一二三四五六七八九十两兩]{1,3})\s*[季期]$").unwrap())
}

fn re_cn_num_season_dir_prefix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^第\s*([一二三四五六七八九十两兩]{1,3})\s*[季期][\s._\-\(\[（【]+(.+)$")
            .unwrap()
    })
}

fn re_hyphen_numeric_title() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\d+(?:-\d+)+$").unwrap())
}

fn re_dotted_acronym() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(^|[\s._\-\(\[])((?:[a-z]\.){2,}[a-z])(\.?)([a-z]*)").unwrap()
    })
}

fn re_honorific_abbr() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(^|[\s._\-\(\[&])(mr|mrs|ms|dr|prof|st|jr|sr)\.").unwrap())
}

fn re_single_letter_hyphen_word() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(^|[\s._\(\[])([a-z]-[a-z]{2,}|[a-z]{2,}-[a-z])($|[\s._\-\)\],!！?？:;])")
            .unwrap()
    })
}

fn re_multi_letter_hyphen_word() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(^|[\s._\(\[])([a-z]{2,}(?:-[a-z]{2,})+)($|[\s._\)\],!！?？:;])").unwrap()
    })
}

fn re_ascii_word_bang() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(^|[\s._\(\[])([a-z][a-z0-9\u{E001}\u{E002}]*)(!+)($|[\s._\-\)\],?:;])")
            .unwrap()
    })
}

fn re_anime_dash() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)^(?:\[([^\]]+)\]|【([^】]+)】)\s*(.+?)\s+[-–]\s*(\d{1,4})(?:v\d)?(?:\s*(?:[\[\(（【]|$))")
            .unwrap()
    })
}

fn re_year_anime_dash() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)^(.+?)\s*[\(\[（【]((?:19|20)\d{2})[\)\]）】]\s*[-–]\s*(\d{1,4})(?:v\d)?(?:[\s._\-\[\(（【]|$)",
        )
        .unwrap()
    })
}

fn re_bracket() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\[[^\]]*\]|【[^】]*】|\([^)]*\)|（[^）]*）").unwrap())
}

fn re_angle_bracket() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"《[^《》]*》|『[^『』]*』|「[^「」]*」").unwrap())
}

fn re_bracket_episode_token() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)^(\d{2,3})(?:v\d|[\s._-]*(?:end|fin|final|完|完结))?$").unwrap()
    })
}

fn re_numeric_range() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\[\(（【|])(\d{1,4})\s*[-~～至]\s*(\d{1,4})(?:fin|end|完)?(?:$|[\s._\]\)）】|])",
        )
        .unwrap()
    })
}

fn re_bare_numeric_ep() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^(\d{1,3})(?:v\d)?$").unwrap())
}

fn re_leading_numeric_before_tech() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^(\d{1,3})(?:v\d)?[\s._-]+(.+)$").unwrap())
}

fn re_versioned_ep() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^(\d{1,4})(?:v\d+)?$").unwrap())
}

fn re_miniseries_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(?:part|pt)[\s._-]*(\d{1,2}|[ivx]{1,4})(?:$|[\s._\-\]\)）】])",
        )
        .unwrap()
    })
}

fn re_trailing_tv_ep() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)[\s._-]+(0\d|[1-9]\d{1,2})(?:v\d)?$").unwrap())
}

fn re_movie_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._-])(part|cd|disc|disk)[\s._-]*(\d{1,2})(?:\b|$)").unwrap()
    })
}

fn re_episode_suffix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)^[\s._-]*(part|extra|special|bonus)[\s._-]*(\d{1,3}|[ivxlcdm]+)\b")
            .unwrap()
    })
}

fn re_complete_season_pack() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(?:complete|全集|全\d+集|共\d+集)(?:$|[\s._\-\]\)）】])",
        )
        .unwrap()
    })
}

fn re_air_date_sep() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?:^|[\s._\-\[\(（【])((?:19|20)\d{2})[.\-_](0[1-9]|1[0-2])[.\-_](0[1-9]|[12]\d|3[01])期?(?:$|[\s._\-\]\)）】])",
        )
        .unwrap()
    })
}

fn re_air_date_cjk() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"((?:19|20)\d{2})\s*年\s*(\d{1,2})\s*月\s*(\d{1,2})\s*[日号]期?").unwrap()
    })
}

fn re_air_date_8() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?:^|[\s._\-\[\(（【])((?:19|20)\d{2})(0[1-9]|1[0-2])(0[1-9]|[12]\d|3[01])期?")
            .unwrap()
    })
}

fn re_air_date_6() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?:^|[\s._\-\[\(（【])(\d{2})(0[1-9]|1[0-2])(0[1-9]|[12]\d|3[01])期?(?:$|[\s._\-\]\)）】])",
        )
        .unwrap()
    })
}

fn re_adjacent_alpha_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^([a-fA-F])(?:$|[\s._\-\]\)）】])").unwrap())
}

fn re_adjacent_sub_num_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^([._-])([1-6])(?:$|[\s._\-\]\)）】])").unwrap())
}

fn re_adjacent_cjk_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^(?:[\s._\-]*)(?:[(（\[【]\s*)?(上|中|下|前[篇編部]|[后後][篇編部])(?:集|篇|編|部)?(?:\s*[)）\]】])?(?:$|[\s._\-\])）】:：+＋&/|])",
        )
        .unwrap()
    })
}

fn re_any_part_token() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[(（【])(?:(part|pt)[\s._-]*(\d{1,2}|[ivxlcdm]+)|(p)([1-6]))(?:$|[\s._\-\])）】])",
        )
        .unwrap()
    })
}

fn re_bracket_cjk_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"[(（\[【]\s*(上|中|下|前[篇編部]|[后後][篇編部])(?:集|篇|編|部)?\s*[)）\]】]")
            .unwrap()
    })
}

fn re_isolated_cjk_part() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?:^|[\s._\-\[(（【+＋&/|])(上|中|下|前[篇編部]|[后後][篇編部])(?:集|篇|編|部)?(?:$|[\s._\-\])）】:：+＋&/|])",
        )
        .unwrap()
    })
}

pub(crate) fn re_pilot_keyword() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(先导片|先导集|先导预告|超前企划|超前聚会|超前营业|发布会|看片会)|(?:^|[\s._\-\[\(（【])(pilot|prologue)(?:$|[\s._\-\]\)）】])",
        )
        .unwrap()
    })
}

fn re_cjk_variant() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(会员加更|会员Plus|会员专享|SVIP尊享|VIP尊享|尊享加长版|未播花絮|未播片段|舞台纯享|单人CUT|彩蛋特辑|复盘特辑|幕后特辑|花絮特辑|番外特辑|未播特辑|会员特辑|衍生特辑|特别特辑|加更版|加更|会员版|尊享版|纯享版|纯享|陪看版|陪看|大神版|案件还原|番外篇|番外|未播|花絮|彩蛋|直拍|衍生)",
        )
        .unwrap()
    })
}

fn re_latin_variant() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(extra|special|bonus|sp)[\s._-]*(\d{1,3}|[ivxlcdm]+)?(?:$|[\s._\-\]\)）】])|(?:^|[\s._\-\[\(（【])(plus|svip|vip|pure[\s._-]*cut|pure|stage[\s._-]*cut|focus[\s._-]*cam|fan[\s._-]*cam|solo[\s._-]*cam|vertical[\s._-]*cam|after[\s._-]*show|behind[\s._-]*the[\s._-]*scenes)(?:$|[\s._\-\]\)）】])",
        )
        .unwrap()
    })
}

fn re_ova_oad() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(?:(ova|oad)[\s._-]*(\d{1,2})?|(sp)[\s._-]*(\d{1,2}))(?:$|[\s._\-\]\)）】])",
        )
        .unwrap()
    })
}

fn re_standalone_sp() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)[\s._\-\[\(（【](sp)(?:$|[\s._\-\]\)）】])").unwrap())
}

fn re_half_ep_marker() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:[\s._\-]+\-\s*|\[\s*|【\s*|[\s._\-](?:e|ep))(\d{1,3})\.5(?:v\d)?(?:\s*[\]】]|[\s._\-]+(?:[\[\(（【]|1080p|720p|2160p|4k|web|bd|hevc|x264|x265|baha))",
        )
        .unwrap()
    })
}

fn re_hard_skip_sample() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(?:sample|trailer|teaser|preview|ncop\d*|nced\d*|pv\d*|cm\d*|bdmenu\d*|dvdmenu\d*|menu[\s._-]?\d{1,2})(?:$|[\s._\-\]\)）】])|(?:预告片|宣传片|样片)",
        )
        .unwrap()
    })
}

fn re_extra_or_sample_video() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(?:sample|trailer|teaser|preview|featurette|behind[\s._-]*the[\s._-]*scenes|making[\s._-]*of|ncop\d*|nced\d*|pv\d*|cm\d*)(?:$|[\s._\-\]\)）】])|(?:预告片?|宣传片|花絮|样片|特典|先导片)",
        )
        .unwrap()
    })
}

fn re_quality_token() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)\b(\d{3,4}x\d{3,4}|bd|4320p|2160p|1080p|1080i|720p|576p|480p|4k|8k|ultra\s?hd|uhd|blu[\s-]?ray|bdrip|web[\s-]?dl|webrip|hdtv|dvdrip|hdr10\+|hdr10|hdr|dv|dovi|x264|x265|h\.?\s?264|h\.?\s?265|hevc|avc|av1|aac|dts(?:\s?hd)?|ddp?5?\s?1|truehd|atmos|remux|proper|repack|rarbg|yts|nf|amzn|dsnp|atvp)\b",
        )
        .unwrap()
    })
}

fn re_audio_channel() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(（【])(?:ddp|dd|dts(?:[\s._:-]?x)?(?:[\s._-]?hd)?(?:[\s._-]?ma)?|aac|ac3|eac3|truehd)?\s*([257])[\s._-]*\.[\s._-]*([01])(?:\s|[._\-\]\)）】]|$|[^a-zA-Z0-9.])",
        )
        .unwrap()
    })
}

fn re_audio_channel_compact() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)\b(?:ddp|dd|dts|aac|ac3|eac3|truehd)([257])([01])\b").unwrap()
    })
}

fn re_color_bit_12() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(（【])12[\s._-]?bit(?:$|[\s._\-\]\)）】])").unwrap()
    })
}

fn re_color_bit_10() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(（【])10[\s._-]?bit(?:$|[\s._\-\]\)）】])").unwrap()
    })
}

fn re_color_bit_8() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(（【])8[\s._-]?bit(?:$|[\s._\-\]\)）】])").unwrap()
    })
}

fn re_frame_rate() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(（【])(120|60|30|25|24)[\s._-]?fps(?:$|[\s._\-\]\)）】])")
            .unwrap()
    })
}

fn re_multi_audio() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(\d{1,2})\s*audios?").unwrap())
}

fn re_cn_sub() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:简繁|繁简|双语|雙語|中字|简中|繁中|国语|國語|官中|中英|(?:^|[\s.\[\(_\-])(?:CHS|CHT|SC|TC|BIG5|GB)(?:$|[\s.\]\)\-_]))",
        )
        .unwrap()
    })
}

fn re_leading_promo() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[★☆✦✧◆◇●○※]+[^★☆✦✧◆◇●○※\s._-]*[★☆✦✧◆◇●○※]*[\s._-]*").unwrap())
}

fn re_leading_site() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^(?i)(?:www\.[^\s]+|复制|(?:更多|最新|高清)?(?:资源|电影|剧集|影视)?(?:请?关注|加|搜|联系)?(?:公众号|vx|wx|qq|tg)[^\s._\-\[\(（【]*|更多资源[^\s._\-\[\(（【]*)[\s._-]*",
        )
        .unwrap()
    })
}

fn re_resolution_dim() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\d{3,4}x\d{3,4}$").unwrap())
}

// =============================================================================
// Public Parsing API
// =============================================================================

/// Parse a video filename (or path) into structured media metadata.
/// Preserves exact backward compatibility with existing callers while aligning with Go's parser.
pub fn parse_media_filename(name_or_path: &str) -> ParsedMedia {
    let trimmed_input = name_or_path.trim();
    let looks_path = looks_like_media_path(trimmed_input);
    let file_name = if looks_path {
        let normalized = trimmed_input.replace(" / ", " \u{0001} ");
        let base = file_basename(&normalized);
        base.replace(" \u{0001} ", " / ")
    } else {
        trimmed_input.to_owned()
    };

    let ext = {
        let e = lowercase_ext(&file_name);
        if KNOWN_MEDIA_EXTS.contains(&e.as_str()) {
            e
        } else {
            String::new()
        }
    };

    let raw_stem = if !ext.is_empty() {
        let cut = file_name.len().saturating_sub(ext.len());
        file_name[..cut].to_owned()
    } else if looks_path {
        file_name.clone()
    } else {
        file_name.replace('/', " ")
    };

    let mut base = normalize_full_width_digits(&raw_stem);

    // Extract and strip `{tmdb-123}` / `[tmdbid=123]` / `[tmdb=123]`
    let tmdb_id_hint = extract_tmdb_id_hint(&base);
    if tmdb_id_hint.is_some() {
        base = re_tmdb_tag().replace_all(&base, " ").trim().to_owned();
    }

    // Detect bilingual slash dual title ("中文名 / English Title ...") before stripping slashes
    let (dual_primary, dual_alternate) = extract_bilingual_slash_titles(&base);
    if dual_primary.is_some() {
        base = base.replace(" / ", " ");
    }

    let clean = normalize_separators(&base);
    let technical = base.replace('_', " ").to_lowercase();

    let mut out = ParsedMedia {
        raw_name: file_name,
        ext,
        tmdb_id_hint,
        has_chinese_sub: re_cn_sub().is_match(&base),
        ..Default::default()
    };

    // Technical tags
    out.resolution = parse_quality(&technical);
    out.source = parse_source(&technical);
    out.release_type = parse_release_type(&technical);
    if out.source.is_empty()
        && !out.release_type.is_empty()
        && out.release_type.eq_ignore_ascii_case("remux")
    {
        out.source = "REMUX".to_owned();
    }
    out.video_codec = parse_video_codec(&technical);
    out.hdr_formats = parse_hdr_formats(&technical);
    out.hdr = out.hdr_formats.first().cloned().unwrap_or_default();
    out.audio_codecs = parse_audio_codecs(&technical);
    out.audio_channels = parse_audio_channels(&technical);
    out.audio_codec = format_primary_audio_codec(&out.audio_codecs, &out.audio_channels);
    out.audio_languages = parse_audio_languages(&base);
    out.subtitles = parse_subtitles(&base, &technical);
    if !out.has_chinese_sub
        && (out
            .subtitles
            .iter()
            .any(|s| matches!(s.as_str(), "CHS" | "CHT" | "官方中字"))
            || out
                .audio_languages
                .iter()
                .any(|l| l == "国语" || l == "粤语"))
    {
        out.has_chinese_sub = true;
    }
    out.release_group = parse_release_group(&base);
    out.color_depth = parse_color_depth(&technical);
    out.frame_rate = parse_frame_rate(&technical);
    out.effect = parse_effect(&out.hdr_formats, &technical);
    out.edition = parse_edition(&base, &technical);
    out.custom_attrs = parse_custom_attributes(&base, &technical);

    // Season pack / complete detection
    out.is_season_pack = is_season_pack_name(&base);

    // Year extraction
    out.year = extract_year(&clean);

    // 1. Anime `[SubGroup] Title - 01` pattern
    let mut matched_anime_dash = false;
    if let Some(caps) = re_anime_dash().captures(&base) {
        let grp = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|m| m.as_str().trim())
            .unwrap_or("");
        let raw_title = caps.get(3).map(|m| m.as_str()).unwrap_or("");
        if let Some(ep_m) = caps.get(4)
            && let Ok(ep) = ep_m.as_str().parse::<i32>()
            && ep > 0
            && ep < 2000
            && !matches!(ep, 480 | 720 | 1080 | 2160)
        {
            if !grp.is_empty() && !is_decorative_bracket_content(grp) {
                out.release_group = grp.to_owned();
            }
            if let Some(s) = extract_explicit_season(raw_title) {
                out.season = Some(s);
                out.season_explicit = true;
            } else {
                out.season = Some(1);
            }
            out.episode = Some(ep);
            out.kind = Some(MediaKind::Anime);
            let cleaned_t = extract_primary_title(raw_title, out.year)
                .unwrap_or_else(|| clean_title(raw_title));
            if !cleaned_t.is_empty() {
                out.title = cleaned_t;
            }
            matched_anime_dash = true;
        }
    }

    // 2. Year-tagged anime dash pattern: `Title (2024) - 01`
    if !matched_anime_dash && let Some(caps) = re_year_anime_dash().captures(&base) {
        let raw_title = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let y_opt = caps.get(2).and_then(|m| m.as_str().parse::<i32>().ok());
        if let Some(ep) = caps.get(3).and_then(|m| m.as_str().parse::<i32>().ok())
            && ep > 0
            && ep < 2000
            && !matches!(ep, 480 | 720 | 1080 | 2160)
        {
            if let Some(y) = y_opt {
                out.year = Some(y);
            }
            if let Some(s) = extract_explicit_season(raw_title) {
                out.season = Some(s);
                out.season_explicit = true;
            } else {
                out.season = Some(1);
            }
            out.episode = Some(ep);
            out.kind = Some(MediaKind::Anime);
            let cleaned_t = extract_primary_title(raw_title, out.year)
                .unwrap_or_else(|| clean_title(raw_title));
            if !cleaned_t.is_empty() {
                out.title = cleaned_t;
            }
            matched_anime_dash = true;
        }
    }

    // 3. Standard season / episode extraction (S01E02, 1x02, 第1季第2集, 第一季第十二集, 第3期, [01], etc.)
    if !matched_anime_dash {
        let (s, e, explicit, is_anime_bracket) = extract_season_episode(&base);
        if let Some(sv) = s {
            out.season = Some(sv);
        }
        out.season_explicit = explicit;
        if let Some(ev) = e {
            out.episode = Some(ev);
        }
        if is_anime_bracket && out.kind.is_none() {
            out.kind = Some(MediaKind::Anime);
        }
    }

    // Multi-episode end (E01-E03, E01-03, E01E02, 1x02x03, 第1-3集)
    if let Some(start_ep) = out.episode {
        out.episode_end = extract_multi_episode_end(&base, start_ep);
    }

    // Broadcast air date (YYYY-MM-DD / YYYYMMDD / YYYY年MM月DD日 / YYMMDD)
    let has_ep_hint = out.season.unwrap_or(0) > 0
        || out.episode.unwrap_or(0) > 0
        || has_explicit_episode_marker(&base);
    let (air_date, air_date_year, air_date_loc) = extract_air_date(&base, has_ep_hint);
    if let Some(d) = air_date {
        out.air_date = Some(d);
        if out.year.is_none() && air_date_year > 0 {
            out.year = Some(air_date_year);
        }
    }

    // Variety / pilot / extra / part markers
    extract_variety_markers(&base, &mut out, air_date_loc);

    // Movie part (Part1 / CD1 / Disc1)
    if let Some(caps) = re_movie_part().captures(&base) {
        let kind_s = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let num_s = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        out.movie_part = normalize_episode_suffix(kind_s, num_s);
    }

    // Unified `part` field for template rendering
    if !out.movie_part.is_empty() && out.episode.is_none() {
        out.part = out.movie_part.clone();
    } else if out.episode_part == "part" && out.episode_part_num > 0 {
        out.part = format!("part{}", out.episode_part_num);
    }

    // Title extraction
    if out.title.is_empty() {
        if let Some(ref primary) = dual_primary {
            out.title =
                extract_primary_title(primary, out.year).unwrap_or_else(|| clean_title(primary));
        }
        if out.title.is_empty() {
            out.title = extract_title(
                &base,
                &clean,
                out.season.unwrap_or(0),
                out.episode.unwrap_or(0),
                out.year,
            );
        }
    }

    // Alternate title (from bilingual slash or Latin suffix after CJK title)
    if let Some(alt) = dual_alternate {
        let cleaned_alt =
            extract_primary_title(&alt, out.year).unwrap_or_else(|| clean_title(&alt));
        if !cleaned_alt.is_empty() && cleaned_alt != out.title {
            out.alternate_title = cleaned_alt;
        }
    } else if contains_cjk(&out.title) {
        let mut prefix = title_prefix(&base, out.year);
        if let Some(m) = re_movie_part().find(&prefix) {
            prefix.truncate(m.start());
        }
        let latin = extract_latin_parts(&prefix);
        if !latin.is_empty() {
            out.alternate_title = latin.join(" ");
        }
    }

    // Final MediaKind classification
    if out.kind.is_none() {
        out.kind = if out.episode.is_some()
            || out.season.is_some()
            || out.air_date.is_some()
            || out.content_kind == CONTENT_KIND_PILOT
            || out.is_season_pack
        {
            Some(MediaKind::Tv)
        } else {
            Some(MediaKind::Movie)
        };
    }

    out
}

/// Parse a media file using its full path (including parent directory context).
/// Automatically skips 120+ generic container directories (`Downloads`, `Movies`, `TV`, `BDMV`,
/// `4K`, `Season X`, etc.) to recover missing show/movie title, year, TMDB hint, and season.
pub fn parse_media_with_context(full_path: &str) -> ParsedMedia {
    let clean_path = full_path.trim().replace('\\', "/");
    let mut parsed = parse_media_filename(&clean_path);

    let dir_season = parse_season_from_path_dirs(&clean_path);
    let is_tv_hint = parsed.kind == Some(MediaKind::Tv)
        || parsed.kind == Some(MediaKind::Anime)
        || parsed.episode.is_some()
        || parsed.season.is_some()
        || dir_season.is_some();

    if is_tv_hint {
        parsed = apply_tv_path_context(parsed, &clean_path);
    }

    // Backfill missing title, year, or tmdb_id_hint from nearest non-generic ancestor directory
    let need_title = parsed.title.trim().is_empty()
        || is_all_digits(parsed.title.trim())
        || is_generic_container_dir(parsed.title.trim());
    let need_year = parsed.year.is_none();
    let need_tmdb = parsed.tmdb_id_hint.is_none();

    if need_title || need_year || need_tmdb {
        let segments = ancestor_dir_segments(&clean_path, 5);
        for seg in segments {
            if is_season_directory_name(&seg) || is_generic_container_dir(&seg) {
                continue;
            }
            let dir_parsed = parse_media_filename(&seg);
            if parsed.tmdb_id_hint.is_none() && dir_parsed.tmdb_id_hint.is_some() {
                parsed.tmdb_id_hint = dir_parsed.tmdb_id_hint;
            }
            if parsed.year.is_none() && dir_parsed.year.is_some() {
                parsed.year = dir_parsed.year;
            }
            if (parsed.title.trim().is_empty()
                || is_all_digits(parsed.title.trim())
                || is_generic_container_dir(parsed.title.trim()))
                && !dir_parsed.title.trim().is_empty()
                && !is_all_digits(dir_parsed.title.trim())
            {
                parsed.title = dir_parsed.title.clone();
                if parsed.alternate_title.is_empty() && !dir_parsed.alternate_title.is_empty() {
                    parsed.alternate_title = dir_parsed.alternate_title;
                }
                break;
            }
        }
    }

    parsed
}

/// Enrich a parsed TV episode with parent directory season fallback, bare numeric episode
/// filenames (`Season 1/01.mp4`), miniseries `Part N`, trailing episode numbers, and ancestor show title.
pub fn apply_tv_path_context(mut parsed: ParsedMedia, file_path: &str) -> ParsedMedia {
    let mut clean_path = file_path.trim().replace('\\', "/");
    if clean_path.contains(" / ") {
        clean_path = clean_path.replace(" / ", " ");
    }
    let file_name = file_basename(&clean_path);
    let mut dir_season = None;
    if !parsed.season_explicit
        && !has_explicit_season_marker(file_name)
        && let Some(ds) = parse_season_from_path_dirs(&clean_path)
    {
        dir_season = Some(ds);
        parsed.season = Some(ds);
        parsed.season_explicit = true;
    }
    apply_bare_numeric_episode(&mut parsed, file_name, dir_season, dir_season.is_some());
    apply_tv_miniseries_part(&mut parsed, file_name);
    apply_trailing_tv_episode(&mut parsed, file_name);

    if (parsed.title.trim().is_empty() || is_all_digits(parsed.title.trim()))
        && let Some(dir_title) = extract_show_title_from_path_dirs(&clean_path)
    {
        parsed.title = dir_title;
    }
    if (parsed.season.is_some() || parsed.episode.is_some())
        && (parsed.kind.is_none() || parsed.kind == Some(MediaKind::Movie))
    {
        parsed.kind = Some(MediaKind::Tv);
    }
    parsed
}

/// Check if a directory name is a season folder (`Season 1`, `Season 0`, `S02`, `第2季`, `第三季`,
/// `Saison 4`, `시즌 2`, or suffixed forms like `Season 1 (2024)`, `Season 02 1080p`, `第1季 2160P`,
/// `S01 - BluRay`, `S02_Remux`).
pub fn is_season_directory_name(name: &str) -> bool {
    season_directory_number(name).is_some()
}

/// Parse season number from a season directory name, preserving `Some(0)` for Specials (`Season 0` / `第0季`)
/// and supporting harmless trailing suffixes (`Season 1 (2024)`, `Season 02 1080p`, `第1季 2160P`,
/// `S01 - BluRay`, `S02_Remux`).
pub fn season_directory_number(name: &str) -> Option<i32> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let norm = normalize_full_width_digits(trimmed);
    if let Some(caps) = re_season_dir_name().captures(&norm) {
        return caps[1].parse::<i32>().ok();
    }
    if let Some(caps) = re_cn_season_dir_name().captures(&norm) {
        return caps[1].parse::<i32>().ok();
    }
    if let Some(caps) = re_cn_num_season_dir_name().captures(&norm) {
        return parse_chinese_numeral(&caps[1]);
    }

    // Reject filenames/folders carrying explicit episode markers (e.g. `S01 - E01`, `S01 - 01`).
    if has_explicit_episode_marker(&norm) {
        return None;
    }
    if let Some(caps) = re_season_dir_prefix().captures(&norm)
        && let Ok(n) = caps[1].parse::<i32>()
        && is_season_dir_suffix(&caps[2])
    {
        return Some(n);
    }
    if let Some(caps) = re_cn_season_dir_prefix().captures(&norm)
        && let Ok(n) = caps[1].parse::<i32>()
        && is_season_dir_suffix(&caps[2])
    {
        return Some(n);
    }
    if let Some(caps) = re_cn_num_season_dir_prefix().captures(&norm)
        && let Some(n) = parse_chinese_numeral(&caps[1])
        && is_season_dir_suffix(&caps[2])
    {
        return Some(n);
    }
    None
}

fn is_season_dir_suffix(raw_suffix: &str) -> bool {
    let trimmed = raw_suffix.trim();
    if trimmed.is_empty() {
        return false;
    }
    if has_explicit_episode_marker(trimmed) {
        return false;
    }
    let mut cleaned = re_cjk_total_or_range_ep()
        .replace_all(trimmed, " ")
        .into_owned();
    cleaned = re_complete_season_pack()
        .replace_all(&cleaned, " ")
        .into_owned();
    cleaned = re_audio_channel().replace_all(&cleaned, " ").into_owned();
    cleaned = re_audio_channel_compact()
        .replace_all(&cleaned, " ")
        .into_owned();
    cleaned = re_color_bit_12().replace_all(&cleaned, " ").into_owned();
    cleaned = re_color_bit_10().replace_all(&cleaned, " ").into_owned();
    cleaned = re_color_bit_8().replace_all(&cleaned, " ").into_owned();
    cleaned = re_frame_rate().replace_all(&cleaned, " ").into_owned();
    cleaned = re_quality_token().replace_all(&cleaned, " ").into_owned();

    let norm = normalize_loose_separators(&cleaned);
    let tokens: Vec<&str> = norm
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | '+' | '&' | '|' | ',' | '~' | '～'))
        .map(trim_token_punct)
        .filter(|t| !t.is_empty())
        .collect();

    let max_year = Utc::now().year() + 2;
    let mut prev_part_label = false;
    for tok in tokens {
        let lower = tok.to_ascii_lowercase();
        let is_year = tok.len() == 4
            && tok.chars().all(|c| c.is_ascii_digit())
            && tok
                .parse::<i32>()
                .is_ok_and(|y| (1900..=max_year).contains(&y));
        if is_year {
            prev_part_label = false;
            continue;
        }
        if prev_part_label && tok.len() <= 2 && tok.chars().all(|c| c.is_ascii_digit()) {
            prev_part_label = false;
            continue;
        }
        if matches!(
            lower.as_str(),
            "part" | "pt" | "cour" | "vol" | "disc" | "disk" | "cd"
        ) {
            prev_part_label = true;
            continue;
        }
        prev_part_label = false;
        let allowed = is_technical_start_token(tok)
            || is_quality_or_codec_token(tok)
            || is_fansub_tail_token(tok)
            || is_subtitle_or_language_token(tok)
            || is_decorative_bracket_content(tok)
            || is_title_noise_token(tok)
            || matches!(
                lower.as_str(),
                "specials"
                    | "special"
                    | "sp"
                    | "ova"
                    | "oad"
                    | "extras"
                    | "extra"
                    | "bonus"
                    | "complete"
                    | "remastered"
                    | "extended"
                    | "uncut"
                    | "unrated"
                    | "hq"
                    | "3d"
                    | "dd"
                    | "ddp"
                    | "dts"
                    | "aac"
                    | "ac3"
                    | "eac3"
                    | "flac"
                    | "opus"
                    | "truehd"
                    | "atmos"
                    | "hmax"
                    | "dsnp"
                    | "atvp"
                    | "blu"
                    | "ray"
                    | "h"
                    | "x"
                    | "264"
                    | "265"
                    | "高码"
                    | "高码率"
                    | "原盘"
                    | "特典"
                    | "番外"
                    | "完结"
                    | "全集"
                    | "典藏版"
                    | "收藏版"
                    | "重制版"
                    | "加长版"
                    | "导演剪辑版"
            );
        if !allowed {
            return false;
        }
    }
    true
}

pub fn parse_season_from_path_dirs(clean_path: &str) -> Option<i32> {
    for seg in ancestor_dir_segments(clean_path, 4) {
        if let Some(n) = season_directory_number(&seg) {
            return Some(n);
        }
        let p = parse_media_filename(&seg);
        if p.season_explicit
            && let Some(s) = p.season
        {
            return Some(s);
        }
    }
    None
}

pub fn extract_show_title_from_path_dirs(clean_path: &str) -> Option<String> {
    for seg in ancestor_dir_segments(clean_path, 4) {
        if is_season_directory_name(&seg) || is_generic_container_dir(&seg) {
            continue;
        }
        let p = parse_media_filename(&seg);
        if !p.title.trim().is_empty() && !is_all_digits(p.title.trim()) {
            return Some(p.title);
        }
        let cleaned = normalize_separators(&remove_decorative_brackets(&strip_leading_noise(&seg)));
        if !cleaned.is_empty() && !is_all_digits(&cleaned) {
            return Some(cleaned);
        }
    }
    None
}

pub fn has_explicit_season_marker(name: &str) -> bool {
    let norm = normalize_full_width_digits(name);
    re_season_episode().is_match(&norm)
        || re_season_episode_no_e().is_match(&norm)
        || re_season_x_episode().is_match(&norm)
        || re_season_only().is_match(&norm)
        || re_ordinal_season().is_match(&norm)
        || re_cjk_season_episode().is_match(&norm)
        || re_cjk_season_episode_rev().is_match(&norm)
        || re_cjk_strict_season_only().is_match(&norm)
        || re_cjk_strict_num_season().is_match(&norm)
}

pub fn has_explicit_episode_marker(name: &str) -> bool {
    let norm = normalize_full_width_digits(name);
    if let Some(caps) = re_cjk_episode_range().captures(&norm) {
        let s = caps[1].parse::<i32>().unwrap_or(0);
        let e = caps[2].parse::<i32>().unwrap_or(0);
        if s > 0 && e > s && e - s <= 3 {
            return true;
        }
    }
    re_season_episode().is_match(&norm)
        || re_season_episode_no_e().is_match(&norm)
        || re_season_x_episode().is_match(&norm)
        || re_cjk_season_episode().is_match(&norm)
        || re_cjk_season_episode_rev().is_match(&norm)
        || find_explicit_episode(&norm).is_some()
        || re_cjk_episode().is_match(&norm)
        || re_cjk_num_episode().is_match(&norm)
        || re_cjk_period_num().is_match(&norm)
        || re_cjk_period_cn().is_match(&norm)
}

/// Convert full-width ASCII digits `０-９` to standard `0-9`.
pub fn normalize_full_width_digits(s: &str) -> String {
    if !s.chars().any(|c| ('０'..='９').contains(&c)) {
        return s.to_owned();
    }
    s.chars()
        .map(|c| {
            if ('０'..='９').contains(&c) {
                char::from_u32('0' as u32 + (c as u32 - '０' as u32)).unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

/// Parse Chinese numerals (`一`..`九十九`, `十`, `十二`, `二十四`, `两`/`兩`) into positive integers.
pub fn parse_chinese_numeral(raw: &str) -> Option<i32> {
    let chars: Vec<char> = raw.trim().chars().collect();
    if chars.is_empty() {
        return None;
    }
    if chars.len() == 1 {
        if chars[0] == '十' {
            return Some(10);
        }
        return chinese_digit(chars[0]);
    }
    if chars.len() == 2 && chars[0] == '十' {
        return chinese_digit(chars[1]).map(|d| 10 + d);
    }
    if chars.len() == 2 && chars[1] == '十' {
        return chinese_digit(chars[0]).map(|d| d * 10);
    }
    if chars.len() == 3 && chars[1] == '十' {
        let hi = chinese_digit(chars[0])?;
        let lo = chinese_digit(chars[2])?;
        return Some(hi * 10 + lo);
    }
    None
}

fn chinese_digit(c: char) -> Option<i32> {
    match c {
        '一' => Some(1),
        '二' | '两' | '兩' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    }
}

pub fn looks_like_media_path(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('\\')
        || trimmed.starts_with('/')
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
    {
        return true;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        return true;
    }
    let ext = lowercase_ext(trimmed);
    !ext.is_empty() && KNOWN_MEDIA_EXTS.contains(&ext.as_str())
}

pub fn is_cjk(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c)
        || ('\u{3400}'..='\u{4DBF}').contains(&c)
        || ('\u{F900}'..='\u{FAFF}').contains(&c)
        || ('\u{20000}'..='\u{2A6DF}').contains(&c)
        || ('\u{3040}'..='\u{309F}').contains(&c)
        || ('\u{30A0}'..='\u{30FF}').contains(&c)
        || ('\u{31F0}'..='\u{31FF}').contains(&c)
        || ('\u{AC00}'..='\u{D7AF}').contains(&c)
        || ('\u{1100}'..='\u{11FF}').contains(&c)
        || ('\u{3130}'..='\u{318F}').contains(&c)
}

pub fn contains_cjk(s: &str) -> bool {
    s.chars().any(is_cjk)
}

pub(crate) fn cjk_part_to_num(s: &str) -> i32 {
    match s.trim() {
        "上" | "前" | "前篇" | "前編" | "前部" => 1,
        "中" | "中篇" | "中編" | "中部" => 2,
        "下" | "后" | "後" | "后篇" | "後篇" | "后編" | "後編" | "后部" | "後部" => {
            3
        }
        _ => 0,
    }
}

pub(crate) fn parse_episode_part_number(s: &str) -> i32 {
    let trimmed = s.trim();
    if is_all_digits(trimmed) {
        return trimmed.parse::<i32>().unwrap_or(0);
    }
    let mut total = 0;
    let mut prev = 0;
    for ch in trimmed.chars().rev() {
        let v = match ch.to_ascii_lowercase() {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            'l' => 50,
            'c' => 100,
            'd' => 500,
            'm' => 1000,
            _ => return 0,
        };
        if v < prev {
            total -= v;
        } else {
            total += v;
            prev = v;
        }
    }
    total
}

// =============================================================================
// Internal Helpers
// =============================================================================

fn file_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    }
}

fn lowercase_ext(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn ancestor_dir_segments(clean_path: &str, max_depth: usize) -> Vec<String> {
    let norm = clean_path.trim().replace('\\', "/");
    let parts: Vec<&str> = norm
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if parts.len() <= 1 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for seg in parts[..parts.len() - 1].iter().rev().take(max_depth) {
        out.push((*seg).to_owned());
    }
    out
}

fn extract_tmdb_id_hint(s: &str) -> Option<i64> {
    let caps = re_tmdb_tag().captures(s)?;
    caps.get(1)
        .or_else(|| caps.get(2))
        .and_then(|m| m.as_str().parse::<i64>().ok())
        .filter(|&id| id > 0)
}

fn extract_bilingual_slash_titles(base: &str) -> (Option<String>, Option<String>) {
    let Some(slash_idx) = base.find(" / ") else {
        return (None, None);
    };
    let left = base[..slash_idx].trim();
    let right_full = base[slash_idx + 3..].trim();
    if left.is_empty() || right_full.is_empty() {
        return (None, None);
    }
    // Truncate right side at technical / year / episode boundary
    let right_prefix = title_prefix(right_full, extract_year(&normalize_separators(right_full)));
    if contains_cjk(left) && !contains_cjk(&right_prefix) && has_ascii_letter(&right_prefix) {
        return (Some(left.to_owned()), Some(right_prefix));
    }
    if !contains_cjk(left) && contains_cjk(&right_prefix) {
        return (Some(right_prefix), Some(left.to_owned()));
    }
    (None, None)
}

fn is_season_pack_name(base: &str) -> bool {
    if re_cjk_total_or_range_ep().is_match(base) || re_complete_season_pack().is_match(base) {
        return true;
    }
    if let Some(caps) = re_numeric_range().captures(base) {
        let a = caps[1].parse::<i32>().unwrap_or(0);
        let b = caps[2].parse::<i32>().unwrap_or(0);
        if a > 0 && b > a && b - a >= 4 && b <= 300 {
            return true;
        }
    }
    false
}

fn extract_year(clean: &str) -> Option<i32> {
    let max_year = Utc::now().year() + 2;
    let matches: Vec<_> = re_year().captures_iter(clean).collect();
    for caps in matches.into_iter().rev() {
        if let Ok(y) = caps[1].parse::<i32>()
            && (1900..=max_year).contains(&y)
            && let Some(m) = caps.get(0)
        {
            // Avoid consuming leading numeric titles like `2001 A Space Odyssey` when no year follows
            let before = clean[..m.start()].trim();
            if before.is_empty() {
                continue;
            }
            return Some(y);
        }
    }
    None
}

fn extract_explicit_season(base: &str) -> Option<i32> {
    if let Some(caps) = re_cjk_strict_season_only().captures(base)
        && let Ok(s) = caps[1].parse::<i32>()
    {
        return Some(s);
    }
    if let Some(caps) = re_cjk_strict_num_season().captures(base)
        && let Some(s) = parse_chinese_numeral(&caps[1])
    {
        return Some(s);
    }
    if let Some(caps) = re_ordinal_season().captures(base)
        && let Ok(s) = caps[1].parse::<i32>()
        && s > 0
    {
        return Some(s);
    }
    if let Some(caps) = re_season_only().captures(base)
        && let Ok(s) = caps[1].parse::<i32>()
    {
        return Some(s);
    }
    None
}

fn parse_arabic_or_cn(s: &str) -> Option<i32> {
    s.trim()
        .parse::<i32>()
        .ok()
        .or_else(|| parse_chinese_numeral(s))
}

/// Returns `(season, episode, season_explicit, is_anime_bracket)`.
fn extract_season_episode(base: &str) -> (Option<i32>, Option<i32>, bool, bool) {
    if let Some(caps) = re_season_episode().captures(base) {
        let s = caps[1].parse::<i32>().ok();
        let e = caps[2].parse::<i32>().ok();
        return (s, e, true, false);
    }
    if let Some(caps) = re_season_episode_no_e().captures(base) {
        let s = caps[1].parse::<i32>().ok();
        let e = caps[2].parse::<i32>().ok();
        return (s, e, true, false);
    }
    if let Some(caps) = re_season_x_episode().captures(base) {
        let s = caps[1].parse::<i32>().ok();
        let e = caps[2].parse::<i32>().ok();
        return (s, e, true, false);
    }
    if let Some(caps) = re_cjk_season_episode().captures(base) {
        let s = parse_arabic_or_cn(&caps[1]);
        let e = parse_arabic_or_cn(&caps[2]);
        if s.is_some() && e.is_some() {
            return (s, e, true, false);
        }
    }
    if let Some(caps) = re_cjk_season_episode_rev().captures(base) {
        let e = caps[1].parse::<i32>().ok();
        let s = caps[2].parse::<i32>().ok();
        return (s, e, true, false);
    }

    let mut explicit_season = extract_explicit_season(base);
    let mut episode: Option<i32> = None;
    let mut is_anime_bracket = false;

    if let Some((_, _, ep)) = find_explicit_episode(base) {
        episode = Some(ep);
    } else if let Some(caps) = re_cjk_episode_range().captures(base) {
        let start_ep = caps[1].parse::<i32>().unwrap_or(0);
        let end_ep = caps[2].parse::<i32>().unwrap_or(0);
        if start_ep > 0 && end_ep > start_ep && end_ep - start_ep <= 3 {
            episode = Some(start_ep);
        }
    } else if let Some(caps) = re_cjk_episode().captures(base) {
        episode = caps[1].parse::<i32>().ok();
    } else if let Some(caps) = re_cjk_num_episode().captures(base) {
        episode = parse_chinese_numeral(&caps[1]);
    } else if let Some(ep) = extract_standalone_cjk_episode(base) {
        episode = Some(ep);
    } else {
        // Strip broadcast dates before loose episode detection
        let no_date = re_air_date_sep().replace_all(base, " ");
        let no_date = re_air_date_cjk().replace_all(&no_date, " ");
        let no_date = re_air_date_8().replace_all(&no_date, " ");
        if let Some((ep, bracketed)) = extract_loose_episode_before_tech(&no_date) {
            episode = Some(ep);
            is_anime_bracket = bracketed;
        }
    }

    // Handle `第X期`: season when no explicit season & another episode exists (anime cour),
    // otherwise episode (variety show).
    if let Some((period_num, _)) = extract_cjk_period_number(base) {
        if explicit_season.is_none() && episode.is_some() {
            explicit_season = Some(period_num);
        } else if episode.is_none() {
            episode = Some(period_num);
        }
    }

    if let Some(ep) = episode {
        if let Some(s) = explicit_season {
            return (Some(s), Some(ep), true, is_anime_bracket);
        }
        return (Some(1), Some(ep), false, is_anime_bracket);
    }
    if let Some(s) = explicit_season {
        return (Some(s), None, true, false);
    }
    (None, None, false, false)
}

fn extract_standalone_cjk_episode(base: &str) -> Option<i32> {
    if !base.contains(['集', '话', '話']) {
        return None;
    }
    let cleaned = re_cjk_episode_range().replace_all(base, " ");
    let cleaned = re_cjk_total_or_range_ep().replace_all(&cleaned, " ");
    if let Some(caps) = re_cjk_bare_episode().captures(&cleaned)
        && let Ok(ep) = caps[1].parse::<i32>()
        && ep > 1
    {
        return Some(ep);
    }
    None
}

fn extract_cjk_period_number(base: &str) -> Option<(i32, (usize, usize))> {
    if let Some(caps) = re_cjk_period_num().captures(base)
        && let Ok(n) = caps[1].parse::<i32>()
        && n > 0
        && let Some(m) = caps.get(0)
    {
        return Some((n, (m.start(), m.end())));
    }
    if let Some(caps) = re_cjk_period_cn().captures(base)
        && let Some(n) = parse_chinese_numeral(&caps[1])
        && let Some(m) = caps.get(0)
    {
        return Some((n, (m.start(), m.end())));
    }
    None
}

fn extract_multi_episode_end(base: &str, start_ep: i32) -> Option<i32> {
    if start_ep <= 0 {
        return None;
    }
    let mut is_x_format = false;
    let loc = re_season_episode()
        .find(base)
        .map(|m| m.end())
        .or_else(|| {
            let m = re_season_x_episode().find(base);
            if m.is_some() {
                is_x_format = true;
            }
            m.map(|x| x.end())
        })
        .or_else(|| find_explicit_episode(base).map(|(_, end, _)| end));

    let Some(end_pos) = loc else {
        if let Some(caps) = re_cjk_episode_range().captures(base) {
            let s = caps[1].parse::<i32>().unwrap_or(0);
            let e = caps[2].parse::<i32>().unwrap_or(0);
            if s == start_ep && e > s && e - s <= 3 {
                return Some(e);
            }
        }
        return None;
    };

    let mut pos = end_pos;
    if pos > 0 && pos <= base.len() {
        let prev = base.as_bytes()[pos - 1];
        if matches!(prev, b'-' | b'~' | b'&' | b'+' | b'x' | b'X') {
            pos -= 1;
        }
    }
    let mut end_ep = start_ep;
    while pos < base.len() {
        let slice = &base[pos..];
        let cap = re_multi_episode_tail().captures(slice).or_else(|| {
            if is_x_format {
                re_multi_episode_x_tail().captures(slice)
            } else {
                re_multi_episode_bare_tail().captures(slice)
            }
        });
        let Some(caps) = cap else {
            break;
        };
        let Some(num_m) = caps.get(1) else {
            break;
        };
        let Ok(next_ep) = num_m.as_str().parse::<i32>() else {
            break;
        };
        if next_ep <= end_ep || next_ep > start_ep + 4 {
            break;
        }
        end_ep = next_ep;
        pos += num_m.end();
    }
    (end_ep > start_ep).then_some(end_ep)
}

fn extract_loose_episode_before_tech(base: &str) -> Option<(i32, bool)> {
    let masked = re_numeric_range().replace_all(base, " RANGE ");
    if let Some(ep) = extract_bracketed_anime_episode(&masked) {
        return Some((ep, true));
    }
    let norm = normalize_loose_separators(&masked);
    let fields: Vec<&str> = norm.split_whitespace().collect();
    if fields.len() < 3 {
        return None;
    }
    for i in 1..fields.len() - 1 {
        let raw = trim_token_punct(fields[i]);
        let Some((ep, is_variant)) = parse_loose_episode_token(raw, false) else {
            continue;
        };
        if is_technical_number_prefix(fields[i - 1]) || is_numeric_unit_token(fields[i + 1]) {
            continue;
        }
        let prefix = fields[..i].join(" ");
        let mut tech_idx = i + 1;
        while tech_idx < fields.len() && is_episode_end_token(fields[tech_idx]) {
            tech_idx += 1;
        }
        if tech_idx >= fields.len() || !is_technical_start_token(fields[tech_idx]) {
            continue;
        }
        if !is_variant && !contains_cjk(&prefix) && count_latin_title_words(&prefix) < 2 {
            continue;
        }
        if is_variant && !contains_cjk(&prefix) && count_latin_title_words(&prefix) < 1 {
            continue;
        }
        return Some((ep, false));
    }
    None
}

fn extract_bracketed_anime_episode(base: &str) -> Option<i32> {
    for m in re_bracket().find_iter(base) {
        let prefix = base[..m.start()].trim();
        if prefix.is_empty() {
            continue;
        }
        let inner = m
            .as_str()
            .trim_matches(|c| matches!(c, '[' | ']' | '(' | ')' | '（' | '）' | '【' | '】'))
            .trim();
        let Some((ep, _)) = parse_loose_episode_token(inner, true) else {
            continue;
        };
        if !contains_cjk(prefix) && count_latin_title_words(prefix) < 1 {
            continue;
        }
        let rest = base[m.end()..].trim();
        if rest.is_empty() {
            // Standalone `[Title][01]` at end of filename!
            return Some(ep);
        }
        let norm_rest = normalize_loose_separators(rest);
        let rest_fields: Vec<&str> = norm_rest.split_whitespace().collect();
        if rest_fields.is_empty() {
            continue;
        }
        let mut tech_idx = 0;
        while tech_idx < rest_fields.len() && is_episode_end_token(rest_fields[tech_idx]) {
            tech_idx += 1;
        }
        if tech_idx >= rest_fields.len() {
            return Some(ep);
        }
        let next_bracketed = rest.starts_with(['[', '【', '(', '（']);
        let tok = trim_token_punct(rest_fields[tech_idx]);
        if is_numeric_unit_token(tok) && !(next_bracketed && tok.eq_ignore_ascii_case("gb")) {
            continue;
        }
        if is_technical_start_token(rest_fields[tech_idx])
            || is_fansub_tail_token(rest_fields[tech_idx])
            || (tech_idx + 1 < rest_fields.len()
                && (is_technical_start_token(rest_fields[tech_idx + 1])
                    || is_fansub_tail_token(rest_fields[tech_idx + 1])))
        {
            return Some(ep);
        }
    }
    None
}

fn parse_loose_episode_token(token: &str, bracketed: bool) -> Option<(i32, bool)> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    let caps = re_bracket_episode_token().captures(trimmed)?;
    let num_str = &caps[1];
    let has_suffix = trimmed.len() > num_str.len();
    if !bracketed && num_str.len() == 3 && num_str.starts_with('0') {
        return None;
    }
    let ep = num_str.parse::<i32>().ok()?;
    if ep <= 0 {
        return None;
    }
    if !bracketed && ep > 200 {
        return None;
    }
    if bracketed && (ep > 999 || matches!(ep, 264 | 265 | 480 | 720)) {
        return None;
    }
    Some((ep, has_suffix))
}

fn parse_bare_numeric_episode(file_name: &str) -> Option<i32> {
    let ext = lowercase_ext(file_name);
    let stem = if !ext.is_empty() && KNOWN_MEDIA_EXTS.contains(&ext.as_str()) {
        &file_name[..file_name.len() - ext.len()]
    } else {
        file_name
    }
    .trim();
    if let Some(caps) = re_bare_numeric_ep().captures(stem) {
        let ep = caps[1].parse::<i32>().ok()?;
        if ep > 0 && ep <= 999 && !matches!(ep, 480 | 720) {
            return Some(ep);
        }
        return None;
    }
    if let Some(caps) = re_leading_numeric_before_tech().captures(stem) {
        let ep = caps[1].parse::<i32>().ok()?;
        if ep > 0 && ep <= 999 && !matches!(ep, 264 | 265 | 480 | 720) {
            let norm = normalize_loose_separators(&caps[2]);
            if let Some(first) = norm.split_whitespace().next()
                && (is_technical_start_token(first) || is_quality_or_codec_token(first))
            {
                return Some(ep);
            }
        }
    }
    None
}

pub(crate) fn apply_bare_numeric_episode(
    parsed: &mut ParsedMedia,
    file_name: &str,
    fallback_season: Option<i32>,
    mark_season_explicit: bool,
) {
    if parsed.episode.unwrap_or(0) != 0
        || should_skip_episode(parsed)
        || parsed.air_date.is_some()
        || parsed.content_kind == CONTENT_KIND_PILOT
    {
        return;
    }
    let Some(ep) = parse_bare_numeric_episode(file_name) else {
        return;
    };
    parsed.episode = Some(ep);
    if parsed.season.unwrap_or(0) <= 0 {
        if let Some(fs) = fallback_season {
            parsed.season = Some(fs);
            if mark_season_explicit {
                parsed.season_explicit = true;
            }
        } else {
            parsed.season = Some(1);
        }
    }
    if parsed.content_kind.is_empty() {
        parsed.content_kind = CONTENT_KIND_MAIN.to_owned();
    }
    if let Some(caps) = re_versioned_ep().captures(parsed.title.trim())
        && caps[1].parse::<i32>().ok() == Some(ep)
    {
        parsed.title.clear();
    }
}

pub(crate) fn apply_tv_miniseries_part(parsed: &mut ParsedMedia, file_name: &str) {
    if parsed.episode.unwrap_or(0) != 0
        || should_skip_episode(parsed)
        || parsed.air_date.is_some()
        || parsed.content_kind == CONTENT_KIND_PILOT
    {
        return;
    }
    let ext = lowercase_ext(file_name);
    let stem = strip_ext_case_insensitive(file_name, &ext).trim();
    let Some(caps) = re_miniseries_part().captures(stem) else {
        return;
    };
    let num = parse_episode_part_number(&caps[1]);
    if num <= 0 || num > 30 {
        return;
    }
    parsed.episode = Some(num);
    if parsed.season.unwrap_or(0) <= 0 {
        parsed.season = Some(1);
    }
    if parsed.content_kind.is_empty() {
        parsed.content_kind = CONTENT_KIND_MAIN.to_owned();
    }
    parsed.movie_part.clear();
    if let Some(m) = caps.get(0)
        && m.start() > 0
        && let Some(clean_t) = extract_primary_title(&stem[..m.start()], parsed.year)
    {
        parsed.title = clean_t;
    }
}

pub(crate) fn apply_trailing_tv_episode(parsed: &mut ParsedMedia, file_name: &str) {
    if parsed.episode.unwrap_or(0) != 0
        || should_skip_episode(parsed)
        || parsed.air_date.is_some()
        || parsed.content_kind == CONTENT_KIND_PILOT
    {
        return;
    }
    let ext = lowercase_ext(file_name);
    let stem = strip_ext_case_insensitive(file_name, &ext).trim();
    if re_cjk_total_or_range_ep().is_match(stem)
        || re_cjk_episode_range().is_match(stem)
        || re_numeric_range().is_match(stem)
        || re_complete_season_pack().is_match(stem)
    {
        return;
    }
    let Some(caps) = re_trailing_tv_ep().captures(stem) else {
        return;
    };
    let Ok(ep) = caps[1].parse::<i32>() else {
        return;
    };
    if ep <= 0 || ep > 300 || matches!(ep, 264 | 265) {
        return;
    }
    let Some(m) = caps.get(0) else {
        return;
    };
    let prefix = stem[..m.start()].trim();
    if prefix.is_empty() || (!contains_cjk(prefix) && count_latin_title_words(prefix) < 1) {
        return;
    }
    let norm = normalize_loose_separators(prefix);
    if let Some(last) = norm.split_whitespace().last()
        && is_technical_number_prefix(last)
    {
        return;
    }
    parsed.episode = Some(ep);
    if parsed.season.unwrap_or(0) <= 0 {
        parsed.season = Some(1);
    }
    if parsed.content_kind.is_empty() {
        parsed.content_kind = CONTENT_KIND_MAIN.to_owned();
    }
    if !parsed.title.is_empty() {
        parsed.title = strip_parsed_episode_from_title(&parsed.title, ep);
    }
}

fn is_valid_calendar_date(year: i32, month: u32, day: u32) -> bool {
    let max_year = Utc::now().year() + 2;
    if year < 1990 || year > max_year {
        return false;
    }
    NaiveDate::from_ymd_opt(year, month, day).is_some()
}

fn is_valid_air_date_right_boundary(rest: &str) -> bool {
    let Some(ch) = rest.chars().next() else {
        return true;
    };
    matches!(
        ch,
        ' ' | '\t'
            | '.'
            | '_'
            | '-'
            | ']'
            | ')'
            | '）'
            | '】'
            | '('
            | '（'
            | '['
            | '【'
            | '上'
            | '中'
            | '下'
            | '+'
            | '＋'
            | '&'
            | '/'
            | '|'
    )
}

fn extract_air_date(
    base: &str,
    has_ep_hint: bool,
) -> (Option<String>, i32, Option<(usize, usize)>) {
    if let Some(caps) = re_air_date_sep().captures(base) {
        let y = caps[1].parse::<i32>().unwrap_or(0);
        let m = caps[2].parse::<u32>().unwrap_or(0);
        let d = caps[3].parse::<u32>().unwrap_or(0);
        if is_valid_calendar_date(y, m, d) {
            let loc = (caps.get(1).unwrap().start(), caps.get(0).unwrap().end());
            return (Some(format!("{y:04}-{m:02}-{d:02}")), y, Some(loc));
        }
    }
    if let Some(caps) = re_air_date_cjk().captures(base) {
        let y = caps[1].parse::<i32>().unwrap_or(0);
        let m = caps[2].parse::<u32>().unwrap_or(0);
        let d = caps[3].parse::<u32>().unwrap_or(0);
        if is_valid_calendar_date(y, m, d) {
            let loc = (caps.get(1).unwrap().start(), caps.get(0).unwrap().end());
            return (Some(format!("{y:04}-{m:02}-{d:02}")), y, Some(loc));
        }
    }
    for caps in re_air_date_8().captures_iter(base) {
        let full = caps.get(0).unwrap();
        if !is_valid_air_date_right_boundary(&base[full.end()..]) {
            continue;
        }
        let y = caps[1].parse::<i32>().unwrap_or(0);
        let m = caps[2].parse::<u32>().unwrap_or(0);
        let d = caps[3].parse::<u32>().unwrap_or(0);
        if is_valid_calendar_date(y, m, d) {
            let loc = (caps.get(1).unwrap().start(), full.end());
            return (Some(format!("{y:04}-{m:02}-{d:02}")), y, Some(loc));
        }
    }
    if has_ep_hint && let Some(caps) = re_air_date_6().captures(base) {
        let yy = caps[1].parse::<i32>().unwrap_or(0);
        let m = caps[2].parse::<u32>().unwrap_or(0);
        let d = caps[3].parse::<u32>().unwrap_or(0);
        let y = 2000 + yy;
        if is_valid_calendar_date(y, m, d) {
            let loc = (caps.get(1).unwrap().start(), caps.get(3).unwrap().end());
            return (Some(format!("{y:04}-{m:02}-{d:02}")), y, Some(loc));
        }
    }
    (None, 0, None)
}

fn find_episode_anchor_end(base: &str, air_date_loc: Option<(usize, usize)>) -> Option<usize> {
    for re in [
        re_season_episode(),
        re_season_episode_no_e(),
        re_season_x_episode(),
    ] {
        if let Some(m) = re.find(base) {
            return Some(m.end());
        }
    }
    if let Some((_, end, _)) = find_explicit_episode(base) {
        return Some(end);
    }
    for re in [
        re_cjk_episode_range(),
        re_cjk_episode(),
        re_cjk_num_episode(),
    ] {
        if let Some(m) = re.find(base) {
            return Some(m.end());
        }
    }
    if let Some((_, (_, end))) = extract_cjk_period_number(base) {
        return Some(end);
    }
    air_date_loc.map(|(_, end)| end)
}

fn normalize_variant_label(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    match s.to_lowercase().as_str() {
        "加更版" | "加更" => "加更".to_owned(),
        "纯享版" | "纯享" => "纯享".to_owned(),
        "会员版" | "尊享版" | "会员专享" | "svip尊享" | "vip尊享" | "尊享加长版" => {
            "会员版".to_owned()
        }
        "会员plus" | "会员加更" => "会员Plus".to_owned(),
        "陪看版" | "陪看" => "陪看".to_owned(),
        "番外篇" | "番外" => "番外".to_owned(),
        "未播花絮" | "未播片段" | "未播" => "未播".to_owned(),
        "单人cut" => "单人CUT".to_owned(),
        "plus" => "Plus".to_owned(),
        "vip" => "VIP".to_owned(),
        "svip" => "SVIP".to_owned(),
        "pure" | "pure cut" | "pure.cut" | "pure-cut" | "pure_cut" => "纯享".to_owned(),
        "stage cut" | "stage.cut" | "stage-cut" | "stage_cut" => "舞台纯享".to_owned(),
        "focus cam" | "focus.cam" | "focus-cam" | "focus_cam" | "fan cam" | "fan.cam"
        | "fan-cam" | "fan_cam" | "fancam" | "solo cam" | "solo.cam" | "solo-cam" | "solo_cam"
        | "vertical cam" | "vertical.cam" | "vertical-cam" | "vertical_cam" => "直拍".to_owned(),
        "aftershow" | "after show" | "after.show" | "after-show" | "after_show" => {
            "AfterShow".to_owned()
        }
        "behindthescenes" | "behind the scenes" | "behind.the.scenes" | "behind-the-scenes"
        | "behind_the_scenes" => "花絮".to_owned(),
        "pilot" | "prologue" => "先导片".to_owned(),
        _ => s.to_owned(),
    }
}

fn extract_episode_suffix(base: &str) -> (String, String, i32) {
    let loc = re_season_episode()
        .find(base)
        .or_else(|| re_season_episode_no_e().find(base));
    if let Some(m) = loc {
        let tail = &base[m.end()..];
        if let Some(caps) = re_episode_suffix().captures(tail) {
            let num = parse_episode_part_number(&caps[2]);
            if num > 0 {
                return (
                    normalize_episode_suffix(&caps[1], &caps[2]),
                    caps[1].to_ascii_lowercase(),
                    num,
                );
            }
        }
    }
    (String::new(), String::new(), 0)
}

fn normalize_episode_suffix(kind: &str, number: &str) -> String {
    let prefix = match kind.to_ascii_lowercase().as_str() {
        "part" => "Part",
        "cd" => "CD",
        "disc" | "disk" => "Disc",
        "extra" => "Extra",
        "special" => "Special",
        "bonus" => "Bonus",
        _ => kind,
    };
    format!("{prefix}{}", number.to_ascii_uppercase())
}

fn extract_variety_markers(
    base: &str,
    parsed: &mut ParsedMedia,
    air_date_loc: Option<(usize, usize)>,
) {
    if re_hard_skip_sample().is_match(base) {
        parsed.content_kind = CONTENT_KIND_SAMPLE.to_owned();
        parsed.episode_part = "sample".to_owned();
        return;
    }
    let has_tv_context = parsed.season.unwrap_or(0) > 0
        || parsed.episode.unwrap_or(0) > 0
        || parsed.air_date.is_some()
        || has_explicit_episode_marker(base)
        || has_explicit_season_marker(base);

    if parsed.episode.unwrap_or(0) == 0
        && parsed.air_date.is_none()
        && re_complete_season_pack().is_match(base)
    {
        if has_tv_context {
            parsed.content_kind = CONTENT_KIND_MAIN.to_owned();
        }
        return;
    }

    // 1. Classic SxxExx Part/Extra/Special/Bonus suffix
    if parsed.season.unwrap_or(0) > 0 {
        let (suffix, part, num) = extract_episode_suffix(base);
        if !part.is_empty() {
            parsed.episode_suffix = suffix.clone();
            parsed.episode_part = part.clone();
            parsed.episode_part_num = num;
            match part.as_str() {
                "extra" | "special" | "bonus" => {
                    parsed.content_kind = CONTENT_KIND_EXTRA.to_owned();
                    parsed.variant_label = suffix;
                }
                "part" => {
                    parsed.content_kind = CONTENT_KIND_MAIN.to_owned();
                }
                _ => {}
            }
        }
    }

    // 2. Pilot / E00
    let pilot_cap = re_pilot_keyword().captures(base);
    let pilot_end = pilot_cap.as_ref().and_then(|c| c.get(0)).map(|m| m.end());
    if let Some(caps) = pilot_cap {
        let label = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        if parsed.content_kind != CONTENT_KIND_EXTRA {
            parsed.content_kind = CONTENT_KIND_PILOT.to_owned();
            parsed.variant_label = normalize_variant_label(label);
        }
    } else if parsed.episode == Some(0)
        && (parsed.season_explicit || has_explicit_episode_marker(base))
        && parsed.season.unwrap_or(0) > 0
        && parsed.content_kind.is_empty()
    {
        parsed.content_kind = CONTENT_KIND_PILOT.to_owned();
        if parsed.variant_label.is_empty() {
            parsed.variant_label = "先导片".to_owned();
        }
    }

    // 3. CJK / Latin variety variants, half-episodes, OVA/OAD/SP
    if parsed.content_kind != CONTENT_KIND_EXTRA {
        if let Some(caps) = re_cjk_variant().captures(base) {
            parsed.content_kind = CONTENT_KIND_EXTRA.to_owned();
            parsed.episode_part = "extra".to_owned();
            parsed.variant_label = normalize_variant_label(&caps[1]);
        } else if parsed.episode.unwrap_or(0) == 0
            && !has_explicit_episode_marker(base)
            && let Some(caps) = re_half_ep_marker().captures(base)
            && let Ok(ep) = caps[1].parse::<i32>()
            && ep > 0
            && ep < 1000
        {
            if parsed.season.unwrap_or(0) <= 0 {
                parsed.season = Some(1);
            }
            parsed.episode = Some(ep);
            parsed.content_kind = CONTENT_KIND_EXTRA.to_owned();
            parsed.episode_part = "special".to_owned();
            parsed.variant_label = format!("SP{ep}.5");
        } else if parsed.episode.unwrap_or(0) == 0
            && !has_explicit_episode_marker(base)
            && let Some(caps) = re_ova_oad().captures(base)
        {
            let (kind_raw, num_raw) = if let Some(m) = caps.get(1) {
                (
                    m.as_str().to_ascii_uppercase(),
                    caps.get(2).map(|n| n.as_str()).unwrap_or(""),
                )
            } else {
                (
                    caps.get(3)
                        .map(|m| m.as_str().to_ascii_uppercase())
                        .unwrap_or_default(),
                    caps.get(4).map(|n| n.as_str()).unwrap_or(""),
                )
            };
            parsed.content_kind = CONTENT_KIND_EXTRA.to_owned();
            parsed.episode_part = "special".to_owned();
            if let Ok(n) = num_raw.parse::<i32>()
                && n > 0
            {
                parsed.episode_part_num = n;
                parsed.episode_suffix = format!("{kind_raw}{n:02}");
                parsed.variant_label = parsed.episode_suffix.clone();
            } else {
                parsed.variant_label = kind_raw;
            }
        } else if parsed.episode.unwrap_or(0) == 0
            && !has_explicit_episode_marker(base)
            && let Some(caps) = re_standalone_sp().captures(base)
            && let Some(m) = caps.get(0)
            && !remove_decorative_brackets(&base[..m.start()])
                .trim()
                .is_empty()
        {
            parsed.content_kind = CONTENT_KIND_EXTRA.to_owned();
            parsed.episode_part = "special".to_owned();
            parsed.variant_label = "SP".to_owned();
        } else if has_tv_context && let Some(caps) = re_latin_variant().captures(base) {
            if let Some(km) = caps.get(1) {
                let kind_lc = km.as_str().to_ascii_lowercase();
                if !(kind_lc == "sp" && parsed.content_kind == CONTENT_KIND_PILOT) {
                    let num_str = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    parsed.content_kind = CONTENT_KIND_EXTRA.to_owned();
                    parsed.episode_part = if kind_lc == "sp" {
                        "special".to_owned()
                    } else {
                        kind_lc.clone()
                    };
                    let n = parse_episode_part_number(num_str);
                    if n > 0 {
                        parsed.episode_part_num = n;
                        parsed.episode_suffix = if kind_lc == "sp" {
                            format!("SP{n:02}")
                        } else {
                            normalize_episode_suffix(&kind_lc, num_str)
                        };
                        parsed.variant_label = parsed.episode_suffix.clone();
                    } else if kind_lc == "sp" {
                        parsed.variant_label = "SP".to_owned();
                    } else {
                        let mut chars = kind_lc.chars();
                        if let Some(first) = chars.next() {
                            parsed.variant_label =
                                format!("{}{}", first.to_ascii_uppercase(), chars.as_str());
                        }
                    }
                }
            } else if let Some(vm) = caps.get(3) {
                parsed.content_kind = CONTENT_KIND_EXTRA.to_owned();
                parsed.episode_part = "extra".to_owned();
                parsed.variant_label = normalize_variant_label(vm.as_str());
            }
        }
    }

    // 4. Flexible episode part number (`上/中/下`, `a/b/c`, `-1/-2`, `Part/Pt/P1`)
    if parsed.episode_part_num == 0
        || (parsed.episode_part != "part" && parsed.content_kind != CONTENT_KIND_EXTRA)
    {
        let part_num = extract_flexible_part_number(base, air_date_loc, pilot_end, has_tv_context);
        if part_num > 0 {
            parsed.episode_part_num = part_num;
            if parsed.content_kind != CONTENT_KIND_EXTRA {
                parsed.episode_part = "part".to_owned();
                parsed.episode_suffix = format!("Part{part_num}");
                if parsed.content_kind.is_empty() {
                    parsed.content_kind = CONTENT_KIND_MAIN.to_owned();
                }
            }
        }
    }

    if parsed.content_kind.is_empty() && has_tv_context {
        parsed.content_kind = CONTENT_KIND_MAIN.to_owned();
    }
}

fn extract_flexible_part_number(
    base: &str,
    air_date_loc: Option<(usize, usize)>,
    pilot_end: Option<usize>,
    has_tv_context: bool,
) -> i32 {
    let anchor_end = find_episode_anchor_end(base, air_date_loc);
    if let Some(end) = anchor_end
        && end <= base.len()
    {
        let tail = &base[end..];
        if let Some(caps) = re_adjacent_alpha_part().captures(tail)
            && let Some(ch) = caps[1].chars().next()
        {
            let lc = ch.to_ascii_lowercase();
            if ('a'..='f').contains(&lc) {
                return (lc as u8 - b'a') as i32 + 1;
            }
        }
        if let Some(caps) = re_adjacent_sub_num_part().captures(tail) {
            let sep = &caps[1];
            let n = caps[2].parse::<i32>().unwrap_or(0);
            let after_tail = tail[caps.get(0).unwrap().end()..].to_ascii_lowercase();
            if !(sep == "." && (after_tail.starts_with('0') || after_tail.starts_with('1')))
                && !after_tail.starts_with("bit")
                && !after_tail.starts_with("fps")
            {
                return n;
            }
        }
        if let Some(caps) = re_adjacent_cjk_part().captures(tail) {
            let n = cjk_part_to_num(&caps[1]);
            if n > 0 {
                return n;
            }
        }
    }

    if let Some(pend) = pilot_end
        && pend <= base.len()
        && let Some(caps) = re_adjacent_cjk_part().captures(&base[pend..])
    {
        let n = cjk_part_to_num(&caps[1]);
        if n > 0 {
            return n;
        }
    }

    if has_tv_context && let Some(caps) = re_bracket_cjk_part().captures(base) {
        let n = cjk_part_to_num(&caps[1]);
        if n > 0 {
            return n;
        }
    }

    let search_start = anchor_end.or(pilot_end);
    if let Some(start) = search_start
        && start < base.len()
    {
        let tail = &base[start..];
        if let Some(caps) = re_any_part_token().captures(tail) {
            if let Some(m) = caps.get(2) {
                let n = parse_episode_part_number(m.as_str());
                if n > 0 {
                    return n;
                }
            }
            if let Some(m) = caps.get(4)
                && let Ok(n) = m.as_str().parse::<i32>()
                && n > 0
            {
                return n;
            }
        }
        if let Some(caps) = re_isolated_cjk_part().captures(tail) {
            let n = cjk_part_to_num(&caps[1]);
            if n > 0 {
                return n;
            }
        }
    }

    0
}

// =============================================================================
// Title Extraction & Noise Stripping
// =============================================================================

fn extract_title(base: &str, clean: &str, _season: i32, episode: i32, year: Option<i32>) -> String {
    if let Some(primary) = extract_primary_title(base, year) {
        return strip_parsed_episode_from_title(&primary, episode);
    }

    let stripped = re_bracket().replace_all(clean, |caps: &regex::Captures<'_>| {
        let m = caps.get(0).map(|x| x.as_str()).unwrap_or("");
        let inner =
            m.trim_matches(|c| matches!(c, '[' | ']' | '(' | ')' | '（' | '）' | '【' | '】'));
        if contains_cjk(inner) && !is_decorative_bracket_content(inner) {
            format!(" {inner} ")
        } else {
            " ".to_owned()
        }
    });
    let stripped = re_quality_token().replace_all(&stripped, " ");
    let stripped = re_season_episode().replace_all(&stripped, |caps: &regex::Captures<'_>| {
        let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        match full.chars().next() {
            Some(c)
                if !matches!(
                    c,
                    's' | 'S' | ' ' | '.' | '_' | '-' | '[' | '(' | '（' | '【'
                ) =>
            {
                format!("{c} ")
            }
            _ => " ".to_owned(),
        }
    });
    let stripped = re_season_only().replace_all(&stripped, " ");
    let stripped = re_cjk_season_episode().replace_all(&stripped, " ");
    let stripped = re_cjk_episode().replace_all(&stripped, " ");
    let stripped = re_cjk_num_episode().replace_all(&stripped, " ");
    let stripped = re_cjk_strict_season_only().replace_all(&stripped, " ");
    let stripped = re_cjk_strict_num_season().replace_all(&stripped, " ");
    let mut title = clean_title(&stripped);
    if let Some(y) = year {
        title = clean_title(&title.replace(&y.to_string(), " "));
    }
    strip_parsed_episode_from_title(&title, episode)
}

const SENTINEL_DOT: char = '\u{E001}';
const SENTINEL_HYPHEN: char = '\u{E002}';
const SENTINEL_BANG: char = '\u{E003}';

fn protect_special_title_tokens(prefix: &str, base: &str) -> String {
    let mut s = prefix.to_owned();

    // 1. Preserve dotted acronyms like `S.H.I.E.L.D.` / `U.N.C.L.E.` (including when the trailing
    //    dot was consumed by `.S07E12`, or when followed immediately by `.Word`).
    s = re_dotted_acronym()
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let pre = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let body = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let trail_dot = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let tail_letters = caps.get(4).map(|m| m.as_str()).unwrap_or("");

            if tail_letters.is_empty() {
                // Entire `body` is the acronym (e.g. `S.H.I.E.L.D` or `S.H.I.E.L.D.`).
                let protected = body.replace('.', &SENTINEL_DOT.to_string());
                if trail_dot.is_empty() {
                    format!("{pre}{protected}{SENTINEL_DOT}")
                } else {
                    format!("{pre}{protected}{SENTINEL_DOT} ")
                }
            } else if trail_dot.is_empty() {
                // Greedy match ate the first letter of a following word (e.g. `S.H.I.E.L.D.Agents`
                // matched `body = "S.H.I.E.L.D.A"`, `tail_letters = "gents"`).
                // Peel back that last letter + check that at least 3 dotted letters remain.
                let prefix_acr = &body[..body.len() - 1];
                let first_letter = &body[body.len() - 1..];
                if prefix_acr.matches('.').count() >= 3 {
                    let protected = prefix_acr.replace('.', &SENTINEL_DOT.to_string());
                    format!("{pre}{protected} {first_letter}{tail_letters}")
                } else {
                    full.to_owned()
                }
            } else {
                // `body.` followed immediately by letters (e.g. `S.H.I.E.L.D.Agents`).
                let protected = body.replace('.', &SENTINEL_DOT.to_string());
                format!("{pre}{protected}{SENTINEL_DOT} {tail_letters}")
            }
        })
        .into_owned();

    // 2. Preserve title honorific abbreviations like `Mr.`, `Mrs.`, `Ms.`, `Dr.`, `St.`, `Prof.`, `Jr.`, `Sr.`.
    s = re_honorific_abbr()
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let pre = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let abbr = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            format!("{pre}{abbr}{SENTINEL_DOT} ")
        })
        .into_owned();

    // 3. Preserve single-letter hyphenated words (`WALL-E`, `K-ON!`, `X-Men`, `V-Wars`).
    s = re_single_letter_hyphen_word()
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let pre = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let word = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let post = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            format!(
                "{pre}{}{post}",
                word.replace('-', &SENTINEL_HYPHEN.to_string())
            )
        })
        .into_owned();

    // 4. Preserve multi-letter tight hyphenated title words (`Spider-Man`, `Spider-Verse`, `Nine-Nine`,
    //    `Ant-Man`, `Shang-Chi`) when hyphens are not acting as the filename's global word separator.
    let base_uses_other_sep = base.contains([' ', '.', '_']);
    let single_standalone_hyphen =
        !base_uses_other_sep && prefix.trim() == base.trim() && prefix.matches('-').count() == 1;
    if base_uses_other_sep || single_standalone_hyphen {
        s = re_multi_letter_hyphen_word()
            .replace_all(&s, |caps: &regex::Captures<'_>| {
                let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
                let pre = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let word = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let post = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                if is_quality_or_codec_token(word)
                    || is_title_noise_token(word)
                    || re_quality_token().is_match(word)
                {
                    return full.to_owned();
                }
                format!(
                    "{pre}{}{post}",
                    word.replace('-', &SENTINEL_HYPHEN.to_string())
                )
            })
            .into_owned();
    }

    // 5. Preserve trailing exclamation marks on non-noise ASCII/hyphenated title words (`K-ON!`, `Haikyu!!`).
    s = re_ascii_word_bang()
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let pre = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let word = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let bangs = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let post = caps.get(4).map(|m| m.as_str()).unwrap_or("");
            let restored = restore_special_title_tokens(word);
            if is_quality_or_codec_token(&restored) || is_title_noise_token(&restored) {
                return full.to_owned();
            }
            let protected_bangs: String = bangs.chars().map(|_| SENTINEL_BANG).collect();
            format!("{pre}{word}{protected_bangs}{post}")
        })
        .into_owned();

    s
}

fn restore_special_title_tokens(s: &str) -> String {
    if !s.contains([SENTINEL_DOT, SENTINEL_HYPHEN, SENTINEL_BANG]) {
        return s.to_owned();
    }
    s.replace(SENTINEL_DOT, ".")
        .replace(SENTINEL_HYPHEN, "-")
        .replace(SENTINEL_BANG, "!")
}

fn extract_primary_title(base: &str, year: Option<i32>) -> Option<String> {
    let prefix = title_prefix(base, year);
    let prefix = strip_leading_noise(&prefix);
    if let Some(book) = extract_leading_book_title(&prefix) {
        return Some(book);
    }

    let prefix = remove_decorative_brackets(&prefix);
    let trimmed_raw = prefix.trim().trim_matches(|c| matches!(c, '.' | '_' | ' '));
    if re_hyphen_numeric_title().is_match(trimmed_raw) {
        return Some(trimmed_raw.to_owned());
    }

    let protected = protect_special_title_tokens(&prefix, base);
    let norm = normalize_separators(&protected);
    let norm = strip_leading_noise(&norm);
    let norm = remove_noise_words_from_title(&norm);
    let norm = strip_leading_title_labels(&norm);

    if let Some(t) = leading_numeric_title(&norm, year) {
        return Some(restore_special_title_tokens(&t));
    }
    if let Some(t) = leading_cjk_title(&norm) {
        return Some(restore_special_title_tokens(&t));
    }
    if let Some(t) = leading_latin_title(&norm) {
        return Some(restore_special_title_tokens(&t));
    }
    if let Some(t) = leading_unicode_title(&norm) {
        return Some(restore_special_title_tokens(&t));
    }
    None
}

fn title_prefix(base: &str, year: Option<i32>) -> String {
    let base = strip_leading_prefix_tags(base);
    let mut cut = base.len();
    if let Some(m) = re_season_episode().find(&base) {
        let start = match m.as_str().chars().next() {
            Some(c)
                if !matches!(
                    c,
                    's' | 'S' | ' ' | '.' | '_' | '-' | '[' | '(' | '（' | '【'
                ) =>
            {
                m.start() + c.len_utf8()
            }
            _ => m.start(),
        };
        if start < cut {
            cut = start;
        }
    }
    for re in [
        re_season_episode_no_e(),
        re_season_x_episode(),
        re_ordinal_season(),
        re_season_only(),
        re_cjk_season_episode(),
        re_cjk_season_episode_rev(),
        re_cjk_strict_season_only(),
        re_cjk_strict_num_season(),
        re_cjk_episode_range(),
        re_cjk_episode(),
        re_cjk_num_episode(),
        re_cjk_period_num(),
        re_cjk_period_cn(),
        re_cjk_total_or_range_ep(),
        re_air_date_sep(),
        re_air_date_cjk(),
        re_air_date_8(),
        re_quality_token(),
    ] {
        if let Some(m) = re.find(&base)
            && m.start() < cut
        {
            cut = m.start();
        }
    }
    if let Some((start, _, _)) = find_explicit_episode(&base)
        && start < cut
    {
        cut = start;
    }
    for re in [re_pilot_keyword(), re_cjk_variant(), re_ova_oad()] {
        if let Some(m) = re.find(&base)
            && m.start() > 0
            && m.start() < cut
        {
            cut = m.start();
        }
    }
    if let Some(y) = year {
        let ys = y.to_string();
        for m in re_year().find_iter(&base) {
            if m.start() > 0 && m.start() < cut && m.as_str() == ys {
                cut = m.start();
            }
        }
    }
    base[..cut].trim().to_owned()
}

fn strip_leading_prefix_tags(s: &str) -> String {
    let trimmed = strip_leading_noise(s);
    let Some((content, end)) = leading_bracket(&trimmed) else {
        return trimmed;
    };
    let rest = trimmed[end..].trim();
    if rest.is_empty() {
        return trimmed;
    }
    if is_year_token(&content)
        || is_decorative_bracket_content(&content)
        || re_cjk_episode().is_match(&content)
        || re_cjk_season_episode().is_match(&content)
    {
        return strip_leading_prefix_tags(rest);
    }
    if !contains_cjk(&content) && (contains_cjk(rest) || count_latin_title_words(rest) >= 1) {
        return strip_leading_prefix_tags(rest);
    }
    trimmed
}

fn strip_leading_noise(input: &str) -> String {
    let mut s = input.trim().to_owned();
    loop {
        let before = s.clone();
        s = s
            .trim_start_matches(['!', '！', '=', '+', '_', ' ', '.', '-'])
            .trim()
            .to_owned();
        if let Some(m) = re_leading_site().find(&s) {
            s = s[m.end()..].trim().to_owned();
        }
        if let Some(m) = re_leading_promo().find(&s) {
            s = s[m.end()..].trim().to_owned();
        }
        if s == before {
            return s;
        }
    }
}

fn extract_leading_book_title(s: &str) -> Option<String> {
    let trimmed = s.trim();
    for (open, close) in [("《", "》"), ("『", "』"), ("「", "」")] {
        if let Some(rest) = trimmed.strip_prefix(open)
            && let Some(end) = rest.find(close)
        {
            let title = rest[..end].trim();
            if contains_cjk(title) && !is_title_noise_token(title) {
                return Some(title.to_owned());
            }
        }
    }
    None
}

fn remove_decorative_brackets(input: &str) -> String {
    let mut s = input.trim().to_owned();
    loop {
        let trimmed = s.trim();
        let Some((content, end)) = leading_bracket(trimmed) else {
            break;
        };
        let rest = trimmed[end..].trim();
        if is_year_token(&content) || is_decorative_bracket_content(&content) {
            s = rest.to_owned();
            continue;
        }
        if contains_cjk(&content) && !contains_cjk(rest) {
            // Preserve `[中文片名]`!
            s = format!("{content} {rest}");
            break;
        }
        if contains_cjk(rest) {
            s = rest.to_owned();
            continue;
        }
        if !contains_cjk(&content) && count_latin_title_words(rest) >= 1 {
            s = rest.to_owned();
            continue;
        }
        s = format!("{content} {rest}");
        break;
    }

    let replaced = re_bracket().replace_all(&s, |caps: &regex::Captures<'_>| {
        let m = caps.get(0).map(|x| x.as_str()).unwrap_or("");
        let content = m
            .trim_matches(|c| matches!(c, '[' | ']' | '(' | ')' | '（' | '）' | '【' | '】'))
            .trim();
        if is_year_token(content)
            || is_decorative_bracket_content(content)
            || parse_loose_episode_token(content, true).is_some()
        {
            " ".to_owned()
        } else if contains_cjk(content) {
            format!(" {content} ")
        } else {
            " ".to_owned()
        }
    });
    re_angle_bracket()
        .replace_all(&replaced, |caps: &regex::Captures<'_>| {
            let m = caps.get(0).map(|x| x.as_str()).unwrap_or("");
            let content = m.trim_matches(|c| matches!(c, '《' | '》' | '『' | '』' | '「' | '」'));
            format!(" {content} ")
        })
        .into_owned()
}

fn leading_bracket(s: &str) -> Option<(String, usize)> {
    let first = s.chars().next()?;
    let close = match first {
        '[' => ']',
        '(' => ')',
        '（' => '）',
        '【' => '】',
        _ => return None,
    };
    let open_len = first.len_utf8();
    let rest = &s[open_len..];
    let close_pos = rest.find(close)?;
    let content = rest[..close_pos].trim().to_owned();
    let end = open_len + close_pos + close.len_utf8();
    Some((content, end))
}

fn is_year_token(s: &str) -> bool {
    let t = s.trim();
    t.chars().count() == 4 && re_year().is_match(t)
}

fn is_decorative_bracket_content(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return true;
    }
    if is_subtitle_or_language_token(t) || re_quality_token().is_match(t) {
        return true;
    }
    let lower = t.to_lowercase();
    if matches!(
        lower.as_str(),
        "测试"
            | "新片"
            | "新番"
            | "港片"
            | "美剧"
            | "新剧"
            | "修正"
            | "重制"
            | "导演剪辑"
            | "典藏"
            | "收藏版"
            | "sp"
            | "ova"
            | "bdmv"
            | "imax"
            | "4k"
            | "3d"
            | "remux"
            | "无广告"
            | "无水印"
            | "无台标"
            | "纯净版"
            | "纯净"
            | "极速"
            | "独家"
            | "抢先"
            | "全网首发"
            | "全网最快"
            | "完整版"
            | "高码率"
            | "无删减"
            | "未删减"
            | "高清版"
            | "超清版"
            | "蓝光"
            | "首发"
            | "热播推荐"
            | "强烈推荐"
            | "精校中字"
            | "官中"
            | "生肉"
            | "熟肉"
            | "中字"
            | "双语"
            | "国语"
            | "粤语"
            | "韩语"
            | "日语"
            | "mp4"
            | "mkv"
            | "baha"
            | "web-dl"
            | "webrip"
            | "chs"
            | "cht"
            | "sc"
            | "tc"
    ) {
        return true;
    }
    lower.contains("www.")
        || lower.contains(".com")
        || lower.contains(".org")
        || lower.contains(".net")
        || lower.contains("公众号")
        || t.ends_with("字幕组")
        || t.ends_with("压制组")
}

fn leading_numeric_title(s: &str, year: Option<i32>) -> Option<String> {
    let fields: Vec<&str> = s.split_whitespace().collect();
    if fields.is_empty() {
        return None;
    }
    let first = trim_token_punct(fields[0]);
    if first.is_empty() || !is_all_digits(first) || year.is_some_and(|y| first == y.to_string()) {
        return None;
    }
    if fields[1..].iter().any(|f| contains_cjk(f)) {
        return None;
    }
    if fields.len() == 1 {
        return Some(first.to_owned());
    }
    let mut tokens = vec![first.to_owned()];
    for i in 1..fields.len() {
        let w = trim_token_punct(fields[i]);
        if w.is_empty() || is_quality_or_codec_token(w) || is_subtitle_or_language_token(w) {
            break;
        }
        let lower = w.to_ascii_lowercase();
        if is_title_noise_token(w) {
            if (lower == "a" || lower == "i")
                && i + 1 < fields.len()
                && has_ascii_letter(fields[i + 1])
                && !is_title_noise_token(fields[i + 1])
            {
                tokens.push(w.to_owned());
                continue;
            }
            if is_latin_title_continuation(w, tokens.last().map(String::as_str).unwrap_or("")) {
                tokens.push(w.to_owned());
                continue;
            }
            break;
        }
        if has_ascii_letter(w) || is_all_digits(w) {
            tokens.push(w.to_owned());
        } else {
            break;
        }
    }
    Some(tokens.join(" "))
}

fn leading_cjk_title(s: &str) -> Option<String> {
    let fields: Vec<&str> = s.split_whitespace().collect();
    for (i, raw) in fields.iter().enumerate() {
        let tok = trim_token_punct(raw);
        if tok.is_empty() || is_title_noise_token(tok) || is_subtitle_or_language_token(tok) {
            continue;
        }
        if !contains_cjk(tok) {
            continue;
        }
        let mut title = tok.to_owned();
        for raw_next in &fields[i + 1..] {
            let next = trim_token_punct(raw_next);
            if next.is_empty() || is_title_noise_token(next) || is_subtitle_or_language_token(next)
            {
                continue;
            }
            if contains_cjk(next) && !has_ascii_letter(next) {
                title.push(' ');
                title.push_str(next);
            } else {
                break;
            }
        }
        return Some(title);
    }
    None
}

fn leading_latin_title(s: &str) -> Option<String> {
    let fields: Vec<&str> = s.split_whitespace().collect();
    let mut tokens: Vec<String> = Vec::new();
    for (i, raw) in fields.iter().enumerate() {
        let tok = trim_token_punct(raw);
        if tok.is_empty()
            || is_title_noise_token(tok)
            || is_subtitle_or_language_token(tok)
            || is_all_digits(tok)
            || is_quality_or_codec_token(tok)
        {
            let lower = tok.to_ascii_lowercase();
            if (lower == "a" || lower == "i")
                && i + 1 < fields.len()
                && has_ascii_letter(fields[i + 1])
                && !is_title_noise_token(fields[i + 1])
            {
                tokens.push(tok.to_owned());
                continue;
            }
            if let Some(prev) = tokens.last()
                && is_latin_title_continuation(tok, prev)
            {
                tokens.push(tok.to_owned());
                continue;
            }
            if !tokens.is_empty() {
                break;
            }
            continue;
        }
        if has_ascii_letter(tok) {
            tokens.push(tok.to_owned());
        } else if !tokens.is_empty() {
            break;
        }
    }
    (!tokens.is_empty()).then(|| tokens.join(" "))
}

fn leading_unicode_title(s: &str) -> Option<String> {
    let mut tokens = Vec::new();
    for raw in s.split_whitespace() {
        let tok = trim_token_punct(raw);
        if tok.is_empty()
            || is_title_noise_token(tok)
            || is_subtitle_or_language_token(tok)
            || is_quality_or_codec_token(tok)
        {
            if !tokens.is_empty() {
                break;
            }
            continue;
        }
        if tok.chars().any(|c| c as u32 > 127 && c.is_alphabetic()) {
            tokens.push(tok.to_owned());
        } else if !tokens.is_empty() {
            break;
        }
    }
    (!tokens.is_empty()).then(|| tokens.join(" "))
}

fn strip_parsed_episode_from_title(title: &str, episode: i32) -> String {
    if episode <= 0 {
        return title.to_owned();
    }
    let words: Vec<&str> = title.split_whitespace().collect();
    let Some(last) = words.last() else {
        return title.to_owned();
    };
    let trimmed = trim_token_punct(last);
    if let Some(caps) = re_versioned_ep().captures(trimmed)
        && caps[1].parse::<i32>().ok() == Some(episode)
    {
        return words[..words.len() - 1].join(" ");
    }
    title.to_owned()
}

fn remove_noise_words_from_title(s: &str) -> String {
    let words: Vec<&str> = s.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    for (i, word) in words.iter().enumerate() {
        if is_leading_title_label(word)
            || is_title_noise_token(word)
            || is_subtitle_or_language_token(word)
        {
            let lower = trim_token_punct(word).to_ascii_lowercase();
            if (lower == "a" || lower == "i")
                && i + 1 < words.len()
                && has_ascii_letter(words[i + 1])
                && !is_title_noise_token(words[i + 1])
            {
                out.push((*word).to_owned());
                continue;
            }
            if let Some(prev) = out.last()
                && is_latin_title_continuation(word, prev)
            {
                out.push((*word).to_owned());
            }
            continue;
        }
        out.push((*word).to_owned());
    }
    out.join(" ")
}

fn strip_leading_title_labels(s: &str) -> String {
    let mut words: Vec<&str> = s.split_whitespace().collect();
    while !words.is_empty() && is_leading_title_label(words[0]) {
        words.remove(0);
    }
    words.join(" ")
}

fn is_leading_title_label(token: &str) -> bool {
    matches!(
        trim_token_punct(token).to_lowercase().as_str(),
        "测试"
            | "新片"
            | "新番"
            | "港片"
            | "美剧"
            | "新剧"
            | "修正"
            | "重制"
            | "导演剪辑"
            | "典藏"
            | "收藏版"
            | "推荐"
            | "人人影视"
            | "人人"
            | "sp"
            | "ova"
            | "bdmv"
            | "imax"
            | "4k"
            | "3d"
            | "remux"
            | "必看"
            | "修正版"
            | "最新高清"
            | "修正音轨"
    )
}

fn is_title_noise_token(token: &str) -> bool {
    let t = trim_token_punct(token);
    if t.is_empty() {
        return true;
    }
    let lower = t.to_lowercase();
    if is_quality_or_codec_token(&lower) || lower.ends_with("audio") || lower.ends_with("audios") {
        return true;
    }
    if is_all_digits(t) || lower == "x" {
        return false;
    }
    if t.chars().count() == 1 && !contains_cjk(t) {
        return true;
    }
    if is_leading_title_label(t) {
        return true;
    }
    matches!(
        lower.as_str(),
        "国产剧"
            | "港剧"
            | "台剧"
            | "韩剧"
            | "日剧"
            | "美剧"
            | "英剧"
            | "动画"
            | "电影"
            | "全集"
            | "高清"
            | "最新"
            | "复制"
            | "请删除"
            | "待校对"
            | "中文标题"
            | "未删减"
            | "网首发"
            | "首发"
            | "组"
            | "热血推荐"
            | "神作"
            | "催泪弹"
            | "燃爆"
            | "催泪"
            | "搞笑"
            | "神作预定"
            | "新番"
            | "网飞"
            | "bd"
            | "end"
            | "final"
            | "完"
            | "完结"
            | "hd"
            | "uhd"
            | "remux"
            | "repack"
            | "proper"
            | "hdtv"
            | "bluray"
            | "webrip"
            | "web"
            | "dl"
            | "hevc"
            | "aac"
            | "ddp"
            | "dd"
            | "ac3"
            | "eac3"
            | "opus"
            | "flac"
            | "dts"
            | "ma"
            | "atmos"
            | "truehd"
            | "web-dl"
            | "web.dl"
            | "10bit"
            | "mkv"
            | "mp4"
            | "avi"
            | "ts"
            | "h264"
            | "h265"
            | "x264"
            | "x265"
            | "avc"
            | "hdr"
            | "hdr10"
            | "imax"
            | "amzn"
            | "nf"
            | "hmax"
            | "dsnp"
            | "atvp"
    )
}

fn is_quality_or_codec_token(token: &str) -> bool {
    matches!(
        trim_token_punct(token).to_ascii_lowercase().as_str(),
        "bd" | "p"
            | "bluray"
            | "hd"
            | "web"
            | "dl"
            | "hdtv"
            | "dvd"
            | "remux"
            | "proper"
            | "repack"
            | "amzn"
            | "imax"
            | "hevc"
            | "aac"
            | "dts"
            | "ddp"
            | "truehd"
            | "atmos"
            | "x264"
            | "x265"
            | "h264"
            | "h265"
            | "ac3"
            | "eac3"
            | "eng"
            | "chs"
            | "cht"
            | "sub"
    )
}

fn is_subtitle_or_language_token(token: &str) -> bool {
    let lower = token.to_lowercase();
    for t in [
        "字幕",
        "中字",
        "英字",
        "双语",
        "国语",
        "粤语",
        "英语",
        "韩语",
        "日语",
        "内嵌",
        "外挂",
        "硬字幕",
        "软字幕",
    ] {
        if lower.contains(t) {
            return true;
        }
    }
    matches!(
        trim_token_punct(&lower),
        "chs" | "cht" | "eng" | "sub" | "subbed" | "sc" | "tc" | "big5"
    )
}

fn is_latin_title_continuation(token: &str, previous: &str) -> bool {
    if token.is_empty() || is_quality_or_codec_token(token) {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    is_all_digits(token) || lower == "x" || (lower == "a" && previous.eq_ignore_ascii_case("upon"))
}

fn is_technical_number_prefix(prev: &str) -> bool {
    matches!(
        trim_token_punct(prev).to_ascii_lowercase().as_str(),
        "h" | "x"
            | "aac"
            | "ac"
            | "dd"
            | "ddp"
            | "dts"
            | "opus"
            | "flac"
            | "mp"
            | "mpeg"
            | "av"
            | "vp"
            | "hdr"
            | "dv"
            | "dovi"
            | "profile"
            | "p"
            | "part"
            | "vol"
            | "disc"
            | "cd"
    )
}

fn is_numeric_unit_token(next: &str) -> bool {
    matches!(
        trim_token_punct(next).to_ascii_lowercase().as_str(),
        "bit"
            | "bits"
            | "fps"
            | "kbps"
            | "mbps"
            | "khz"
            | "hz"
            | "gb"
            | "mb"
            | "kb"
            | "ch"
            | "audio"
            | "audios"
            | "channel"
            | "channels"
    )
}

fn is_episode_end_token(token: &str) -> bool {
    matches!(
        trim_token_punct(token).to_lowercase().as_str(),
        "end" | "fin" | "final" | "完" | "完结"
    )
}

fn is_technical_start_token(token: &str) -> bool {
    let t = trim_token_punct(token);
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if re_resolution_dim().is_match(&lower) {
        return true;
    }
    matches!(
        lower.as_str(),
        "bd" | "4k"
            | "8k"
            | "uhd"
            | "2160p"
            | "1080p"
            | "720p"
            | "480p"
            | "web"
            | "webdl"
            | "webrip"
            | "hdtv"
            | "bluray"
            | "bdrip"
            | "bdremux"
            | "tvrip"
            | "dvdrip"
            | "hevc"
            | "avc"
            | "av1"
            | "x264"
            | "x265"
            | "h264"
            | "h265"
            | "ma10p"
            | "hi10p"
            | "ma444p"
            | "hi444p"
            | "hi444pp"
            | "mp4"
            | "mkv"
            | "avi"
            | "ts"
            | "10bit"
            | "8bit"
            | "12bit"
            | "baha"
            | "bilibili"
            | "bglobal"
            | "crunchyroll"
            | "cr"
            | "nf"
            | "netflix"
            | "amzn"
            | "abema"
            | "sentai"
            | "hidive"
    ) || is_quality_or_codec_token(&lower)
}

fn is_fansub_tail_token(token: &str) -> bool {
    let t = trim_token_punct(token);
    if t.is_empty() {
        return false;
    }
    if is_subtitle_or_language_token(t) {
        return true;
    }
    matches!(
        t.to_lowercase().as_str(),
        "mp4"
            | "mkv"
            | "avi"
            | "ts"
            | "baha"
            | "bilibili"
            | "bglobal"
            | "cr"
            | "crunchyroll"
            | "nf"
            | "netflix"
            | "amzn"
            | "abema"
            | "at-x"
            | "sentai"
            | "hidive"
            | "vrv"
            | "avc"
            | "av1"
            | "flac"
            | "opus"
            | "10bit"
            | "8bit"
            | "12bit"
            | "gb"
            | "big5"
            | "jp"
            | "jpn"
            | "sc"
            | "tc"
            | "chs"
            | "cht"
            | "简"
            | "繁"
            | "简日"
            | "繁日"
            | "简繁"
            | "简中"
            | "繁中"
            | "中日"
            | "生肉"
            | "内嵌"
            | "内封"
    )
}

fn extract_latin_parts(base: &str) -> Vec<String> {
    base.split(|c: char| {
        matches!(
            c,
            '_' | '.' | '-' | '[' | ']' | '(' | ')' | '（' | '）' | '【' | '】' | ' ' | '/'
        ) || c.is_ascii_digit()
    })
    .map(str::trim)
    .filter(|tok| {
        tok.len() > 1
            && !contains_cjk(tok)
            && has_ascii_letter(tok)
            && !is_quality_or_codec_token(tok)
            && !is_title_noise_token(tok)
    })
    .map(str::to_owned)
    .collect()
}

// =============================================================================
// Technical Tag Parsers (Go Parity)
// =============================================================================

fn parse_quality(lower: &str) -> String {
    if lower.contains("4320p") || contains_word_lower(lower, "8k") {
        "4320p".to_owned()
    } else if lower.contains("2160p")
        || contains_word_lower(lower, "4k")
        || lower.contains("ultra hd")
        || contains_word_lower(lower, "uhd")
    {
        "2160p".to_owned()
    } else if lower.contains("1080p") {
        "1080p".to_owned()
    } else if lower.contains("1080i") {
        "1080i".to_owned()
    } else if lower.contains("720p") {
        "720p".to_owned()
    } else if lower.contains("576p") {
        "576p".to_owned()
    } else if lower.contains("480p") {
        "480p".to_owned()
    } else {
        String::new()
    }
}

fn parse_source(lower: &str) -> String {
    if lower.contains("ultra hd blu ray")
        || lower.contains("uhd blu ray")
        || lower.contains("ultra hd bluray")
        || lower.contains("uhd bluray")
        || lower.contains("uhd.bluray")
        || lower.contains("uhd blu-ray")
    {
        "UHD BluRay".to_owned()
    } else if lower.contains("blu-ray")
        || lower.contains("bdmv")
        || lower.contains("blu ray")
        || lower.contains("bluray")
        || contains_word_lower(lower, "bd")
    {
        "BluRay".to_owned()
    } else if lower.contains("bd720p") || lower.contains("bd1080p") || lower.contains("bdrip") {
        "BDRip".to_owned()
    } else if lower.contains("web dl") || lower.contains("web-dl") || lower.contains("web.dl") {
        "WEB-DL".to_owned()
    } else if lower.contains("webrip") {
        "WEBRip".to_owned()
    } else if lower.contains("hdtv") {
        "HDTV".to_owned()
    } else if lower.contains("dvdrip") {
        "DVDRip".to_owned()
    } else if contains_word_lower(lower, "uhd") {
        "UHD".to_owned()
    } else if contains_word_lower(lower, "nf") {
        "NF".to_owned()
    } else if contains_word_lower(lower, "amzn") {
        "AMZN".to_owned()
    } else if contains_word_lower(lower, "dsnp") {
        "DSNP".to_owned()
    } else if contains_word_lower(lower, "atvp") {
        "ATVP".to_owned()
    } else {
        String::new()
    }
}

fn parse_release_type(lower: &str) -> String {
    if contains_word_lower(lower, "remux") {
        "Remux".to_owned()
    } else if contains_word_lower(lower, "proper") {
        "PROPER".to_owned()
    } else if contains_word_lower(lower, "repack") {
        "REPACK".to_owned()
    } else {
        String::new()
    }
}

fn parse_video_codec(lower: &str) -> String {
    if contains_word_lower(lower, "hevc")
        || contains_word_lower(lower, "h265")
        || lower.contains("h 265")
        || lower.contains("h.265")
        || lower.contains("x265")
    {
        "HEVC".to_owned()
    } else if contains_word_lower(lower, "h264")
        || lower.contains("h 264")
        || lower.contains("h.264")
        || lower.contains("x264")
        || contains_word_lower(lower, "avc")
    {
        "H.264".to_owned()
    } else if contains_word_lower(lower, "av1") {
        "AV1".to_owned()
    } else if contains_word_lower(lower, "vp9") {
        "VP9".to_owned()
    } else if lower.contains("mpeg-2") || contains_word_lower(lower, "mpeg2") {
        "MPEG-2".to_owned()
    } else {
        String::new()
    }
}

fn contains_dv_profile(lower: &str, profile: &str) -> bool {
    [
        format!("dolby vision p{profile}"),
        format!("dolby.vision.p{profile}"),
        format!("dv p{profile}"),
        format!("dv.p{profile}"),
        format!("dovi p{profile}"),
        format!("dovi.p{profile}"),
    ]
    .iter()
    .any(|p| lower.contains(p))
}

fn parse_hdr_formats(lower: &str) -> Vec<String> {
    let mut formats = Vec::new();
    if contains_dv_profile(lower, "7") {
        formats.push("Dolby Vision P7".to_owned());
    } else if contains_dv_profile(lower, "5") {
        formats.push("Dolby Vision P5".to_owned());
    } else if contains_dv_profile(lower, "8") {
        formats.push("Dolby Vision P8".to_owned());
    }
    if contains_word_lower(lower, "dovi")
        || contains_word_lower(lower, "dv")
        || lower.contains("dolby vision")
    {
        formats.push("Dolby Vision".to_owned());
    }
    if contains_word_lower(lower, "hdr10+")
        || lower.contains("hdr10 plus")
        || contains_word_lower(lower, "hdr10plus")
    {
        formats.push("HDR10+".to_owned());
    } else if lower.contains("hdr vivid")
        || lower.contains("hdr.vivid")
        || lower.contains("hdr-vivid")
    {
        formats.push("HDR Vivid".to_owned());
    } else if contains_word_lower(lower, "hdr10") {
        formats.push("HDR10".to_owned());
    } else if contains_word_lower(lower, "hlg") {
        formats.push("HLG".to_owned());
    } else if contains_word_lower(lower, "sdr") {
        formats.push("SDR".to_owned());
    } else if contains_word_lower(lower, "hdr") {
        formats.push("HDR".to_owned());
    }
    unique_strings(formats)
}

fn parse_audio_codecs(lower: &str) -> Vec<String> {
    let mut codecs = Vec::new();
    let has_atmos = contains_word_lower(lower, "atmos") || lower.contains("全景声");
    let has_dtsx = lower.contains("dts:x") || lower.contains("dts-x") || lower.contains("dts x");
    let has_dtshd = !has_dtsx
        && (lower.contains("dts hd ma")
            || lower.contains("dts-hd ma")
            || lower.contains("dts.hd ma")
            || lower.contains("dts-hd.ma")
            || lower.contains("dts.hd.ma")
            || lower.contains("dts hd")
            || lower.contains("dts-hd")
            || lower.contains("dts.hd"));
    let has_truehd = contains_word_lower(lower, "truehd");
    let has_truehd_atmos = has_truehd && has_atmos;
    let has_ddp = contains_word_lower(lower, "ddp")
        || lower.contains("ddp2")
        || lower.contains("ddp5")
        || lower.contains("ddp7")
        || lower.contains("dd+");
    let has_eac3 =
        contains_word_lower(lower, "eac3") || lower.contains("e ac3") || lower.contains("e-ac3");
    let has_ddp_atmos = (has_ddp || has_eac3) && has_atmos;

    if has_dtsx {
        codecs.push("DTS:X".to_owned());
    }
    if has_truehd_atmos {
        codecs.push("TrueHD Atmos".to_owned());
    }
    if has_dtshd {
        codecs.push("DTS-HD MA".to_owned());
    } else if !has_dtsx && contains_word_lower(lower, "dts") {
        codecs.push("DTS".to_owned());
    }
    if has_truehd && !has_truehd_atmos {
        codecs.push("TrueHD".to_owned());
    }
    if has_ddp_atmos {
        codecs.push("DDP Atmos".to_owned());
    }
    if !has_ddp_atmos && has_ddp {
        codecs.push("DDP".to_owned());
    } else if !has_ddp
        && (contains_word_lower(lower, "dd")
            || lower.contains("dd2")
            || lower.contains("dd5")
            || lower.contains("dd7"))
    {
        codecs.push("DD".to_owned());
    }
    if !has_ddp_atmos && !has_ddp && has_eac3 {
        codecs.push("E-AC3".to_owned());
    }
    if contains_word_lower(lower, "flac") {
        codecs.push("FLAC".to_owned());
    }
    if contains_word_lower(lower, "aac") {
        codecs.push("AAC".to_owned());
    }
    if contains_word_lower(lower, "ac3") && !has_eac3 {
        codecs.push("AC3".to_owned());
    }
    if contains_word_lower(lower, "opus") {
        codecs.push("Opus".to_owned());
    }
    if has_atmos && !has_truehd_atmos && !has_ddp_atmos {
        codecs.push("Atmos".to_owned());
    }
    unique_strings(codecs)
}

fn parse_audio_channels(lower: &str) -> String {
    if let Some(caps) = re_audio_channel().captures(lower) {
        return format!("{}.{}", &caps[1], &caps[2]);
    }
    if let Some(caps) = re_audio_channel_compact().captures(lower) {
        return format!("{}.{}", &caps[1], &caps[2]);
    }
    String::new()
}

/// Merge `DDP` / `DDP Atmos` with channel layout (`5.1` -> `DDP 5.1`), matching Go `formatAudioCodecTag`.
pub fn format_primary_audio_codec(codecs: &[String], channels: &str) -> String {
    let Some(first) = codecs.first() else {
        return String::new();
    };
    if !channels.is_empty() && matches!(first.as_str(), "DDP" | "DDP Atmos") {
        format!("{first} {channels}")
    } else {
        first.clone()
    }
}

fn parse_audio_languages(base: &str) -> Vec<String> {
    let mut langs = Vec::new();
    if base.contains("国英")
        || base.contains("国粤")
        || base.contains("国台")
        || base.contains("国日")
        || base.contains("国语")
        || base.contains("普通话")
        || base.contains("公映国语")
    {
        langs.push("国语".to_owned());
    }
    if base.contains("粤语") || base.contains('粤') {
        langs.push("粤语".to_owned());
    }
    if base.contains("国英") || base.contains("英语") || base.contains("英文") {
        langs.push("英语".to_owned());
    }
    unique_strings(langs)
}

fn parse_subtitles(base: &str, lower: &str) -> Vec<String> {
    let mut subs = Vec::new();
    if lower.contains("pgs") {
        subs.push("PGS".to_owned());
    }
    if contains_word_lower(lower, "ass") {
        subs.push("ASS".to_owned());
    }
    if contains_word_lower(lower, "srt") {
        subs.push("SRT".to_owned());
    }
    if base.contains("中字")
        || base.contains("中英")
        || base.contains("简中")
        || base.contains("简体")
        || base.contains("简繁")
        || base.contains("简日")
        || contains_word_lower(lower, "chs")
    {
        subs.push("CHS".to_owned());
    }
    if base.contains("繁中")
        || base.contains("繁体")
        || base.contains("简繁")
        || base.contains("繁日")
        || contains_word_lower(lower, "cht")
    {
        subs.push("CHT".to_owned());
    }
    if base.contains("英字")
        || base.contains("英文字幕")
        || base.contains("中英")
        || base.contains("简繁英")
    {
        subs.push("ENG".to_owned());
    }
    if base.contains("官中") {
        subs.push("官方中字".to_owned());
    }
    if contains_word_lower(lower, "subbed") || contains_word_lower(lower, "sub") {
        subs.push("SUB".to_owned());
    }
    unique_strings(subs)
}

fn parse_color_depth(lower: &str) -> String {
    if re_color_bit_12().is_match(lower) {
        "12-bit".to_owned()
    } else if re_color_bit_10().is_match(lower)
        || contains_word_lower(lower, "ma10p")
        || contains_word_lower(lower, "hi10p")
    {
        "10-bit".to_owned()
    } else if re_color_bit_8().is_match(lower) {
        "8-bit".to_owned()
    } else {
        String::new()
    }
}

fn parse_frame_rate(lower: &str) -> String {
    re_frame_rate()
        .captures(lower)
        .map(|caps| format!("{}fps", &caps[1]))
        .unwrap_or_default()
}

fn parse_effect(hdr_formats: &[String], lower: &str) -> String {
    let mut parts: Vec<String> = hdr_formats.to_vec();
    if contains_word_lower(lower, "3d") {
        parts.push("3D".to_owned());
    }
    if lower.contains("高码") || contains_word_lower(lower, "hq") {
        parts.push("HQ".to_owned());
    }
    unique_strings(parts).join(" ")
}

fn parse_edition(base: &str, lower: &str) -> String {
    if lower.contains("director's cut")
        || lower.contains("directors cut")
        || lower.contains("director.s.cut")
        || lower.contains("directors.cut")
        || base.contains("导演剪辑版")
        || base.contains("导演剪辑")
    {
        "Director's Cut".to_owned()
    } else if contains_word_lower(lower, "imax") {
        "IMAX".to_owned()
    } else if contains_word_lower(lower, "extended") || base.contains("加长版") {
        "Extended".to_owned()
    } else if contains_word_lower(lower, "remastered") || base.contains("重制版") {
        "Remastered".to_owned()
    } else if contains_word_lower(lower, "uncut")
        || contains_word_lower(lower, "unrated")
        || base.contains("未删减")
        || base.contains("无删减")
    {
        "Uncut".to_owned()
    } else if contains_word_lower(lower, "theatrical") || base.contains("剧场版") {
        "Theatrical".to_owned()
    } else if contains_word_lower(lower, "criterion") {
        "Criterion".to_owned()
    } else if lower.contains("open matte") || lower.contains("open.matte") {
        "Open Matte".to_owned()
    } else {
        String::new()
    }
}

fn parse_custom_attributes(base: &str, lower: &str) -> Vec<String> {
    let mut attrs = Vec::new();
    if let Some(caps) = re_multi_audio().captures(lower) {
        attrs.push(format!("{}Audios", &caps[1]));
    }
    if base.contains("多音轨") {
        attrs.push("多音轨".to_owned());
    }
    if base.contains("特效") {
        attrs.push("特效字幕".to_owned());
    }
    unique_strings(attrs)
}

fn parse_release_group(base: &str) -> String {
    let raw = re_tmdb_tag().replace_all(base, "");
    let raw = raw.trim();
    let cleaned = re_bracket().replace_all(raw, "");
    if let Some((_, tail)) = cleaned.rsplit_once('-') {
        let mut group = tail.trim();
        if let Some((before_dot, _)) = group.split_once('.') {
            group = before_dot;
        }
        if !group.is_empty() && !group.contains(' ') && !is_all_digits(group) && group.len() <= 32 {
            match group.to_ascii_lowercase().as_str() {
                "dl" | "hd" | "web" | "bluray" | "bdrip" | "dts" | "hevc" | "x264" | "x265"
                | "ray" | "ac3" | "ma" | "bit" => {}
                _ => return group.to_owned(),
            }
        }
    }
    if let Some((content, end)) = leading_bracket(raw)
        && end < raw.len()
        && !raw[end..].trim().is_empty()
        && !content.is_empty()
        && !content.contains(' ')
        && !is_year_token(&content)
        && !is_decorative_bracket_content(&content)
        && !is_all_digits(&content)
        && !re_cjk_episode().is_match(&content)
        && !re_cjk_season_episode().is_match(&content)
        && !re_quality_token().is_match(&content)
    {
        return content;
    }
    String::new()
}

// =============================================================================
// String Utilities
// =============================================================================

fn is_word_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '.' | '_'
                | '@'
                | '+'
                | '-'
                | '/'
                | '['
                | ']'
                | '('
                | ')'
                | '【'
                | '】'
                | '（'
                | '）'
                | ','
                | '&'
                | '|'
                | ':'
        )
}

pub(crate) fn contains_word_lower(ls: &str, lw: &str) -> bool {
    if lw.is_empty() || ls.len() < lw.len() {
        return false;
    }
    let mut offset = 0;
    while offset <= ls.len() - lw.len() {
        let Some(idx) = ls[offset..].find(lw) else {
            return false;
        };
        let start = offset + idx;
        let end = start + lw.len();
        let left_ok = start == 0
            || ls[..start]
                .chars()
                .next_back()
                .is_some_and(is_word_delimiter);
        let right_ok = end == ls.len() || ls[end..].chars().next().is_some_and(is_word_delimiter);
        if left_ok && right_ok {
            return true;
        }
        offset = start + ls[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

pub(crate) fn unique_strings(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        if !v.is_empty() && seen.insert(v.clone()) {
            out.push(v);
        }
    }
    out
}

fn normalize_separators(s: &str) -> String {
    s.replace(['_', '.', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_loose_separators(s: &str) -> String {
    s.replace(
        ['_', '.', '-', '[', ']', '(', ')', '【', '】', '（', '）'],
        " ",
    )
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
}

fn trim_token_punct(s: &str) -> &str {
    s.trim_matches(|c: char| {
        matches!(
            c,
            '_' | '.'
                | '-'
                | '['
                | ']'
                | '('
                | ')'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '='
                | '+'
                | '@'
                | '!'
                | '！'
        )
    })
}

fn is_all_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

fn has_ascii_letter(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_alphabetic())
}

fn count_latin_title_words(s: &str) -> usize {
    s.split_whitespace()
        .map(trim_token_punct)
        .filter(|tok| {
            !tok.is_empty()
                && has_ascii_letter(tok)
                && !is_all_digits(tok)
                && !is_quality_or_codec_token(tok)
        })
        .count()
}

fn clean_title(raw: &str) -> String {
    raw.replace(['.', '_', '　'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| c == '-' || c == '–' || c.is_whitespace())
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_movie_tv_anime_and_chinese_filenames() {
        let m = parse_media_filename(
            "Oppenheimer.2023.2160p.UHD.BluRay.REMUX.DV.HDR10+.HEVC.TrueHD.7.1.Atmos-FGT.mkv",
        );
        assert_eq!(m.kind, Some(MediaKind::Movie));
        assert_eq!(m.title, "Oppenheimer");
        assert_eq!(m.year, Some(2023));
        assert_eq!(m.resolution, "2160p");
        assert_eq!(m.source, "UHD BluRay");
        assert_eq!(m.release_type, "Remux");
        assert_eq!(m.video_codec, "HEVC");
        assert_eq!(m.audio_codec, "TrueHD Atmos");
        assert_eq!(m.audio_channels, "7.1");
        assert_eq!(m.release_group, "FGT");

        let tv = parse_media_filename("Severance.S02E05.1080p.ATVP.WEB-DL.H.264.DDP5.1-NTb.mkv");
        assert_eq!(tv.kind, Some(MediaKind::Tv));
        assert_eq!(tv.title, "Severance");
        assert_eq!(tv.season, Some(2));
        assert_eq!(tv.episode, Some(5));
        assert_eq!(tv.resolution, "1080p");
        assert_eq!(tv.video_codec, "H.264");
        assert_eq!(tv.audio_codec, "DDP 5.1");
        assert_eq!(tv.audio_channels, "5.1");

        let anime = parse_media_filename("[ANi] 葬送的芙莉莲 - 12 [1080P][Baha][WEB-DL][CHT].mp4");
        assert_eq!(anime.kind, Some(MediaKind::Anime));
        assert_eq!(anime.release_group, "ANi");
        assert_eq!(anime.title, "葬送的芙莉莲");
        assert_eq!(anime.season, Some(1));
        assert_eq!(anime.episode, Some(12));
        assert!(anime.has_chinese_sub);

        let cn = parse_media_filename("庆余年 第2季第08集 2160p.mp4");
        assert_eq!(cn.kind, Some(MediaKind::Tv));
        assert_eq!(cn.title, "庆余年");
        assert_eq!(cn.season, Some(2));
        assert_eq!(cn.episode, Some(8));
    }

    #[test]
    fn parses_multi_episode_numeric_titles_and_avoids_cn_sub_false_positives() {
        let multi1 = parse_media_filename("Friends.S01E01-E02.1080p.mkv");
        assert_eq!(multi1.season, Some(1));
        assert_eq!(multi1.episode, Some(1));
        assert_eq!(multi1.episode_end, Some(2));

        let multi2 = parse_media_filename("Friends.S01E03-04.1080p.mkv");
        assert_eq!(multi2.episode, Some(3));
        assert_eq!(multi2.episode_end, Some(4));

        let multi3 = parse_media_filename("Friends.S01E05E06.1080p.mkv");
        assert_eq!(multi3.episode, Some(5));
        assert_eq!(multi3.episode_end, Some(6));

        let odyssey = parse_media_filename("2001.A.Space.Odyssey.1968.2160p.BluRay.mkv");
        assert_eq!(odyssey.title, "2001 A Space Odyssey");
        assert_eq!(odyssey.year, Some(1968));

        let odyssey_no_year = parse_media_filename("2001.A.Space.Odyssey.2160p.mkv");
        assert_eq!(odyssey_no_year.title, "2001 A Space Odyssey");
        assert_eq!(odyssey_no_year.year, None);

        let escape = parse_media_filename("Escape.Plan.2013.4GB.1080p.mkv");
        assert!(!escape.has_chinese_sub);

        let real_chs = parse_media_filename("Escape.Plan.2013.1080p.CHS.mkv");
        assert!(real_chs.has_chinese_sub);
    }

    #[test]
    fn parses_cn_numerals_fullwidth_tmdb_tags_cjk_brackets_and_bilingual_slash() {
        let cn_num = parse_media_filename("庆余年 第一季 第十二集 1080p.mkv");
        assert_eq!(cn_num.title, "庆余年");
        assert_eq!(cn_num.season, Some(1));
        assert_eq!(cn_num.episode, Some(12));
        assert!(cn_num.season_explicit);

        let fw = parse_media_filename("三体 第０２季第１５集.mp4");
        assert_eq!(fw.season, Some(2));
        assert_eq!(fw.episode, Some(15));

        let pack = parse_media_filename("狂飙 全39集 4K.mkv");
        assert!(pack.is_season_pack);
        assert_eq!(pack.episode, None);

        let tmdb1 = parse_media_filename("Inception {tmdb-27205}.2010.2160p.mkv");
        assert_eq!(tmdb1.tmdb_id_hint, Some(27205));
        assert_eq!(tmdb1.title, "Inception");
        assert_eq!(tmdb1.year, Some(2010));

        let tmdb2 = parse_media_filename("三体 [tmdbid=108545].S01E01.1080p.mkv");
        assert_eq!(tmdb2.tmdb_id_hint, Some(108545));
        assert_eq!(tmdb2.title, "三体");
        assert_eq!(tmdb2.season, Some(1));
        assert_eq!(tmdb2.episode, Some(1));

        let cjk_bracket = parse_media_filename("[葬送的芙莉莲][01][1080P][WEB-DL].mp4");
        assert_eq!(cjk_bracket.title, "葬送的芙莉莲");
        assert_eq!(cjk_bracket.episode, Some(1));

        let year_dash = parse_media_filename("Dandadan (2024) - 03 [1080p].mkv");
        assert_eq!(year_dash.title, "Dandadan");
        assert_eq!(year_dash.year, Some(2024));
        assert_eq!(year_dash.episode, Some(3));

        let dual = parse_media_filename("流浪地球2 / The Wandering Earth II (2023) 2160p.IMAX.mkv");
        assert_eq!(dual.title, "流浪地球2");
        assert_eq!(dual.alternate_title, "The Wandering Earth II");
        assert_eq!(dual.year, Some(2023));
        assert_eq!(dual.edition, "IMAX");
    }

    #[test]
    fn parses_parent_context_and_filters_samples_and_generic_dirs() {
        assert!(GENERIC_CONTAINER_DIRS.len() >= 120);
        assert!(is_generic_container_dir("Downloads"));
        assert!(is_generic_container_dir("BDMV"));
        assert!(is_generic_container_dir("4K"));
        assert!(is_generic_container_dir("Season 2"));
        assert!(is_generic_container_dir("国产剧"));
        assert!(!is_generic_container_dir("Severance (2022)"));

        let ctx_ep =
            parse_media_with_context("/Downloads/TV/漫长的季节 (2023)/Season 1/05.2160p.mkv");
        assert_eq!(ctx_ep.title, "漫长的季节");
        assert_eq!(ctx_ep.year, Some(2023));
        assert_eq!(ctx_ep.season, Some(1));
        assert!(ctx_ep.season_explicit);
        assert_eq!(ctx_ep.episode, Some(5));

        assert!(is_video_file("movie.MKV"));
        assert!(!is_video_file("movie.srt"));
        assert!(is_sidecar_file("movie.zh.ass"));
        assert!(is_sidecar_file("movie.nfo"));
        assert!(is_ignored_sample_or_extra("movie.sample.mkv"));
        assert!(is_ignored_sample_or_extra("Show.NCOP01.mkv"));
        assert!(is_ignored_sample_or_extra("Show.PV02.mp4"));
        assert!(is_ignored_sample_or_extra("subtitle.srt"));
        assert!(!is_ignored_sample_or_extra(
            "The.Menu.2022.1080p.BluRay.mkv"
        ));
    }

    #[test]
    fn preserves_special_hyphenated_and_punctuated_titles() {
        let walle = parse_media_filename("WALL-E.2008.2160p.UHD.BluRay.REMUX.mkv");
        assert_eq!(walle.kind, Some(MediaKind::Movie));
        assert_eq!(walle.title, "WALL-E");
        assert_eq!(walle.year, Some(2008));
        assert_eq!(walle.season, None);
        assert_eq!(walle.episode, None);

        let walle_paren = parse_media_filename("WALL-E (2008) 1080p.mkv");
        assert_eq!(walle_paren.kind, Some(MediaKind::Movie));
        assert_eq!(walle_paren.title, "WALL-E");
        assert_eq!(walle_paren.year, Some(2008));

        let walle_dot = parse_media_filename("WALL·E.2008.2160p.UHD.BluRay.mkv");
        assert_eq!(walle_dot.kind, Some(MediaKind::Movie));
        assert_eq!(walle_dot.title, "WALL·E");
        assert_eq!(walle_dot.year, Some(2008));

        let kon_ep = parse_media_filename("K-ON!.S01E01.1080p.BluRay.mkv");
        assert_eq!(kon_ep.title, "K-ON!");
        assert_eq!(kon_ep.season, Some(1));
        assert_eq!(kon_ep.episode, Some(1));

        let kon_sp = parse_media_filename("[VCB-Studio] K-ON! [SP02][Ma10p_1080p][x265_flac].mkv");
        assert_eq!(kon_sp.title, "K-ON!");
        assert_eq!(kon_sp.content_kind, CONTENT_KIND_EXTRA);

        let kon_anime = parse_media_filename("[ANi] K-ON! - 03 [1080p].mkv");
        assert_eq!(kon_anime.title, "K-ON!");
        assert_eq!(kon_anime.episode, Some(3));
        assert_eq!(kon_anime.kind, Some(MediaKind::Anime));

        let shield = parse_media_filename("Agents.of.S.H.I.E.L.D.S07E12E13.1080p.WEB-DL.mkv");
        assert_eq!(shield.title, "Agents of S.H.I.E.L.D.");
        assert_eq!(shield.season, Some(7));
        assert_eq!(shield.episode, Some(12));
        assert_eq!(shield.episode_end, Some(13));

        let shield_sp = parse_media_filename("Agents of S.H.I.E.L.D. (2013) S01E01.mkv");
        assert_eq!(shield_sp.title, "Agents of S.H.I.E.L.D.");
        assert_eq!(shield_sp.year, Some(2013));
        assert_eq!(shield_sp.season, Some(1));
        assert_eq!(shield_sp.episode, Some(1));

        let shield_short = parse_media_filename("S.H.I.E.L.D.S01E02.1080p.mkv");
        assert_eq!(shield_short.title, "S.H.I.E.L.D.");
        assert_eq!(shield_short.season, Some(1));
        assert_eq!(shield_short.episode, Some(2));

        let shield_word = parse_media_filename("S.H.I.E.L.D.Files.S01E01.1080p.mkv");
        assert_eq!(shield_word.title, "S.H.I.E.L.D. Files");

        let uncle = parse_media_filename("The.Man.from.U.N.C.L.E.2015.1080p.BluRay.mkv");
        assert_eq!(uncle.title, "The Man from U.N.C.L.E.");
        assert_eq!(uncle.year, Some(2015));

        let mr_robot = parse_media_filename("Mr.Robot.S03E08.1080p.AMZN.WEB-DL.DDP5.1.mkv");
        assert_eq!(mr_robot.title, "Mr. Robot");
        assert_eq!(mr_robot.season, Some(3));
        assert_eq!(mr_robot.episode, Some(8));

        let mr_robot_sp = parse_media_filename("Mr. Robot S01E01.mkv");
        assert_eq!(mr_robot_sp.title, "Mr. Robot");

        let dr_stone = parse_media_filename("Dr.Stone.S01E01.1080p.WEB-DL.mkv");
        assert_eq!(dr_stone.title, "Dr. Stone");
        assert_eq!(dr_stone.season, Some(1));
        assert_eq!(dr_stone.episode, Some(1));

        let dr_stone_anime = parse_media_filename("[SubsPlease] Dr. Stone - 05 [1080p].mkv");
        assert_eq!(dr_stone_anime.title, "Dr. Stone");
        assert_eq!(dr_stone_anime.episode, Some(5));

        let spider = parse_media_filename("Spider-Man.No.Way.Home.2021.2160p.UHD.BluRay.mkv");
        assert_eq!(spider.title, "Spider-Man No Way Home");
        assert_eq!(spider.year, Some(2021));

        let spider_solo = parse_media_filename("Spider-Man.2002.1080p.BluRay.mkv");
        assert_eq!(spider_solo.title, "Spider-Man");
        assert_eq!(spider_solo.year, Some(2002));

        let xmen = parse_media_filename("X-Men.Days.of.Future.Past.2014.2160p.UHD.BluRay.mkv");
        assert_eq!(xmen.title, "X-Men Days of Future Past");
        assert_eq!(xmen.year, Some(2014));

        let xmen_solo = parse_media_filename("X-Men.2000.1080p.mkv");
        assert_eq!(xmen_solo.title, "X-Men");
        assert_eq!(xmen_solo.year, Some(2000));

        // Dash-separated multi-word release names still split cleanly into words
        let dash_sep = parse_media_filename("The-Dark-Knight-2008-1080p.mkv");
        assert_eq!(dash_sep.title, "The Dark Knight");
        assert_eq!(dash_sep.year, Some(2008));

        // Hyphenated numeric title preserved
        let n911 = parse_media_filename("9-1-1.S05E01.1080p.mkv");
        assert_eq!(n911.title, "9-1-1");
        assert_eq!(n911.season, Some(5));
        assert_eq!(n911.episode, Some(1));
    }

    #[test]
    fn parses_suffixed_season_directories_and_parent_context() {
        for (dir, want) in [
            ("Season 1 (2024)", Some(1)),
            ("Season 02 1080p", Some(2)),
            ("第1季 2160P", Some(1)),
            ("第二季 1080p 中字", Some(2)),
            ("S01 - BluRay", Some(1)),
            ("S02_Remux", Some(2)),
            ("Season 0 (Specials)", Some(0)),
            ("S03.2160p.WEB-DL.H.265", Some(3)),
            ("Season 4 Part 2", Some(4)),
        ] {
            assert_eq!(
                season_directory_number(dir),
                want,
                "season_directory_number({dir:?})"
            );
            assert!(
                is_season_directory_name(dir),
                "is_season_directory_name({dir:?}) should be true"
            );
            assert!(
                is_generic_container_dir(dir),
                "is_generic_container_dir({dir:?}) should be true"
            );
        }

        // Full show folders or episode files must NOT be misclassified as season folders
        for not_season in [
            "Severance S01 2160p",
            "庆余年 第2季 2160P",
            "Season of the Witch (2011)",
            "S01E01 1080p",
            "S01 - E01",
            "S01 - 01",
            "S01 - Severance",
            "Season 1 - The Beginning",
        ] {
            assert_eq!(
                season_directory_number(not_season),
                None,
                "season_directory_number({not_season:?}) should be None"
            );
            assert!(
                !is_season_directory_name(not_season),
                "is_season_directory_name({not_season:?}) should be false"
            );
        }

        let ctx1 = parse_media_with_context(
            "/TV/Agents of S.H.I.E.L.D. (2013)/Season 1 (2024)/05.1080p.mkv",
        );
        assert_eq!(ctx1.title, "Agents of S.H.I.E.L.D.");
        assert_eq!(ctx1.year, Some(2013));
        assert_eq!(ctx1.season, Some(1));
        assert!(ctx1.season_explicit);
        assert_eq!(ctx1.episode, Some(5));

        let ctx2 = parse_media_with_context("/TV/庆余年/第1季 2160P/08.mkv");
        assert_eq!(ctx2.title, "庆余年");
        assert_eq!(ctx2.season, Some(1));
        assert_eq!(ctx2.episode, Some(8));

        let ctx3 = parse_media_with_context("/TV/Severance/S02_Remux/03.2160p.mkv");
        assert_eq!(ctx3.title, "Severance");
        assert_eq!(ctx3.season, Some(2));
        assert_eq!(ctx3.episode, Some(3));

        let ctx4 = parse_media_with_context("/TV/Dr. Stone/S01 - BluRay/02.mkv");
        assert_eq!(ctx4.title, "Dr. Stone");
        assert_eq!(ctx4.season, Some(1));
        assert_eq!(ctx4.episode, Some(2));
    }

    #[test]
    fn parses_cjk_attached_season_episode_and_anime_dash_explicit_season() {
        // D3-P1-1: CJK directly attached to SxxExx without separator
        let p_cjk = parse_media_filename("庆余年S02E01.mkv");
        assert_eq!(p_cjk.title, "庆余年");
        assert_eq!(p_cjk.season, Some(2));
        assert_eq!(p_cjk.episode, Some(1));
        assert!(p_cjk.season_explicit);

        let p_cjk2 = parse_media_filename("凡人修仙传S01E12.2160p.WEB-DL.mkv");
        assert_eq!(p_cjk2.title, "凡人修仙传");
        assert_eq!(p_cjk2.season, Some(1));
        assert_eq!(p_cjk2.episode, Some(12));

        // D3-P1-2: re_anime_dash & re_year_anime_dash explicit season extraction
        let a1 = parse_media_filename("[ANi] Frieren S02 - 01 [1080P][Baha][WEB-DL].mp4");
        assert_eq!(a1.title, "Frieren");
        assert_eq!(a1.season, Some(2));
        assert!(a1.season_explicit);
        assert_eq!(a1.episode, Some(1));

        let a2 = parse_media_filename("[LoliHouse] 葬送的芙莉莲 第2季 - 01 [WebRip 1080p].mkv");
        assert_eq!(a2.title, "葬送的芙莉莲");
        assert_eq!(a2.season, Some(2));
        assert!(a2.season_explicit);
        assert_eq!(a2.episode, Some(1));

        let a3 = parse_media_filename("Frieren S02 (2026) - 03 [1080p].mkv");
        assert_eq!(a3.title, "Frieren");
        assert_eq!(a3.year, Some(2026));
        assert_eq!(a3.season, Some(2));
        assert!(a3.season_explicit);
        assert_eq!(a3.episode, Some(3));

        let a4 = parse_media_filename("葬送的芙莉莲 第2季 (2026) - 04.mkv");
        assert_eq!(a4.title, "葬送的芙莉莲");
        assert_eq!(a4.year, Some(2026));
        assert_eq!(a4.season, Some(2));
        assert!(a4.season_explicit);
        assert_eq!(a4.episode, Some(4));

        // Plain anime dash without explicit season still defaults to season 1 (not explicit)
        let a5 = parse_media_filename("[ANi] Frieren - 05 [1080P].mp4");
        assert_eq!(a5.season, Some(1));
        assert!(!a5.season_explicit);
        assert_eq!(a5.episode, Some(5));
    }

    #[test]
    fn strips_media_extensions_case_insensitively() {
        // D3-P2-6: uppercase extensions must be stripped properly in sample/extra & trailing-ep helpers
        assert!(is_ignored_sample_or_extra("Sample.MKV"));
        assert!(is_ignored_sample_or_extra("Trailer.MP4"));
        assert!(is_ignored_sample_or_extra("subtitle.SRT"));
        assert!(is_extra_or_sample_video("Movie.Trailer.MKV"));
        assert!(is_extra_or_sample_video("Show.Featurette.MP4"));

        let mut p_miniseries = parse_media_filename("Chernobyl.Part.2.MKV");
        apply_tv_miniseries_part(&mut p_miniseries, "Chernobyl.Part.2.MKV");
        assert_eq!(p_miniseries.season, Some(1));
        assert_eq!(p_miniseries.episode, Some(2));

        let mut p_trailing = parse_media_filename("庆余年 05.MP4");
        p_trailing.episode = None;
        apply_trailing_tv_episode(&mut p_trailing, "庆余年 05.MP4");
        assert_eq!(p_trailing.episode, Some(5));
    }
}
