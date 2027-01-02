//! Level-1 media identity matching engine (aligned with Go `internal/subscription/matcher/identity.go`).
//!
//! Conservative by design: prefers a miss over a silent mismatch. Covers:
//! - Traditional/Simplified Chinese folding & title normalization
//! - Alias coverage (>= 60%) + season-name combos (variety shows)
//! - Short-alias guardrail (<= 2 CJK chars or <= 4 ASCII chars require strict word boundary + year or external ID)
//! - Year ±1 tolerance (movies) & premiere-year lower bound (TV) + multi-year anthology/collection rejection
//! - Remake & twin movie disambiguation via year / external ID
//! - Genre 16 animation vs. live-action isolation (including PT genre metadata parsing)
//! - Sample / trailer / extra / audiobook / standalone variety-extra blocking
//! - Multi-episode ranges (`E01-E03`), season packs (`S01 Complete`/`全24集`), and 7-day future air-date guardrail

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use hexgate_db::{MediaItemRow, MediaSeasonRow, ResourceCandidateRow, SubscriptionWantedItemRow};
use hexgate_organizer::parser::{
    CONTENT_KIND_EXTRA, ParsedMedia, is_hard_sample_or_trailer, is_ignored_sample_or_extra,
    is_video_file, parse_media_filename, parse_media_with_context,
};
use hexgate_organizer::variety::map_absolute_episode;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::scorer::CandidateInput;

pub const MOVIE_YEAR_TOLERANCE: i32 = 1;
pub const TV_PREMIERE_YEAR_TOLERANCE: i32 = 1;
pub const MIN_ALIAS_COVERAGE: f64 = 0.60;
pub const TMDB_GENRE_ANIMATION: i32 = 16;
pub const SEASON_PACK_FUTURE_AIR_LEAD_DAYS: i64 = 7;

/// Same-title same-year twin movie record used to guard against silent movie mis-matching.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityTwin {
    pub tmdb_id: i64,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original_title: String,
    #[serde(default)]
    pub year: i32,
}

/// Pure domain identity built from `MediaItemRow` + `MediaSeasonRow` + extended metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaIdentity {
    /// `"movie"` | `"tv"`
    pub kind: String,
    pub tmdb_id: i64,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub douban_id: String,
    pub title: String,
    #[serde(default)]
    pub original_title: String,
    #[serde(default)]
    pub year: i32,
    #[serde(default)]
    pub original_language: String,
    #[serde(default)]
    pub origin_countries: Vec<String>,
    #[serde(default)]
    pub genre_ids: Vec<i32>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub season_names: BTreeMap<i32, String>,
    #[serde(default)]
    pub identity_twins: Vec<IdentityTwin>,
}

impl MediaIdentity {
    pub fn from_media_row(media: &MediaItemRow, seasons: &[MediaSeasonRow]) -> Self {
        let mut season_names = BTreeMap::new();
        for s in seasons {
            if !s.name.trim().is_empty() {
                season_names.insert(s.season_number as i32, s.name.trim().to_owned());
            }
        }
        Self {
            kind: media.kind.trim().to_ascii_lowercase(),
            tmdb_id: media.tmdb_id,
            imdb_id: media.imdb_id.trim().to_owned(),
            douban_id: media.douban_id.trim().to_owned(),
            title: media.title.trim().to_owned(),
            original_title: media.original_title.trim().to_owned(),
            year: media.year as i32,
            original_language: String::new(),
            origin_countries: Vec::new(),
            genre_ids: Vec::new(),
            aliases: Vec::new(),
            season_names,
            identity_twins: Vec::new(),
        }
    }
}

/// Rich candidate input for Level-1 identity matching and Level-2 rule/smart evaluation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CandidateIdentityInput {
    pub fingerprint: String,
    /// `"hexpool"` | `"hexpool_rapid"` | `"cloud_share"` | `"torrent"` | `"magnet"` | `"ed2k"` | `"pt"` | `"tg"` ...
    pub source_kind: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub category: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub douban_id: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub season_hint: i32,
    #[serde(default)]
    pub episode_hint: i32,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default)]
    pub seeders: Option<i32>,
    #[serde(default)]
    pub download_factor: Option<f64>,
    #[serde(default)]
    pub hit_and_run: Option<bool>,
    #[serde(default)]
    pub published_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub observed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub files_hint: Vec<String>,
    #[serde(default)]
    pub download_url: String,
    #[serde(default)]
    pub ed2k: String,
}

impl From<&CandidateInput> for CandidateIdentityInput {
    fn from(c: &CandidateInput) -> Self {
        Self {
            fingerprint: c.fingerprint.clone(),
            source_kind: c.source_kind.clone(),
            provider: c.provider.clone(),
            category: c.category.clone(),
            title: c.title.clone(),
            subtitle: c.subtitle.clone(),
            imdb_id: c.imdb_id.clone(),
            douban_id: c.douban_id.clone(),
            tmdb_id: c.tmdb_id,
            size_bytes: c.size_bytes,
            seeders: c.seeders,
            hit_and_run: c.hit_and_run,
            download_factor: c.download_factor,
            published_at: hexgate_db::parse_compat_timestamp(&c.published_at),
            files_hint: c.files_hint.clone(),
            download_url: c.download_url.clone(),
            ed2k: c.ed2k.clone(),
            ..Default::default()
        }
    }
}

impl From<&ResourceCandidateRow> for CandidateIdentityInput {
    fn from(r: &ResourceCandidateRow) -> Self {
        Self {
            fingerprint: r.fingerprint.clone(),
            source_kind: r.source_kind.clone(),
            provider: r.provider.clone(),
            category: r.category.clone(),
            title: r.title.clone(),
            subtitle: r.subtitle.clone(),
            imdb_id: r.imdb_id.clone(),
            douban_id: r.douban_id.clone(),
            tmdb_id: r.tmdb_id,
            size_bytes: r.size_bytes,
            seeders: r.seeders.map(|v| v as i32),
            download_factor: r.download_factor,
            hit_and_run: r.hit_and_run,
            published_at: r
                .published_at
                .as_deref()
                .and_then(hexgate_db::parse_compat_timestamp),
            observed_at: hexgate_db::parse_compat_timestamp(&r.observed_at),
            download_url: r.download_url.clone(),
            ed2k: r.ed2k.clone(),
            ..Default::default()
        }
    }
}

/// Structured attributes extracted from a candidate's title and subtitle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParsedCandidate {
    pub title_segments: Vec<String>,
    #[serde(default)]
    pub year: i32,
    #[serde(default)]
    pub year_range: bool,
    #[serde(default)]
    pub season: i32,
    #[serde(default)]
    pub season_explicit: bool,
    #[serde(default)]
    pub episodes: Vec<i32>,
    #[serde(default)]
    pub is_season_pack: bool,
    #[serde(default)]
    pub max_episode_hint: i32,
    #[serde(default)]
    pub resolution: String,
    #[serde(default)]
    pub source_tier: String,
    #[serde(default)]
    pub video_codec: String,
    #[serde(default)]
    pub hdr_formats: Vec<String>,
    #[serde(default)]
    pub is_dv_p5: bool,
    #[serde(default)]
    pub subtitle_languages: Vec<String>,
    #[serde(default)]
    pub audio_languages: Vec<String>,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub release_group: String,
    #[serde(default)]
    pub is_variety_extra: bool,
    #[serde(default)]
    pub is_sample_or_trailer: bool,
    #[serde(default)]
    pub variant_label: String,
    #[serde(default)]
    pub episode_part_num: i32,
    #[serde(default)]
    pub air_date: Option<String>,
}

/// Result of Level-1 identity matching.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IdentityMatch {
    pub matched: bool,
    #[serde(default)]
    pub by_external_id: bool,
    #[serde(default)]
    pub id_conflict: bool,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub season: i32,
    #[serde(default)]
    pub episodes: Vec<i32>,
    #[serde(default)]
    pub is_season_pack: bool,
    #[serde(default)]
    pub coverage: f64,
    #[serde(default)]
    pub matched_alias: String,
    #[serde(default)]
    pub matched_by: String,
    #[serde(default)]
    pub reject_reason: String,
}

#[derive(Debug, Clone)]
struct NormAlias {
    raw: String,
    norm: String,
    runes: usize,
    is_short: bool,
}

#[derive(Debug, Clone)]
struct AliasSeasonMatch {
    raw: String,
    season: i32,
}

/// Precomputed aliases & season-name combos for repeated matching against the same media item.
#[derive(Debug, Clone)]
pub struct PreparedMediaIdentity {
    pub media: MediaIdentity,
    aliases: Vec<NormAlias>,
    season_combos: HashMap<String, AliasSeasonMatch>,
}

// =============================================================================
// Compiled Regexes & Lookup Tables
// =============================================================================

static RE_MOVIE_YEAR_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^\d])((?:19|20)\d{2})\s*[-–—~～]\s*((?:19|20)\d{2})(?:$|[^\d])").unwrap()
});

static RE_SEGMENT_BOUNDARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:19|20)\d{2}|(?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])期?|(?:19|20)\d{2}[.\-_](?:0[1-9]|1[0-2])[.\-_](?:0[1-9]|[12]\d|3[01])|s\d{1,3}(?:e\d{1,3})?|season\d{1,3}|ep?\d{1,3}|2160p|1080p|720p|480p|4k|uhd|web[\-_.]?dl|webrip|blu[\-_.]?ray|bdrip|remux|hdtv|x264|x265|h264|h265|hevc|avc|hdr10\+?|hdr|dv|dovi|complete|全\d{1,4}[集话話期]|全季.*|全集.*|合集|第\d{1,4}[集话話期](?:[上中下])?|第[一二三四五六七八九十两兩]{1,3}[期集话話])$",
    )
    .unwrap()
});

static RE_SE_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)s(\d{1,3})[\s._-]*e(\d{1,3})(?:\s*[-~至]\s*e(\d{1,3})|[-~至](\d{1,3}))(?:$|[\s._\-\])】])",
    )
    .unwrap()
});

static RE_EP_RANGE_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[^A-Za-z0-9])(?:e|ep)[\s._-]*(\d{1,3})(?:\s*[-~至]\s*(?:e|ep)(\d{1,3})|[-~至](\d{1,3}))(?:$|[^A-Za-z0-9])",
    )
    .unwrap()
});

static RE_SPECIAL_EP0: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:s\d{1,3}[\s._-]*)?ep?0{2}\b").unwrap());

static RE_CJK_EP_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"第\s*(\d{1,4})\s*[-~至]\s*(\d{1,4})\s*[集话話期]").unwrap());

static RE_CJK_SINGLE_EP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"第\s*(\d{1,4})\s*[集话話期]").unwrap());

static RE_CJK_TOTAL_EP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"全\s*(\d{1,4})\s*[集话話期]").unwrap());

static RE_CJK_UP_TO_EP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:更至|更新至|至)\s*第?\s*(\d{1,4})\s*[集话話期]").unwrap());

static RE_CJK_NUM_SEASON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"第\s*([一二三四五六七八九十两兩]{1,3})\s*季").unwrap());

static RE_COMPLETE_PACK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:\bcomplete\b|全集|全季|合集|整季)").unwrap());

static RE_INCLUDES_BONUS_PACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:含|附|带)\s*(?:未播|独家|精彩|完整)?\s*(?:加更|花絮|纯享|先导|特辑|衍生|番外|会员)(?:版|篇|集)?").unwrap()
});

static RE_SUBTITLE_PAREN_ALIAS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[（(]([^()（）]{2,40})[)）]").unwrap());

static RE_NON_VIDEO_AUDIOBOOK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\baudiobooks?\b|有声书|有声小说|广播剧|电子书|\bhdsab\b|\bmp3\b)").unwrap()
});

static RE_EXPLICIT_ANIMATION_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:国漫|国创|日漫|番剧|新番|动画版|动漫版|剧场版动画|动画片|动画电影|动漫|\banime\b|\banimation\b)",
    )
    .unwrap()
});

static RE_ANIMATION_KEYWORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"动画").unwrap());

static RE_ANIMATION_FALSE_POSITIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"动画(?:特效|改编|化|师|制作组)").unwrap());

static RE_EXPLICIT_LIVE_ACTION_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:真人版|真人剧|真人电影|\blive[\s-]?action\b|国产剧|国剧|陆剧|大陆剧|内地剧|古装剧|武侠剧|仙侠剧|都市剧|悬疑剧|韩剧|日剧|美剧|英剧|台剧|港剧|泰剧|电视剧|网剧|连续剧)",
    )
    .unwrap()
});

static RE_PT_GENRE_FIELD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"类型\s*[:：]\s*([^|｜\n\[\]()（）]+)").unwrap());

static RE_PT_GENRE_FIELD_STOP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:主演|导演|编剧|演员|地区|国家|制片|语言|年份|上映|首播|集数)\s*[:：]").unwrap()
});

static RE_DV_P5: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bdv[\s._-]*p5\b|\bdovi[\s._-]*p5\b|profile[\s._-]*5\b|\bp5\b.*(?:dv|dovi|dolby))",
    )
    .unwrap()
});

static RE_HDR_FALLBACK_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[\s._\-\[\(])hdr(?:$|[\s._\-\]\)])").unwrap());

static RE_DV_FALLBACK_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\s._\-\[\(])(?:dv|dovi|dolby[\s._-]*vision)(?:$|[\s._\-\]\)])").unwrap()
});

static RE_HLG_FALLBACK_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[\s._\-\[\(])hlg(?:$|[\s._\-\]\)])").unwrap());

static RE_ZH_SUB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:中字|简繁|繁简|简中|繁中|双语|雙語|特效字幕|内封中|內封中|内嵌中|內嵌中|中英|chs|cht|zh[\-_]?(?:cn|tw|hk|hans|hant)\b|chinese[\s._-]*sub)",
    )
    .unwrap()
});

static RE_EN_SUB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:英字|中英|双语|雙語|\beng[\s._-]*sub|\benglish[\s._-]*sub)").unwrap()
});

static RE_JA_SUB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:日字|日中|\bjpn[\s._-]*sub|\bjapanese[\s._-]*sub)").unwrap()
});

static RE_ZH_AUDIO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:国语|國語|国配|國配|国粤|國粵|粤语|粵語|普通话|台配|中配|mandarin|cantonese)",
    )
    .unwrap()
});

static RE_EN_AUDIO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:英语|英語|英配|english[\s._-]*audio)").unwrap());

static RE_JA_AUDIO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:日语|日語|日配|japanese[\s._-]*audio)").unwrap());

static RE_TRAILING_GROUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-([A-Za-z][A-Za-z0-9@._]{1,24})$").unwrap());

static RE_LEADING_FANSUB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[([^\[\]]{2,24})\]").unwrap());

static RE_BRACKET_EP_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[【]\s*(\d{1,4})\s*[-~～–—]\s*(\d{1,4})\s*[\]】]").unwrap());

static RE_BRACKET_PURE_NUM_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{1,4}\s*[-~～–—]\s*\d{1,4}$").unwrap());

static RE_BRACKET_EP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[【](\d{1,4})(?:v\d)?[\]】]").unwrap());

static RE_PLATFORMS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "nf",
            Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:nf|netflix)(?:$|[\s._\-\]\)])").unwrap(),
        ),
        (
            "amzn",
            Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:amzn|amazon)(?:$|[\s._\-\]\)])").unwrap(),
        ),
        (
            "atvp",
            Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:atvp|appletv\+?)(?:$|[\s._\-\]\)])").unwrap(),
        ),
        (
            "dsnp",
            Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:dsnp|disney\+?)(?:$|[\s._\-\]\)])").unwrap(),
        ),
        (
            "hmax",
            Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:hmax|max)(?:$|[\s._\-\]\)])").unwrap(),
        ),
        (
            "bglobal",
            Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:bglobal|bilibili|baha)(?:$|[\s._\-\]\)])")
                .unwrap(),
        ),
        (
            "kktv",
            Regex::new(
                r"(?i)(?:^|[\s._\-\[\(])(?:kktv|friDay|myvideo|iqiyi|iq|wetv|youku|mgtv)(?:$|[\s._\-\]\)])",
            )
            .unwrap(),
        ),
    ]
});

static NON_GROUP_TOKENS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "dl", "ray", "hd", "ma", "rip", "264", "265", "hevc", "avc", "hdr", "hdr10", "dv", "dovi",
        "sdr", "remux", "web", "hdtv", "aac", "ddp", "atmos", "dts", "flac", "10bit", "8bit",
        "chs", "cht",
    ]
    .into_iter()
    .collect()
});

static TRAD_TO_SIMP: LazyLock<HashMap<char, char>> = LazyLock::new(|| {
    let pairs: &[(char, char)] = &[
        ('國', '国'),
        ('電', '电'),
        ('劇', '剧'),
        ('話', '话'),
        ('愛', '爱'),
        ('夢', '梦'),
        ('龍', '龙'),
        ('風', '风'),
        ('雲', '云'),
        ('無', '无'),
        ('雙', '双'),
        ('與', '与'),
        ('為', '为'),
        ('從', '从'),
        ('來', '来'),
        ('時', '时'),
        ('間', '间'),
        ('長', '长'),
        ('開', '开'),
        ('關', '关'),
        ('門', '门'),
        ('問', '问'),
        ('題', '题'),
        ('號', '号'),
        ('場', '场'),
        ('戰', '战'),
        ('爭', '争'),
        ('紀', '纪'),
        ('記', '记'),
        ('錄', '录'),
        ('傳', '传'),
        ('說', '说'),
        ('語', '语'),
        ('華', '华'),
        ('東', '东'),
        ('樂', '乐'),
        ('廳', '厅'),
        ('萬', '万'),
        ('億', '亿'),
        ('歲', '岁'),
        ('體', '体'),
        ('會', '会'),
        ('學', '学'),
        ('機', '机'),
        ('動', '动'),
        ('畫', '画'),
        ('聲', '声'),
        ('視', '视'),
        ('頻', '频'),
        ('網', '网'),
        ('盤', '盘'),
        ('藍', '蓝'),
        ('條', '条'),
        ('個', '个'),
        ('這', '这'),
        ('裏', '里'),
        ('後', '后'),
        ('復', '复'),
        ('歸', '归'),
        ('殺', '杀'),
        ('獵', '猎'),
        ('俠', '侠'),
        ('盜', '盗'),
        ('賊', '贼'),
        ('獄', '狱'),
        ('惡', '恶'),
        ('紅', '红'),
        ('銀', '银'),
        ('鐵', '铁'),
        ('鋼', '钢'),
        ('聖', '圣'),
        ('靈', '灵'),
        ('劍', '剑'),
        ('槍', '枪'),
        ('車', '车'),
        ('飛', '飞'),
        ('馬', '马'),
        ('鳥', '鸟'),
        ('魚', '鱼'),
        ('貓', '猫'),
        ('見', '见'),
        ('聽', '听'),
        ('頭', '头'),
        ('顏', '颜'),
        ('點', '点'),
        ('線', '线'),
        ('邊', '边'),
        ('過', '过'),
        ('進', '进'),
        ('遠', '远'),
        ('還', '还'),
        ('選', '选'),
        ('遺', '遗'),
        ('醫', '医'),
        ('釋', '释'),
        ('鐘', '钟'),
        ('鏡', '镜'),
        ('鎮', '镇'),
        ('陽', '阳'),
        ('陰', '阴'),
        ('際', '际'),
        ('離', '离'),
        ('難', '难'),
        ('靜', '静'),
        ('響', '响'),
        ('頁', '页'),
        ('頂', '顶'),
        ('順', '顺'),
        ('須', '须'),
        ('預', '预'),
        ('領', '领'),
        ('顯', '显'),
        ('驚', '惊'),
        ('麗', '丽'),
        ('黃', '黄'),
        ('齊', '齐'),
        ('齒', '齿'),
        ('龜', '龟'),
        ('實', '实'),
        ('寶', '宝'),
        ('審', '审'),
        ('寫', '写'),
        ('寬', '宽'),
        ('層', '层'),
        ('屬', '属'),
        ('島', '岛'),
        ('嶺', '岭'),
        ('師', '师'),
        ('帶', '带'),
        ('帳', '帐'),
        ('幣', '币'),
        ('幫', '帮'),
        ('廣', '广'),
        ('張', '张'),
        ('強', '强'),
        ('彈', '弹'),
        ('當', '当'),
        ('徵', '征'),
        ('徹', '彻'),
        ('憶', '忆'),
        ('應', '应'),
        ('懷', '怀'),
        ('懸', '悬'),
        ('戀', '恋'),
        ('戲', '戏'),
        ('戶', '户'),
        ('拋', '抛'),
        ('掃', '扫'),
        ('掛', '挂'),
        ('採', '采'),
        ('換', '换'),
        ('據', '据'),
        ('擔', '担'),
        ('擊', '击'),
        ('擠', '挤'),
        ('擬', '拟'),
        ('擴', '扩'),
        ('攝', '摄'),
        ('擺', '摆'),
        ('斷', '断'),
        ('曉', '晓'),
        ('暫', '暂'),
        ('書', '书'),
        ('極', '极'),
        ('構', '构'),
        ('樣', '样'),
        ('標', '标'),
        ('樹', '树'),
        ('橋', '桥'),
        ('檔', '档'),
        ('檢', '检'),
        ('權', '权'),
        ('歡', '欢'),
        ('歷', '历'),
        ('殘', '残'),
        ('毀', '毁'),
        ('畢', '毕'),
        ('氣', '气'),
        ('漢', '汉'),
        ('決', '决'),
        ('沒', '没'),
        ('濟', '济'),
        ('濤', '涛'),
        ('濱', '滨'),
        ('濾', '滤'),
        ('濫', '滥'),
        ('濕', '湿'),
        ('澤', '泽'),
        ('濃', '浓'),
        ('濁', '浊'),
        ('滅', '灭'),
        ('燈', '灯'),
        ('災', '灾'),
        ('煙', '烟'),
        ('熱', '热'),
        ('燒', '烧'),
        ('營', '营'),
        ('爺', '爷'),
        ('牽', '牵'),
        ('獨', '独'),
        ('獅', '狮'),
        ('獎', '奖'),
        ('獸', '兽'),
        ('獻', '献'),
        ('現', '现'),
        ('環', '环'),
        ('璽', '玺'),
        ('產', '产'),
        ('畝', '亩'),
        ('異', '异'),
        ('瘋', '疯'),
        ('療', '疗'),
        ('發', '发'),
        ('皺', '皱'),
        ('監', '监'),
        ('盧', '卢'),
        ('眾', '众'),
        ('睜', '睁'),
        ('碼', '码'),
        ('確', '确'),
        ('種', '种'),
        ('稱', '称'),
        ('積', '积'),
        ('穩', '稳'),
        ('窮', '穷'),
        ('窺', '窥'),
        ('競', '竞'),
        ('筆', '笔'),
        ('築', '筑'),
        ('節', '节'),
        ('範', '范'),
        ('簡', '简'),
        ('簽', '签'),
        ('籌', '筹'),
        ('籃', '篮'),
        ('類', '类'),
        ('約', '约'),
        ('級', '级'),
        ('純', '纯'),
        ('紙', '纸'),
        ('紛', '纷'),
        ('紡', '纺'),
        ('細', '细'),
        ('終', '终'),
        ('組', '组'),
        ('結', '结'),
        ('絕', '绝'),
        ('絡', '络'),
        ('給', '给'),
        ('統', '统'),
        ('絲', '丝'),
        ('經', '经'),
        ('綜', '综'),
        ('綠', '绿'),
        ('維', '维'),
        ('緊', '紧'),
        ('緒', '绪'),
        ('練', '练'),
        ('縣', '县'),
        ('總', '总'),
        ('績', '绩'),
        ('織', '织'),
        ('繞', '绕'),
        ('繪', '绘'),
        ('繼', '继'),
        ('續', '续'),
        ('罰', '罚'),
        ('羅', '罗'),
        ('義', '义'),
        ('習', '习'),
        ('聯', '联'),
        ('聰', '聪'),
        ('職', '职'),
        ('肅', '肃'),
        ('勝', '胜'),
        ('脈', '脉'),
        ('腳', '脚'),
        ('脫', '脱'),
        ('腦', '脑'),
        ('臉', '脸'),
        ('臨', '临'),
        ('舉', '举'),
        ('舊', '旧'),
        ('艦', '舰'),
        ('艱', '艰'),
        ('藝', '艺'),
        ('蘇', '苏'),
        ('處', '处'),
        ('虛', '虚'),
        ('衛', '卫'),
        ('補', '补'),
        ('裝', '装'),
        ('製', '制'),
        ('複', '复'),
        ('襲', '袭'),
        ('規', '规'),
        ('覺', '觉'),
        ('覽', '览'),
        ('觀', '观'),
        ('觸', '触'),
        ('計', '计'),
        ('訂', '订'),
        ('訊', '讯'),
        ('討', '讨'),
        ('許', '许'),
        ('設', '设'),
        ('訪', '访'),
        ('評', '评'),
        ('詞', '词'),
        ('試', '试'),
        ('詩', '诗'),
        ('該', '该'),
        ('詳', '详'),
        ('認', '认'),
        ('誤', '误'),
        ('課', '课'),
        ('調', '调'),
        ('談', '谈'),
        ('請', '请'),
        ('論', '论'),
        ('謎', '谜'),
        ('謝', '谢'),
        ('證', '证'),
        ('識', '识'),
        ('譜', '谱'),
        ('譯', '译'),
        ('議', '议'),
        ('護', '护'),
        ('讀', '读'),
        ('變', '变'),
        ('讓', '让'),
        ('讚', '赞'),
        ('負', '负'),
        ('財', '财'),
        ('責', '责'),
        ('賢', '贤'),
        ('敗', '败'),
        ('貨', '货'),
        ('質', '质'),
        ('貧', '贫'),
        ('購', '购'),
        ('貫', '贯'),
        ('貴', '贵'),
        ('買', '买'),
        ('費', '费'),
        ('貼', '贴'),
        ('貿', '贸'),
        ('賀', '贺'),
        ('資', '资'),
        ('賦', '赋'),
        ('賭', '赌'),
        ('賞', '赏'),
        ('賠', '赔'),
        ('賴', '赖'),
        ('賺', '赚'),
        ('賽', '赛'),
        ('贊', '赞'),
        ('贈', '赠'),
        ('贏', '赢'),
        ('趕', '赶'),
        ('趙', '赵'),
        ('躍', '跃'),
        ('軍', '军'),
        ('軌', '轨'),
        ('軒', '轩'),
        ('軟', '软'),
        ('較', '较'),
        ('載', '载'),
        ('輔', '辅'),
        ('輕', '轻'),
        ('輛', '辆'),
        ('輝', '辉'),
        ('輩', '辈'),
        ('輪', '轮'),
        ('輸', '输'),
        ('轉', '转'),
        ('轟', '轰'),
        ('辦', '办'),
        ('辭', '辞'),
        ('農', '农'),
        ('連', '连'),
        ('運', '运'),
        ('達', '达'),
        ('違', '违'),
        ('遙', '遥'),
        ('遜', '逊'),
        ('適', '适'),
        ('遲', '迟'),
        ('邁', '迈'),
        ('邏', '逻'),
        ('鄧', '邓'),
        ('郵', '邮'),
        ('鄉', '乡'),
        ('鄭', '郑'),
        ('鄰', '邻'),
        ('醬', '酱'),
        ('針', '针'),
        ('釣', '钓'),
        ('鈴', '铃'),
        ('銅', '铜'),
        ('銘', '铭'),
        ('銷', '销'),
        ('銳', '锐'),
        ('錯', '错'),
        ('錢', '钱'),
        ('錦', '锦'),
        ('錫', '锡'),
        ('鍵', '键'),
        ('鍾', '钟'),
        ('鑑', '鉴'),
        ('閃', '闪'),
        ('閉', '闭'),
        ('悶', '闷'),
        ('聞', '闻'),
        ('閣', '阁'),
        ('閱', '阅'),
        ('闆', '板'),
        ('闊', '阔'),
        ('闖', '闯'),
        ('隊', '队'),
        ('階', '阶'),
        ('陣', '阵'),
        ('陸', '陆'),
        ('陳', '陈'),
        ('險', '险'),
        ('隨', '随'),
        ('隱', '隐'),
        ('隻', '只'),
        ('雜', '杂'),
        ('雞', '鸡'),
        ('霧', '雾'),
        ('項', '项'),
        ('頑', '顽'),
        ('顧', '顾'),
        ('頓', '顿'),
        ('頗', '颇'),
        ('額', '额'),
        ('願', '愿'),
        ('顛', '颠'),
        ('飄', '飘'),
        ('飯', '饭'),
        ('飲', '饮'),
        ('飾', '饰'),
        ('餅', '饼'),
        ('養', '养'),
        ('館', '馆'),
        ('馳', '驰'),
        ('驅', '驱'),
        ('駁', '驳'),
        ('駐', '驻'),
        ('駕', '驾'),
        ('駛', '驶'),
        ('駝', '驼'),
        ('駭', '骇'),
        ('驗', '验'),
        ('驟', '骤'),
        ('髮', '发'),
        ('鬧', '闹'),
        ('鬥', '斗'),
        ('鬱', '郁'),
        ('魯', '鲁'),
        ('鮮', '鲜'),
        ('鯨', '鲸'),
        ('鳳', '凤'),
        ('鳴', '鸣'),
        ('鴨', '鸭'),
        ('鴻', '鸿'),
        ('鵝', '鹅'),
        ('鶴', '鹤'),
        ('鷹', '鹰'),
        ('鹽', '盐'),
        ('麥', '麦'),
        ('麵', '面'),
        ('麼', '么'),
        ('黨', '党'),
        ('齋', '斋'),
        ('齡', '龄'),
        ('転', '转'),
        ('術', '术'),
        ('職', '职'),
    ];
    pairs.iter().copied().collect()
});

// =============================================================================
// Title Normalization & Short-Alias Guard
// =============================================================================

fn is_cjk_char(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(is_cjk_char)
}

/// Folds Traditional -> Simplified Chinese, lowercases ASCII & Unicode letters, and strips punctuation/whitespace.
pub fn normalize_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        let mapped = if ch.is_ascii_uppercase() {
            ch.to_ascii_lowercase()
        } else if !ch.is_ascii() {
            let lower = ch.to_lowercase().next().unwrap_or(ch);
            *TRAD_TO_SIMP.get(&lower).unwrap_or(&lower)
        } else {
            ch
        };
        if mapped.is_ascii_lowercase()
            || mapped.is_ascii_digit()
            || (!mapped.is_ascii() && (mapped.is_alphanumeric() || is_cjk_char(mapped)))
        {
            out.push(mapped);
        }
    }
    out
}

/// Short-alias guardrail: <= 2 CJK chars (e.g. "三体", "色戒") OR <= 4 ASCII/Latin chars (e.g. "Up", "Her", "Lost", "Dune", "24").
/// Short aliases require strict word boundary (exact normalized segment equality) AND year or external ID confirmation.
pub fn is_short_alias(norm: &str) -> bool {
    let len = norm.chars().count();
    if len == 0 {
        return false;
    }
    if contains_cjk(norm) {
        len <= 2
    } else {
        len <= 4
    }
}

/// Canonicalizes HDR tag aliases (`HDR` -> `HDR10`, `DOVI`/`DOLBYVISION` -> `DV`).
pub fn canonical_hdr(raw: &str) -> String {
    let u = raw.trim().to_ascii_uppercase().replace(' ', "");
    match u.as_str() {
        "HDR" => "HDR10".to_owned(),
        "DOVI" | "DOLBYVISION" => "DV".to_owned(),
        _ => u,
    }
}

// =============================================================================
// Candidate Parsing (Title + Subtitle + Path Context)
// =============================================================================

fn sanitize_subtitle_for_parse(sub: &str) -> String {
    if sub.trim().is_empty() {
        return String::new();
    }
    sub.replace(['/', '\\', '|', '｜'], " ").trim().to_owned()
}

fn looks_like_media_path(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if s.starts_with('/') || s.starts_with('\\') {
        return true;
    }
    if s.len() >= 3 {
        let bytes = s.as_bytes();
        if bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return true;
        }
    }
    (s.contains('/') || s.contains('\\')) && is_video_file(s)
}

fn parse_title_safely(title: &str) -> ParsedMedia {
    if looks_like_media_path(title) {
        parse_media_with_context(title)
    } else {
        // Neutralize '/' in PT titles (e.g. "动作/动画/奇幻") so parser does not treat it as a path.
        let sanitized = title.replace(['/', '\\'], " ");
        parse_media_filename(&sanitized)
    }
}

fn has_non_video_explicit_ext(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    for ext in [
        ".mp3", ".flac", ".wav", ".aac", ".m4a", ".ogg", ".opus", ".epub", ".pdf", ".mobi",
        ".azw3", ".txt", ".nfo", ".srt", ".ass", ".ssa", ".sup", ".sub", ".vtt", ".jpg", ".jpeg",
        ".png", ".webp",
    ] {
        if lower.ends_with(ext) {
            return true;
        }
    }
    false
}

/// Checks sample/trailer/NCOP/NCED/PV/featurette using `hexgate_organizer::parser::is_ignored_sample_or_extra`,
/// safely handling bare scene release titles without file extensions.
pub fn is_candidate_sample_or_trailer(title: &str, subtitle: &str, is_season_pack: bool) -> bool {
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return false;
    }
    if has_non_video_explicit_ext(trimmed_title) {
        return true;
    }
    let title_check_name = if is_video_file(trimmed_title) {
        trimmed_title.to_owned()
    } else {
        format!("{}.mkv", trimmed_title.replace(['/', '\\'], " "))
    };
    if is_hard_sample_or_trailer(&title_check_name) {
        return true;
    }
    if !is_season_pack {
        let stripped_title = RE_INCLUDES_BONUS_PACK.replace_all(trimmed_title, " ");
        let stripped_check_name = if is_video_file(stripped_title.trim()) {
            stripped_title.trim().to_owned()
        } else {
            format!("{}.mkv", stripped_title.trim().replace(['/', '\\'], " "))
        };
        if is_ignored_sample_or_extra(&stripped_check_name) {
            return true;
        }
    }
    if !is_season_pack && !subtitle.trim().is_empty() {
        let stripped = RE_INCLUDES_BONUS_PACK.replace_all(subtitle, " ");
        let sub_check = format!("{}.mkv", sanitize_subtitle_for_parse(&stripped));
        if is_hard_sample_or_trailer(&sub_check) {
            return true;
        }
    }
    false
}

fn parse_chinese_season_number(raw: &str) -> i32 {
    let digit = |c: char| -> i32 {
        match c {
            '一' => 1,
            '二' | '两' | '兩' => 2,
            '三' => 3,
            '四' => 4,
            '五' => 5,
            '六' => 6,
            '七' => 7,
            '八' => 8,
            '九' => 9,
            _ => 0,
        }
    };
    let chars: Vec<char> = raw.trim().chars().collect();
    match chars.as_slice() {
        ['十'] => 10,
        [c] => digit(*c),
        ['十', c] => {
            let d = digit(*c);
            if d > 0 { 10 + d } else { 0 }
        }
        [c, '十'] => {
            let d = digit(*c);
            if d > 0 { d * 10 } else { 0 }
        }
        [hi, '十', lo] => {
            let h = digit(*hi);
            let l = digit(*lo);
            if h > 0 && l > 0 { h * 10 + l } else { 0 }
        }
        _ => 0,
    }
}

fn extract_cjk_num_season(text: &str) -> i32 {
    RE_CJK_NUM_SEASON
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| parse_chinese_season_number(m.as_str()))
        .unwrap_or(0)
}

fn extract_unicode_roman_season(text: &str) -> i32 {
    for ch in text.chars() {
        match ch {
            'Ⅱ' => return 2,
            'Ⅲ' => return 3,
            'Ⅳ' => return 4,
            'Ⅴ' => return 5,
            'Ⅵ' => return 6,
            _ => {}
        }
    }
    0
}

fn extract_season_from_parent_dirs(path: &str) -> Option<i32> {
    if !looks_like_media_path(path) {
        return None;
    }
    let norm = path.replace('\\', "/");
    let idx = norm.rfind('/')?;
    if idx == 0 {
        return None;
    }
    for seg in norm[..idx].split('/').rev() {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let pd = parse_media_filename(seg);
        if pd.season_explicit
            && let Some(s) = pd.season
            && s >= 0
        {
            return Some(s);
        }
        let cjk_s = extract_cjk_num_season(seg);
        if cjk_s > 0 {
            return Some(cjk_s);
        }
    }
    None
}

fn is_four_digit_year(s: &str) -> bool {
    s.len() == 4
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<i32>().is_ok_and(|y| (1900..=2099).contains(&y))
}

fn heuristic_segment(input: &str) -> String {
    let mut s = input.trim();
    if s.is_empty() {
        return String::new();
    }
    while s.starts_with('[') || s.starts_with('【') {
        if let Some(rest) = s.strip_prefix('[') {
            if let Some(end) = rest.find(']') {
                s = rest[end + 1..].trim();
            } else {
                break;
            }
        } else if let Some(rest) = s.strip_prefix('【') {
            if let Some(end) = rest.find('】') {
                s = rest[end + '】'.len_utf8()..].trim();
            } else {
                break;
            }
        }
    }
    let replaced = s.replace(['.', '_', '[', ']', '(', ')', '【', '】', '（', '）'], " ");
    let tokens: Vec<&str> = replaced.split_whitespace().collect();
    let is_likely_year_title =
        tokens.len() >= 2 && is_four_digit_year(tokens[0]) && is_four_digit_year(tokens[1]);
    let mut kept = Vec::with_capacity(tokens.len());
    for (i, tok) in tokens.iter().enumerate() {
        if i > 0 && RE_SEGMENT_BOUNDARY.is_match(tok) {
            break;
        }
        if i == 0 && RE_SEGMENT_BOUNDARY.is_match(tok) && !is_likely_year_title {
            break;
        }
        kept.push(*tok);
    }
    kept.join(" ").trim().to_owned()
}

fn split_subtitle_head(sub: &str) -> Vec<String> {
    let sub = sub.trim();
    if sub.is_empty() {
        return Vec::new();
    }
    let mut parts = vec![sub.to_owned()];
    for sep in ["|", "/", "｜", " - "] {
        if let Some(idx) = sub.find(sep)
            && idx > 0
        {
            let head = sub[..idx].trim();
            if !head.is_empty() {
                parts.push(head.to_owned());
            }
            let rest = sub[idx + sep.len()..].trim();
            if !rest.is_empty() {
                parts.push(rest.to_owned());
            }
        }
    }
    for cap in RE_SUBTITLE_PAREN_ALIAS.captures_iter(sub) {
        if let Some(m) = cap.get(1) {
            let inner = m.as_str().trim();
            if !inner.is_empty() {
                parts.push(inner.to_owned());
            }
        }
    }
    parts
}

fn extract_title_segments(
    title: &str,
    subtitle: &str,
    p: &ParsedMedia,
    ps: Option<&ParsedMedia>,
) -> Vec<String> {
    let mut raw = Vec::new();
    if !title.is_empty() {
        if !p.title.trim().is_empty() {
            raw.push(p.title.trim().to_owned());
        }
        if !p.alternate_title.trim().is_empty() {
            raw.push(p.alternate_title.trim().to_owned());
        }
        let seg = heuristic_segment(title);
        if !seg.is_empty() {
            raw.push(seg);
        }
        // Also capture bracketed segments in fansub titles like [无职转生 第三季][Mushoku Tensei]
        for piece in split_bracket_segments(title) {
            if RE_BRACKET_PURE_NUM_RANGE.is_match(piece.trim()) {
                continue;
            }
            let h = heuristic_segment(&piece);
            if !h.is_empty() {
                raw.push(h);
            }
        }
    }
    if !subtitle.is_empty() {
        let trimmed_sub = subtitle.trim();
        for (idx, piece) in split_subtitle_head(subtitle).into_iter().enumerate() {
            let seg = heuristic_segment(&piece);
            if !seg.is_empty() {
                raw.push(seg);
            }
            let piece_parsed = if idx == 0 && piece == trimmed_sub {
                ps.cloned()
                    .unwrap_or_else(|| parse_media_filename(&sanitize_subtitle_for_parse(&piece)))
            } else {
                parse_media_filename(&sanitize_subtitle_for_parse(&piece))
            };
            if !piece_parsed.title.trim().is_empty() {
                raw.push(piece_parsed.title.trim().to_owned());
            }
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut add_seg = |s: String| {
        let trimmed = s.trim();
        let norm = normalize_title(trimmed);
        if !norm.is_empty() && seen.insert(norm) {
            out.push(trimmed.to_owned());
        }
    };
    for s in raw {
        if RE_CJK_NUM_SEASON.is_match(&s) {
            let stripped = RE_CJK_NUM_SEASON.replace_all(&s, " ").into_owned();
            add_seg(s);
            add_seg(stripped);
        } else {
            add_seg(s);
        }
    }
    out
}

fn split_bracket_segments(title: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_bracket = false;
    for ch in title.chars() {
        match ch {
            '[' | '【' => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_owned());
                }
                cur.clear();
                in_bracket = true;
            }
            ']' | '】' => {
                if in_bracket && !cur.trim().is_empty() {
                    out.push(cur.trim().to_owned());
                }
                cur.clear();
                in_bracket = false;
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_owned());
    }
    out
}

fn has_movie_year_range(text: &str) -> bool {
    if let Some(cap) = RE_MOVIE_YEAR_RANGE.captures(text) {
        let y1: i32 = cap
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let y2: i32 = cap
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        return y1 >= 1900 && y2 > y1;
    }
    false
}

fn extract_episodes_from_parsed(
    title: &str,
    subtitle: &str,
    p: &ParsedMedia,
    ps: Option<&ParsedMedia>,
    season_hint: i32,
    episode_hint: i32,
) -> (i32, bool, Vec<i32>, bool, i32) {
    let combined = format!("{} {}", title.trim(), subtitle.trim())
        .trim()
        .to_owned();
    let mut season = 0_i32;
    let mut season_explicit = false;

    if p.season_explicit
        && let Some(s) = p.season
    {
        season = s;
        season_explicit = true;
    }
    if !season_explicit && let Some(s) = extract_season_from_parent_dirs(title) {
        season = s;
        season_explicit = true;
    }
    if !season_explicit {
        let s = extract_cjk_num_season(title);
        if s > 0 {
            season = s;
            season_explicit = true;
        }
    }
    if !season_explicit && !subtitle.is_empty() {
        if let Some(ps_val) = ps
            && ps_val.season_explicit
            && let Some(s) = ps_val.season
        {
            season = s;
            season_explicit = true;
        }
        if !season_explicit {
            let s = extract_cjk_num_season(subtitle);
            if s > 0 {
                season = s;
                season_explicit = true;
            }
        }
    }

    let mut ep_set = BTreeSet::new();
    let mut max_ep_hint = 0_i32;
    let mut is_pack = false;

    let mut add_range = |a: i32, b: i32| {
        if a <= 0 || b < a || b - a > 500 {
            return;
        }
        for e in a..=b {
            ep_set.insert(e);
        }
        if b > max_ep_hint {
            max_ep_hint = b;
        }
    };

    // Guard against misinterpreting single-episode part markers (e.g. S09E01-1) as an episode range.
    let is_single_ep_part =
        p.episode_part == "part" && p.episode_part_num > 0 && p.episode.unwrap_or(0) > 0;

    if !is_single_ep_part {
        if let Some(cap) = RE_SE_RANGE.captures(&combined) {
            let full = cap.get(0).unwrap();
            let tail = combined[full.end()..].to_ascii_lowercase();
            if !tail.starts_with("bit") && !tail.starts_with(".1") && !tail.starts_with(".0") {
                let s: i32 = cap
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                let a: i32 = cap
                    .get(2)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                let b: i32 = cap
                    .get(3)
                    .or_else(|| cap.get(4))
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                if s >= 0 && !season_explicit {
                    season = s;
                    season_explicit = true;
                }
                if b > a && b - a <= 200 {
                    add_range(a, b);
                }
            }
        } else if let Some(cap) = RE_EP_RANGE_ONLY.captures(&combined) {
            let full = cap.get(0).unwrap();
            let tail = combined[full.end()..].to_ascii_lowercase();
            if !tail.starts_with("bit") && !tail.starts_with(".1") && !tail.starts_with(".0") {
                let a: i32 = cap
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                let b: i32 = cap
                    .get(2)
                    .or_else(|| cap.get(3))
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                if b > a && b - a <= 200 {
                    add_range(a, b);
                }
            }
        } else if let (Some(a), Some(b)) = (p.episode, p.episode_end)
            && b > a
            && b - a <= 200
        {
            add_range(a, b);
        }
    }

    if let Some(cap) = RE_CJK_EP_RANGE.captures(&combined) {
        let a: i32 = cap
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let b: i32 = cap
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        add_range(a, b);
    }
    if !is_single_ep_part {
        let mut found_bracket_range: Option<(i32, i32)> = None;
        for text in [title, subtitle] {
            if text.trim().is_empty() {
                continue;
            }
            for cap in RE_BRACKET_EP_RANGE.captures_iter(text) {
                let a: i32 = cap
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                let b: i32 = cap
                    .get(2)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                if a > 0 && b > a && b - a <= 200 && a < 1900 && b < 1900 {
                    found_bracket_range = Some((a, b));
                    break;
                }
            }
            if found_bracket_range.is_some() {
                break;
            }
        }
        if let Some((a, b)) = found_bracket_range {
            drop(add_range);
            if ep_set.is_empty() {
                for e in a..=b {
                    ep_set.insert(e);
                }
                if b > max_ep_hint {
                    max_ep_hint = b;
                }
            }
        }
    }
    if let Some(cap) = RE_CJK_TOTAL_EP.captures(&combined) {
        let n: i32 = cap
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        if n > max_ep_hint {
            max_ep_hint = n;
        }
        is_pack = true;
    }
    if let Some(cap) = RE_CJK_UP_TO_EP.captures(&combined) {
        let n: i32 = cap
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        if n > max_ep_hint {
            max_ep_hint = n;
        }
    }

    if ep_set.is_empty() {
        let mut ep = p.episode.unwrap_or(0);
        if ep == 0
            && let Some(ps_val) = ps
        {
            ep = ps_val.episode.unwrap_or(0);
        }
        if ep == 0
            && let Some(cap) = RE_CJK_SINGLE_EP.captures(&combined)
        {
            ep = cap
                .get(1)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
        }
        if ep == 0 {
            for cap in RE_BRACKET_EP.captures_iter(title) {
                let n: i32 = cap
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                if n > 0 && n < 1900 && !matches!(n, 264 | 265 | 480 | 720 | 1080 | 2160) {
                    ep = n;
                    break;
                }
            }
        }
        if ep == 0 && episode_hint > 0 {
            ep = episode_hint;
        }
        if ep > 0 {
            ep_set.insert(ep);
            if ep > max_ep_hint {
                max_ep_hint = ep;
            }
        }
    }

    if !ep_set.is_empty() && !season_explicit {
        let roman = extract_unicode_roman_season(&combined);
        if roman > 0 {
            season = roman;
            season_explicit = true;
        }
    }
    if !season_explicit && season_hint > 0 {
        season = season_hint;
    }

    let mut episodes: Vec<i32> = ep_set.into_iter().collect();
    let is_special_zero = episodes.is_empty() && RE_SPECIAL_EP0.is_match(&combined);
    if is_special_zero {
        episodes.push(0);
    }
    if episodes.is_empty()
        && !is_special_zero
        && (season > 0 || RE_COMPLETE_PACK.is_match(&combined))
    {
        is_pack = true;
    }
    if episodes.len() > 1 {
        is_pack = true;
    }
    (season, season_explicit, episodes, is_pack, max_ep_hint)
}

fn normalize_resolution(q: &str, lower: &str) -> String {
    let q = q.trim().to_ascii_lowercase();
    if q.contains("2160") || q.contains("4k") {
        "2160p".to_owned()
    } else if q.contains("1080") {
        "1080p".to_owned()
    } else if q.contains("720") {
        "720p".to_owned()
    } else if q.contains("480") {
        "480p".to_owned()
    } else if lower.contains("2160p") || lower.contains("4k") || lower.contains("uhd") {
        "2160p".to_owned()
    } else if lower.contains("1080p") || lower.contains("1080i") {
        "1080p".to_owned()
    } else if lower.contains("720p") {
        "720p".to_owned()
    } else if lower.contains("480p") {
        "480p".to_owned()
    } else {
        String::new()
    }
}

fn normalize_source_tier(src: &str, rel_type: &str, lower: &str) -> String {
    let s = format!("{} {}", src.trim(), rel_type.trim()).to_ascii_lowercase();
    if s.contains("remux") || lower.contains("remux") {
        "remux".to_owned()
    } else if s.contains("blu-ray")
        || s.contains("bluray")
        || lower.contains("bluray")
        || lower.contains("blu-ray")
    {
        if lower.contains("bdrip")
            || lower.contains("encode")
            || lower.contains("x265")
            || lower.contains("x264")
        {
            "rip".to_owned()
        } else {
            "blu-ray".to_owned()
        }
    } else if s.contains("web-dl")
        || s.contains("webdl")
        || lower.contains("web-dl")
        || lower.contains("webdl")
    {
        "web-dl".to_owned()
    } else if s.contains("webrip")
        || s.contains("bdrip")
        || lower.contains("webrip")
        || lower.contains("bdrip")
    {
        "rip".to_owned()
    } else if s.contains("hdtv") || lower.contains("hdtv") {
        "tv".to_owned()
    } else {
        String::new()
    }
}

fn normalize_video_codec(vc: &str, lower: &str) -> String {
    let c = vc.trim().to_ascii_lowercase();
    if c.contains("265")
        || c.contains("hevc")
        || lower.contains("x265")
        || lower.contains("h265")
        || lower.contains("h.265")
        || lower.contains("hevc")
    {
        "hevc".to_owned()
    } else if c.contains("264")
        || c.contains("avc")
        || lower.contains("x264")
        || lower.contains("h264")
        || lower.contains("h.264")
        || lower.contains("avc")
    {
        "avc".to_owned()
    } else if c.contains("av1") || lower.contains("av1") {
        "av1".to_owned()
    } else {
        String::new()
    }
}

fn canonical_hdr_list(tags: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for t in tags {
        let c = canonical_hdr(t);
        if !c.is_empty() {
            set.insert(c);
        }
    }
    set.into_iter().collect()
}

fn detect_hdr_fallback(lower: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    if lower.contains("hdr10+") {
        set.insert("HDR10+".to_owned());
    } else if lower.contains("hdr10") || RE_HDR_FALLBACK_WORD.is_match(lower) {
        set.insert("HDR10".to_owned());
    }
    if RE_DV_FALLBACK_WORD.is_match(lower) {
        set.insert("DV".to_owned());
    }
    if RE_HLG_FALLBACK_WORD.is_match(lower) {
        set.insert("HLG".to_owned());
    }
    set.into_iter().collect()
}

fn extract_subtitle_langs(
    parsed_subs: &[String],
    has_zh_hint: bool,
    combined: &str,
) -> Vec<String> {
    let mut set = BTreeSet::new();
    if has_zh_hint {
        set.insert("zh".to_owned());
    }
    for s in parsed_subs {
        let ls = s.to_ascii_lowercase();
        if ls.contains('中')
            || ls.contains("zh")
            || ls.contains("chs")
            || ls.contains("cht")
            || ls.contains('简')
            || ls.contains('繁')
        {
            set.insert("zh".to_owned());
        } else if ls.contains('英') || ls.contains("en") {
            set.insert("en".to_owned());
        } else if ls.contains('日') || ls.contains("ja") || ls.contains("jp") {
            set.insert("ja".to_owned());
        }
    }
    if RE_ZH_SUB.is_match(combined) {
        set.insert("zh".to_owned());
    }
    if RE_EN_SUB.is_match(combined) {
        set.insert("en".to_owned());
    }
    if RE_JA_SUB.is_match(combined) {
        set.insert("ja".to_owned());
    }
    set.into_iter().collect()
}

fn extract_audio_langs(parsed_audio: &[String], combined: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for a in parsed_audio {
        let la = a.to_ascii_lowercase();
        if la.contains('国')
            || la.contains('國')
            || la.contains('粤')
            || la.contains('粵')
            || la.contains("zh")
            || la.contains("mandarin")
            || la.contains("cantonese")
        {
            set.insert("zh".to_owned());
        } else if la.contains('英') || la.contains("en") {
            set.insert("en".to_owned());
        } else if la.contains('日') || la.contains("ja") || la.contains("jp") {
            set.insert("ja".to_owned());
        }
    }
    if RE_ZH_AUDIO.is_match(combined) {
        set.insert("zh".to_owned());
    }
    if RE_EN_AUDIO.is_match(combined) {
        set.insert("en".to_owned());
    }
    if RE_JA_AUDIO.is_match(combined) {
        set.insert("ja".to_owned());
    }
    set.into_iter().collect()
}

fn extract_platforms(combined: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for (id, re) in RE_PLATFORMS.iter() {
        if re.is_match(combined) {
            set.insert((*id).to_owned());
        }
    }
    set.into_iter().collect()
}

fn extract_release_group_fallback(title: &str) -> String {
    let mut t = title.trim();
    if t.is_empty() {
        return String::new();
    }
    let lower = t.to_ascii_lowercase();
    for ext in [".mkv", ".mp4", ".ts", ".m2ts", ".avi", ".mov", ".iso"] {
        if lower.ends_with(ext) {
            t = t[..t.len() - ext.len()].trim();
            break;
        }
    }
    if let Some(cap) = RE_TRAILING_GROUP.captures(t)
        && let Some(m) = cap.get(1)
    {
        let g = m.as_str().trim();
        if !NON_GROUP_TOKENS.contains(g.to_ascii_lowercase().as_str()) {
            return g.to_owned();
        }
    }
    if let Some(cap) = RE_LEADING_FANSUB.captures(t)
        && let Some(m) = cap.get(1)
    {
        let g = m.as_str().trim();
        if !g.is_empty() && !NON_GROUP_TOKENS.contains(g.to_ascii_lowercase().as_str()) {
            return g.to_owned();
        }
    }
    String::new()
}

/// Parses normalized identity & quality attributes from a `CandidateIdentityInput`.
pub fn parse_candidate(cand: &CandidateIdentityInput) -> ParsedCandidate {
    let p = parse_title_safely(&cand.title);
    let sanitized_sub = sanitize_subtitle_for_parse(&cand.subtitle);
    let ps = if sanitized_sub.is_empty() {
        None
    } else {
        Some(parse_media_filename(&sanitized_sub))
    };

    let combined = format!("{} {}", cand.title.trim(), cand.subtitle.trim())
        .trim()
        .to_owned();
    let lower_combined = combined.to_ascii_lowercase();

    let (season, season_explicit, episodes, is_pack, max_ep) = extract_episodes_from_parsed(
        &cand.title,
        &cand.subtitle,
        &p,
        ps.as_ref(),
        cand.season_hint,
        cand.episode_hint,
    );

    let year = p
        .year
        .filter(|&y| y > 0)
        .or_else(|| ps.as_ref().and_then(|v| v.year).filter(|&y| y > 0))
        .unwrap_or(0);

    let mut hdrs = canonical_hdr_list(&p.hdr_formats);
    if hdrs.is_empty() && !p.hdr.trim().is_empty() {
        hdrs = canonical_hdr_list(std::slice::from_ref(&p.hdr));
    }
    if hdrs.is_empty() {
        hdrs = detect_hdr_fallback(&lower_combined);
    }
    let is_dv_p5 = RE_DV_P5.is_match(&combined);
    if is_dv_p5 && !hdrs.iter().any(|h| h == "DV") {
        hdrs.push("DV".to_owned());
        hdrs.sort();
    }

    let sub_langs = extract_subtitle_langs(
        &p.subtitles,
        p.has_chinese_sub || ps.as_ref().is_some_and(|v| v.has_chinese_sub),
        &combined,
    );
    let audio_langs = extract_audio_langs(&p.audio_languages, &combined);
    let platforms = extract_platforms(&combined);

    let release_group = if !p.release_group.trim().is_empty() {
        p.release_group.trim().to_owned()
    } else {
        extract_release_group_fallback(&cand.title)
    };

    let mut is_variety_extra = false;
    let mut variant_label = p.variant_label.clone();
    let mut part_num = p.episode_part_num;
    if !is_pack {
        if p.content_kind == CONTENT_KIND_EXTRA {
            is_variety_extra = true;
        } else if let Some(ref ps_val) = ps {
            if ps_val.content_kind == CONTENT_KIND_EXTRA {
                let stripped = RE_INCLUDES_BONUS_PACK.replace_all(&cand.subtitle, " ");
                let ps_stripped = parse_media_filename(&sanitize_subtitle_for_parse(&stripped));
                if ps_stripped.content_kind == CONTENT_KIND_EXTRA {
                    is_variety_extra = true;
                    if !ps_stripped.variant_label.is_empty() {
                        variant_label = ps_stripped.variant_label;
                    }
                }
            }
            if part_num == 0 && ps_val.episode_part == "part" {
                part_num = ps_val.episode_part_num;
            }
        }
    }

    let allow_explicit_s00_special = season_explicit && season == 0 && !episodes.is_empty();
    let is_sample_or_trailer = is_candidate_sample_or_trailer(
        &cand.title,
        &cand.subtitle,
        is_pack || allow_explicit_s00_special,
    );
    let air_date = p
        .air_date
        .clone()
        .or_else(|| ps.as_ref().and_then(|v| v.air_date.clone()));

    ParsedCandidate {
        title_segments: extract_title_segments(&cand.title, &cand.subtitle, &p, ps.as_ref()),
        year,
        year_range: has_movie_year_range(&cand.title),
        season,
        season_explicit,
        episodes,
        is_season_pack: is_pack,
        max_episode_hint: max_ep,
        resolution: normalize_resolution(&p.resolution, &lower_combined),
        source_tier: normalize_source_tier(&p.source, &p.release_type, &lower_combined),
        video_codec: normalize_video_codec(&p.video_codec, &lower_combined),
        hdr_formats: hdrs,
        is_dv_p5,
        subtitle_languages: sub_langs,
        audio_languages: audio_langs,
        platforms,
        release_group,
        is_variety_extra,
        is_sample_or_trailer,
        variant_label,
        episode_part_num: part_num,
        air_date,
    }
}

// =============================================================================
// Prepared Identity & Level-1 Matching
// =============================================================================

fn collect_normalized_aliases(media: &MediaIdentity) -> Vec<NormAlias> {
    let mut inputs = Vec::with_capacity(media.aliases.len() + 2);
    if !media.title.trim().is_empty() {
        inputs.push(media.title.trim().to_owned());
    }
    if !media.original_title.trim().is_empty() {
        inputs.push(media.original_title.trim().to_owned());
    }
    for a in &media.aliases {
        if !a.trim().is_empty() {
            inputs.push(a.trim().to_owned());
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in inputs {
        let norm = normalize_title(&raw);
        if norm.is_empty() || !seen.insert(norm.clone()) {
            continue;
        }
        let runes = norm.chars().count();
        let is_short = is_short_alias(&norm);
        out.push(NormAlias {
            raw,
            norm,
            runes,
            is_short,
        });
    }
    out
}

/// Precomputes normalized aliases and season-name combos for repeated candidate matching.
pub fn prepare_media_identity(media: MediaIdentity) -> PreparedMediaIdentity {
    let aliases = collect_normalized_aliases(&media);
    let mut combos = Vec::new();
    for (&sn, sname) in &media.season_names {
        let ns = normalize_title(sname);
        if ns.is_empty() || ns.starts_with("season") || ns.starts_with('第') {
            continue;
        }
        combos.push((sn, ns));
    }
    combos.sort_by_key(|(sn, _)| *sn);
    let mut season_combos = HashMap::new();
    for al in &aliases {
        for (sn, ns) in &combos {
            let key = format!("{}{}", al.norm, ns);
            season_combos
                .entry(key)
                .or_insert_with(|| AliasSeasonMatch {
                    raw: al.raw.clone(),
                    season: *sn,
                });
        }
    }
    PreparedMediaIdentity {
        media,
        aliases,
        season_combos,
    }
}

/// Performs Level-1 identity matching against a `MediaIdentity`.
pub fn match_candidate_identity(
    media: &MediaIdentity,
    cand: &CandidateIdentityInput,
    parsed: &ParsedCandidate,
) -> IdentityMatch {
    let prepared = prepare_media_identity(media.clone());
    match_prepared_identity(&prepared, cand, parsed)
}

/// Performs Level-1 identity matching using a precomputed `PreparedMediaIdentity`.
pub fn match_prepared_identity(
    pm: &PreparedMediaIdentity,
    cand: &CandidateIdentityInput,
    parsed: &ParsedCandidate,
) -> IdentityMatch {
    let media = &pm.media;
    let cat = cand.category.trim().to_ascii_lowercase();

    // 1. Category & non-video / audiobook coarse reject.
    if matches!(
        cat.as_str(),
        "music"
            | "audio"
            | "audiobook"
            | "ebook"
            | "book"
            | "software"
            | "game"
            | "ost"
            | "有声书"
            | "有声小说"
            | "电子书"
            | "音乐"
    ) {
        return IdentityMatch {
            reject_reason: "category_mismatch:non_video".to_owned(),
            ..Default::default()
        };
    }
    if media.kind == "movie" && cat == "tv" {
        return IdentityMatch {
            reject_reason: "category_mismatch:tv".to_owned(),
            ..Default::default()
        };
    }
    if media.kind == "tv" && cat == "movie" {
        return IdentityMatch {
            reject_reason: "category_mismatch:movie".to_owned(),
            ..Default::default()
        };
    }
    let combined_raw = format!("{} {}", cand.title, cand.subtitle);
    if parsed.resolution.is_empty()
        && parsed.source_tier.is_empty()
        && parsed.video_codec.is_empty()
        && RE_NON_VIDEO_AUDIOBOOK.is_match(&combined_raw)
    {
        return IdentityMatch {
            reject_reason: "non_video_audiobook".to_owned(),
            ..Default::default()
        };
    }

    // 1b. Sample / trailer / extra blocking (reuses organizer `is_ignored_sample_or_extra`).
    if parsed.is_sample_or_trailer {
        return IdentityMatch {
            reject_reason: "sample_or_extra".to_owned(),
            ..Default::default()
        };
    }

    // 2. Movie multi-year anthology/collection guard (e.g., "Fast & Furious 2001-2023").
    if media.kind == "movie" && parsed.year_range {
        return IdentityMatch {
            reject_reason: "movie_year_range_collection".to_owned(),
            ..Default::default()
        };
    }

    // 2b. Standalone variety extra release guard (加更版/纯享版/VIP/Plus).
    if media.kind == "tv" && parsed.is_variety_extra && !parsed.is_season_pack {
        let label = if parsed.variant_label.trim().is_empty() {
            "extra"
        } else {
            parsed.variant_label.trim()
        };
        return IdentityMatch {
            reject_reason: format!("variety_extra_variant:{label}"),
            ..Default::default()
        };
    }

    // 3. External ID check: exact match wins; mismatch flags id_conflict without hard veto.
    let mut id_conflict = false;
    if media.tmdb_id > 0 && cand.tmdb_id > 0 {
        if media.tmdb_id == cand.tmdb_id {
            if media.kind == "movie"
                && cat != "movie"
                && (parsed.season > 0 || !parsed.episodes.is_empty() || parsed.is_season_pack)
            {
                return IdentityMatch {
                    reject_reason: "tmdb_cross_kind_tv_signal_on_movie".to_owned(),
                    ..Default::default()
                };
            }
            return finalize_unit_match(
                media,
                parsed,
                0,
                IdentityMatch {
                    matched: true,
                    by_external_id: true,
                    confidence: 1.0,
                    coverage: 1.0,
                    matched_by: "tmdb_id".to_owned(),
                    ..Default::default()
                },
            );
        }
        id_conflict = true;
    }
    if !media.imdb_id.trim().is_empty() && !cand.imdb_id.trim().is_empty() {
        if media
            .imdb_id
            .trim()
            .eq_ignore_ascii_case(cand.imdb_id.trim())
        {
            return finalize_unit_match(
                media,
                parsed,
                0,
                IdentityMatch {
                    matched: true,
                    by_external_id: true,
                    confidence: 0.98,
                    coverage: 1.0,
                    matched_by: "imdb_id".to_owned(),
                    ..Default::default()
                },
            );
        }
        id_conflict = true;
    }
    if !media.douban_id.trim().is_empty() && !cand.douban_id.trim().is_empty() {
        if media.douban_id.trim() == cand.douban_id.trim() {
            return finalize_unit_match(
                media,
                parsed,
                0,
                IdentityMatch {
                    matched: true,
                    by_external_id: true,
                    confidence: 0.95,
                    coverage: 1.0,
                    matched_by: "douban_id".to_owned(),
                    ..Default::default()
                },
            );
        }
        id_conflict = true;
    }

    // 4. Title/alias matching.
    if pm.aliases.is_empty() || parsed.title_segments.is_empty() {
        return IdentityMatch {
            reject_reason: "no_aliases_or_segments".to_owned(),
            ..Default::default()
        };
    }

    let mut best_cov = 0.0_f64;
    let mut best_alias = String::new();
    let mut best_by = String::new();
    let mut best_season_from_combo = 0_i32;
    let mut short_alias_rejected = false;

    for raw_seg in &parsed.title_segments {
        let seg_norm = normalize_title(raw_seg);
        if seg_norm.is_empty() {
            continue;
        }
        // 4a. Season-name combo O(1) lookup (e.g. "中餐厅·南洋拾光季").
        if let Some(hit) = pm.season_combos.get(&seg_norm) {
            best_cov = 1.0;
            best_alias = hit.raw.clone();
            best_by = "alias_season_name".to_owned();
            best_season_from_combo = hit.season;
            break;
        }

        let seg_runes = seg_norm.chars().count();
        for al in &pm.aliases {
            if al.runes == 0 {
                continue;
            }
            if !seg_norm.contains(&al.norm) && !al.norm.contains(&seg_norm) {
                continue;
            }

            // 4b. Short-alias guardrail (<= 2 CJK chars OR <= 4 ASCII chars):
            // Must have strict word boundary (exact normalized segment equality) AND year confirmation
            // (external ID confirmation already short-circuited in step 3). For TV shows with
            // structural season/episode/pack markers, undated weekly releases (`parsed.year == 0`)
            // or later-season years (`parsed.year >= media.year`) are allowed.
            if al.is_short {
                let exact_boundary = seg_norm == al.norm;
                let mut year_ok = media.year > 0 && parsed.year == media.year;
                if !year_ok
                    && media.kind == "tv"
                    && (parsed.season > 0 || !parsed.episodes.is_empty() || parsed.is_season_pack)
                    && (parsed.year == 0 || (media.year > 0 && parsed.year >= media.year))
                {
                    year_ok = true;
                }
                if !exact_boundary || !year_ok {
                    short_alias_rejected = true;
                    continue;
                }
            }

            let min_len = al.runes.min(seg_runes) as f64;
            let max_len = al.runes.max(seg_runes) as f64;
            let cov = min_len / max_len;
            if cov >= MIN_ALIAS_COVERAGE && cov > best_cov {
                best_cov = cov;
                best_alias = al.raw.clone();
                best_by = "alias_coverage".to_owned();
            }
        }
    }

    if best_cov < MIN_ALIAS_COVERAGE {
        return IdentityMatch {
            reject_reason: if short_alias_rejected {
                "short_alias_requires_exact_year".to_owned()
            } else {
                "alias_coverage_below_threshold".to_owned()
            },
            ..Default::default()
        };
    }

    // 5. Year constraints (movies ±1, TV premiere year lower bound).
    if media.year > 0 && parsed.year > 0 {
        if media.kind == "movie" {
            let diff = (media.year - parsed.year).abs();
            if diff > MOVIE_YEAR_TOLERANCE {
                return IdentityMatch {
                    reject_reason: format!("movie_year_mismatch:{}!={}", parsed.year, media.year),
                    ..Default::default()
                };
            }
        } else if media.kind == "tv" && parsed.year < media.year - TV_PREMIERE_YEAR_TOLERANCE {
            return IdentityMatch {
                reject_reason: format!("tv_year_before_premiere:{}<{}", parsed.year, media.year),
                ..Default::default()
            };
        }
    }

    // 5b. Twin-movie / same-title remake disambiguation guardrail.
    if media.kind == "movie" && !media.identity_twins.is_empty() {
        let matched_norm = normalize_title(&best_alias);
        let has_ambiguous_twin = media.identity_twins.iter().any(|tw| {
            let year_close = tw.year == 0
                || parsed.year == 0
                || (tw.year - parsed.year).abs() <= MOVIE_YEAR_TOLERANCE;
            if !year_close {
                return false;
            }
            let tw_title = normalize_title(&tw.title);
            let tw_orig = normalize_title(&tw.original_title);
            tw_title == matched_norm || (!tw_orig.is_empty() && tw_orig == matched_norm)
        });
        if has_ambiguous_twin {
            return IdentityMatch {
                reject_reason: "twin_movie_requires_external_id".to_owned(),
                ..Default::default()
            };
        }
    }

    // 6. Genre 16 animation vs. live-action disambiguation.
    if !media.genre_ids.is_empty() {
        let is_anim = media.genre_ids.contains(&TMDB_GENRE_ANIMATION);
        let cand_anim = has_animation_signal(&cat, &cand.title, &cand.subtitle);
        if !is_anim && cand_anim && !media_mentions_animation(media) {
            return IdentityMatch {
                reject_reason: "animation_signal_on_live_action".to_owned(),
                ..Default::default()
            };
        }
        if is_anim
            && !cand_anim
            && has_explicit_live_action_signal(&cand.title, &cand.subtitle)
            && !media_mentions_live_action(media)
        {
            return IdentityMatch {
                reject_reason: "live_action_signal_on_animation".to_owned(),
                ..Default::default()
            };
        }
    }

    let mut conf = 0.70 + 0.25 * best_cov;
    if id_conflict {
        conf *= 0.6;
    }
    let res = IdentityMatch {
        matched: true,
        by_external_id: false,
        id_conflict,
        confidence: conf,
        coverage: best_cov,
        matched_alias: best_alias,
        matched_by: best_by,
        ..Default::default()
    };
    finalize_unit_match(media, parsed, best_season_from_combo, res)
}

fn finalize_unit_match(
    media: &MediaIdentity,
    parsed: &ParsedCandidate,
    combo_season: i32,
    mut m: IdentityMatch,
) -> IdentityMatch {
    if media.kind == "movie" {
        if !m.by_external_id && (parsed.season > 0 || !parsed.episodes.is_empty()) {
            return IdentityMatch {
                reject_reason: "tv_unit_on_movie".to_owned(),
                ..Default::default()
            };
        }
        m.season = 0;
        m.episodes = vec![0];
        m.is_season_pack = false;
        return m;
    }

    let mut season = parsed.season;
    if combo_season > 0 && !parsed.season_explicit && season == 0 {
        season = combo_season;
    }
    if !parsed.season_explicit && season == 0 {
        season = 1;
    }
    m.season = season;
    m.episodes = parsed.episodes.clone();
    m.is_season_pack = parsed.is_season_pack || parsed.episodes.is_empty();
    m
}

/// Detects same-title same-year twin movies from a TMDB search result list.
pub fn detect_identity_twins(media: &MediaIdentity, pool: &[IdentityTwin]) -> Vec<IdentityTwin> {
    if media.kind != "movie" {
        return Vec::new();
    }
    let norm_title = normalize_title(&media.title);
    let norm_orig = normalize_title(&media.original_title);
    pool.iter()
        .filter(|tw| {
            if tw.tmdb_id == media.tmdb_id {
                return false;
            }
            if media.year > 0 && tw.year > 0 && (tw.year - media.year).abs() > MOVIE_YEAR_TOLERANCE
            {
                return false;
            }
            let tt = normalize_title(&tw.title);
            let to = normalize_title(&tw.original_title);
            (!norm_title.is_empty() && (tt == norm_title || to == norm_title))
                || (!norm_orig.is_empty() && (tt == norm_orig || to == norm_orig))
        })
        .cloned()
        .collect()
}

pub fn has_animation_signal(cat: &str, title: &str, subtitle: &str) -> bool {
    if matches!(
        cat.trim().to_ascii_lowercase().as_str(),
        "anime" | "animation" | "动漫" | "动画" | "国漫"
    ) {
        return true;
    }
    let combined = format!("{} {}", title.trim(), subtitle.trim());
    if combined.trim().is_empty() {
        return false;
    }
    if RE_EXPLICIT_ANIMATION_TAG.is_match(&combined) {
        return true;
    }
    let cleaned = RE_ANIMATION_FALSE_POSITIVE.replace_all(&combined, " ");
    RE_ANIMATION_KEYWORD.is_match(&cleaned)
}

pub fn has_explicit_live_action_signal(title: &str, subtitle: &str) -> bool {
    let combined = format!("{} {}", title.trim(), subtitle.trim());
    if combined.trim().is_empty() {
        return false;
    }
    if RE_EXPLICIT_LIVE_ACTION_TAG.is_match(&combined) {
        return true;
    }
    for cap in RE_PT_GENRE_FIELD.captures_iter(&combined) {
        let Some(m) = cap.get(1) else { continue };
        let mut segment = m.as_str().trim();
        if let Some(stop) = RE_PT_GENRE_FIELD_STOP.find(segment) {
            segment = segment[..stop.start()].trim();
        }
        if segment.chars().count() < 2 {
            continue;
        }
        if !has_animation_signal("", segment, "") {
            return true;
        }
    }
    false
}

fn media_mentions_animation(media: &MediaIdentity) -> bool {
    if has_animation_signal("", &media.title, &media.original_title) {
        return true;
    }
    media
        .aliases
        .iter()
        .any(|a| has_animation_signal("", a, ""))
}

fn media_mentions_live_action(media: &MediaIdentity) -> bool {
    let combined = format!("{} {}", media.title, media.original_title);
    if RE_EXPLICIT_LIVE_ACTION_TAG.is_match(&combined) {
        return true;
    }
    media
        .aliases
        .iter()
        .any(|a| RE_EXPLICIT_LIVE_ACTION_TAG.is_match(a))
}

// =============================================================================
// Pending Unit Matching (Multi-Ep, Season Pack, Absolute Ep Map, 7-Day Future Guard)
// =============================================================================

fn parse_air_year(air_date: &str) -> i32 {
    let trimmed = air_date.trim();
    trimmed
        .get(..4)
        .and_then(|prefix| prefix.parse::<i32>().ok())
        .filter(|&y| (1900..=2100).contains(&y))
        .unwrap_or(0)
}

/// Returns `true` if `air_date` (`YYYY-MM-DD`) is strictly more than `lead_days` after `now`.
pub fn is_far_future_air_date(air_date: &str, now: DateTime<Utc>, lead_days: i64) -> bool {
    let trimmed = air_date.trim();
    let Some(date_str) = trimmed.get(..10) else {
        return false;
    };
    let Ok(aired) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
        return false;
    };
    let cutoff = (now + ChronoDuration::days(lead_days)).date_naive();
    aired > cutoff
}

/// Maps a verified candidate to the subset of pending wanted items it satisfies, enforcing:
/// - Explicit season 0 isolation & unmarked season-1 defaults
/// - Multi-episode ranges (`E01-E03`), season packs (`S01 Complete` / `全24集`), and cross-season absolute numbering
/// - 7-day future air-date guardrail to prevent premature grabbing of far-future unaired episodes
#[allow(clippy::too_many_arguments)]
pub fn match_candidate_to_pending_units(
    now: DateTime<Utc>,
    media_kind: &str,
    media_year: i32,
    cand: &CandidateIdentityInput,
    parsed: &ParsedCandidate,
    id_match: &IdentityMatch,
    seasons: &[MediaSeasonRow],
    pending: &[SubscriptionWantedItemRow],
) -> Vec<SubscriptionWantedItemRow> {
    if media_kind.eq_ignore_ascii_case("movie") {
        // Match Go `pipeline.go:4128`: do not block movie candidates with the 7-day TV season-pack
        // future air-date guard (streaming/digital leaks often precede regional theatrical dates).
        return pending.to_vec();
    }

    let mut cand_season = parsed.season;
    if cand_season == 0 && id_match.matched_by == "alias_season_name" && id_match.season > 0 {
        cand_season = id_match.season;
    }

    let mut season_air_year: HashMap<i32, i32> = HashMap::new();
    let mut series_floor_year = 0_i32;
    let mut record_floor = |y: i32| {
        if y > 0 && (series_floor_year == 0 || y < series_floor_year) {
            series_floor_year = y;
        }
    };
    if media_year > 0 {
        record_floor(media_year);
    }

    let mut season_ep_counts: Vec<(i32, i32)> = Vec::new();
    for ms in seasons {
        if ms.season_number > 0 && ms.episode_count > 0 {
            season_ep_counts.push((ms.season_number as i32, ms.episode_count as i32));
        }
        let y = parse_air_year(&ms.air_date);
        if y > 0 {
            season_air_year.entry(ms.season_number as i32).or_insert(y);
            if ms.season_number > 0 {
                record_floor(y);
            }
        }
    }
    for w in pending {
        let y = parse_air_year(&w.air_date);
        if y > 0 {
            season_air_year.entry(w.season_number as i32).or_insert(y);
            if w.season_number > 0 {
                record_floor(y);
            }
        }
    }
    let s1_year = season_air_year.get(&1).copied().unwrap_or(0);
    if s1_year > 0 {
        record_floor(s1_year);
    }

    let sk_low = cand.source_kind.trim().to_ascii_lowercase();
    let is_cloud_share = matches!(
        sk_low.as_str(),
        "cloud_share" | "115_share" | "tg" | "pansou" | "dian115"
    );
    let is_multi_file_offline =
        sk_low == "ed2k" && (cand.download_url.contains('\n') || cand.ed2k.contains('\n'));
    let is_multi_file_pack = is_cloud_share || is_multi_file_offline;

    // Align unmarked later-season single episodes by year before episode-list matching
    // (e.g. `Severance.2025.EP03` when S1 aired 2022 and S2 aired 2025 -> infer cand_season = 2).
    if cand_season == 0 && !parsed.season_explicit && parsed.year > 0 {
        let mut year_matched_seasons: Vec<i32> = season_air_year
            .iter()
            .filter_map(|(&s, &y)| {
                (s > 1
                    && y > 0
                    && (parsed.year - y).abs() <= 1
                    && (s1_year == 0 || parsed.year > s1_year))
                    .then_some(s)
            })
            .collect();
        year_matched_seasons.sort_unstable();
        year_matched_seasons.dedup();
        if year_matched_seasons.len() == 1 {
            cand_season = year_matched_seasons[0];
        }
    }

    // Remap absolute episode numbers (e.g. anime ep 25 -> S02E01) using organizer's variety mapper.
    let remapped_coords: Vec<(i32, i32)> = parsed
        .episodes
        .iter()
        .map(|&ep| {
            let src_s = if cand_season > 0 { cand_season } else { 1 };
            map_absolute_episode(src_s, ep, parsed.season_explicit, &season_ep_counts)
        })
        .collect();

    let mut out = Vec::new();
    for w in pending {
        let ws = w.season_number as i32;
        let we = w.episode_number as i32;

        // Check absolute-remapped coordinates first when explicit episodes exist.
        // Match Go `pipeline.go:4236`: do NOT apply the 7-day future air-date guard to explicit
        // single episodes so early VIP/pre-release episodes (超前点播) can still match.
        if !remapped_coords.is_empty() {
            let direct_hit = if parsed.season_explicit && cand_season == 0 {
                ws == 0 && parsed.episodes.contains(&we)
            } else {
                remapped_coords.iter().any(|&(ms, me)| ms == ws && me == we)
            };
            if direct_hit {
                // Year check on unmarked / non-ID-matched releases
                let target_year = season_air_year.get(&ws).copied().unwrap_or(0);
                if parsed.year > 0 && !is_multi_file_offline && !id_match.by_external_id {
                    let floor_y = if series_floor_year > 0 {
                        series_floor_year
                    } else {
                        target_year
                    };
                    if floor_y > 0 && parsed.year < floor_y - 1 {
                        continue;
                    }
                }
                out.push(w.clone());
            }
            continue;
        }

        // 7-day future air-date guard applies strictly to implicit TV season packs.
        if is_far_future_air_date(&w.air_date, now, SEASON_PACK_FUTURE_AIR_LEAD_DAYS) {
            continue;
        }

        // Season pack / whole-series match (no explicit episode list).
        if parsed.season_explicit && cand_season == 0 {
            if ws != 0 {
                continue;
            }
        } else if cand_season > 0 && ws != cand_season {
            continue;
        }

        let target_year = season_air_year.get(&ws).copied().unwrap_or(0);
        if cand_season == 0 && !parsed.season_explicit {
            if ws == 0 && !is_multi_file_pack {
                continue;
            }
            if parsed.year > 0
                && target_year > 0
                && parsed.year < target_year - 1
                && !is_multi_file_offline
            {
                continue;
            }
            if ws > 1 && !is_multi_file_pack {
                let explicit_later_season = parsed.year > 0
                    && target_year > 0
                    && (parsed.year - target_year).abs() <= 1
                    && (s1_year == 0 || parsed.year > s1_year);
                if !explicit_later_season {
                    continue;
                }
            }
        } else if parsed.year > 0 && !is_multi_file_offline && !id_match.by_external_id {
            let floor_y = if series_floor_year > 0 {
                series_floor_year
            } else {
                target_year
            };
            if floor_y > 0 && parsed.year < floor_y - 1 {
                continue;
            }
        }

        // Guard against matching an unnumbered non-pack torrent/magnet (no explicit episodes,
        // no season, no pack/complete keyword) to arbitrary high-numbered ongoing episodes.
        if !is_multi_file_pack && !parsed.is_season_pack && cand_season == 0 {
            continue;
        }
        if !is_multi_file_pack && parsed.max_episode_hint > 0 && we > parsed.max_episode_hint {
            continue;
        }

        if parsed.is_season_pack || is_multi_file_pack || (cand_season > 0 && cand_season == ws) {
            out.push(w.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn blocks_low_coverage_substring_and_matches_season_name_combo() {
        let media = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 999001,
            title: "金特务：本色回归".into(),
            aliases: vec!["Mr Kim".into(), "金部长".into()],
            ..Default::default()
        };
        let cand = CandidateIdentityInput {
            title: "The.Dream.Life.of.Mr.Kim.S01E01.1080p.NF.WEB-DL.H264-GROUP".into(),
            ..Default::default()
        };
        let m = match_candidate_identity(&media, &cand, &parse_candidate(&cand));
        assert!(!m.matched);
        assert_eq!(m.reject_reason, "alias_coverage_below_threshold");

        let mut variety = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 888001,
            title: "中餐厅".into(),
            aliases: vec!["The Chinese Restaurant".into()],
            ..Default::default()
        };
        variety.season_names.insert(10, "南洋拾光季".into());
        let v_cand = CandidateIdentityInput {
            title: "中餐厅·南洋拾光季.S10E01.2160p.WEB-DL.H265-Group".into(),
            ..Default::default()
        };
        let vm = match_candidate_identity(&variety, &v_cand, &parse_candidate(&v_cand));
        assert!(vm.matched);
        assert_eq!(vm.matched_by, "alias_season_name");
        assert_eq!(vm.season, 10);
        assert_eq!(vm.episodes, vec![1]);
    }

    #[test]
    fn short_alias_guardrail_enforces_boundary_and_year_or_id() {
        let up = MediaIdentity {
            kind: "movie".into(),
            tmdb_id: 14160,
            imdb_id: "tt1049413".into(),
            title: "飞屋环游记".into(),
            year: 2009,
            aliases: vec!["Up".into()],
            ..Default::default()
        };
        // Wrong year rejected
        let wrong_year = CandidateIdentityInput {
            title: "Up.2010.1080p.BluRay.x264-GRP".into(),
            ..Default::default()
        };
        let r1 = match_candidate_identity(&up, &wrong_year, &parse_candidate(&wrong_year));
        assert!(!r1.matched);
        assert_eq!(r1.reject_reason, "short_alias_requires_exact_year");

        // Missing year rejected
        let no_year = CandidateIdentityInput {
            title: "Up.1080p.BluRay.x264-GRP".into(),
            ..Default::default()
        };
        assert!(!match_candidate_identity(&up, &no_year, &parse_candidate(&no_year)).matched);

        // Exact year matched
        let good = CandidateIdentityInput {
            title: "Up.2009.1080p.BluRay.x264-GRP".into(),
            ..Default::default()
        };
        assert!(match_candidate_identity(&up, &good, &parse_candidate(&good)).matched);

        // External IMDb ID confirms short alias even without year
        let by_id = CandidateIdentityInput {
            title: "Up.1080p.BluRay.x264-GRP".into(),
            imdb_id: "tt1049413".into(),
            ..Default::default()
        };
        let r_id = match_candidate_identity(&up, &by_id, &parse_candidate(&by_id));
        assert!(r_id.matched && r_id.by_external_id);

        // <=2 CJK chars ("三体") & <=4 ASCII ("Silo")
        let santi = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 200001,
            title: "三体".into(),
            year: 2023,
            ..Default::default()
        };
        // Undated weekly TV episode WITH structural SxxExx marker is allowed (D3-P1-5)
        let santi_weekly = CandidateIdentityInput {
            title: "三体.S01E01.2160p.WEB-DL.mkv".into(),
            ..Default::default()
        };
        assert!(
            match_candidate_identity(&santi, &santi_weekly, &parse_candidate(&santi_weekly))
                .matched
        );
        // Markerless undated TV release MUST still be rejected
        let santi_markerless = CandidateIdentityInput {
            title: "三体.2160p.WEB-DL.mkv".into(),
            ..Default::default()
        };
        assert!(
            !match_candidate_identity(
                &santi,
                &santi_markerless,
                &parse_candidate(&santi_markerless)
            )
            .matched
        );
        let santi_embed = CandidateIdentityInput {
            title: "三体前传.2023.S01E01.2160p.WEB-DL.mkv".into(),
            ..Default::default()
        };
        assert!(
            !match_candidate_identity(&santi, &santi_embed, &parse_candidate(&santi_embed)).matched
        );
        let santi_ok = CandidateIdentityInput {
            title: "三体.2023.S01E01.2160p.WEB-DL.mkv".into(),
            ..Default::default()
        };
        assert!(match_candidate_identity(&santi, &santi_ok, &parse_candidate(&santi_ok)).matched);

        let silo = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 125988,
            title: "羊毛战记".into(),
            original_title: "Silo".into(),
            year: 2023,
            aliases: vec!["Silo".into()],
            ..Default::default()
        };
        let silo_weekly = CandidateIdentityInput {
            title: "Silo.S02E03.2160p.ATVP.WEB-DL.DDP5.1.H.265-GRP".into(),
            ..Default::default()
        };
        assert!(
            match_candidate_identity(&silo, &silo_weekly, &parse_candidate(&silo_weekly)).matched
        );
        let silo_markerless = CandidateIdentityInput {
            title: "Silo.2160p.ATVP.WEB-DL.H.265-GRP".into(),
            ..Default::default()
        };
        assert!(
            !match_candidate_identity(&silo, &silo_markerless, &parse_candidate(&silo_markerless))
                .matched
        );
    }

    #[test]
    fn remaps_absolute_episodes_even_when_candidate_season_is_positive() {
        // D3-P1-6: anime multi-season absolute numbering when parser assigns season = 1
        let anime = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 209867,
            title: "葬送的芙莉莲".into(),
            original_title: "Frieren".into(),
            year: 2023,
            genre_ids: vec![TMDB_GENRE_ANIMATION],
            aliases: vec!["Frieren".into()],
            ..Default::default()
        };
        let seasons = vec![
            MediaSeasonRow {
                media_item_id: 1,
                season_number: 1,
                name: "Season 1".into(),
                episode_count: 28,
                air_date: "2023-09-29".into(),
                ..Default::default()
            },
            MediaSeasonRow {
                media_item_id: 1,
                season_number: 2,
                name: "Season 2".into(),
                episode_count: 12,
                air_date: "2026-01-16".into(),
                ..Default::default()
            },
        ];
        let now = Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap();
        let pending = vec![SubscriptionWantedItemRow {
            id: 201,
            subscription_id: 1,
            media_item_id: 1,
            kind: "tv".into(),
            season_number: 2,
            episode_number: 1,
            in_scope: true,
            air_date: "2026-01-16".into(),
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
        }];

        // Explicit S01E29 (cand_season == 1 > 0) remaps via map_absolute_episode to S02E01
        let cand_s01 = CandidateIdentityInput {
            source_kind: "torrent".into(),
            title: "Frieren.S01E29.1080p.WEB-DL.H265-GRP".into(),
            ..Default::default()
        };
        let parsed_s01 = parse_candidate(&cand_s01);
        assert_eq!(parsed_s01.season, 1);
        assert_eq!(parsed_s01.episodes, vec![29]);
        let id_s01 = match_candidate_identity(&anime, &cand_s01, &parsed_s01);
        assert!(id_s01.matched);
        let matched_s01 = match_candidate_to_pending_units(
            now,
            "tv",
            2023,
            &cand_s01,
            &parsed_s01,
            &id_s01,
            &seasons,
            &pending,
        );
        assert_eq!(matched_s01.len(), 1);
        assert_eq!(
            (matched_s01[0].season_number, matched_s01[0].episode_number),
            (2, 1)
        );

        // Anime dash `[Sub] Frieren - 29` (parsed season = 1, season_explicit = false) also maps to S02E01
        let cand_dash = CandidateIdentityInput {
            source_kind: "torrent".into(),
            title: "[ANi] Frieren - 29 [1080P][WEB-DL].mp4".into(),
            ..Default::default()
        };
        let parsed_dash = parse_candidate(&cand_dash);
        let id_dash = match_candidate_identity(&anime, &cand_dash, &parsed_dash);
        assert!(id_dash.matched);
        let matched_dash = match_candidate_to_pending_units(
            now,
            "tv",
            2023,
            &cand_dash,
            &parsed_dash,
            &id_dash,
            &seasons,
            &pending,
        );
        assert_eq!(matched_dash.len(), 1);
        assert_eq!(
            (
                matched_dash[0].season_number,
                matched_dash[0].episode_number
            ),
            (2, 1)
        );
    }

    #[test]
    fn twin_movie_and_remake_disambiguation() {
        // Remake: Dune 1984 vs Dune 2021
        let dune_2021 = MediaIdentity {
            kind: "movie".into(),
            tmdb_id: 438631,
            imdb_id: "tt1160419".into(),
            title: "沙丘".into(),
            original_title: "Dune".into(),
            year: 2021,
            ..Default::default()
        };
        let dune_1984 = CandidateIdentityInput {
            title: "Dune.1984.2160p.BluRay.REMUX.HEVC-GRP".into(),
            ..Default::default()
        };
        assert!(
            !match_candidate_identity(&dune_2021, &dune_1984, &parse_candidate(&dune_1984)).matched
        );

        // Twin movie: same title + same year requires external ID
        let odyssey = MediaIdentity {
            kind: "movie".into(),
            tmdb_id: 20261,
            imdb_id: "tt2026100".into(),
            title: "The Odyssey".into(),
            original_title: "The Odyssey".into(),
            year: 2026,
            identity_twins: vec![IdentityTwin {
                tmdb_id: 20262,
                title: "The Odyssey".into(),
                original_title: "The Odyssey".into(),
                year: 2026,
            }],
            ..Default::default()
        };
        let no_id = CandidateIdentityInput {
            title: "The.Odyssey.2026.2160p.WEB-DL.HEVC-GRP".into(),
            ..Default::default()
        };
        let m_no_id = match_candidate_identity(&odyssey, &no_id, &parse_candidate(&no_id));
        assert!(!m_no_id.matched);
        assert_eq!(m_no_id.reject_reason, "twin_movie_requires_external_id");

        let with_id = CandidateIdentityInput {
            title: "The.Odyssey.2026.2160p.WEB-DL.HEVC-GRP".into(),
            tmdb_id: 20261,
            ..Default::default()
        };
        let m_with_id = match_candidate_identity(&odyssey, &with_id, &parse_candidate(&with_id));
        assert!(m_with_id.matched && m_with_id.by_external_id);
    }

    #[test]
    fn isolates_animation_vs_live_action_and_rejects_samples_and_collections() {
        let anime = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 297921,
            title: "雪中悍刀行".into(),
            year: 2026,
            genre_ids: vec![16, 18],
            aliases: vec!["Warriors Brisk in Snow".into()],
            ..Default::default()
        };
        let live_undated = CandidateIdentityInput {
            source_kind: "torrent".into(),
            title: "Sword Snow Stride S01 Complete 2160p WEB-DL H265-LeagueWEB".into(),
            subtitle: "雪中悍刀行 全38集 | 类型:剧情/武侠/古装 主演:张若昀/李庚希".into(),
            ..Default::default()
        };
        let m_live =
            match_candidate_identity(&anime, &live_undated, &parse_candidate(&live_undated));
        assert!(!m_live.matched);
        assert_eq!(m_live.reject_reason, "live_action_signal_on_animation");

        let drama = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 153496,
            title: "雪中悍刀行".into(),
            year: 2021,
            genre_ids: vec![18, 10759],
            aliases: vec!["Sword Snow Stride".into()],
            ..Default::default()
        };
        let anime_cand = CandidateIdentityInput {
            source_kind: "torrent".into(),
            title: "[GM-Team][国漫][雪中悍刀行][2026][05][HEVC][4K]".into(),
            ..Default::default()
        };
        let m_anim = match_candidate_identity(&drama, &anime_cand, &parse_candidate(&anime_cand));
        assert!(!m_anim.matched);
        assert_eq!(m_anim.reject_reason, "animation_signal_on_live_action");

        // Multi-year movie anthology rejected
        let faf = MediaIdentity {
            kind: "movie".into(),
            title: "速度与激情".into(),
            year: 2001,
            aliases: vec!["The Fast And The Furious".into()],
            ..Default::default()
        };
        let col = CandidateIdentityInput {
            title: "The.Fast.And.The.Furious.2001-2023.2160p.BluRay.REMUX.HEVC-GRP".into(),
            ..Default::default()
        };
        let m_col = match_candidate_identity(&faf, &col, &parse_candidate(&col));
        assert!(!m_col.matched);
        assert_eq!(m_col.reject_reason, "movie_year_range_collection");

        // Sample / trailer rejected
        let trailer = CandidateIdentityInput {
            title: "The.Fast.And.The.Furious.2001.Trailer.1080p.mkv".into(),
            ..Default::default()
        };
        let m_tr = match_candidate_identity(&faf, &trailer, &parse_candidate(&trailer));
        assert!(!m_tr.matched);
        assert_eq!(m_tr.reject_reason, "sample_or_extra");
    }

    #[test]
    fn expands_ranges_season_packs_and_enforces_7_day_future_air_date_guard() {
        let media = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 95396,
            title: "Severance".into(),
            year: 2022,
            ..Default::default()
        };
        let now = Utc.with_ymd_and_hms(2026, 6, 10, 12, 0, 0).unwrap();
        let mk_wanted = |ep: i64, air_date: &str| SubscriptionWantedItemRow {
            id: ep,
            subscription_id: 1,
            media_item_id: 1,
            kind: "tv".into(),
            season_number: 1,
            episode_number: ep,
            in_scope: true,
            air_date: air_date.into(),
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
        let pending = vec![
            mk_wanted(1, "2026-06-01"),
            mk_wanted(2, "2026-06-08"),
            mk_wanted(3, "2026-06-15"), // +5 days: within 7d window -> allowed
            mk_wanted(4, "2026-06-25"), // +15 days: beyond 7d window -> blocked
        ];

        // Multi-episode range E01-E03
        let range_cand = CandidateIdentityInput {
            source_kind: "torrent".into(),
            title: "Severance.S01E01-E03.2160p.WEB-DL.HEVC-GRP".into(),
            ..Default::default()
        };
        let parsed_range = parse_candidate(&range_cand);
        assert_eq!(parsed_range.episodes, vec![1, 2, 3]);
        let id_range = match_candidate_identity(&media, &range_cand, &parsed_range);
        let matched_range = match_candidate_to_pending_units(
            now,
            "tv",
            2022,
            &range_cand,
            &parsed_range,
            &id_range,
            &[],
            &pending,
        );
        assert_eq!(
            matched_range
                .iter()
                .map(|w| w.episode_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // Season pack must NOT claim episode 4 airing 15 days in the future
        let pack_cand = CandidateIdentityInput {
            source_kind: "torrent".into(),
            title: "Severance.S01.Complete.2160p.WEB-DL.HEVC-GRP".into(),
            ..Default::default()
        };
        let parsed_pack = parse_candidate(&pack_cand);
        assert!(parsed_pack.is_season_pack);
        let id_pack = match_candidate_identity(&media, &pack_cand, &parsed_pack);
        let matched_pack = match_candidate_to_pending_units(
            now,
            "tv",
            2022,
            &pack_cand,
            &parsed_pack,
            &id_pack,
            &[],
            &pending,
        );
        assert_eq!(
            matched_pack
                .iter()
                .map(|w| w.episode_number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn parses_cjk_season_pack_slash_pt_title_season0_and_variety_bonus_nuance() {
        // CJK "全24集" + "第三季"
        let cjk_pack = CandidateIdentityInput {
            source_kind: "cloud_share".into(),
            title: "无职转生：到了异世界就拿出真本事 第三季 (2026) 1080P 全24集 内封简繁字幕"
                .into(),
            ..Default::default()
        };
        let p_cjk = parse_candidate(&cjk_pack);
        assert_eq!(p_cjk.season, 3);
        assert!(p_cjk.is_season_pack);
        assert_eq!(p_cjk.max_episode_hint, 24);

        // PT title with unspaced slashes in genre/cast must not be truncated as path
        let pt_slash = CandidateIdentityInput {
            source_kind: "torrent".into(),
            title: "A Record of a Mortals Journey to Immortality S01 2020 2160p WEB-DL H.265 HDR AAC-HHWEB[凡人修仙传 / A Mortal's Journey | 第205集 | 类型: 动作/动画/奇幻]".into(),
            ..Default::default()
        };
        let p_slash = parse_candidate(&pt_slash);
        assert_eq!(p_slash.season, 1);
        assert_eq!(p_slash.episodes, vec![205]);
        assert!(!p_slash.is_season_pack);

        // Explicit S00E03 preserved as Season 0
        let s0 = CandidateIdentityInput {
            title: "/tv/石纪元 (2019)/Season 0/石纪元 - S00E03 - 2160p.mkv".into(),
            ..Default::default()
        };
        let p_s0 = parse_candidate(&s0);
        assert!(p_s0.season_explicit && p_s0.season == 0);
        assert_eq!(p_s0.episodes, vec![3]);

        // Standalone variety extra rejected while main episode mentioning "含未播花絮" passes
        let variety = MediaIdentity {
            kind: "tv".into(),
            title: "大侦探".into(),
            year: 2024,
            ..Default::default()
        };
        let standalone_extra = CandidateIdentityInput {
            title: "大侦探.S09E01.加更版.2160p.WEB-DL.mkv".into(),
            ..Default::default()
        };
        let m_extra = match_candidate_identity(
            &variety,
            &standalone_extra,
            &parse_candidate(&standalone_extra),
        );
        assert!(!m_extra.matched);
        assert!(m_extra.reject_reason.starts_with("variety_extra_variant:"));

        let main_with_bonus_note = CandidateIdentityInput {
            title: "大侦探.S09E01.2160p.WEB-DL.H265-GRP".into(),
            subtitle: "大侦探 第01期 | 含未播花絮".into(),
            ..Default::default()
        };
        let m_main = match_candidate_identity(
            &variety,
            &main_with_bonus_note,
            &parse_candidate(&main_with_bonus_note),
        );
        assert!(
            m_main.matched,
            "expected main episode with bonus note to pass: {:?}",
            m_main
        );
    }

    #[test]
    fn parses_bracket_episode_ranges_and_blocks_unnumbered_anime_magnet_fallback() {
        let now = Utc.with_ymd_and_hms(2026, 12, 30, 2, 30, 0).unwrap();
        let mk_wanted = |ep: i64| SubscriptionWantedItemRow {
            id: ep,
            subscription_id: 1,
            media_item_id: 1,
            kind: "tv".into(),
            season_number: 1,
            episode_number: ep,
            in_scope: true,
            air_date: "2026-12-20".into(),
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

        let cases = [
            (
                "灵境行者",
                "Spirit Realm Walker",
                2026,
                "[GM-Team][国漫][灵境行者][Spirit Realm Walker][2026][10-14][HEVC][GB][4K]",
                vec![10, 11, 12, 13, 14],
                "10-14",
                19_i64,
            ),
            (
                "仙逆",
                "Renegade Immortal",
                2023,
                "[GM-Team][国漫][仙逆][Renegade Immortal][2023][142-144][AVC][GB][1080P]",
                vec![142, 143, 144],
                "142-144",
                174_i64,
            ),
            (
                "光阴之外",
                "Beyond Time's Gaze",
                2025,
                "[GM-Team][国漫][光阴之外][Beyond Time's Gaze][2025][38-39][GB][4K HEVC 10Bit]",
                vec![38, 39],
                "38-39",
                55_i64,
            ),
            (
                "牧神记",
                "Tales of Qin Mu",
                2024,
                "[GM-Team][国漫][牧神记][Tales of Qin Mu][2024][84-86][AVC][GB][1080P]",
                vec![84, 85, 86],
                "84-86",
                116_i64,
            ),
        ];

        for (title, orig, year, raw_title, expected_eps, raw_range, ongoing_ep) in cases {
            let media = MediaIdentity {
                kind: "tv".into(),
                tmdb_id: 1000 + ongoing_ep,
                title: title.into(),
                original_title: orig.into(),
                year,
                genre_ids: vec![TMDB_GENRE_ANIMATION],
                ..Default::default()
            };
            let cand = CandidateIdentityInput {
                source_kind: "magnet".into(),
                provider: "anime-dmhy".into(),
                title: raw_title.into(),
                ..Default::default()
            };
            let parsed = parse_candidate(&cand);
            assert_eq!(parsed.episodes, expected_eps, "title={raw_title}");
            assert!(parsed.is_season_pack, "title={raw_title}");
            assert_eq!(
                parsed.max_episode_hint,
                *expected_eps.last().unwrap(),
                "title={raw_title}"
            );
            assert!(
                !parsed.title_segments.iter().any(|s| s == raw_range),
                "range segment must not pollute title_segments for {raw_title}: {:?}",
                parsed.title_segments
            );

            let id_match = match_candidate_identity(&media, &cand, &parsed);
            assert!(id_match.matched, "identity should match for {raw_title}");

            // Must NOT match ongoing high-numbered episode outside range
            let ongoing_pending = vec![mk_wanted(ongoing_ep)];
            let matched_ongoing = match_candidate_to_pending_units(
                now,
                "tv",
                year,
                &cand,
                &parsed,
                &id_match,
                &[],
                &ongoing_pending,
            );
            assert!(
                matched_ongoing.is_empty(),
                "old range {raw_range} must not match ongoing E{ongoing_ep}"
            );

            // Must match when wanted episode IS inside the range
            let inside_ep = i64::from(expected_eps[0]);
            let inside_pending = vec![mk_wanted(inside_ep)];
            let matched_inside = match_candidate_to_pending_units(
                now,
                "tv",
                year,
                &cand,
                &parsed,
                &id_match,
                &[],
                &inside_pending,
            );
            assert_eq!(matched_inside.len(), 1);
            assert_eq!(matched_inside[0].episode_number, inside_ep);
        }

        // Year range [2024-2026] must NOT be parsed as episode range
        let year_range_cand = CandidateIdentityInput {
            source_kind: "magnet".into(),
            provider: "anime-dmhy".into(),
            title: "[GM-Team][国漫][灵境行者][Spirit Realm Walker][2024-2026][HEVC][4K]".into(),
            ..Default::default()
        };
        let parsed_yr = parse_candidate(&year_range_cand);
        assert!(parsed_yr.episodes.is_empty());
        assert!(!parsed_yr.is_season_pack);

        // Unnumbered non-pack anime magnet must NOT match ongoing E19+
        let media = MediaIdentity {
            kind: "tv".into(),
            tmdb_id: 1019,
            title: "灵境行者".into(),
            original_title: "Spirit Realm Walker".into(),
            year: 2026,
            genre_ids: vec![TMDB_GENRE_ANIMATION],
            ..Default::default()
        };
        let unnumbered_magnet = CandidateIdentityInput {
            source_kind: "magnet".into(),
            provider: "anime-mikan".into(),
            title: "[GM-Team][国漫][灵境行者][Spirit Realm Walker][2026][HEVC][GB][4K]".into(),
            ..Default::default()
        };
        let p_un = parse_candidate(&unnumbered_magnet);
        assert!(p_un.episodes.is_empty() && !p_un.is_season_pack);
        let id_un = match_candidate_identity(&media, &unnumbered_magnet, &p_un);
        assert!(id_un.matched);
        let matched_un = match_candidate_to_pending_units(
            now,
            "tv",
            2026,
            &unnumbered_magnet,
            &p_un,
            &id_un,
            &[],
            &[mk_wanted(19)],
        );
        assert!(
            matched_un.is_empty(),
            "unnumbered non-pack magnet must not match high-episode ongoing wanted"
        );

        // Cloud share without explicit episode still matches (share contents are inspected later)
        let unnumbered_share = CandidateIdentityInput {
            source_kind: "cloud_share".into(),
            provider: "tg".into(),
            title: "灵境行者 (2026) 4K HEVC".into(),
            ..Default::default()
        };
        let p_sh = parse_candidate(&unnumbered_share);
        let id_sh = match_candidate_identity(&media, &unnumbered_share, &p_sh);
        assert!(id_sh.matched);
        let matched_sh = match_candidate_to_pending_units(
            now,
            "tv",
            2026,
            &unnumbered_share,
            &p_sh,
            &id_sh,
            &[],
            &[mk_wanted(19)],
        );
        assert_eq!(matched_sh.len(), 1);
    }
}
