use std::collections::HashMap;
use std::time::Duration;

use reqwest::Client;
use serde_json::{Value, json};

use super::types::{DiscoverChartKind, RawChartItem, RawChartList};

pub(crate) const CN_BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const MAX_PLATFORM_ITEMS: usize = 20;
const MAX_ALL_ITEMS: usize = 30;
const CN_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

const NOISE_SUFFIXES: &[&str] = &[
    "4K",
    "HD",
    "BLURAY",
    "国语版",
    "国语",
    "粤语版",
    "粤语",
    "配音版",
    "配音",
    "未删减版",
    "未删减",
    "加长版",
    "加长",
    "修复版",
    "修复",
    "重映版",
    "重映",
    "特别版",
    "特别",
    "独播",
    "VIP",
    "预告片",
    "预告",
];

/// Strips up to 3 trailing marketing/edition suffixes (e.g. `（4K）`, `[未删减版]`, `VIP`).
pub(crate) fn clean_title(raw: &str) -> String {
    let mut current = raw.trim().to_owned();
    for _ in 0..3 {
        let trimmed = current.trim_end();
        let Some(next) = strip_one_noise_suffix(trimmed) else {
            break;
        };
        let next = next.trim().to_owned();
        if next.is_empty() || next == current {
            break;
        }
        current = next;
    }
    current.trim().to_owned()
}

fn strip_one_noise_suffix(s: &str) -> Option<String> {
    // Check bracketed trailing tokens first: (...), （...）, [...], 【...】
    for (open, close) in [('(', ')'), ('（', '）'), ('[', ']'), ('【', '】')] {
        if let Some(without_close) = s.strip_suffix(close)
            && let Some(open_idx) = without_close.rfind(open)
        {
            let inner = without_close[open_idx + open.len_utf8()..].trim();
            if is_noise_token(inner) {
                return Some(without_close[..open_idx].trim_end().to_owned());
            }
        }
    }

    // Check bare trailing token separated by whitespace or end-of-string.
    let upper = s.to_uppercase();
    for suffix in NOISE_SUFFIXES {
        if upper.ends_with(suffix) {
            let cut = s.len().saturating_sub(suffix.len());
            if s.is_char_boundary(cut) {
                let prefix = &s[..cut];
                // Avoid stripping ASCII suffix mid-word (e.g. "HD" inside a word).
                let is_ascii_suffix = suffix.is_ascii();
                let boundary_ok = !is_ascii_suffix
                    || prefix.is_empty()
                    || prefix
                        .chars()
                        .next_back()
                        .is_some_and(|ch| !ch.is_ascii_alphanumeric());
                if boundary_ok && !prefix.trim().is_empty() {
                    return Some(prefix.trim_end().to_owned());
                }
            }
        }
    }
    None
}

fn is_noise_token(token: &str) -> bool {
    let upper = token.trim().to_uppercase();
    NOISE_SUFFIXES.iter().any(|&suffix| upper == suffix)
}

/// Normalizes a title for cross-platform matching: cleans edition suffixes, lowercases, and
/// strips whitespace & punctuation.
pub(crate) fn normalize_title(raw: &str) -> String {
    clean_title(raw)
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

/// Formats Chinese large play counts (e.g., `125000000` -> `▶ 1.3亿`, `45200` -> `▶ 4.5万`).
pub(crate) fn format_cn_count(value: f64) -> Option<String> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    if value >= 100_000_000.0 {
        Some(format!("▶ {:.1}亿", value / 100_000_000.0))
    } else if value >= 10_000.0 {
        Some(format!("▶ {:.1}万", value / 10_000.0))
    } else {
        Some(format!("▶ {}", value.round() as i64))
    }
}

fn normalize_remote_image_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Some(trimmed.to_owned());
    }
    None
}

fn parse_year_prefix(raw: &str) -> Option<i32> {
    let digits: String = raw
        .trim()
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .take(4)
        .collect();
    if digits.len() == 4 {
        digits
            .parse::<i32>()
            .ok()
            .filter(|&y| (1900..=2100).contains(&y))
    } else {
        None
    }
}

fn extract_four_digit_year(raw: &str) -> Option<i32> {
    let bytes = raw.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    for window in bytes.windows(4) {
        if window.iter().all(u8::is_ascii_digit)
            && let Ok(text) = std::str::from_utf8(window)
            && let Ok(year) = text.parse::<i32>()
            && (1950..=2099).contains(&year)
        {
            return Some(year);
        }
    }
    None
}

fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_as_non_empty_str(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn round_one_decimal(v: f64) -> Option<f64> {
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some((v * 10.0).round() / 10.0)
}

#[derive(Clone, Debug)]
pub(crate) struct PlatformHotItem {
    pub(crate) platform: String,
    pub(crate) title: String,
    pub(crate) norm_title: String,
    pub(crate) kind: DiscoverChartKind,
    pub(crate) rank: u32,
    pub(crate) weight: f64,
    pub(crate) year: Option<i32>,
    pub(crate) rating: Option<f64>,
    pub(crate) heat_score: Option<f64>,
    pub(crate) heat_label: Option<String>,
    pub(crate) poster_url: Option<String>,
    pub(crate) referer: Option<String>,
    pub(crate) tmdb_id: Option<i64>,
    pub(crate) tmdb_poster_path: Option<String>,
    pub(crate) tmdb_backdrop_path: Option<String>,
    pub(crate) overview: Option<String>,
    pub(crate) release_date: Option<String>,
}

pub(crate) fn parse_iqiyi(
    body: &str,
    kind: DiscoverChartKind,
    weight: f64,
) -> Vec<PlatformHotItem> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(data) = root.get("data") else {
        return Vec::new();
    };
    let entries = data.get("items").and_then(Value::as_array).and_then(|arr| {
        arr.first()
            .and_then(|first| first.get("contents"))
            .and_then(Value::as_array)
            .or(Some(arr))
    });
    let Some(entries) = entries else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in entries {
        let raw_title = entry
            .get("title")
            .and_then(value_as_non_empty_str)
            .or_else(|| entry.get("name").and_then(value_as_non_empty_str));
        let Some(raw_title) = raw_title else {
            continue;
        };
        let title = clean_title(raw_title);
        let norm_title = normalize_title(&title);
        if norm_title.is_empty() {
            continue;
        }
        let rating = entry
            .get("score")
            .and_then(value_as_f64)
            .and_then(round_one_decimal);
        let hot_index = entry.get("hotIndex").and_then(value_as_f64);
        let heat_label = hot_index
            .filter(|&v| v > 0.0)
            .map(|v| format!("热度 {}", v.round() as i64));
        let poster_url = entry
            .get("imageCover")
            .and_then(value_as_non_empty_str)
            .or_else(|| entry.get("imageUrl").and_then(value_as_non_empty_str))
            .and_then(normalize_remote_image_url);
        let year = entry
            .get("year")
            .and_then(value_as_non_empty_str)
            .and_then(parse_year_prefix)
            .or_else(|| {
                entry
                    .get("publishTime")
                    .and_then(value_as_non_empty_str)
                    .and_then(parse_year_prefix)
            });

        out.push(PlatformHotItem {
            platform: "iqiyi".to_owned(),
            title,
            norm_title,
            kind,
            rank: (out.len() + 1) as u32,
            weight,
            year,
            rating,
            heat_score: hot_index,
            heat_label,
            poster_url,
            referer: Some("https://www.iqiyi.com/".to_owned()),
            tmdb_id: None,
            tmdb_poster_path: None,
            tmdb_backdrop_path: None,
            overview: None,
            release_date: None,
        });
        if out.len() >= MAX_PLATFORM_ITEMS {
            break;
        }
    }
    out
}

pub(crate) fn parse_bilibili(
    body: &str,
    kind: DiscoverChartKind,
    weight: f64,
) -> Vec<PlatformHotItem> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(list) = root
        .get("result")
        .and_then(|r| r.get("list"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in list {
        let Some(raw_title) = entry.get("title").and_then(value_as_non_empty_str) else {
            continue;
        };
        let title = clean_title(raw_title);
        let norm_title = normalize_title(&title);
        if norm_title.is_empty() {
            continue;
        }
        let rating = entry
            .get("rating")
            .and_then(|r| r.get("score"))
            .and_then(value_as_f64)
            .and_then(round_one_decimal);
        let views = entry
            .get("stat")
            .and_then(|s| s.get("view"))
            .and_then(value_as_f64);
        let icon_text = entry
            .get("icon_font")
            .and_then(|f| f.get("text"))
            .and_then(value_as_non_empty_str)
            .map(|text| format!("▶ {text}"));
        let heat_label = icon_text.or_else(|| views.and_then(format_cn_count));
        let poster_url = entry
            .get("cover")
            .and_then(value_as_non_empty_str)
            .and_then(normalize_remote_image_url);

        out.push(PlatformHotItem {
            platform: "bilibili".to_owned(),
            title,
            norm_title,
            kind,
            rank: (out.len() + 1) as u32,
            weight,
            year: None,
            rating,
            heat_score: views,
            heat_label,
            poster_url,
            referer: Some("https://www.bilibili.com/".to_owned()),
            tmdb_id: None,
            tmdb_poster_path: None,
            tmdb_backdrop_path: None,
            overview: None,
            release_date: None,
        });
        if out.len() >= MAX_PLATFORM_ITEMS {
            break;
        }
    }
    out
}

pub(crate) fn parse_mgtv(body: &str, kind: DiscoverChartKind, weight: f64) -> Vec<PlatformHotItem> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(docs) = root
        .get("data")
        .and_then(|d| d.get("hitDocs"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in docs {
        let Some(raw_title) = entry.get("title").and_then(value_as_non_empty_str) else {
            continue;
        };
        let title = clean_title(raw_title);
        let norm_title = normalize_title(&title);
        if norm_title.is_empty() {
            continue;
        }
        let year = entry
            .get("year")
            .and_then(value_as_non_empty_str)
            .and_then(parse_year_prefix);
        let rating = entry
            .get("score")
            .and_then(value_as_f64)
            .and_then(round_one_decimal);
        let heat_label = entry
            .get("rightCorner")
            .and_then(|rc| rc.get("text"))
            .and_then(value_as_non_empty_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                entry
                    .get("rightCorner")
                    .and_then(value_as_non_empty_str)
                    .map(ToOwned::to_owned)
            });
        let poster_url = entry
            .get("img")
            .and_then(value_as_non_empty_str)
            .and_then(normalize_remote_image_url);

        out.push(PlatformHotItem {
            platform: "mgtv".to_owned(),
            title,
            norm_title,
            kind,
            rank: (out.len() + 1) as u32,
            weight,
            year,
            rating,
            heat_score: None,
            heat_label,
            poster_url,
            referer: Some("https://www.mgtv.com/".to_owned()),
            tmdb_id: None,
            tmdb_poster_path: None,
            tmdb_backdrop_path: None,
            overview: None,
            release_date: None,
        });
        if out.len() >= MAX_PLATFORM_ITEMS {
            break;
        }
    }
    out
}

pub(crate) fn parse_douban(
    body: &str,
    kind: DiscoverChartKind,
    weight: f64,
) -> Vec<PlatformHotItem> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(items) = root
        .get("subject_collection_items")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in items {
        let Some(raw_title) = entry.get("title").and_then(value_as_non_empty_str) else {
            continue;
        };
        let title = clean_title(raw_title);
        let norm_title = normalize_title(&title);
        if norm_title.is_empty() {
            continue;
        }
        let year = entry
            .get("year")
            .and_then(value_as_non_empty_str)
            .and_then(parse_year_prefix);
        let rating = entry
            .get("rating")
            .and_then(|r| r.get("value"))
            .and_then(value_as_f64)
            .and_then(round_one_decimal);
        let poster_url = entry
            .get("pic")
            .and_then(|pic| {
                pic.get("large")
                    .and_then(value_as_non_empty_str)
                    .or_else(|| pic.get("normal").and_then(value_as_non_empty_str))
            })
            .and_then(normalize_remote_image_url);
        let heat_label = rating.map(|score| format!("豆瓣 {score:.1}"));

        out.push(PlatformHotItem {
            platform: "douban".to_owned(),
            title,
            norm_title,
            kind,
            rank: (out.len() + 1) as u32,
            weight,
            year,
            rating,
            heat_score: rating,
            heat_label,
            poster_url,
            referer: Some("https://m.douban.com/".to_owned()),
            tmdb_id: None,
            tmdb_poster_path: None,
            tmdb_backdrop_path: None,
            overview: None,
            release_date: None,
        });
        if out.len() >= MAX_PLATFORM_ITEMS {
            break;
        }
    }
    out
}

pub(crate) fn parse_tencent(
    body: &str,
    kind: DiscoverChartKind,
    weight: f64,
) -> Vec<PlatformHotItem> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };

    let mut raw_items = Vec::new();
    collect_tencent_params(&root, &mut raw_items, 0);

    let mut dedup: HashMap<String, PlatformHotItem> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for params in raw_items {
        let Some(raw_title) = params.get("title").and_then(value_as_non_empty_str) else {
            continue;
        };
        let has_marker = params
            .get("new_pic_vt")
            .and_then(value_as_non_empty_str)
            .is_some()
            || params.get("cid").and_then(value_as_non_empty_str).is_some();
        if !has_marker {
            continue;
        }
        let title = clean_title(raw_title);
        let norm_title = normalize_title(&title);
        if norm_title.is_empty() {
            continue;
        }
        let rating = params
            .get("opinion_score")
            .and_then(value_as_f64)
            .and_then(round_one_decimal);
        let year = params
            .get("publish_date")
            .and_then(value_as_non_empty_str)
            .and_then(parse_year_prefix);
        let heat_label = params
            .get("episode_updated")
            .and_then(value_as_non_empty_str)
            .or_else(|| params.get("timelong").and_then(value_as_non_empty_str))
            .map(ToOwned::to_owned);
        let poster_url = params
            .get("new_pic_vt")
            .and_then(value_as_non_empty_str)
            .or_else(|| params.get("new_pic_hz").and_then(value_as_non_empty_str))
            .and_then(normalize_remote_image_url);
        let heat_score = params.get("hotval").and_then(value_as_f64).or(rating);

        let key = format!("{}:{norm_title}", kind.as_str());
        if let Some(existing) = dedup.get_mut(&key) {
            if heat_score.unwrap_or(0.0) > existing.heat_score.unwrap_or(0.0) {
                existing.heat_score = heat_score;
            }
            if existing.poster_url.is_none() {
                existing.poster_url = poster_url;
            }
            if existing.rating.is_none() {
                existing.rating = rating;
            }
            continue;
        }
        order.push(key.clone());
        dedup.insert(
            key,
            PlatformHotItem {
                platform: "tencent".to_owned(),
                title,
                norm_title,
                kind,
                rank: 0,
                weight,
                year,
                rating,
                heat_score,
                heat_label,
                poster_url,
                referer: Some("https://v.qq.com/".to_owned()),
                tmdb_id: None,
                tmdb_poster_path: None,
                tmdb_backdrop_path: None,
                overview: None,
                release_date: None,
            },
        );
    }

    let mut out = Vec::new();
    for key in order {
        if let Some(mut item) = dedup.remove(&key) {
            item.rank = (out.len() + 1) as u32;
            out.push(item);
            if out.len() >= MAX_PLATFORM_ITEMS {
                break;
            }
        }
    }
    out
}

fn collect_tencent_params<'a>(node: &'a Value, acc: &mut Vec<&'a Value>, depth: usize) {
    if depth > 24 {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(params) = map.get("item_params").or_else(|| map.get("params"))
                && params.is_object()
            {
                acc.push(params);
            }
            for child in map.values() {
                collect_tencent_params(child, acc, depth + 1);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_tencent_params(child, acc, depth + 1);
            }
        }
        _ => {}
    }
}

pub(crate) fn parse_youku_html(html: &str) -> Vec<PlatformHotItem> {
    let Some(raw_json) = extract_youku_initial_data_json(html) else {
        return Vec::new();
    };
    let sanitized = replace_js_undefined_values(&raw_json);
    let Ok(root) = serde_json::from_str::<Value>(&sanitized) else {
        return Vec::new();
    };

    let mut candidates = Vec::new();
    collect_youku_show_nodes(&root, &mut candidates, 0);

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for node in candidates {
        let Some(raw_title) = node
            .get("title")
            .and_then(value_as_non_empty_str)
            .or_else(|| node.get("showName").and_then(value_as_non_empty_str))
        else {
            continue;
        };
        if is_youku_preview_or_ad(node) {
            continue;
        }
        let title = clean_title(raw_title);
        let norm_title = normalize_title(&title);
        if norm_title.is_empty() || !seen.insert(norm_title.clone()) {
            continue;
        }
        let year = node
            .get("subtitle")
            .and_then(value_as_non_empty_str)
            .and_then(extract_four_digit_year)
            .or_else(|| {
                node.get("releaseDate")
                    .and_then(value_as_non_empty_str)
                    .and_then(extract_four_digit_year)
            });
        let rating = node
            .get("score")
            .and_then(value_as_f64)
            .and_then(round_one_decimal);
        let heat_label = node
            .get("updateInfo")
            .and_then(value_as_non_empty_str)
            .or_else(|| node.get("summary").and_then(value_as_non_empty_str))
            .map(ToOwned::to_owned);
        let poster_url = node
            .get("img")
            .and_then(value_as_non_empty_str)
            .or_else(|| node.get("imgUrl").and_then(value_as_non_empty_str))
            .or_else(|| node.get("showVthumbUrl").and_then(value_as_non_empty_str))
            .and_then(normalize_remote_image_url);

        out.push(PlatformHotItem {
            platform: "youku".to_owned(),
            title,
            norm_title,
            kind: DiscoverChartKind::Series,
            rank: (out.len() + 1) as u32,
            weight: 0.9,
            year,
            rating,
            heat_score: None,
            heat_label,
            poster_url,
            referer: Some("https://www.youku.com/".to_owned()),
            tmdb_id: None,
            tmdb_poster_path: None,
            tmdb_backdrop_path: None,
            overview: None,
            release_date: None,
        });
        if out.len() >= MAX_PLATFORM_ITEMS {
            break;
        }
    }
    out
}

fn extract_youku_initial_data_json(html: &str) -> Option<String> {
    let marker = "window.__INITIAL_DATA__";
    let start_idx = html.find(marker)?;
    let after_marker = &html[start_idx + marker.len()..];
    let brace_offset = after_marker.find('{')?;
    let slice = &after_marker[brace_offset..];

    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escape = false;
    for (idx, ch) in slice.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(slice[..=idx].to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

/// Replaces JavaScript `:\s*undefined` property values with `:null` outside of quoted strings.
fn replace_js_undefined_values(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();
    let mut in_string = false;
    let mut escape = false;

    while let Some((idx, ch)) = chars.next() {
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == ':' {
            out.push(':');
            // Peek ahead past ASCII whitespace for bare `undefined`.
            let rest = &input[idx + 1..];
            let ws_len = rest.len() - rest.trim_start_matches([' ', '\t', '\r', '\n']).len();
            let trimmed = &rest[ws_len..];
            if let Some(after_undef) = trimmed.strip_prefix("undefined") {
                let boundary_ok = after_undef
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '$');
                if boundary_ok {
                    let skip_until = idx + 1 + ws_len + "undefined".len();
                    while let Some(&(next_idx, _)) = chars.peek() {
                        if next_idx < skip_until {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    out.push_str("null");
                    continue;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn collect_youku_show_nodes<'a>(node: &'a Value, acc: &mut Vec<&'a Value>, depth: usize) {
    if depth > 28 {
        return;
    }
    match node {
        Value::Object(map) => {
            let is_show = map
                .get("action_type")
                .and_then(Value::as_str)
                .is_some_and(|s| s == "JUMP_TO_SHOW")
                || map
                    .get("action")
                    .and_then(|a| a.get("type"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| s == "JUMP_TO_SHOW");
            if is_show {
                acc.push(node);
            }
            for child in map.values() {
                collect_youku_show_nodes(child, acc, depth + 1);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_youku_show_nodes(child, acc, depth + 1);
            }
        }
        _ => {}
    }
}

fn is_youku_preview_or_ad(node: &Value) -> bool {
    const BLOCKED: &[&str] = &["预约", "即将上线", "预告", "广告"];
    let check_text = |text: &str| BLOCKED.iter().any(|word| text.contains(word));
    if let Some(info) = node.get("updateInfo").and_then(Value::as_str)
        && check_text(info)
    {
        return true;
    }
    if let Some(arr) = node.get("rbTexts").and_then(Value::as_array) {
        for item in arr {
            if let Some(text) = item.as_str()
                && check_text(text)
            {
                return true;
            }
            if let Some(text) = item.get("text").and_then(Value::as_str)
                && check_text(text)
            {
                return true;
            }
        }
    }
    false
}

/// Interleaves platform sub-lists (e.g. series + movies) into a single ranked list of up to 20.
fn interleave_platform_items(
    buckets: Vec<Vec<PlatformHotItem>>,
    max_items: usize,
) -> Vec<PlatformHotItem> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let max_len = buckets.iter().map(Vec::len).max().unwrap_or(0);
    for idx in 0..max_len {
        for bucket in &buckets {
            if let Some(item) = bucket.get(idx) {
                let key = format!("{}:{}", item.kind.as_str(), item.norm_title);
                if seen.insert(key) {
                    let mut cloned = item.clone();
                    cloned.rank = (out.len() + 1) as u32;
                    out.push(cloned);
                    if out.len() >= max_items {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// Merges all 6 domestic platform lists via reciprocal-rank weighted fusion (`weight / (rank + 2)`).
pub(crate) fn merge_all(by_platform: &HashMap<String, Vec<PlatformHotItem>>) -> Vec<RawChartItem> {
    struct Accumulator {
        item: PlatformHotItem,
        fusion_score: f64,
        platforms: Vec<String>,
    }

    let platform_order = ["douban", "iqiyi", "tencent", "youku", "bilibili", "mgtv"];
    let mut merged: HashMap<String, Accumulator> = HashMap::new();

    for platform in platform_order {
        let Some(items) = by_platform.get(platform) else {
            continue;
        };
        for item in items {
            let key = format!("{}:{}", item.kind.as_str(), item.norm_title);
            let contrib = item.weight / (f64::from(item.rank) + 2.0);
            if let Some(acc) = merged.get_mut(&key) {
                acc.fusion_score += contrib;
                if !acc.platforms.iter().any(|p| p == platform) {
                    acc.platforms.push(platform.to_owned());
                }
                if acc.item.rating.is_none() || (platform == "douban" && item.rating.is_some()) {
                    acc.item.rating = item.rating;
                }
                if acc.item.year.is_none() {
                    acc.item.year = item.year;
                }
                if acc.item.poster_url.is_none() && item.poster_url.is_some() {
                    acc.item.poster_url = item.poster_url.clone();
                    acc.item.referer = item.referer.clone();
                }
                if acc.item.heat_label.is_none() && item.heat_label.is_some() {
                    acc.item.heat_label = item.heat_label.clone();
                }
                if acc.item.tmdb_id.is_none() && item.tmdb_id.is_some() {
                    acc.item.tmdb_id = item.tmdb_id;
                    acc.item.tmdb_poster_path = item.tmdb_poster_path.clone();
                    acc.item.tmdb_backdrop_path = item.tmdb_backdrop_path.clone();
                    acc.item.overview = item.overview.clone();
                    acc.item.release_date = item.release_date.clone();
                }
            } else {
                merged.insert(
                    key,
                    Accumulator {
                        item: item.clone(),
                        fusion_score: contrib,
                        platforms: vec![platform.to_owned()],
                    },
                );
            }
        }
    }

    let mut ranked: Vec<Accumulator> = merged.into_values().collect();
    ranked.sort_by(|a, b| {
        b.fusion_score
            .total_cmp(&a.fusion_score)
            .then_with(|| b.platforms.len().cmp(&a.platforms.len()))
            .then_with(|| a.item.rank.cmp(&b.item.rank))
            .then_with(|| a.item.title.cmp(&b.item.title))
    });

    ranked
        .into_iter()
        .take(MAX_ALL_ITEMS)
        .enumerate()
        .map(|(idx, acc)| {
            let mut raw = platform_item_to_raw(&acc.item, "cn_all", (idx + 1) as u32);
            raw.heat_score = Some((acc.fusion_score * 100.0).round() / 100.0);
            raw.platforms = acc.platforms;
            raw
        })
        .collect()
}

fn platform_item_to_raw(item: &PlatformHotItem, list_id: &str, rank: u32) -> RawChartItem {
    let id = match item.tmdb_id {
        Some(tmdb_id) => format!("tmdb:{}:{tmdb_id}", item.kind.as_str()),
        None => format!("{list_id}:{}:{}", item.kind.as_str(), item.norm_title),
    };
    RawChartItem {
        id,
        tmdb_id: item.tmdb_id,
        kind: item.kind,
        title: item.title.clone(),
        original_title: None,
        year: item.year,
        rating: item.rating,
        votes: None,
        overview: item.overview.clone(),
        genres: Vec::new(),
        release_date: item.release_date.clone(),
        tmdb_poster_path: item.tmdb_poster_path.clone(),
        tmdb_backdrop_path: item.tmdb_backdrop_path.clone(),
        remote_poster_url: item.poster_url.clone(),
        remote_referer: item.referer.clone(),
        rank,
        heat_score: item.heat_score,
        heat_label: item.heat_label.clone(),
        platforms: vec![item.platform.clone()],
    }
}

async fn get_text(client: &Client, url: &str, referer: &str) -> Option<String> {
    let resp = client
        .get(url)
        .timeout(CN_REQUEST_TIMEOUT)
        .header("User-Agent", CN_BROWSER_UA)
        .header("Referer", referer)
        .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.text().await.ok()
}

async fn fetch_iqiyi(client: &Client) -> Vec<PlatformHotItem> {
    let url_tv = "https://mesh.if.iqiyi.com/portal/pcw/rankList/comSecRankList?page_st=-1&tag=-1&category_id=2&date=&pg_num=1";
    let url_movie = "https://mesh.if.iqiyi.com/portal/pcw/rankList/comSecRankList?page_st=-1&tag=-1&category_id=1&date=&pg_num=1";
    let (tv_body, movie_body) = tokio::join!(
        get_text(client, url_tv, "https://www.iqiyi.com/"),
        get_text(client, url_movie, "https://www.iqiyi.com/")
    );
    let tv = tv_body
        .as_deref()
        .map(|b| parse_iqiyi(b, DiscoverChartKind::Series, 1.0))
        .unwrap_or_default();
    let movie = movie_body
        .as_deref()
        .map(|b| parse_iqiyi(b, DiscoverChartKind::Movie, 0.9))
        .unwrap_or_default();
    interleave_platform_items(vec![tv, movie], MAX_PLATFORM_ITEMS)
}

async fn fetch_bilibili(client: &Client) -> Vec<PlatformHotItem> {
    let url_anime = "https://api.bilibili.com/pgc/web/rank/list?day=3&season_type=1";
    let url_guochuang = "https://api.bilibili.com/pgc/web/rank/list?day=3&season_type=4";
    let url_movie = "https://api.bilibili.com/pgc/web/rank/list?day=3&season_type=2";
    let (anime_body, guo_body, movie_body) = tokio::join!(
        get_text(client, url_anime, "https://www.bilibili.com/"),
        get_text(client, url_guochuang, "https://www.bilibili.com/"),
        get_text(client, url_movie, "https://www.bilibili.com/")
    );
    let guo = guo_body
        .as_deref()
        .map(|b| parse_bilibili(b, DiscoverChartKind::Series, 0.85))
        .unwrap_or_default();
    let anime = anime_body
        .as_deref()
        .map(|b| parse_bilibili(b, DiscoverChartKind::Series, 0.8))
        .unwrap_or_default();
    let movie = movie_body
        .as_deref()
        .map(|b| parse_bilibili(b, DiscoverChartKind::Movie, 0.8))
        .unwrap_or_default();
    interleave_platform_items(vec![guo, anime, movie], MAX_PLATFORM_ITEMS)
}

async fn fetch_mgtv(client: &Client) -> Vec<PlatformHotItem> {
    let url_tv = "https://pianku.api.mgtv.com/rider/list/pcweb/v3?platform=pcweb&channelId=2&pn=1&pc=20&hudong=1&_support=10000000&kind=a1&area=a1&year=all&chargeInfo=a1&sort=c2";
    let url_movie = "https://pianku.api.mgtv.com/rider/list/pcweb/v3?platform=pcweb&channelId=3&pn=1&pc=20&hudong=1&_support=10000000&kind=a1&area=a1&year=all&chargeInfo=a1&sort=c2";
    let (tv_body, movie_body) = tokio::join!(
        get_text(client, url_tv, "https://www.mgtv.com/"),
        get_text(client, url_movie, "https://www.mgtv.com/")
    );
    let tv = tv_body
        .as_deref()
        .map(|b| parse_mgtv(b, DiscoverChartKind::Series, 0.9))
        .unwrap_or_default();
    let movie = movie_body
        .as_deref()
        .map(|b| parse_mgtv(b, DiscoverChartKind::Movie, 0.8))
        .unwrap_or_default();
    interleave_platform_items(vec![tv, movie], MAX_PLATFORM_ITEMS)
}

async fn fetch_douban(client: &Client) -> Vec<PlatformHotItem> {
    let url_tv = "https://m.douban.com/rexxar/api/v2/subject_collection/tv_chinese_best_weekly/items?start=0&count=20";
    let url_movie = "https://m.douban.com/rexxar/api/v2/subject_collection/movie_weekly_best/items?start=0&count=20";
    let (tv_body, movie_body) = tokio::join!(
        get_text(client, url_tv, "https://m.douban.com/"),
        get_text(client, url_movie, "https://m.douban.com/")
    );
    let tv = tv_body
        .as_deref()
        .map(|b| parse_douban(b, DiscoverChartKind::Series, 1.1))
        .unwrap_or_default();
    let movie = movie_body
        .as_deref()
        .map(|b| parse_douban(b, DiscoverChartKind::Movie, 1.1))
        .unwrap_or_default();
    interleave_platform_items(vec![tv, movie], MAX_PLATFORM_ITEMS)
}

async fn post_tencent_channel(client: &Client, channel_id: &str) -> Option<String> {
    let url = "https://pbaccess.video.qq.com/trpc.vector_layout.page_view.PageService/getPage?video_appid=3000010&vplatform=2";
    let payload = json!({
        "page_params": {
            "channel_id": channel_id,
            "page_type": "channel",
            "page_id": "channel_list_second_page"
        },
        "page_context": {}
    });
    let resp = client
        .post(url)
        .timeout(CN_REQUEST_TIMEOUT)
        .header("User-Agent", CN_BROWSER_UA)
        .header("Origin", "https://v.qq.com")
        .header("Referer", "https://v.qq.com/")
        .json(&payload)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.text().await.ok()
}

async fn fetch_tmdb_network_fallback(
    tmdb_client: &Client,
    tmdb_api_key: &str,
    lang: &str,
    network_id: u32,
    platform: &str,
    weight: f64,
) -> Vec<PlatformHotItem> {
    let Ok(mut url) = reqwest::Url::parse("https://api.tmdb.org/3/discover/tv") else {
        return Vec::new();
    };
    url.query_pairs_mut()
        .append_pair("api_key", tmdb_api_key)
        .append_pair("language", lang)
        .append_pair("with_networks", &network_id.to_string())
        .append_pair("sort_by", "popularity.desc")
        .append_pair("page", "1");

    let Ok(resp) = tmdb_client
        .get(url)
        .timeout(CN_REQUEST_TIMEOUT)
        .send()
        .await
    else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(root) = resp.json::<Value>().await else {
        return Vec::new();
    };
    let Some(results) = root.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in results {
        let Some(raw_title) = entry
            .get("name")
            .and_then(value_as_non_empty_str)
            .or_else(|| entry.get("original_name").and_then(value_as_non_empty_str))
        else {
            continue;
        };
        let title = clean_title(raw_title);
        let norm_title = normalize_title(&title);
        if norm_title.is_empty() {
            continue;
        }
        let tmdb_id = entry.get("id").and_then(Value::as_i64);
        let release_date = entry
            .get("first_air_date")
            .and_then(value_as_non_empty_str)
            .map(ToOwned::to_owned);
        let year = release_date.as_deref().and_then(parse_year_prefix);
        let rating = entry
            .get("vote_average")
            .and_then(value_as_f64)
            .and_then(round_one_decimal);
        let tmdb_poster_path = entry
            .get("poster_path")
            .and_then(value_as_non_empty_str)
            .map(ToOwned::to_owned);
        let tmdb_backdrop_path = entry
            .get("backdrop_path")
            .and_then(value_as_non_empty_str)
            .map(ToOwned::to_owned);
        let overview = entry
            .get("overview")
            .and_then(value_as_non_empty_str)
            .map(ToOwned::to_owned);

        out.push(PlatformHotItem {
            platform: platform.to_owned(),
            title,
            norm_title,
            kind: DiscoverChartKind::Series,
            rank: (out.len() + 1) as u32,
            weight,
            year,
            rating,
            heat_score: entry.get("popularity").and_then(value_as_f64),
            heat_label: rating.map(|s| format!("★ {s:.1}")),
            poster_url: None,
            referer: None,
            tmdb_id,
            tmdb_poster_path,
            tmdb_backdrop_path,
            overview,
            release_date,
        });
        if out.len() >= MAX_PLATFORM_ITEMS {
            break;
        }
    }
    out
}

async fn fetch_tencent(
    direct_client: &Client,
    tmdb_client: &Client,
    tmdb_api_key: Option<&str>,
    lang: &str,
) -> Vec<PlatformHotItem> {
    let (tv_body, variety_body, movie_body) = tokio::join!(
        post_tencent_channel(direct_client, "100113"),
        post_tencent_channel(direct_client, "100109"),
        post_tencent_channel(direct_client, "100173"),
    );
    let tv = tv_body
        .as_deref()
        .map(|b| parse_tencent(b, DiscoverChartKind::Series, 1.0))
        .unwrap_or_default();
    let variety = variety_body
        .as_deref()
        .map(|b| parse_tencent(b, DiscoverChartKind::Series, 0.9))
        .unwrap_or_default();
    let movie = movie_body
        .as_deref()
        .map(|b| parse_tencent(b, DiscoverChartKind::Movie, 0.92))
        .unwrap_or_default();
    let merged = interleave_platform_items(vec![tv, movie, variety], MAX_PLATFORM_ITEMS);
    if !merged.is_empty() {
        return merged;
    }
    if let Some(key) = tmdb_api_key {
        return fetch_tmdb_network_fallback(tmdb_client, key, lang, 2007, "tencent", 0.95).await;
    }
    Vec::new()
}

async fn fetch_youku(
    direct_client: &Client,
    tmdb_client: &Client,
    tmdb_api_key: Option<&str>,
    lang: &str,
) -> Vec<PlatformHotItem> {
    if let Some(html) = get_text(
        direct_client,
        "https://www.youku.com/ku/webtv",
        "https://www.youku.com/",
    )
    .await
    {
        let items = parse_youku_html(&html);
        if !items.is_empty() {
            return items;
        }
    }
    if let Some(html) = get_text(
        direct_client,
        "https://www.youku.com/ku/webhome",
        "https://www.youku.com/",
    )
    .await
    {
        let items = parse_youku_html(&html);
        if !items.is_empty() {
            return items;
        }
    }
    if let Some(key) = tmdb_api_key {
        return fetch_tmdb_network_fallback(tmdb_client, key, lang, 1419, "youku", 0.9).await;
    }
    Vec::new()
}

/// Fetches all 7 domestic hotlists concurrently (`cn_all` + 6 platform lists).
pub(crate) async fn fetch_cn_hotlists(
    direct_client: &Client,
    tmdb_client: &Client,
    tmdb_api_key: Option<&str>,
    lang: &str,
) -> Vec<RawChartList> {
    let (douban, iqiyi, tencent, youku, bilibili, mgtv) = tokio::join!(
        fetch_douban(direct_client),
        fetch_iqiyi(direct_client),
        fetch_tencent(direct_client, tmdb_client, tmdb_api_key, lang),
        fetch_youku(direct_client, tmdb_client, tmdb_api_key, lang),
        fetch_bilibili(direct_client),
        fetch_mgtv(direct_client),
    );

    let mut by_platform: HashMap<String, Vec<PlatformHotItem>> = HashMap::new();
    by_platform.insert("douban".to_owned(), douban);
    by_platform.insert("iqiyi".to_owned(), iqiyi);
    by_platform.insert("tencent".to_owned(), tencent);
    by_platform.insert("youku".to_owned(), youku);
    by_platform.insert("bilibili".to_owned(), bilibili);
    by_platform.insert("mgtv".to_owned(), mgtv);

    let cn_all_items = merge_all(&by_platform);

    let specs = [
        ("cn_douban", "豆瓣热门", "douban"),
        ("cn_iqiyi", "爱奇艺热播", "iqiyi"),
        ("cn_tencent", "腾讯视频热播", "tencent"),
        ("cn_youku", "优酷热播", "youku"),
        ("cn_bilibili", "B站热播", "bilibili"),
        ("cn_mgtv", "芒果TV热播", "mgtv"),
    ];

    let mut lists = Vec::with_capacity(7);
    lists.push(RawChartList {
        id: "cn_all".to_owned(),
        title: "国内全网热播".to_owned(),
        category: "cn".to_owned(),
        source: "cn_hotlist".to_owned(),
        items: cn_all_items,
    });

    for (list_id, title, platform_key) in specs {
        let items = by_platform
            .get(platform_key)
            .map(|entries| {
                entries
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| platform_item_to_raw(entry, list_id, (idx + 1) as u32))
                    .collect()
            })
            .unwrap_or_default();
        lists.push(RawChartList {
            id: list_id.to_owned(),
            title: title.to_owned(),
            category: "cn".to_owned(),
            source: list_id.to_owned(),
            items,
        });
    }

    lists
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_and_normalize_title_strips_edition_suffixes() {
        assert_eq!(clean_title("庆余年第二季（4K）(未删减版)"), "庆余年第二季");
        assert_eq!(clean_title("流浪地球2 [国语] VIP"), "流浪地球2");
        assert_eq!(normalize_title("繁花 · 4K 独播"), "繁花");
        assert_eq!(normalize_title("Dune: Part Two (4K)"), "duneparttwo");
    }

    #[test]
    fn format_cn_count_formats_wan_and_yi() {
        assert_eq!(format_cn_count(126_000_000.0).as_deref(), Some("▶ 1.3亿"));
        assert_eq!(format_cn_count(120_000_000.0).as_deref(), Some("▶ 1.2亿"));
        assert_eq!(format_cn_count(45_200.0).as_deref(), Some("▶ 4.5万"));
        assert_eq!(format_cn_count(880.0).as_deref(), Some("▶ 880"));
        assert_eq!(format_cn_count(0.0), None);
    }

    #[test]
    fn parse_iqiyi_extracts_contents() {
        let body = r#"{
            "data": {
                "items": [{
                    "contents": [
                        {"title": "唐朝诡事录之西行（4K）", "score": 8.6, "hotIndex": 9821, "imageCover": "//pic.iqiyipic.com/a.jpg"}
                    ]
                }]
            }
        }"#;
        let items = parse_iqiyi(body, DiscoverChartKind::Series, 1.0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "唐朝诡事录之西行");
        assert_eq!(items[0].rating, Some(8.6));
        assert_eq!(items[0].heat_label.as_deref(), Some("热度 9821"));
        assert_eq!(
            items[0].poster_url.as_deref(),
            Some("https://pic.iqiyipic.com/a.jpg")
        );
    }

    #[test]
    fn parse_bilibili_extracts_rating_and_views() {
        let body = r#"{
            "result": {
                "list": [
                    {"title": "凡人修仙传", "rating": {"score": 9.6}, "stat": {"view": 210000000}, "cover": "https://i0.hdslb.com/a.jpg"}
                ]
            }
        }"#;
        let items = parse_bilibili(body, DiscoverChartKind::Series, 0.85);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "凡人修仙传");
        assert_eq!(items[0].rating, Some(9.6));
        assert_eq!(items[0].heat_label.as_deref(), Some("▶ 2.1亿"));
    }

    #[test]
    fn parse_mgtv_and_douban_extract_items() {
        let mgtv_body = r#"{
            "data": {
                "hitDocs": [
                    {"title": "国色芳华", "year": "2025", "score": "8.2", "rightCorner": {"text": "更新至24集"}, "img": "https://img.mgtv.com/p.jpg"}
                ]
            }
        }"#;
        let mgtv = parse_mgtv(mgtv_body, DiscoverChartKind::Series, 0.9);
        assert_eq!(mgtv.len(), 1);
        assert_eq!(mgtv[0].year, Some(2025));
        assert_eq!(mgtv[0].heat_label.as_deref(), Some("更新至24集"));

        let douban_body = r#"{
            "subject_collection_items": [
                {"title": "山花烂漫时", "year": "2024", "rating": {"value": 9.6}, "pic": {"large": "https://img1.doubanio.com/a.jpg"}}
            ]
        }"#;
        let douban = parse_douban(douban_body, DiscoverChartKind::Series, 1.1);
        assert_eq!(douban.len(), 1);
        assert_eq!(douban[0].rating, Some(9.6));
        assert_eq!(douban[0].heat_label.as_deref(), Some("豆瓣 9.6"));
    }

    #[test]
    fn parse_tencent_dedups_and_keeps_max_heat() {
        let body = r#"{
            "data": {
                "cards": [
                    {"item_params": {"title": "庆余年2", "cid": "c1", "opinion_score": "8.4", "hotval": 28000, "new_pic_vt": "https://puui.qpic.cn/a.jpg", "publish_date": "2024-05-16"}},
                    {"item_params": {"title": "庆余年2 VIP", "cid": "c1", "opinion_score": "8.4", "hotval": 31000, "new_pic_vt": "https://puui.qpic.cn/a.jpg"}}
                ]
            }
        }"#;
        let items = parse_tencent(body, DiscoverChartKind::Series, 1.0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].heat_score, Some(31000.0));
        assert_eq!(items[0].year, Some(2024));
    }

    #[test]
    fn parse_youku_html_handles_undefined_and_filters_previews() {
        let html = r#"
            <html><script>
            window.__INITIAL_DATA__ = {
                "meta": undefined,
                "nodes": [
                    {"action_type": "JUMP_TO_SHOW", "title": "藏海传", "subtitle": "2025 古装", "updateInfo": "更新至18集", "img": "//ykimg.alicdn.com/z.jpg"},
                    {"action_type": "JUMP_TO_SHOW", "title": "某待播剧", "updateInfo": "即将上线 预约", "img": "//ykimg.alicdn.com/p.jpg"}
                ]
            };
            </script></html>
        "#;
        let items = parse_youku_html(html);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "藏海传");
        assert_eq!(items[0].year, Some(2025));
        assert_eq!(
            items[0].poster_url.as_deref(),
            Some("https://ykimg.alicdn.com/z.jpg")
        );
    }

    #[test]
    fn merge_all_ranks_multi_platform_hits_higher() {
        let mut by_platform = HashMap::new();
        by_platform.insert(
            "douban".to_owned(),
            vec![
                PlatformHotItem {
                    platform: "douban".to_owned(),
                    title: "山花烂漫时".to_owned(),
                    norm_title: "山花烂漫时".to_owned(),
                    kind: DiscoverChartKind::Series,
                    rank: 1,
                    weight: 1.1,
                    year: Some(2024),
                    rating: Some(9.6),
                    heat_score: Some(9.6),
                    heat_label: Some("豆瓣 9.6".to_owned()),
                    poster_url: Some("https://img1.doubanio.com/a.jpg".to_owned()),
                    referer: Some("https://m.douban.com/".to_owned()),
                    tmdb_id: None,
                    tmdb_poster_path: None,
                    tmdb_backdrop_path: None,
                    overview: None,
                    release_date: None,
                },
                PlatformHotItem {
                    platform: "douban".to_owned(),
                    title: "仅豆瓣".to_owned(),
                    norm_title: "仅豆瓣".to_owned(),
                    kind: DiscoverChartKind::Movie,
                    rank: 2,
                    weight: 1.1,
                    year: Some(2025),
                    rating: Some(8.0),
                    heat_score: Some(8.0),
                    heat_label: Some("豆瓣 8.0".to_owned()),
                    poster_url: None,
                    referer: None,
                    tmdb_id: None,
                    tmdb_poster_path: None,
                    tmdb_backdrop_path: None,
                    overview: None,
                    release_date: None,
                },
            ],
        );
        by_platform.insert(
            "iqiyi".to_owned(),
            vec![PlatformHotItem {
                platform: "iqiyi".to_owned(),
                title: "山花烂漫时 4K".to_owned(),
                norm_title: "山花烂漫时".to_owned(),
                kind: DiscoverChartKind::Series,
                rank: 2,
                weight: 1.0,
                year: None,
                rating: Some(9.2),
                heat_score: Some(9500.0),
                heat_label: Some("热度 9500".to_owned()),
                poster_url: None,
                referer: None,
                tmdb_id: None,
                tmdb_poster_path: None,
                tmdb_backdrop_path: None,
                overview: None,
                release_date: None,
            }],
        );

        let merged = merge_all(&by_platform);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].title, "山花烂漫时");
        assert_eq!(merged[0].rank, 1);
        assert_eq!(merged[0].platforms, vec!["douban", "iqiyi"]);
        assert_eq!(merged[0].rating, Some(9.6));
    }
}
