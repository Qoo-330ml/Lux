//! Telegram channel source with:
//! - Public web preview (`t.me/s/{ch}`) scraping & `?before=` pagination
//! - Real MTProto (`grammers-* 0.12`) private/invite/numeric channel support, auto web->MTProto
//!   fallback, and cross-channel `messages.searchGlobal`
//! - Long-lived realtime push listener + supervisor (exponential backoff 3s..60s, 200-item ring
//!   buffer, 20 recent events, 20s per-channel gap cooldown)
//! - Async cancellable background historical backfill (`start_backfill` / `stop_backfill`) with
//!   newest catch-up before older pagination and live `BackfillSnapshot`
//! - Background & manual `sync_latest` incremental catch-up runner (`startup`, `periodic`,
//!   `mtproto_connect`, `gap_recovery`, `manual`)
//! - 10+ cloud link & proximity receive-code extraction (excluding archive passwords),
//!   TMDB/IMDb/Douban ID extraction, synopsis-noise scoring, and SQLite WAL + FTS5 local index
//!
//! Aligned with Go `sources/tg/{main,auth,realtime,backfill,sync_latest}.go`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use grammers_mtsender::UpdatesConfiguration;
use grammers_session::types::PeerId;
use grammers_tl_types as tl;
use hexgate_core::{HexError, Result};
use hexgate_subscription::CandidateInput;
use parking_lot::RwLock;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::bencode::extract_magnet_info_hash;
use crate::tg_index::{
    TgCursorUpdate, TgFeedRingBuffer, TgHistoryIndex, TgHistorySearchOptions, TgHistoryStats,
    build_query_variants, extract_msg_id_from_detail_url, preset_channel_groups,
    score_tg_search_item,
};
use crate::tg_mtproto::{
    JoinedTgChannel, MtprotoManager, NormalizedTgProxy, ResolvedTgPeer, TgChannelKind,
    TgChannelTarget, TgGlobalSearchHit, normalize_tg_proxy_url, parse_channel_target_list,
    parse_mtproto_message,
};
use crate::{
    DiagnoseCheck, ResourceSource, SearchQuery, SourceActionResponse, SourceDiagnoseResult,
    SourceItem, SourceItemsResponse, configure_http_client,
};

const DEFAULT_CONCURRENCY: usize = 4;
const MAX_CONCURRENCY: usize = 10;
const DEFAULT_SEARCH_PAGES: usize = 2;
const MAX_SEARCH_PAGES: usize = 5;

const DEFAULT_BACKFILL_PAGES: usize = 20;
const MAX_BACKFILL_PAGES: usize = 200;
const DEFAULT_BACKFILL_DELAY: Duration = Duration::from_millis(450);

const DEFAULT_SYNC_INTERVAL_SEC: u64 = 180;
const MIN_SYNC_INTERVAL_SEC: u64 = 30;
const MAX_SYNC_INTERVAL_SEC: u64 = 3600;
const DEFAULT_SYNC_INITIAL_DELAY: Duration = Duration::from_secs(12);
const DEFAULT_CATCHUP_PAGES: usize = 5;
const MAX_CATCHUP_PAGES: usize = 20;
const GAP_CATCHUP_COOLDOWN: Duration = Duration::from_secs(20);

const REALTIME_SCOPE_CONFIGURED: &str = "configured";
const REALTIME_SCOPE_ALL_JOINED: &str = "all_joined";
const REALTIME_MAX_BUFFER_ITEMS: usize = 200;
const REALTIME_MAX_RECENT_ITEMS: usize = 20;

const MAX_DIAGNOSE_CHANNELS: usize = 8;

fn re_msg_wrap() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"<div class="tgme_widget_message_wrap[^"]*""#).unwrap())
}

fn re_data_post() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"data-post="([^"]+)""#).unwrap())
}

fn re_msg_text() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?s)<div class="tgme_widget_message_text[^"]*"[^>]*>(.*?)</div>"#).unwrap()
    })
}

fn re_time_attr() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"<time[^>]*datetime="([^"]+)""#).unwrap())
}

fn re_href() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"href="([^"]+)""#).unwrap())
}

fn re_html_tags() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}

fn re_br_tag() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)<br\s*/?>").unwrap())
}

/// Plain URL extractor supporting http(s), magnet, and ed2k (WITHOUT requiring trailing slash!).
fn re_plain_url() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?i)(?:https?://[^\s"'<>]+|magnet:\?xt=urn:btih:[a-z0-9]+[^\s"'<>]*|ed2k://\|file\|[^\s"'<>]+)"#)
            .unwrap()
    })
}

fn re_pwd_param() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(?:password|pwd|code|receive_code)=([a-z0-9]{4,8})").unwrap())
}

fn re_pwd_fragment() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)#([a-z0-9]{4,8})(?:\s|$)").unwrap())
}

fn re_pwd_label() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:提取码|密码|访问码|pwd)\s*[:：]?\s*([a-z0-9]{4,8})").unwrap()
    })
}

fn re_archive_pwd() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:解压密码|解压码|压缩密码|unzip\s*(?:pwd|pass|password)?)\s*[:：]?\s*[a-z0-9]{4,8}")
            .unwrap()
    })
}

fn re_imdb() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)\b(tt\d{7,9})\b").unwrap())
}

fn re_tmdb() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:tmdb(?:\s*id)?\s*[:：#]?\s*|themoviedb\.org/(?:movie|tv)/)(\d{2,9})")
            .unwrap()
    })
}

fn re_douban() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:(?:douban|豆瓣)(?:\s*id)?\s*[:：#]?\s*|movie\.douban\.com/subject/)(\d{5,10})",
        )
        .unwrap()
    })
}

fn re_data_before() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"data-before="(\d+)""#).unwrap())
}

fn re_before_param() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[?&]before=(\d+)").unwrap())
}

pub(crate) fn find_plain_urls(plain: &str) -> Vec<String> {
    re_plain_url()
        .find_iter(plain)
        .map(|m| m.as_str().to_owned())
        .collect()
}

pub(crate) fn extract_media_ids_from_text(plain: &str) -> (String, String, i64) {
    let imdb_id = re_imdb()
        .captures(plain)
        .map(|c| c[1].trim().to_ascii_lowercase())
        .unwrap_or_default();
    let douban_id = re_douban()
        .captures(plain)
        .map(|c| c[1].trim().to_owned())
        .unwrap_or_default();
    let tmdb_id = re_tmdb()
        .captures(plain)
        .and_then(|c| c[1].trim().parse::<i64>().ok())
        .unwrap_or(0);
    (imdb_id, douban_id, tmdb_id)
}

/// Classify 10+ cloud share providers + magnet + ed2k.
pub fn classify_tg_link(raw_url: &str) -> (&'static str, &'static str) {
    let u = raw_url.trim().to_ascii_lowercase();
    if u.starts_with("magnet:?") {
        return ("magnet", "magnet");
    }
    if u.starts_with("ed2k://") {
        return ("ed2k", "magnet");
    }
    if u.contains("115.com/s/") || u.contains("115cdn.com/s/") || u.contains("anxia.com/s/") {
        return ("115", "cloud_share");
    }
    if u.contains("pan.quark.cn/s/") {
        return ("quark", "cloud_share");
    }
    if u.contains("123pan.com/s/")
        || u.contains("123pan.cn/s/")
        || u.contains("123684.com/s/")
        || u.contains("123865.com/s/")
        || u.contains("123912.com/s/")
    {
        return ("123", "cloud_share");
    }
    if u.contains("alipan.com/s/") || u.contains("aliyundrive.com/s/") {
        return ("aliyun", "cloud_share");
    }
    if u.contains("pan.baidu.com/s/") {
        return ("baidu", "cloud_share");
    }
    if u.contains("drive.uc.cn/s/") {
        return ("uc", "cloud_share");
    }
    if u.contains("pan.xunlei.com/s/") {
        return ("xunlei", "cloud_share");
    }
    if u.contains("cloud.189.cn/") {
        return ("189", "cloud_share");
    }
    if u.contains("caiyun.139.com/") {
        return ("139", "cloud_share");
    }
    if u.contains("mypikpak.com/s/") {
        return ("pikpak", "cloud_share");
    }
    ("", "")
}

pub(crate) fn normalize_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "115" | "115pan" | "115cdn" => "115".into(),
        "quark" | "夸克" => "quark".into(),
        "123" | "123pan" => "123".into(),
        "aliyun" | "alipan" | "aliyundrive" | "阿里" => "aliyun".into(),
        "baidu" | "百度" => "baidu".into(),
        "uc" => "uc".into(),
        "xunlei" | "迅雷" => "xunlei".into(),
        "189" | "tianyi" | "天翼" => "189".into(),
        "139" | "移动" => "139".into(),
        "pikpak" => "pikpak".into(),
        "magnet" => "magnet".into(),
        "ed2k" => "ed2k".into(),
        other => other.to_owned(),
    }
}

fn unescape_html(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn html_to_plain_lines(html: &str) -> String {
    let with_nl = re_br_tag().replace_all(html, "\n");
    let stripped = re_html_tags().replace_all(&with_nl, "");
    unescape_html(&stripped)
}

/// Extract per-URL receive code using a 64-char proximity window up to newline after the URL,
/// stripping archive/unzip passwords (`解压密码` etc.) and avoiding cross-contamination on multi-URL posts.
pub fn extract_proximity_receive_code(raw_url: &str, text: &str) -> String {
    if let Some(c) = re_pwd_param().captures(raw_url) {
        return c[1].to_owned();
    }
    if let Some(c) = re_pwd_fragment().captures(raw_url) {
        return c[1].to_owned();
    }
    let sanitized = re_archive_pwd().replace_all(text, " ");
    let multi_url = re_plain_url().find_iter(&sanitized).count() > 1;

    if let Some(idx) = sanitized.find(raw_url) {
        let after = &sanitized[idx + raw_url.len()..];
        let line_slice = after.split('\n').next().unwrap_or(after);
        let window: String = line_slice.chars().take(64).collect();
        if let Some(c) = re_pwd_label().captures(&window) {
            return c[1].to_owned();
        }
    }

    if multi_url {
        return String::new();
    }
    re_pwd_label()
        .captures(&sanitized)
        .map(|c| c[1].to_owned())
        .unwrap_or_default()
}

/// Extract 10+ cloud share links, magnet URIs, and ed2k links (with proximity passwords)
/// from Telegram message text or HTML (backwards-compatible export).
pub fn extract_cloud_and_magnet_links(text: &str) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    let mut add_url = |raw: &str| {
        let cleaned = unescape_html(raw.trim())
            .trim_end_matches(['.', ',', ';', ')', '>', ']', '】', '）'])
            .to_owned();
        if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
            urls.push(cleaned);
        }
    };

    for caps in re_href().captures_iter(text) {
        add_url(&caps[1]);
    }
    let plain = html_to_plain_lines(text);
    for m in re_plain_url().find_iter(&plain) {
        add_url(m.as_str());
    }

    let mut out = Vec::new();
    for u in urls {
        let (provider, _) = classify_tg_link(&u);
        if provider.is_empty() {
            continue;
        }
        let pwd = if provider == "magnet" || provider == "ed2k" {
            String::new()
        } else {
            extract_proximity_receive_code(&u, &plain)
        };
        out.push((u, pwd));
    }
    out
}

/// Parsed page from `https://t.me/s/{channel}` or MTProto history/search.
#[derive(Debug, Clone, Default)]
pub struct TgChannelPage {
    pub items: Vec<SourceItem>,
    pub message_blocks: usize,
    pub min_msg_id: i64,
    pub max_msg_id: i64,
    pub next_before_id: i64,
}

pub(crate) fn extract_title_and_subtitle(plain: &str) -> (String, String) {
    let mut clean = Vec::new();
    for line in plain.lines() {
        let mut t = line.trim();
        if t.is_empty() {
            continue;
        }
        let low = t.to_ascii_lowercase();
        if low.starts_with("http://")
            || low.starts_with("https://")
            || low.starts_with("magnet:?")
            || low.starts_with("ed2k://")
        {
            continue;
        }
        for prefix in ["名称：", "名称:", "片名：", "片名:", "标题：", "标题:"] {
            if let Some(rest) = t.strip_prefix(prefix) {
                t = rest.trim();
            }
        }
        if !t.is_empty() {
            clean.push(t.to_owned());
        }
    }
    if clean.is_empty() {
        return (String::new(), String::new());
    }
    let title = clean[0].clone();
    if clean.len() == 1 {
        return (title, String::new());
    }
    let sub: String = clean[1..clean.len().min(3)]
        .join(" | ")
        .chars()
        .take(220)
        .collect();
    (title, sub)
}

pub(crate) fn tg_hash_key(channel: &str, post_id: &str, provider: &str, url: &str) -> String {
    let mut h = Sha256::new();
    for part in [channel, post_id, provider, url] {
        h.update(part.trim().as_bytes());
        h.update([0u8]);
    }
    hex::encode(&h.finalize()[..12])
}

/// Parse a full Telegram public channel HTML page (`t.me/s/{channel}`) extracting messages,
/// 10+ cloud links (`href` + plain text), proximity passwords, TMDB/IMDb/Douban IDs, timestamps,
/// and pagination `next_before_id`.
pub fn parse_tg_channel_html_page(channel: &str, doc: &str) -> TgChannelPage {
    let chunks: Vec<&str> = re_msg_wrap().split(doc).collect();
    if chunks.len() <= 1 {
        return TgChannelPage::default();
    }
    let message_blocks = chunks.len() - 1;
    let mut out = Vec::new();
    let mut min_msg_id: i64 = 0;
    let mut max_msg_id: i64 = 0;

    for chunk in &chunks[1..] {
        let post_id = re_data_post()
            .captures(chunk)
            .map(|c| c[1].trim().to_owned())
            .unwrap_or_default();
        if !post_id.is_empty() {
            let mid = extract_msg_id_from_detail_url(&format!("/{post_id}"));
            if mid > 0 {
                if min_msg_id == 0 || mid < min_msg_id {
                    min_msg_id = mid;
                }
                if mid > max_msg_id {
                    max_msg_id = mid;
                }
            }
        }

        let published_at = re_time_attr()
            .captures(chunk)
            .and_then(|c| DateTime::parse_from_rfc3339(c[1].trim()).ok())
            .map(|dt| dt.timestamp())
            .unwrap_or(0);

        let text_html = re_msg_text()
            .captures(chunk)
            .map(|c| c[1].to_owned())
            .unwrap_or_default();
        if text_html.trim().is_empty() {
            continue;
        }

        let mut url_set = HashSet::new();
        let mut raw_urls = Vec::new();
        let mut add_url = |raw: &str| {
            let cleaned = unescape_html(raw.trim())
                .trim_end_matches(['.', ',', ';', ')', '>', ']', '】', '）'])
                .to_owned();
            if !cleaned.is_empty() && url_set.insert(cleaned.clone()) {
                raw_urls.push(cleaned);
            }
        };
        for caps in re_href().captures_iter(&text_html) {
            add_url(&caps[1]);
        }
        let plain_text = html_to_plain_lines(&text_html);
        for m in re_plain_url().find_iter(&plain_text) {
            add_url(m.as_str());
        }
        if raw_urls.is_empty() {
            continue;
        }

        let (title, sub) = extract_title_and_subtitle(&plain_text);
        if title.is_empty() {
            continue;
        }
        let (imdb_id, douban_id, tmdb_id) = extract_media_ids_from_text(&plain_text);
        let detail_url = if !post_id.is_empty() {
            format!("https://t.me/{post_id}")
        } else {
            String::new()
        };
        let subtitle = if sub.is_empty() {
            format!("tg:@{channel}")
        } else {
            format!("{sub} · tg:@{channel}")
        };

        for u in raw_urls {
            let (provider, source_kind) = classify_tg_link(&u);
            if provider.is_empty() {
                continue;
            }
            let receive_code = if provider == "magnet" || provider == "ed2k" {
                String::new()
            } else {
                extract_proximity_receive_code(&u, &plain_text)
            };
            let ext_id = tg_hash_key(channel, &post_id, provider, &u);
            let ed2k = if u.to_ascii_lowercase().starts_with("ed2k://") {
                u.clone()
            } else {
                String::new()
            };
            let info_hash = extract_magnet_info_hash(&u).unwrap_or_default();

            out.push(SourceItem {
                external_id: ext_id,
                source_kind: source_kind.into(),
                provider: provider.into(),
                title: title.clone(),
                subtitle: subtitle.clone(),
                detail_url: detail_url.clone(),
                download_url: u,
                receive_code,
                ed2k,
                info_hash,
                imdb_id: imdb_id.clone(),
                douban_id: douban_id.clone(),
                tmdb_id,
                published_at,
                ..Default::default()
            });
        }
    }

    let mut next_before_id: i64 = 0;
    let mut consider = |raw: &str| {
        if let Ok(n) = raw.trim().parse::<i64>()
            && n > 0
            && (next_before_id == 0 || n < next_before_id)
        {
            next_before_id = n;
        }
    };
    for c in re_data_before().captures_iter(doc) {
        consider(&c[1]);
    }
    for c in re_before_param().captures_iter(doc) {
        consider(&c[1]);
    }

    TgChannelPage {
        items: out,
        message_blocks,
        min_msg_id,
        max_msg_id,
        next_before_id,
    }
}

/// Backwards-compatible HTML candidate extractor returning `(title, url, receive_code)`.
pub fn extract_tg_html_candidates(
    html: &str,
    channel: &str,
    fallback_keyword: &str,
) -> Vec<(String, String, String)> {
    let page = parse_tg_channel_html_page(channel, html);
    if !page.items.is_empty() {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for it in page.items {
            if seen.insert(it.download_url.clone()) {
                let truncated: String = it.title.chars().take(180).collect();
                out.push((
                    format!("{truncated} [@{channel}]"),
                    it.download_url,
                    it.receive_code,
                ));
            }
        }
        return out;
    }

    // Fallback when HTML lacks tgme_widget_message_wrap (minimal snippets)
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (url, pwd) in extract_cloud_and_magnet_links(html) {
        if seen.insert(url.clone()) {
            out.push((format!("{fallback_keyword} [@{channel}]"), url, pwd));
        }
    }
    out
}

// =============================================================================
// Configuration & Wire Status Snapshots (100% aligned with Frontend & Go)
// =============================================================================

/// Core configuration for `TgChannelSource` (existing public fields kept strictly backwards-compatible).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgChannelConfig {
    pub id: String,
    #[serde(default)]
    pub channels: Vec<String>,
    /// Optional preset group: `"115_focus"` | `"multi_4k"` | `"all_recommended"`.
    #[serde(default)]
    pub channel_preset: String,
    /// Optional preview base URL (default `"https://t.me/s"`).
    #[serde(default)]
    pub base_url: String,
    /// Optional cloud provider whitelist (e.g. `["115", "quark"]`).
    #[serde(default)]
    pub cloud_types: Vec<String>,
    /// Number of `?before=` pages per channel on search (1–5, default 2).
    #[serde(default)]
    pub search_pages: usize,
    /// Concurrent channel fetches (1–10, default 4).
    #[serde(default)]
    pub concurrency: usize,
    /// Optional HTTP/SOCKS5 proxy URL (`"direct"` to force no proxy).
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub insecure_tls: bool,
    #[serde(default)]
    pub timeout_sec: u64,
    /// Optional state directory for SQLite WAL + FTS5 local historical index.
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
}

/// Extended MTProto, realtime monitor, history backfill, and incremental sync options.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TgMtprotoOptions {
    /// `"auto"` | `"web"` | `"mtproto"` (default `"auto"`).
    pub fetch_mode: String,
    pub api_id: i32,
    pub api_hash: String,
    pub token: String,
    pub enable_history_index: bool,
    pub enable_global_search: bool,
    pub enable_realtime_monitor: bool,
    /// `"configured"` | `"all_joined"` (accepts `"all"` alias, default `"configured"`).
    pub realtime_scope: String,
    /// Default max backfill pages per channel (default 20, clamped 1..=200).
    pub history_backfill_pages: usize,
    /// Periodic `sync_latest` interval in seconds (default 180; `0` disables; non-zero clamped 30..=3600).
    pub history_sync_interval_sec: u64,
}

impl Default for TgMtprotoOptions {
    fn default() -> Self {
        Self {
            fetch_mode: "auto".into(),
            api_id: 0,
            api_hash: String::new(),
            token: String::new(),
            enable_history_index: true,
            enable_global_search: true,
            enable_realtime_monitor: true,
            realtime_scope: REALTIME_SCOPE_CONFIGURED.into(),
            history_backfill_pages: DEFAULT_BACKFILL_PAGES,
            history_sync_interval_sec: DEFAULT_SYNC_INTERVAL_SEC,
        }
    }
}

/// Realtime captured event item matching frontend `TGHistoryIndexDialog` `recent_events`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TgRealtimeEventSummary {
    pub channel: String,
    pub title: String,
    pub provider: String,
    pub download_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail_url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_edit: bool,
    pub captured_at: i64,
}

/// Realtime monitor snapshot matching exact frontend `HistoryStatusPayload.realtime` wire schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TgRealtimeSnapshot {
    pub enabled: bool,
    pub scope: String,
    /// `"disabled"` | `"connecting"` | `"connected"` | `"reconnecting"` | `"stopped"`
    pub state: String,
    pub tracked_channels: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub joined_tracked_channels: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unjoined_tracked_channels: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub gap_recoveries: usize,
    pub captured_messages: usize,
    pub captured_items: usize,
    pub buffered_items: usize,
    pub reconnects: usize,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub connected_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub last_event_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_events: Vec<TgRealtimeEventSummary>,
}

/// Live backfill progress snapshot matching exact frontend `HistoryStatusPayload.backfill` wire schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackfillSnapshot {
    pub running: bool,
    pub done: bool,
    pub canceled: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub finished_at: i64,
    pub max_pages_per_channel: usize,
    pub total_channels: usize,
    pub completed_channels: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub current_channel: String,
    pub pages_fetched: usize,
    pub messages_scanned: usize,
    pub items_parsed: usize,
    pub items_indexed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
}

/// Alias for `BackfillSnapshot`.
pub type TgBackfillSnapshot = BackfillSnapshot;

/// Incremental `sync_latest` status snapshot matching exact frontend `HistoryStatusPayload.sync` wire schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncLatestStatus {
    pub enabled: bool,
    pub interval_sec: u64,
    pub running: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_reason: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub last_sync_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub last_duration_ms: i64,
    pub last_new_items: usize,
    pub last_scanned_msgs: usize,
    pub total_runs: usize,
    pub total_new_items: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Alias for `SyncLatestStatus`.
pub type TgSyncLatestStatus = SyncLatestStatus;

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn normalize_realtime_scope(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "all_joined" | "all" => REALTIME_SCOPE_ALL_JOINED.into(),
        _ => REALTIME_SCOPE_CONFIGURED.into(),
    }
}

fn normalize_fetch_mode(raw: &str) -> Result<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok("auto".into()),
        "web" => Ok("web".into()),
        "mtproto" => Ok("mtproto".into()),
        other => Err(HexError::InvalidInput(format!(
            "不支持的 TG 拉取模式 {other:?}（支持 auto / web / mtproto）"
        ))),
    }
}

fn clamp_backfill_pages(raw: usize, fallback: usize) -> usize {
    let v = if raw == 0 {
        if fallback == 0 {
            DEFAULT_BACKFILL_PAGES
        } else {
            fallback
        }
    } else {
        raw
    };
    v.clamp(1, MAX_BACKFILL_PAGES)
}

fn clamp_catchup_pages(raw: usize, fallback: usize) -> usize {
    let v = if raw == 0 {
        if fallback == 0 {
            DEFAULT_CATCHUP_PAGES
        } else {
            fallback
        }
    } else {
        raw
    };
    v.clamp(1, MAX_CATCHUP_PAGES)
}

fn clamp_sync_interval_sec(raw: u64) -> u64 {
    if raw == 0 {
        0
    } else {
        raw.clamp(MIN_SYNC_INTERVAL_SEC, MAX_SYNC_INTERVAL_SEC)
    }
}

// =============================================================================
// Realtime Monitor (ring buffer 200, recent_events 20, scope filtering, gap tracking)
// =============================================================================

struct RealtimeState {
    allowed_keys: HashSet<String>,
    allowed_users: HashSet<String>,
    allowed_ids: HashSet<i64>,
    tracked_channels: HashMap<i64, bool>, // bare channel_id -> is_joined
    state: String,
    tracked_count: usize,
    joined_tracked: usize,
    unjoined_tracked: usize,
    gap_recoveries: usize,
    captured_msgs: usize,
    captured_items: usize,
    reconnects: usize,
    connected_at: i64,
    last_event_at: i64,
    last_error: String,
    buffer_order: VecDeque<String>,
    buffer_by_id: HashMap<String, SourceItem>,
    recent_events: VecDeque<TgRealtimeEventSummary>,
}

/// Thread-safe realtime capture state & bounded deduplicated feed ring buffer (cap 200)
/// plus recent events list (cap 20).
pub struct TgRealtimeMonitor {
    enabled: bool,
    scope: String,
    state: RwLock<RealtimeState>,
    history: RwLock<Option<Arc<TgHistoryIndex>>>,
}

impl TgRealtimeMonitor {
    pub fn new(
        enabled: bool,
        scope: &str,
        targets: &[TgChannelTarget],
        history: Option<Arc<TgHistoryIndex>>,
    ) -> Self {
        let norm_scope = normalize_realtime_scope(scope);
        let mut allowed_keys = HashSet::with_capacity(targets.len());
        let mut allowed_users = HashSet::with_capacity(targets.len());
        let mut allowed_ids = HashSet::with_capacity(targets.len());
        for t in targets {
            if !t.canon_key.is_empty() {
                allowed_keys.insert(t.canon_key.clone());
            }
            if !t.username.is_empty() {
                allowed_users.insert(t.username.to_ascii_lowercase());
            }
            if t.channel_id > 0 {
                allowed_ids.insert(t.channel_id);
            }
        }
        let initial_state = if enabled { "connecting" } else { "disabled" };
        Self {
            enabled,
            scope: norm_scope,
            state: RwLock::new(RealtimeState {
                allowed_keys,
                allowed_users,
                allowed_ids,
                tracked_channels: HashMap::new(),
                state: initial_state.into(),
                tracked_count: 0,
                joined_tracked: 0,
                unjoined_tracked: 0,
                gap_recoveries: 0,
                captured_msgs: 0,
                captured_items: 0,
                reconnects: 0,
                connected_at: 0,
                last_event_at: 0,
                last_error: String::new(),
                buffer_order: VecDeque::with_capacity(REALTIME_MAX_BUFFER_ITEMS),
                buffer_by_id: HashMap::with_capacity(REALTIME_MAX_BUFFER_ITEMS),
                recent_events: VecDeque::with_capacity(REALTIME_MAX_RECENT_ITEMS),
            }),
            history: RwLock::new(history),
        }
    }

    pub fn set_history(&self, history: Option<Arc<TgHistoryIndex>>) {
        *self.history.write() = history;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn register_resolved_peer(&self, peer: &ResolvedTgPeer) {
        let mut g = self.state.write();
        if peer.channel_id > 0 {
            g.allowed_ids.insert(peer.channel_id);
        }
        if !peer.username.trim().is_empty() {
            let low = peer.username.trim().to_ascii_lowercase();
            g.allowed_keys.insert(format!("public:{low}"));
            g.allowed_users.insert(low);
        }
    }

    pub fn set_state(&self, state: &str, err_msg: &str) {
        let mut g = self.state.write();
        g.state = state.to_owned();
        if state == "connected" {
            g.connected_at = Utc::now().timestamp();
            g.last_error.clear();
        } else if !err_msg.is_empty() {
            g.last_error = err_msg.to_owned();
        }
    }

    pub fn inc_reconnect(&self, err_msg: &str) {
        let mut g = self.state.write();
        g.reconnects += 1;
        g.state = "reconnecting".into();
        if !err_msg.is_empty() {
            g.last_error = err_msg.to_owned();
        }
    }

    pub fn set_tracked_channels(&self, channels: HashMap<i64, bool>) {
        let mut g = self.state.write();
        let mut joined = 0usize;
        let mut unjoined = 0usize;
        for &is_joined in channels.values() {
            if is_joined {
                joined += 1;
            } else {
                unjoined += 1;
            }
        }
        g.tracked_count = channels.len();
        g.joined_tracked = joined;
        g.unjoined_tracked = unjoined;
        g.tracked_channels = channels;
    }

    pub fn mark_channel_inaccessible(&self, channel_id: i64) {
        if channel_id <= 0 {
            return;
        }
        let mut g = self.state.write();
        if let Some(is_joined) = g.tracked_channels.remove(&channel_id) {
            g.tracked_count = g.tracked_channels.len();
            if is_joined && g.joined_tracked > 0 {
                g.joined_tracked -= 1;
            } else if !is_joined && g.unjoined_tracked > 0 {
                g.unjoined_tracked -= 1;
            }
        }
    }

    pub fn record_gap_recovery(&self) {
        self.state.write().gap_recoveries += 1;
    }

    pub fn buffer_items(&self, items: &[SourceItem]) {
        if items.is_empty() {
            return;
        }
        let mut g = self.state.write();
        for it in items {
            let ext_id = it.external_id.trim();
            if ext_id.is_empty() {
                continue;
            }
            if !g.buffer_by_id.contains_key(ext_id) {
                g.buffer_order.push_back(ext_id.to_owned());
            }
            g.buffer_by_id.insert(ext_id.to_owned(), it.clone());
        }
        while g.buffer_order.len() > REALTIME_MAX_BUFFER_ITEMS {
            if let Some(evict) = g.buffer_order.pop_front() {
                g.buffer_by_id.remove(&evict);
            }
        }
    }

    pub fn matches_scope(&self, channel_key: &str, username: &str, channel_id: i64) -> bool {
        if !self.enabled {
            return false;
        }
        if self.scope == REALTIME_SCOPE_ALL_JOINED {
            return true;
        }
        let g = self.state.read();
        if !channel_key.is_empty() && g.allowed_keys.contains(channel_key) {
            return true;
        }
        if !username.is_empty() && g.allowed_users.contains(&username.to_ascii_lowercase()) {
            return true;
        }
        if channel_id > 0 && g.allowed_ids.contains(&channel_id) {
            return true;
        }
        false
    }

    /// Process a live or edited MTProto message: check scope, parse share links, persist atomically
    /// to SQLite (`upsert_items_and_update_cursor`), and push into the 200-item ring buffer +
    /// 20-item `recent_events`.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_tg_message(
        &self,
        msg: &tl::types::Message,
        username: &str,
        title: &str,
        is_edit: bool,
        only_new: bool,
        allowed_providers: &HashSet<String>,
    ) -> usize {
        if !self.enabled {
            return 0;
        }
        let (channel_id, channel_key) = match &msg.peer_id {
            tl::enums::Peer::Channel(pc) => {
                let ck = if !username.trim().is_empty() {
                    format!("public:{}", username.trim().to_ascii_lowercase())
                } else {
                    format!("id:{}", pc.channel_id)
                };
                (pc.channel_id, ck)
            }
            tl::enums::Peer::Chat(pc) => (pc.chat_id, format!("id:{}", pc.chat_id)),
            tl::enums::Peer::User(_) => return 0,
        };

        if !self.matches_scope(&channel_key, username, channel_id) {
            return 0;
        }
        let label = if !username.trim().is_empty() {
            username.trim()
        } else if !title.trim().is_empty() {
            title.trim()
        } else {
            channel_key.as_str()
        };

        let items = parse_mtproto_message(label, username, channel_id, msg, allowed_providers);
        if items.is_empty() {
            return 0;
        }

        let hist_opt = self.history.read().clone();
        let mut inserted = items.len();
        if let Some(ref hist) = hist_opt {
            match hist
                .upsert_items_and_update_cursor(
                    &items,
                    &TgCursorUpdate {
                        channel_key: channel_key.clone(),
                        channel_label: label.to_owned(),
                        newest_msg_id: i64::from(msg.id),
                        scanned_delta: 1,
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(n) => inserted = n,
                Err(e) => {
                    warn!(channel = %label, error = %e, "realtime upsert_items_and_update_cursor failed");
                }
            }
        }
        if only_new && inserted == 0 {
            return 0;
        }

        let now = Utc::now().timestamp();
        let mut g = self.state.write();
        let mut added = Vec::new();
        for it in items {
            let exists = g.buffer_by_id.contains_key(&it.external_id);
            if only_new && hist_opt.is_none() && exists {
                continue;
            }
            if !exists {
                g.buffer_order.push_back(it.external_id.clone());
            }
            g.buffer_by_id.insert(it.external_id.clone(), it.clone());
            added.push(it);
        }
        if added.is_empty() {
            return 0;
        }
        g.captured_msgs += 1;
        if only_new && hist_opt.is_some() && inserted < added.len() {
            g.captured_items += inserted;
        } else {
            g.captured_items += added.len();
        }
        g.last_event_at = now;
        for it in &added {
            let ev = TgRealtimeEventSummary {
                channel: label.to_owned(),
                title: it.title.clone(),
                provider: it.provider.clone(),
                download_url: it.download_url.clone(),
                detail_url: it.detail_url.clone(),
                is_edit,
                captured_at: now,
            };
            g.recent_events.push_front(ev);
            while g.recent_events.len() > REALTIME_MAX_RECENT_ITEMS {
                g.recent_events.pop_back();
            }
        }
        while g.buffer_order.len() > REALTIME_MAX_BUFFER_ITEMS {
            if let Some(evict) = g.buffer_order.pop_front() {
                g.buffer_by_id.remove(&evict);
            }
        }
        if only_new && hist_opt.is_some() {
            inserted
        } else {
            added.len()
        }
    }

    pub fn buffered_items(
        &self,
        allow_providers: &[String],
        since_unix: i64,
        limit: usize,
    ) -> Vec<SourceItem> {
        let allowed: HashSet<String> = allow_providers
            .iter()
            .map(|p| normalize_provider(p))
            .filter(|p| !p.is_empty())
            .collect();
        let g = self.state.read();
        let mut out: Vec<SourceItem> = g
            .buffer_by_id
            .values()
            .filter(|it| {
                if since_unix > 0 && it.published_at > 0 && it.published_at < since_unix {
                    return false;
                }
                if !allowed.is_empty() && !allowed.contains(&normalize_provider(&it.provider)) {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        out.sort_by_key(|it| std::cmp::Reverse(it.published_at));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        out
    }

    pub fn snapshot(&self) -> TgRealtimeSnapshot {
        let g = self.state.read();
        TgRealtimeSnapshot {
            enabled: self.enabled,
            scope: self.scope.clone(),
            state: g.state.clone(),
            tracked_channels: g.tracked_count,
            joined_tracked_channels: g.joined_tracked,
            unjoined_tracked_channels: g.unjoined_tracked,
            gap_recoveries: g.gap_recoveries,
            captured_messages: g.captured_msgs,
            captured_items: g.captured_items,
            buffered_items: g.buffer_by_id.len(),
            reconnects: g.reconnects,
            connected_at: g.connected_at,
            last_event_at: g.last_event_at,
            last_error: g.last_error.clone(),
            recent_events: g.recent_events.iter().cloned().collect(),
        }
    }
}

// =============================================================================
// Backfill Runner & Sync Latest Runner State
// =============================================================================

struct BackfillState {
    progress: BackfillSnapshot,
    cancel: Option<CancellationToken>,
    done_notify: Arc<Notify>,
}

struct BackfillRunner {
    inner: RwLock<BackfillState>,
}

impl BackfillRunner {
    fn new() -> Self {
        Self {
            inner: RwLock::new(BackfillState {
                progress: BackfillSnapshot::default(),
                cancel: None,
                done_notify: Arc::new(Notify::new()),
            }),
        }
    }

    fn snapshot(&self) -> BackfillSnapshot {
        self.inner.read().progress.clone()
    }

    fn is_running(&self) -> bool {
        self.inner.read().progress.running
    }

    fn stop(&self) -> (bool, BackfillSnapshot) {
        let mut g = self.inner.write();
        let was_running = g.progress.running;
        if was_running {
            g.progress.canceled = true;
        }
        if let Some(ref c) = g.cancel {
            c.cancel();
        }
        (was_running, g.progress.clone())
    }

    async fn stop_and_wait(&self, timeout: Duration) {
        let (was_running, notify) = {
            let mut g = self.inner.write();
            let running = g.progress.running;
            if running {
                g.progress.canceled = true;
            }
            if let Some(ref c) = g.cancel {
                c.cancel();
            }
            (running, Arc::clone(&g.done_notify))
        };
        if !was_running {
            return;
        }
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let still_running = {
            let g = self.inner.read();
            g.progress.running && Arc::ptr_eq(&g.done_notify, &notify)
        };
        if !still_running {
            return;
        }
        let _ = tokio::time::timeout(timeout, notified).await;
    }
}

struct SyncLatestRunner {
    status: RwLock<SyncLatestStatus>,
    run_mu: tokio::sync::Mutex<()>,
    gap_cooldown: RwLock<HashMap<i64, Instant>>,
}

impl SyncLatestRunner {
    fn new(enabled: bool, interval_sec: u64) -> Self {
        Self {
            status: RwLock::new(SyncLatestStatus {
                enabled,
                interval_sec,
                ..Default::default()
            }),
            run_mu: tokio::sync::Mutex::new(()),
            gap_cooldown: RwLock::new(HashMap::new()),
        }
    }

    fn configure(&self, enabled: bool, interval_sec: u64) {
        let mut g = self.status.write();
        g.enabled = enabled;
        g.interval_sec = interval_sec;
    }

    fn snapshot(&self) -> SyncLatestStatus {
        self.status.read().clone()
    }

    fn allow_gap_catchup(&self, channel_id: i64) -> bool {
        if channel_id <= 0 {
            return false;
        }
        let now = Instant::now();
        let mut g = self.gap_cooldown.write();
        if let Some(last) = g.get(&channel_id)
            && now.duration_since(*last) < GAP_CATCHUP_COOLDOWN
        {
            return false;
        }
        g.insert(channel_id, now);
        true
    }
}

#[derive(Debug, Default)]
struct ChannelCatchUpStats {
    pages_fetched: usize,
    scanned_msgs: usize,
    items_parsed: usize,
    items_inserted: usize,
}

// =============================================================================
// TgChannelSource
// =============================================================================

/// Full-featured Telegram channel source supporting public web preview scraping,
/// MTProto private/invite/numeric channel access, realtime push listener + supervisor,
/// async cancellable historical backfill, periodic/manual `sync_latest`, global search,
/// synopsis-noise scoring, and SQLite WAL + FTS5 local historical index.
pub struct TgChannelSource {
    id: String,
    base_url: String,
    fetch_mode: String,
    proxy: NormalizedTgProxy,
    channels: Vec<String>,
    targets: Vec<TgChannelTarget>,
    cloud_types: Vec<String>,
    search_pages: usize,
    concurrency: usize,
    timeout: Duration,
    enable_history_index: bool,
    enable_global_search: bool,
    enable_realtime_monitor: bool,
    history_backfill_pages: usize,
    history_sync_interval_sec: u64,
    backfill_delay: Duration,
    sync_initial_delay: Duration,
    http: reqwest::Client,
    mtproto: Option<Arc<MtprotoManager>>,
    history: Option<Arc<TgHistoryIndex>>,
    feed_ring: Arc<TgFeedRingBuffer>,
    realtime: Arc<TgRealtimeMonitor>,
    backfill: Arc<BackfillRunner>,
    sync_latest: Arc<SyncLatestRunner>,
    shutdown_token: CancellationToken,
    workers_started: AtomicBool,
    worker_handles: RwLock<Vec<JoinHandle<()>>>,
}

impl TgChannelSource {
    /// Backwards-compatible public web constructor.
    pub fn new(id: impl Into<String>, channels: Vec<String>) -> Self {
        let http = configure_http_client(
            20,
            None,
            false,
            Some("Mozilla/5.0 (compatible; Hexgate-Source-TG/0.5)"),
            false,
        )
        .unwrap_or_default();
        let targets = parse_channel_target_list(&channels);
        let cleaned: Vec<String> = targets.iter().map(|t| t.display.clone()).collect();
        let realtime = Arc::new(TgRealtimeMonitor::new(
            false,
            REALTIME_SCOPE_CONFIGURED,
            &targets,
            None,
        ));
        Self {
            id: id.into(),
            base_url: "https://t.me/s".into(),
            fetch_mode: "auto".into(),
            proxy: NormalizedTgProxy {
                raw: String::new(),
                direct_only: false,
                scheme: String::new(),
                url: None,
                source: String::new(),
            },
            channels: cleaned,
            targets,
            cloud_types: Vec::new(),
            search_pages: DEFAULT_SEARCH_PAGES,
            concurrency: DEFAULT_CONCURRENCY,
            enable_history_index: true,
            enable_global_search: true,
            enable_realtime_monitor: false,
            history_backfill_pages: DEFAULT_BACKFILL_PAGES,
            history_sync_interval_sec: DEFAULT_SYNC_INTERVAL_SEC,
            backfill_delay: DEFAULT_BACKFILL_DELAY,
            sync_initial_delay: DEFAULT_SYNC_INITIAL_DELAY,
            timeout: Duration::from_secs(20),
            http,
            mtproto: None,
            history: None,
            feed_ring: Arc::new(TgFeedRingBuffer::new(REALTIME_MAX_BUFFER_ITEMS)),
            realtime,
            backfill: Arc::new(BackfillRunner::new()),
            sync_latest: Arc::new(SyncLatestRunner::new(false, 0)),
            shutdown_token: CancellationToken::new(),
            workers_started: AtomicBool::new(false),
            worker_handles: RwLock::new(Vec::new()),
        }
    }

    /// Backwards-compatible constructor using default `TgMtprotoOptions`.
    pub fn from_config(cfg: TgChannelConfig) -> Result<Self> {
        Self::from_config_with_options(cfg, TgMtprotoOptions::default())
    }

    /// Construct a full-featured `TgChannelSource` with MTProto, realtime, backfill, and sync options.
    pub fn from_config_with_options(cfg: TgChannelConfig, opts: TgMtprotoOptions) -> Result<Self> {
        let mut raw_channels = cfg.channels;
        if !cfg.channel_preset.trim().is_empty() {
            let presets = preset_channel_groups();
            if let Some(list) = presets.get(cfg.channel_preset.trim().to_ascii_lowercase().as_str())
            {
                raw_channels.extend(list.iter().map(|s| (*s).to_owned()));
            }
        }
        let targets = parse_channel_target_list(&raw_channels);
        if targets.is_empty() {
            return Err(HexError::InvalidInput(
                "请至少配置一个 Telegram 频道名称或私密频道目标".into(),
            ));
        }

        let fetch_mode = normalize_fetch_mode(&opts.fetch_mode)?;
        let proxy = normalize_tg_proxy_url(&cfg.proxy_url)?;
        let timeout_sec = if cfg.timeout_sec == 0 {
            20
        } else {
            cfg.timeout_sec
        };

        let token = opts.token.trim();
        let api_hash = opts.api_hash.trim();
        let mtproto = if !token.is_empty() {
            if opts.api_id <= 0 || api_hash.is_empty() {
                return Err(HexError::InvalidInput(
                    "已配置 Telegram 登录会话 token，请同时填写有效的 API ID 和 API Hash".into(),
                ));
            }
            Some(Arc::new(MtprotoManager::new(
                opts.api_id,
                api_hash,
                token,
                &cfg.proxy_url,
                Duration::from_secs(timeout_sec),
            )?))
        } else {
            None
        };

        // Go validation rules from BuildInstance
        if fetch_mode == "mtproto" && mtproto.is_none() {
            return Err(HexError::InvalidInput(
                "MTProto 模式需要先填写 API ID / API Hash 并完成 Telegram 扫码登录".into(),
            ));
        }
        let has_private = targets.iter().any(TgChannelTarget::requires_login);
        let all_private = targets.iter().all(TgChannelTarget::requires_login);
        if has_private && mtproto.is_none() {
            return Err(HexError::InvalidInput(
                "配置的频道包含私密邀请链接或数字频道 ID，请先完成 Telegram 扫码登录".into(),
            ));
        }
        if fetch_mode == "web" && all_private {
            return Err(HexError::InvalidInput(
                "纯网页预览模式（web）不支持私密频道目标，请改用 auto 或 mtproto 模式".into(),
            ));
        }

        let base_url = if cfg.base_url.trim().is_empty() {
            "https://t.me/s".into()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        let http_proxy = if proxy.direct_only {
            Some("direct")
        } else {
            (!cfg.proxy_url.trim().is_empty()).then_some(cfg.proxy_url.as_str())
        };
        let http = configure_http_client(
            timeout_sec,
            http_proxy,
            cfg.insecure_tls,
            Some("Mozilla/5.0 (compatible; Hexgate-Source-TG/0.5)"),
            false,
        )?;
        let search_pages = if cfg.search_pages == 0 {
            DEFAULT_SEARCH_PAGES
        } else {
            cfg.search_pages.clamp(1, MAX_SEARCH_PAGES)
        };
        let concurrency = if cfg.concurrency == 0 {
            DEFAULT_CONCURRENCY
        } else {
            cfg.concurrency.clamp(1, MAX_CONCURRENCY)
        };
        let cloud_types: Vec<String> = cfg
            .cloud_types
            .into_iter()
            .map(|p| normalize_provider(&p))
            .filter(|p| !p.is_empty())
            .collect();
        let channels: Vec<String> = targets.iter().map(|t| t.display.clone()).collect();

        let realtime_enabled = mtproto.is_some() && opts.enable_realtime_monitor;
        let realtime_scope = normalize_realtime_scope(&opts.realtime_scope);
        let history_backfill_pages =
            clamp_backfill_pages(opts.history_backfill_pages, DEFAULT_BACKFILL_PAGES);
        let history_sync_interval_sec = clamp_sync_interval_sec(opts.history_sync_interval_sec);

        let realtime = Arc::new(TgRealtimeMonitor::new(
            realtime_enabled,
            &realtime_scope,
            &targets,
            None,
        ));
        let sync_enabled = opts.enable_history_index && history_sync_interval_sec > 0;

        Ok(Self {
            id: if cfg.id.trim().is_empty() {
                "tg".into()
            } else {
                cfg.id.trim().to_owned()
            },
            base_url,
            fetch_mode,
            proxy,
            channels,
            targets,
            cloud_types,
            search_pages,
            concurrency,
            timeout: Duration::from_secs(timeout_sec),
            enable_history_index: opts.enable_history_index,
            enable_global_search: opts.enable_global_search,
            enable_realtime_monitor: realtime_enabled,
            history_backfill_pages,
            history_sync_interval_sec,
            backfill_delay: DEFAULT_BACKFILL_DELAY,
            sync_initial_delay: DEFAULT_SYNC_INITIAL_DELAY,
            http,
            mtproto,
            history: None,
            feed_ring: Arc::new(TgFeedRingBuffer::new(REALTIME_MAX_BUFFER_ITEMS)),
            realtime,
            backfill: Arc::new(BackfillRunner::new()),
            sync_latest: Arc::new(SyncLatestRunner::new(
                sync_enabled,
                if sync_enabled {
                    history_sync_interval_sec
                } else {
                    0
                },
            )),
            shutdown_token: CancellationToken::new(),
            workers_started: AtomicBool::new(false),
            worker_handles: RwLock::new(Vec::new()),
        })
    }

    /// Attach a local SQLite WAL + FTS5 `TgHistoryIndex` / `Arc<TgIndexStore>`.
    /// Respects `enable_history_index` (when `false`, leaves local history disabled).
    pub fn with_history(mut self, history: impl Into<Arc<TgHistoryIndex>>) -> Self {
        if self.enable_history_index {
            let hist = history.into();
            self.realtime.set_history(Some(Arc::clone(&hist)));
            self.history = Some(hist);
            let sync_enabled = self.history_sync_interval_sec > 0;
            self.sync_latest.configure(
                sync_enabled,
                if sync_enabled {
                    self.history_sync_interval_sec
                } else {
                    0
                },
            );
        }
        self
    }

    /// Override inter-page backfill/catch-up pacing delay (primarily for fast unit tests).
    pub fn with_backfill_delay(mut self, delay: Duration) -> Self {
        self.backfill_delay = delay;
        self
    }

    /// Override initial background `sync_latest` startup delay (primarily for fast unit tests).
    pub fn with_sync_initial_delay(mut self, delay: Duration) -> Self {
        self.sync_initial_delay = delay;
        self
    }

    pub fn history(&self) -> Option<&TgHistoryIndex> {
        self.history.as_deref()
    }

    pub fn history_arc(&self) -> Option<Arc<TgHistoryIndex>> {
        self.history.clone()
    }

    pub fn feed_ring(&self) -> &TgFeedRingBuffer {
        &self.feed_ring
    }

    pub fn channels(&self) -> &[String] {
        &self.channels
    }

    pub fn targets(&self) -> &[TgChannelTarget] {
        &self.targets
    }

    pub fn channel_keys(&self) -> Vec<String> {
        self.targets
            .iter()
            .filter(|t| !t.canon_key.is_empty())
            .map(|t| t.canon_key.clone())
            .collect()
    }

    pub fn mtproto_available(&self) -> bool {
        self.mtproto.is_some()
    }

    pub fn realtime_monitor(&self) -> &Arc<TgRealtimeMonitor> {
        &self.realtime
    }

    pub fn realtime_snapshot(&self) -> TgRealtimeSnapshot {
        self.realtime.snapshot()
    }

    pub fn backfill_snapshot(&self) -> BackfillSnapshot {
        self.backfill.snapshot()
    }

    pub fn sync_latest_snapshot(&self) -> SyncLatestStatus {
        self.sync_latest.snapshot()
    }

    fn allowed_provider_set(&self) -> HashSet<String> {
        self.cloud_types
            .iter()
            .map(|p| normalize_provider(p))
            .filter(|p| !p.is_empty())
            .collect()
    }

    // =========================================================================
    // Lifecycle: Realtime Supervisor & Periodic Sync Latest Workers
    // =========================================================================

    /// Idempotently spawn background workers for this long-lived TG source instance:
    /// 1. Realtime MTProto supervisor (when MTProto is configured & `enable_realtime_monitor` is true)
    /// 2. Periodic `sync_latest` runner (when local history is attached & `history_sync_interval_sec > 0`)
    pub fn start_background_workers(self: &Arc<Self>) {
        if self.workers_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut handles = self.worker_handles.write();

        // 1. Realtime push listener + supervisor
        if self.mtproto.is_some() && self.enable_realtime_monitor {
            let src = Arc::clone(self);
            handles.push(tokio::spawn(async move {
                src.run_realtime_supervisor().await;
            }));
        }

        // 2. Background sync_latest loop (12s initial delay -> startup sync -> periodic ticker)
        if self.history.is_some()
            && self.enable_history_index
            && !self.targets.is_empty()
            && self.history_sync_interval_sec > 0
        {
            self.sync_latest
                .configure(true, self.history_sync_interval_sec);
            let src = Arc::clone(self);
            handles.push(tokio::spawn(async move {
                src.run_background_sync_loop().await;
            }));
        } else {
            self.sync_latest.configure(false, 0);
        }
    }

    /// Gracefully stop all background workers (supervisor, periodic sync, active backfill)
    /// and disconnect MTProto within a single shared 3-second shutdown budget.
    pub async fn shutdown(&self) {
        self.shutdown_with_timeout(Duration::from_secs(3)).await;
    }

    /// Gracefully stop all background workers (supervisor, periodic sync, active backfill)
    /// and disconnect MTProto within a single shared `budget`.
    /// Any worker `JoinHandle` still running at the deadline is explicitly aborted and briefly
    /// awaited so cancellation completes promptly.
    pub async fn shutdown_with_timeout(&self, budget: Duration) {
        let deadline = tokio::time::Instant::now() + budget;
        self.shutdown_token.cancel();

        let handles: Vec<JoinHandle<()>> = {
            let mut g = self.worker_handles.write();
            std::mem::take(&mut *g)
        };

        let backfill_fut = async {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            self.backfill.stop_and_wait(remaining).await;
        };

        let mtproto_fut = async {
            if let Some(ref mgr) = self.mtproto {
                let _ = tokio::time::timeout_at(deadline, mgr.disconnect()).await;
            }
        };

        let workers_fut = async {
            let futs = handles.into_iter().map(|mut h| async move {
                if tokio::time::timeout_at(deadline, &mut h).await.is_err() {
                    h.abort();
                    let _ = tokio::time::timeout(Duration::from_millis(50), h).await;
                }
            });
            futures_util::future::join_all(futs).await;
        };

        tokio::join!(backfill_fut, mtproto_fut, workers_fut);

        if self.enable_realtime_monitor {
            self.realtime.set_state("stopped", "");
        }
    }

    async fn run_background_sync_loop(self: Arc<Self>) {
        let cancel = self.shutdown_token.clone();
        if !self.sync_initial_delay.is_zero() {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(self.sync_initial_delay) => {}
            }
        }
        if !cancel.is_cancelled() && !self.backfill.is_running() {
            let _ = self.run_sync_latest("startup", DEFAULT_CATCHUP_PAGES).await;
        }

        let mut ticker = tokio::time::interval(Duration::from_secs(self.history_sync_interval_sec));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume the immediate first tick so we wait one full interval after startup sync.
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = ticker.tick() => {
                    if cancel.is_cancelled() {
                        return;
                    }
                    if self.backfill.is_running() {
                        continue;
                    }
                    let _ = self.run_sync_latest("periodic", DEFAULT_CATCHUP_PAGES).await;
                }
            }
        }
    }

    async fn run_realtime_supervisor(self: Arc<Self>) {
        let Some(ref mgr) = self.mtproto else {
            self.realtime.set_state("disabled", "");
            return;
        };
        let cancel = self.shutdown_token.clone();
        let mut backoff = Duration::from_secs(3);

        loop {
            if cancel.is_cancelled() {
                self.realtime.set_state("stopped", "");
                return;
            }
            self.realtime.set_state("connecting", "");

            let client = match tokio::select! {
                _ = cancel.cancelled() => {
                    self.realtime.set_state("stopped", "");
                    return;
                }
                res = mgr.ensure_connected() => res,
            } {
                Ok(c) => c,
                Err(e) => {
                    if cancel.is_cancelled() {
                        self.realtime.set_state("stopped", "");
                        return;
                    }
                    self.realtime.inc_reconnect(&e.to_string());
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            self.realtime.set_state("stopped", "");
                            return;
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                    continue;
                }
            };

            // Prime joined dialogs & configured targets into session peer/PTS cache BEFORE stream_updates
            let scope_all = self.realtime.scope() == REALTIME_SCOPE_ALL_JOINED;
            if let Ok(primed) = mgr.prime_channels(scope_all, &self.targets).await {
                for rp in &primed.resolved_peers {
                    self.realtime.register_resolved_peer(rp);
                }
                self.realtime.set_tracked_channels(primed.tracked);
            }

            backoff = Duration::from_secs(3);
            self.realtime.set_state("connected", "");

            // Trigger restart/disconnect catch-up sync if backfill is not running
            if self.history.is_some() && !self.backfill.is_running() {
                let src_sync = Arc::clone(&self);
                tokio::spawn(async move {
                    let _ = src_sync
                        .run_sync_latest("mtproto_connect", DEFAULT_CATCHUP_PAGES)
                        .await;
                });
            }

            // Stream updates until disconnect or shutdown
            let Some(updates_rx) = mgr.take_updates_receiver() else {
                // Fallback: wait until underlying runner notifies closed
                if let Some(closed) = mgr.closed_notify() {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            self.realtime.set_state("stopped", "");
                            return;
                        }
                        _ = closed.notified() => {}
                    }
                }
                self.realtime
                    .inc_reconnect("MTProto 连接断开，准备自动重连");
                mgr.disconnect().await;
                continue;
            };

            let stream_res = client
                .stream_updates(updates_rx, UpdatesConfiguration { catch_up: true })
                .await;
            let mut stream = match stream_res {
                Ok(s) => s,
                Err(e) => {
                    self.realtime
                        .inc_reconnect(&format!("初始化实时更新流失败: {e}"));
                    mgr.disconnect().await;
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            self.realtime.set_state("stopped", "");
                            return;
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                    continue;
                }
            };

            let allowed = self.allowed_provider_set();
            info!(id = %self.id, scope = %self.realtime.scope(), "TG realtime MTProto stream active");

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = stream.sync_update_state().await;
                        self.realtime.set_state("stopped", "");
                        return;
                    }
                    next = stream.next_raw() => {
                        match next {
                            Ok((upd, _state, peer_map)) => {
                                self.dispatch_realtime_update(upd, &peer_map, &allowed).await;
                            }
                            Err(e) => {
                                if cancel.is_cancelled() {
                                    self.realtime.set_state("stopped", "");
                                    return;
                                }
                                warn!(id = %self.id, error = %e, "TG realtime update stream ended; reconnecting");
                                self.realtime.inc_reconnect(&format!("MTProto 连接断开，准备自动重连: {e}"));
                                break;
                            }
                        }
                    }
                }
            }

            mgr.disconnect().await;
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.realtime.set_state("stopped", "");
                    return;
                }
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }

    async fn dispatch_realtime_update(
        self: &Arc<Self>,
        upd: tl::enums::Update,
        peer_map: &grammers_client::peer::PeerMap,
        allowed: &HashSet<String>,
    ) {
        match upd {
            tl::enums::Update::NewChannelMessage(u) => {
                if let tl::enums::Message::Message(msg) = u.message {
                    self.handle_incoming_message(&msg, peer_map, false, allowed)
                        .await;
                }
            }
            tl::enums::Update::EditChannelMessage(u) => {
                if let tl::enums::Message::Message(msg) = u.message {
                    self.handle_incoming_message(&msg, peer_map, true, allowed)
                        .await;
                }
            }
            tl::enums::Update::NewMessage(u) => {
                if let tl::enums::Message::Message(msg) = u.message {
                    self.handle_incoming_message(&msg, peer_map, false, allowed)
                        .await;
                }
            }
            tl::enums::Update::EditMessage(u) => {
                if let tl::enums::Message::Message(msg) = u.message {
                    self.handle_incoming_message(&msg, peer_map, true, allowed)
                        .await;
                }
            }
            tl::enums::Update::ChannelTooLong(u) => {
                self.realtime.record_gap_recovery();
                let src = Arc::clone(self);
                let ch_id = u.channel_id;
                tokio::spawn(async move {
                    src.catch_up_channel_by_id(ch_id).await;
                });
            }
            _ => {}
        }
    }

    async fn handle_incoming_message(
        &self,
        msg: &tl::types::Message,
        peer_map: &grammers_client::peer::PeerMap,
        is_edit: bool,
        allowed: &HashSet<String>,
    ) {
        let mut username = String::new();
        let mut title = String::new();
        let pid = PeerId::from(&msg.peer_id);
        if let Some(peer) = peer_map.get(pid) {
            if let Some(u) = peer.username() {
                username = u.to_owned();
            }
            if let Some(n) = peer.name() {
                title = n.to_owned();
            }
        }
        if (username.is_empty() || title.is_empty())
            && let Some(ref mgr) = self.mtproto
            && let Some(bare) = pid.bare_id()
            && let Some(rp) = mgr.lookup_peer_by_id(bare)
        {
            if username.is_empty() {
                username = rp.username;
            }
            if title.is_empty() {
                title = rp.title;
            }
        }
        let captured = self
            .realtime
            .handle_tg_message(msg, &username, &title, is_edit, false, allowed)
            .await;
        if captured > 0 {
            debug!(
                id = %self.id,
                channel = %if username.is_empty() { &title } else { &username },
                captured,
                is_edit,
                "realtime TG items captured"
            );
        }
    }

    // =========================================================================
    // Channel Page Fetching (Web / MTProto / Auto Fallback)
    // =========================================================================

    async fn fetch_channel_web_page(
        http: &reqwest::Client,
        base_url: &str,
        channel: &str,
        query: &str,
        before_id: i64,
    ) -> Result<TgChannelPage> {
        let mut endpoint = format!("{}/{}", base_url, urlencoding::encode(channel));
        let mut qp = Vec::new();
        if !query.trim().is_empty() {
            qp.push(format!("q={}", urlencoding::encode(query.trim())));
        }
        if before_id > 0 {
            qp.push(format!("before={before_id}"));
        }
        if !qp.is_empty() {
            endpoint.push('?');
            endpoint.push_str(&qp.join("&"));
        }
        let resp = http
            .get(&endpoint)
            .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
            .send()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if status >= 400 {
            return Err(HexError::upstream(format!("HTTP {status}")));
        }
        let html = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        Ok(parse_tg_channel_html_page(channel, &html))
    }

    async fn fetch_channel_web_pages(
        http: &reqwest::Client,
        base_url: &str,
        channel: &str,
        query: &str,
        max_pages: usize,
    ) -> Result<(Vec<SourceItem>, usize, i64, i64)> {
        let pages = max_pages.clamp(1, MAX_SEARCH_PAGES);
        let mut seen = HashSet::new();
        let mut all = Vec::new();
        let mut total_blocks = 0usize;
        let mut min_id: i64 = 0;
        let mut max_id: i64 = 0;
        let mut before_id: i64 = 0;

        for page_idx in 0..pages {
            let res = Self::fetch_channel_web_page(http, base_url, channel, query, before_id).await;
            let page = match res {
                Ok(p) => p,
                Err(e) => {
                    if page_idx > 0 && !all.is_empty() {
                        break;
                    }
                    return Err(e);
                }
            };
            total_blocks += page.message_blocks;
            if page.min_msg_id > 0 && (min_id == 0 || page.min_msg_id < min_id) {
                min_id = page.min_msg_id;
            }
            if page.max_msg_id > max_id {
                max_id = page.max_msg_id;
            }
            for it in page.items {
                if seen.insert(it.external_id.clone()) {
                    all.push(it);
                }
            }
            if page.message_blocks == 0
                || page.next_before_id <= 0
                || (before_id > 0 && page.next_before_id >= before_id)
            {
                break;
            }
            before_id = page.next_before_id;
        }
        Ok((all, total_blocks, min_id, max_id))
    }

    async fn fetch_target_pages(
        &self,
        target: &TgChannelTarget,
        query: &str,
        per_channel_limit: i32,
        max_pages: usize,
    ) -> Result<(Vec<SourceItem>, usize, i64, i64, &'static str)> {
        let use_mtproto_only = self.fetch_mode == "mtproto" || target.requires_login();
        let empty_filter = HashSet::new();
        if use_mtproto_only {
            let Some(ref mgr) = self.mtproto else {
                return Err(HexError::InvalidInput(format!(
                    "频道 {} 需要 Telegram 登录会话",
                    target.display
                )));
            };
            let (items, blocks, min_id, max_id) = mgr
                .fetch_channel_pages(target, query, max_pages, per_channel_limit, &empty_filter)
                .await?;
            return Ok((items, blocks, min_id, max_id, "mtproto"));
        }

        let web_res = Self::fetch_channel_web_pages(
            &self.http,
            &self.base_url,
            &target.username,
            query,
            max_pages,
        )
        .await;
        let should_fallback = self.fetch_mode == "auto"
            && self.mtproto.is_some()
            && match &web_res {
                Err(_) => true,
                Ok((items, blocks, _, _)) => {
                    (query.trim().is_empty() && *blocks == 0)
                        || (!query.trim().is_empty() && items.is_empty())
                }
            };
        if should_fallback && let Some(ref mgr) = self.mtproto {
            match mgr
                .fetch_channel_pages(target, query, max_pages, per_channel_limit, &empty_filter)
                .await
            {
                Ok((items, blocks, min_id, max_id)) => {
                    return Ok((items, blocks, min_id, max_id, "mtproto"));
                }
                Err(mt_err) => {
                    if let Ok((items, blocks, min_id, max_id)) = web_res {
                        return Ok((items, blocks, min_id, max_id, "web"));
                    }
                    let web_err = web_res.unwrap_err();
                    return Err(HexError::upstream(format!(
                        "网页预览失败({web_err})，MTProto 回退也失败({mt_err})"
                    )));
                }
            }
        }
        let (items, blocks, min_id, max_id) = web_res?;
        Ok((items, blocks, min_id, max_id, "web"))
    }

    async fn fetch_channel_history_page(
        &self,
        target: &TgChannelTarget,
        before_id: i64,
    ) -> Result<TgChannelPage> {
        let use_mtproto_only = self.fetch_mode == "mtproto" || target.requires_login();
        let empty_filter = HashSet::new();
        if use_mtproto_only {
            let Some(ref mgr) = self.mtproto else {
                return Err(HexError::InvalidInput(format!(
                    "频道 {} 需要 Telegram 登录会话",
                    target.display
                )));
            };
            let mt = mgr
                .fetch_channel_page(target, "", before_id as i32, 60, &empty_filter)
                .await?;
            return Ok(TgChannelPage {
                items: mt.items,
                message_blocks: mt.message_blocks,
                min_msg_id: mt.min_msg_id,
                max_msg_id: mt.max_msg_id,
                next_before_id: mt.next_before_id,
            });
        }

        let web_res = Self::fetch_channel_web_page(
            &self.http,
            &self.base_url,
            &target.username,
            "",
            before_id,
        )
        .await;
        let should_fallback = self.fetch_mode == "auto"
            && self.mtproto.is_some()
            && match &web_res {
                Err(_) => true,
                Ok(p) => before_id == 0 && p.message_blocks == 0,
            };
        if should_fallback && let Some(ref mgr) = self.mtproto {
            match mgr
                .fetch_channel_page(target, "", before_id as i32, 60, &empty_filter)
                .await
            {
                Ok(mt) => {
                    return Ok(TgChannelPage {
                        items: mt.items,
                        message_blocks: mt.message_blocks,
                        min_msg_id: mt.min_msg_id,
                        max_msg_id: mt.max_msg_id,
                        next_before_id: mt.next_before_id,
                    });
                }
                Err(mt_err) => {
                    if let Ok(p) = web_res {
                        return Ok(p);
                    }
                    let web_err = web_res.unwrap_err();
                    return Err(HexError::upstream(format!(
                        "网页翻页失败({web_err})，MTProto 回退也失败({mt_err})"
                    )));
                }
            }
        }
        web_res
    }

    /// Concurrently scrape all configured channels with fault tolerance:
    /// single-channel errors are collected as warnings and NEVER abort other channels.
    async fn collect_channels(
        &self,
        query: &str,
        since_unix: i64,
        limit: usize,
        max_pages: usize,
    ) -> Result<SourceItemsResponse> {
        let sem = Arc::new(Semaphore::new(self.concurrency.max(1)));
        let per_channel_limit = limit.clamp(20, 40) as i32;
        let mut results = Vec::with_capacity(self.targets.len());

        // Use futures join_all via JoinSet-free concurrent futures so `&self` can be borrowed cleanly.
        let futs = self.targets.iter().map(|target| {
            let sem_c = Arc::clone(&sem);
            async move {
                let _permit = sem_c.acquire().await;
                let res = self
                    .fetch_target_pages(target, query, per_channel_limit, max_pages)
                    .await;
                (target, res)
            }
        });
        for item in futures_util::future::join_all(futs).await {
            results.push(item);
        }

        let allowed = self.allowed_provider_set();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut warnings = Vec::new();
        let mut failed_count = 0usize;
        let mut batches: Vec<(String, String, Vec<SourceItem>)> = Vec::new();

        for (target, res) in results {
            match res {
                Err(e) => {
                    failed_count += 1;
                    warnings.push(format!("频道 {} 拉取失败: {e}", target.display));
                }
                Ok((items, _blocks, _min_id, max_id, _via)) => {
                    if self.history.is_some() && !items.is_empty() {
                        batches.push((
                            target.canon_key.clone(),
                            target.display.clone(),
                            items.clone(),
                        ));
                    }
                    if let Some(ref hist) = self.history
                        && query.trim().is_empty()
                        && max_id > 0
                    {
                        let _ = hist
                            .update_cursor(&TgCursorUpdate {
                                channel_key: target.canon_key.clone(),
                                channel_label: target.display.clone(),
                                newest_msg_id: max_id,
                                ..Default::default()
                            })
                            .await;
                    }
                    for item in items {
                        if since_unix > 0 && item.published_at > 0 && item.published_at < since_unix
                        {
                            continue;
                        }
                        if !allowed.is_empty()
                            && !allowed.contains(&normalize_provider(&item.provider))
                        {
                            continue;
                        }
                        if seen.insert(item.external_id.clone()) {
                            out.push(item);
                        }
                    }
                }
            }
        }

        if let Some(ref hist) = self.history
            && !batches.is_empty()
        {
            let _ = hist.upsert_channel_batches(&batches).await;
        }

        if out.is_empty() && failed_count == self.targets.len() && !self.targets.is_empty() {
            return Err(HexError::Network(format!(
                "所有 Telegram 频道拉取均失败: {}",
                warnings.join("; ")
            )));
        }

        out.sort_by_key(|a| std::cmp::Reverse(a.published_at));
        if query.trim().is_empty() && !out.is_empty() {
            self.feed_ring.push_items(&out);
        }
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(SourceItemsResponse {
            items: out,
            warnings,
        })
    }

    // =========================================================================
    // Incremental Catch-up (`sync_latest` + gap recovery)
    // =========================================================================

    /// Run an incremental catch-up across all configured targets, recording full `SyncLatestStatus`.
    pub async fn run_sync_latest(
        &self,
        reason: &str,
        max_pages: usize,
    ) -> Result<SyncLatestStatus> {
        if self.history.is_none() {
            return Err(HexError::Unsupported("当前实例未启用本地历史索引库".into()));
        }
        if self.targets.is_empty() {
            return Err(HexError::InvalidInput("当前实例未配置任何频道".into()));
        }
        let pages = clamp_catchup_pages(max_pages, DEFAULT_CATCHUP_PAGES);
        let _run_guard = self.sync_latest.run_mu.lock().await;

        let started = Instant::now();
        {
            let mut st = self.sync_latest.status.write();
            st.running = true;
            st.last_reason = reason.to_owned();
        }

        let workers = self.concurrency.clamp(1, 2).min(self.targets.len());
        let sem = Arc::new(Semaphore::new(workers));
        let cancel = self.shutdown_token.clone();

        let futs = self.targets.iter().map(|target| {
            let sem_c = Arc::clone(&sem);
            let cancel_c = cancel.clone();
            async move {
                let _permit = sem_c.acquire().await;
                if cancel_c.is_cancelled() {
                    return (target, ChannelCatchUpStats::default(), None);
                }
                match self
                    .catch_up_single_channel(target, pages, self.backfill_delay, &cancel_c)
                    .await
                {
                    Ok(st) => (target, st, None),
                    Err(e) => (target, ChannelCatchUpStats::default(), Some(e)),
                }
            }
        });
        let results = futures_util::future::join_all(futs).await;

        let mut total_new = 0usize;
        let mut total_scanned = 0usize;
        let mut warnings = Vec::new();
        let mut last_err = String::new();
        for (target, st, err) in results {
            total_new += st.items_inserted;
            total_scanned += st.scanned_msgs;
            if let Some(e) = err {
                let warn = format!("频道 {} 增量追新失败: {e}", target.display);
                if warnings.len() < 20 {
                    warnings.push(warn.clone());
                }
                last_err = warn;
            }
        }

        let snap = {
            let mut st = self.sync_latest.status.write();
            st.running = false;
            st.last_reason = reason.to_owned();
            st.last_sync_at = Utc::now().timestamp();
            st.last_duration_ms = started.elapsed().as_millis() as i64;
            st.last_new_items = total_new;
            st.last_scanned_msgs = total_scanned;
            st.total_runs += 1;
            st.total_new_items += total_new;
            st.last_error = last_err.clone();
            st.warnings = warnings.clone();
            st.clone()
        };

        if warnings.len() == self.targets.len() && !last_err.is_empty() {
            return Err(HexError::upstream(last_err));
        }
        Ok(snap)
    }

    /// Backwards-compatible wrapper returning newly inserted item count.
    pub async fn sync_latest(&self, max_pages_per_channel: usize) -> Result<usize> {
        let snap = self
            .run_sync_latest("manual", max_pages_per_channel)
            .await?;
        Ok(snap.last_new_items)
    }

    /// Fetch messages newer than the channel's stored `newest_msg_id` (or 1 page to seed a brand-new channel).
    async fn catch_up_single_channel(
        &self,
        target: &TgChannelTarget,
        max_pages: usize,
        delay: Duration,
        cancel: &CancellationToken,
    ) -> Result<ChannelCatchUpStats> {
        let mut stats = ChannelCatchUpStats::default();
        let Some(ref hist) = self.history else {
            return Ok(stats);
        };

        let cur = hist.get_cursor(&target.canon_key).await?;
        let stop_at_msg_id = cur.as_ref().map(|c| c.newest_msg_id).unwrap_or(0);
        let mut has_oldest = cur.as_ref().is_some_and(|c| c.oldest_msg_id > 0);

        // Brand-new channel without cursor yet: seed with 1 newest page only.
        let effective_pages = if stop_at_msg_id == 0 {
            1
        } else {
            clamp_catchup_pages(max_pages, DEFAULT_CATCHUP_PAGES)
        };

        let mut before_id: i64 = 0;
        for page_idx in 0..effective_pages {
            if cancel.is_cancelled() {
                break;
            }
            let page = match self.fetch_channel_history_page(target, before_id).await {
                Ok(p) => p,
                Err(e) => {
                    let _ = hist
                        .update_cursor(&TgCursorUpdate {
                            channel_key: target.canon_key.clone(),
                            channel_label: target.display.clone(),
                            last_error: e.to_string(),
                            ..Default::default()
                        })
                        .await;
                    return Err(e);
                }
            };
            stats.pages_fetched += 1;

            let all_older_or_known =
                stop_at_msg_id > 0 && page.max_msg_id > 0 && page.max_msg_id <= stop_at_msg_id;
            let candidate_items: Vec<SourceItem> = if all_older_or_known {
                Vec::new()
            } else if stop_at_msg_id <= 0 {
                page.items
            } else {
                page.items
                    .into_iter()
                    .filter(|it| {
                        let mid = extract_msg_id_from_detail_url(&it.detail_url);
                        mid == 0 || mid > stop_at_msg_id
                    })
                    .collect()
            };

            let scanned_delta: usize = if all_older_or_known {
                0
            } else if stop_at_msg_id <= 0
                || page.min_msg_id == 0
                || page.min_msg_id > stop_at_msg_id
            {
                page.message_blocks
            } else if !candidate_items.is_empty() {
                candidate_items.len()
            } else if page.max_msg_id > stop_at_msg_id {
                1
            } else {
                0
            };

            let mut inserted = 0usize;
            if !candidate_items.is_empty() {
                inserted = hist
                    .upsert_items(&target.canon_key, &target.display, &candidate_items)
                    .await?;
                if inserted > 0 {
                    self.realtime.buffer_items(&candidate_items);
                    self.feed_ring.push_items(&candidate_items);
                }
            }

            let mut oldest_update = 0i64;
            let mut exhausted_update = false;
            if !has_oldest {
                oldest_update = page.min_msg_id;
                exhausted_update = page.message_blocks == 0
                    || page.next_before_id <= 0
                    || (before_id > 0 && page.next_before_id >= before_id);
            }

            if page.max_msg_id > 0 || !has_oldest {
                let _ = hist
                    .update_cursor(&TgCursorUpdate {
                        channel_key: target.canon_key.clone(),
                        channel_label: target.display.clone(),
                        oldest_msg_id: oldest_update,
                        newest_msg_id: page.max_msg_id,
                        scanned_delta: scanned_delta as i64,
                        exhausted: exhausted_update,
                        clear_error: true,
                        ..Default::default()
                    })
                    .await;
                if oldest_update > 0 {
                    has_oldest = true;
                }
            }

            stats.scanned_msgs += scanned_delta;
            stats.items_parsed += candidate_items.len();
            stats.items_inserted += inserted;

            if all_older_or_known {
                break;
            }
            if page.message_blocks == 0
                || page.next_before_id <= 0
                || (before_id > 0 && page.next_before_id >= before_id)
            {
                break;
            }
            if stop_at_msg_id > 0
                && ((page.min_msg_id > 0 && page.min_msg_id <= stop_at_msg_id)
                    || page.next_before_id <= stop_at_msg_id)
            {
                break;
            }
            before_id = page.next_before_id;

            if !delay.is_zero() && page_idx + 1 < effective_pages {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
        Ok(stats)
    }

    /// Trigger per-channel gap catch-up guarded by a 20s cooldown per channel ID.
    pub async fn catch_up_channel_by_id(&self, channel_id: i64) -> bool {
        if self.history.is_none() || channel_id <= 0 {
            return false;
        }
        if !self.sync_latest.allow_gap_catchup(channel_id) {
            return false;
        }
        let Some(target) = self.find_target_by_channel_id(channel_id) else {
            return false;
        };
        let cancel = self.shutdown_token.child_token();
        if let Ok(Ok(st)) = tokio::time::timeout(
            Duration::from_secs(45),
            self.catch_up_single_channel(
                &target,
                DEFAULT_CATCHUP_PAGES,
                self.backfill_delay,
                &cancel,
            ),
        )
        .await
            && st.items_inserted > 0
        {
            let mut s = self.sync_latest.status.write();
            s.last_reason = "gap_recovery".into();
            s.last_sync_at = Utc::now().timestamp();
            s.last_new_items = st.items_inserted;
            s.last_scanned_msgs = st.scanned_msgs;
            s.total_runs += 1;
            s.total_new_items += st.items_inserted;
        }
        true
    }

    fn find_target_by_channel_id(&self, channel_id: i64) -> Option<TgChannelTarget> {
        if channel_id <= 0 {
            return None;
        }
        if let Some(t) = self.targets.iter().find(|t| t.channel_id == channel_id) {
            return Some(t.clone());
        }
        if let Some(ref mgr) = self.mtproto
            && let Some(rp) = mgr.lookup_peer_by_id(channel_id)
            && !rp.username.is_empty()
        {
            let want_key = format!("public:{}", rp.username.to_ascii_lowercase());
            if let Some(t) = self
                .targets
                .iter()
                .find(|t| t.canon_key == want_key || t.username.eq_ignore_ascii_case(&rp.username))
            {
                return Some(t.clone());
            }
        }
        None
    }

    // =========================================================================
    // Async Background Historical Backfill (`start_backfill` / `stop_backfill`)
    // =========================================================================

    /// Start an async cancellable background backfill across all configured channels.
    /// Idempotent: if a backfill is already running, returns `Ok((false, current_snapshot))`.
    pub fn start_backfill(
        self: &Arc<Self>,
        max_pages: usize,
        reset: bool,
    ) -> Result<(bool, BackfillSnapshot)> {
        if self.history.is_none() {
            return Err(HexError::Unsupported("当前实例未启用本地历史索引库".into()));
        }
        if self.targets.is_empty() {
            return Err(HexError::InvalidInput("当前实例未配置任何频道".into()));
        }
        let pages = clamp_backfill_pages(max_pages, self.history_backfill_pages);

        let (initial_snap, run_cancel) = {
            let mut g = self.backfill.inner.write();
            if g.progress.running {
                return Ok((false, g.progress.clone()));
            }
            let cancel = self.shutdown_token.child_token();
            g.cancel = Some(cancel.clone());
            g.done_notify = Arc::new(Notify::new());
            g.progress = BackfillSnapshot {
                running: true,
                done: false,
                canceled: false,
                started_at: Utc::now().timestamp(),
                finished_at: 0,
                max_pages_per_channel: pages,
                total_channels: self.targets.len(),
                completed_channels: 0,
                current_channel: String::new(),
                pages_fetched: 0,
                messages_scanned: 0,
                items_parsed: 0,
                items_indexed: 0,
                warnings: Vec::new(),
                last_error: String::new(),
            };
            (g.progress.clone(), cancel)
        };

        let src = Arc::clone(self);
        tokio::spawn(async move {
            src.run_history_backfill(run_cancel, pages, reset).await;
        });
        Ok((true, initial_snap))
    }

    /// Cancel an active background backfill task, returning `(was_running, snapshot)`.
    pub fn stop_backfill(&self) -> (bool, BackfillSnapshot) {
        self.backfill.stop()
    }

    /// Cancel an active background backfill task and wait up to `timeout` for termination.
    pub async fn stop_backfill_and_wait(&self, timeout: Duration) {
        self.backfill.stop_and_wait(timeout).await;
    }

    async fn run_history_backfill(&self, cancel: CancellationToken, max_pages: usize, reset: bool) {
        if reset && let Some(ref hist) = self.history {
            let _ = hist.reset_cursors_for_channels(&self.channel_keys()).await;
        }

        let workers = self.concurrency.clamp(1, 2).min(self.targets.len());
        let sem = Arc::new(Semaphore::new(workers));

        let futs = self.targets.iter().map(|target| {
            let sem_c = Arc::clone(&sem);
            let cancel_c = cancel.clone();
            async move {
                let _permit = sem_c.acquire().await;
                if cancel_c.is_cancelled() {
                    return;
                }
                self.backfill_single_channel(target, max_pages, reset, &cancel_c)
                    .await;
                let mut g = self.backfill.inner.write();
                g.progress.completed_channels += 1;
            }
        });
        futures_util::future::join_all(futs).await;

        let notify = {
            let mut g = self.backfill.inner.write();
            g.progress.running = false;
            g.progress.done = true;
            g.progress.current_channel.clear();
            g.progress.finished_at = Utc::now().timestamp();
            if cancel.is_cancelled() {
                g.progress.canceled = true;
            }
            g.cancel = None;
            Arc::clone(&g.done_notify)
        };
        notify.notify_waiters();
    }

    async fn backfill_single_channel(
        &self,
        target: &TgChannelTarget,
        max_pages: usize,
        reset: bool,
        cancel: &CancellationToken,
    ) {
        let Some(ref hist) = self.history else {
            return;
        };
        {
            let mut g = self.backfill.inner.write();
            g.progress.current_channel = target.display.clone();
        }

        let mut before_id = 0i64;
        let mut exhausted = false;
        if !reset && let Ok(Some(cur)) = hist.get_cursor(&target.canon_key).await {
            // Always catch up newer messages above newest_msg_id first, even if older history is exhausted!
            if cur.newest_msg_id > 0 {
                match self
                    .catch_up_single_channel(
                        target,
                        max_pages.min(DEFAULT_CATCHUP_PAGES),
                        self.backfill_delay,
                        cancel,
                    )
                    .await
                {
                    Ok(st) => {
                        let mut g = self.backfill.inner.write();
                        g.progress.pages_fetched += st.pages_fetched;
                        g.progress.messages_scanned += st.scanned_msgs;
                        g.progress.items_parsed += st.items_parsed;
                        g.progress.items_indexed += st.items_inserted;
                    }
                    Err(e) => {
                        let warn_msg = format!("频道 {} 增量追新失败: {e}", target.display);
                        let mut g = self.backfill.inner.write();
                        if g.progress.warnings.len() < 30 {
                            g.progress.warnings.push(warn_msg.clone());
                        }
                        g.progress.last_error = warn_msg;
                    }
                }
            }
            exhausted = cur.exhausted;
            before_id = cur.oldest_msg_id;
        }
        if exhausted {
            return;
        }

        for page_idx in 0..max_pages {
            if cancel.is_cancelled() {
                return;
            }
            let page = match self.fetch_channel_history_page(target, before_id).await {
                Ok(p) => p,
                Err(e) => {
                    let warn_msg = format!(
                        "频道 {} 第 {} 页回溯失败: {e}",
                        target.display,
                        page_idx + 1
                    );
                    let _ = hist
                        .update_cursor(&TgCursorUpdate {
                            channel_key: target.canon_key.clone(),
                            channel_label: target.display.clone(),
                            mark_backfill_run: true,
                            last_error: e.to_string(),
                            ..Default::default()
                        })
                        .await;
                    let mut g = self.backfill.inner.write();
                    if g.progress.warnings.len() < 30 {
                        g.progress.warnings.push(warn_msg.clone());
                    }
                    g.progress.last_error = warn_msg;
                    return;
                }
            };

            let items_parsed = page.items.len();
            let next_before = page.next_before_id;
            let page_exhausted = page.message_blocks == 0
                || next_before <= 0
                || (before_id > 0 && next_before >= before_id);

            let inserted = match hist
                .upsert_items_and_update_cursor(
                    &page.items,
                    &TgCursorUpdate {
                        channel_key: target.canon_key.clone(),
                        channel_label: target.display.clone(),
                        oldest_msg_id: page.min_msg_id,
                        newest_msg_id: page.max_msg_id,
                        scanned_delta: page.message_blocks as i64,
                        exhausted: page_exhausted,
                        mark_backfill_run: true,
                        clear_error: true,
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(n) => n,
                Err(e) => {
                    let mut g = self.backfill.inner.write();
                    g.progress.last_error = e.to_string();
                    0
                }
            };

            {
                let mut g = self.backfill.inner.write();
                g.progress.pages_fetched += 1;
                g.progress.messages_scanned += page.message_blocks;
                g.progress.items_parsed += items_parsed;
                g.progress.items_indexed += inserted;
            }

            if page_exhausted {
                return;
            }
            before_id = next_before;

            if !self.backfill_delay.is_zero() && page_idx + 1 < max_pages {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(self.backfill_delay) => {}
                }
            }
        }
    }

    /// Backfill older messages from one single channel synchronously (preserved helper).
    pub async fn backfill_channel(&self, channel: &str, max_pages: usize) -> Result<usize> {
        let Some(ref hist) = self.history else {
            return Err(HexError::Unsupported("未启用本地历史索引库".into()));
        };
        let target = crate::tg_mtproto::parse_single_channel_target(channel)
            .ok_or_else(|| HexError::InvalidInput(format!("无效频道名称: {channel}")))?;
        let mut before_id = hist
            .get_cursor(&target.canon_key)
            .await?
            .map(|c| c.oldest_msg_id)
            .unwrap_or(0);
        let mut inserted = 0usize;
        let mut scanned = 0i64;
        let mut exhausted = false;

        for _ in 0..max_pages.clamp(1, MAX_BACKFILL_PAGES) {
            let page = self.fetch_channel_history_page(&target, before_id).await?;
            scanned += page.message_blocks as i64;
            if !page.items.is_empty() {
                inserted += hist
                    .upsert_items(&target.canon_key, &target.display, &page.items)
                    .await?;
            }
            if page.min_msg_id > 0 {
                before_id = page.min_msg_id;
            }
            if page.message_blocks == 0 || page.next_before_id <= 0 {
                exhausted = true;
                break;
            }
            before_id = page.next_before_id;
        }
        hist.update_cursor(&TgCursorUpdate {
            channel_key: target.canon_key,
            channel_label: target.display,
            oldest_msg_id: before_id,
            scanned_delta: scanned,
            exhausted,
            mark_backfill_run: true,
            clear_error: true,
            ..Default::default()
        })
        .await?;
        Ok(inserted)
    }

    // =========================================================================
    // Plugin / Instance Actions (Go + Frontend Exact Schema Parity)
    // =========================================================================

    /// Action helper (`sync_latest`): Incrementally sync latest messages into SQLite FTS5.
    pub async fn sync_public_channels(
        &self,
        max_pages_per_channel: usize,
    ) -> Result<SourceActionResponse> {
        let Some(ref hist) = self.history else {
            return Err(HexError::Unsupported(
                "当前实例未启用本地历史索引库，请先开启「启用本地历史索引库」并保存".into(),
            ));
        };
        let sync_snap = self
            .run_sync_latest("manual", max_pages_per_channel)
            .await?;
        let stats = hist.stats().await?;
        let mut msg = format!(
            "增量同步完成：检查 {} 个频道，新增 {} 条资源",
            self.targets.len(),
            sync_snap.last_new_items
        );
        if !sync_snap.warnings.is_empty() {
            msg.push_str(&format!("（{} 个频道告警）", sync_snap.warnings.len()));
        }
        Ok(SourceActionResponse {
            ok: true,
            message: msg,
            data: serde_json::json!({
                "sync": sync_snap,
                "stats": stats,
            }),
        })
    }

    /// Action helper (`search_history`): Query local SQLite FTS5 history index directly.
    pub async fn search_history(&self, query: &str, limit: usize) -> Result<Vec<SourceItem>> {
        self.search_history_with_options(&TgHistorySearchOptions {
            query: query.to_owned(),
            providers: self.cloud_types.clone(),
            channel_keys: self.channel_keys(),
            include_all_channels: false,
            limit: if limit == 0 { 40 } else { limit },
            ..Default::default()
        })
        .await
    }

    pub async fn search_history_with_options(
        &self,
        opts: &TgHistorySearchOptions,
    ) -> Result<Vec<SourceItem>> {
        let Some(ref hist) = self.history else {
            return Err(HexError::Unsupported("当前实例未启用本地历史索引库".into()));
        };
        hist.search(opts).await
    }

    pub async fn index_stats(&self) -> Result<TgHistoryStats> {
        let Some(ref hist) = self.history else {
            return Err(HexError::Unsupported("当前实例未启用本地历史索引库".into()));
        };
        hist.stats().await
    }

    pub async fn rebuild_fts(&self) -> Result<usize> {
        let Some(ref hist) = self.history else {
            return Err(HexError::Unsupported("当前实例未启用本地历史索引库".into()));
        };
        hist.rebuild_fts().await
    }

    pub async fn clear_history(&self, clear_all: bool) -> Result<u64> {
        let Some(ref hist) = self.history else {
            return Ok(0);
        };
        self.stop_backfill_and_wait(Duration::from_secs(2)).await;
        if clear_all {
            hist.clear().await
        } else {
            hist.clear_channels(&self.channel_keys()).await
        }
    }

    /// Format configured targets as `JoinedTgChannel[]` when MTProto is not configured.
    pub fn list_configured_channels(&self) -> SourceActionResponse {
        let channels: Vec<JoinedTgChannel> = self
            .targets
            .iter()
            .map(|t| {
                let id = match t.kind {
                    TgChannelKind::NumericId => format!("-100{}", t.channel_id),
                    _ => t.canon_key.clone(),
                };
                let target = if !t.username.is_empty() {
                    t.username.clone()
                } else {
                    t.display.clone()
                };
                JoinedTgChannel {
                    id,
                    title: t.display.clone(),
                    username: t.username.clone(),
                    target,
                    private: t.requires_login(),
                    broadcast: true,
                }
            })
            .collect();
        SourceActionResponse {
            ok: true,
            message: format!("已配置 {} 个频道", channels.len()),
            data: serde_json::json!({
                "channels": channels,
                "count": channels.len(),
                "mtproto_available": self.mtproto.is_some(),
            }),
        }
    }

    /// List joined channels via MTProto when configured, or fall back to configured channels.
    pub async fn list_channels_action(&self) -> Result<SourceActionResponse> {
        if let Some(ref mgr) = self.mtproto {
            let channels = mgr.list_joined_channels().await?;
            return Ok(SourceActionResponse {
                ok: true,
                message: format!("共发现 {} 个已加入的频道/群组", channels.len()),
                data: serde_json::json!({
                    "channels": channels,
                    "count": channels.len(),
                    "mtproto_available": true,
                }),
            });
        }
        Ok(self.list_configured_channels())
    }

    async fn history_status_action(&self) -> Result<SourceActionResponse> {
        let rt_snap = self.realtime.snapshot();
        let sync_snap = self.sync_latest.snapshot();
        let bf_snap = self.backfill.snapshot();

        let Some(ref hist) = self.history else {
            return Ok(SourceActionResponse {
                ok: true,
                message: "当前实例未启用本地历史索引库（可在实例配置中打开「启用本地历史索引库」）"
                    .into(),
                data: serde_json::json!({
                    "enabled": false,
                    "default_backfill_pages": self.history_backfill_pages,
                    "configured_channels": self.targets.len(),
                    "backfill": bf_snap,
                    "realtime": rt_snap,
                    "sync": sync_snap,
                }),
            });
        };

        let stats = hist.stats().await?;
        let msg = if bf_snap.running {
            format!(
                "回溯进行中（{}/{} 频道 · 已翻 {} 页 · 新增 {} 条）· 历史库总计 {} 条",
                bf_snap.completed_channels,
                bf_snap.total_channels,
                bf_snap.pages_fetched,
                bf_snap.items_indexed,
                stats.total_items
            )
        } else if sync_snap.running {
            format!(
                "正在增量同步最新消息 · 历史库总计 {} 条（{} 个频道）",
                stats.total_items, stats.total_channels
            )
        } else {
            format!(
                "本地历史库共 {} 条资源（{} 个频道）",
                stats.total_items, stats.total_channels
            )
        };

        Ok(SourceActionResponse {
            ok: true,
            message: msg,
            data: serde_json::json!({
                "enabled": true,
                "default_backfill_pages": self.history_backfill_pages,
                "configured_channels": self.targets.len(),
                "stats": stats,
                "backfill": bf_snap,
                "realtime": rt_snap,
                "sync": sync_snap,
            }),
        })
    }

    fn realtime_status_action(&self) -> SourceActionResponse {
        let snap = self.realtime.snapshot();
        let msg = if snap.enabled {
            format!(
                "实时监听状态：{} · 追踪 {} 个频道 · 已捕获 {} 条资源（{} 条消息）",
                snap.state, snap.tracked_channels, snap.captured_items, snap.captured_messages
            )
        } else {
            "实时监听未开启（需配置 Telegram 登录会话并开启「MTProto 秒级实时监听」）".into()
        };
        SourceActionResponse {
            ok: true,
            message: msg,
            data: serde_json::json!({
                "realtime": snap,
            }),
        }
    }

    pub async fn status_snapshot(&self) -> Result<SourceActionResponse> {
        let stats = match self.history {
            Some(ref hist) => Some(hist.stats().await?),
            None => None,
        };
        let rt = self.realtime.snapshot();
        let bf = self.backfill.snapshot();
        let sync = self.sync_latest.snapshot();
        let history_enabled = stats.is_some();
        let total_items = stats.as_ref().map(|s| s.total_items).unwrap_or(0);
        let msg = format!(
            "TG 频道源就绪（{} 个频道 · 模式 {} · 本地索引 {} 条 · 实时状态 {}）",
            self.targets.len(),
            self.fetch_mode,
            total_items,
            rt.state
        );
        Ok(SourceActionResponse {
            ok: true,
            message: msg,
            data: serde_json::json!({
                "mode": self.fetch_mode,
                "configured_channels": self.targets.len(),
                "channels": self.channels,
                "history_enabled": history_enabled,
                "fts_enabled": self.history.as_ref().is_some_and(|h| h.fts_enabled()),
                "feed_ring_count": self.feed_ring.len(),
                "mtproto_available": self.mtproto.is_some(),
                "realtime": rt,
                "backfill": bf,
                "sync": sync,
                "stats": stats,
            }),
        })
    }

    /// Unified action dispatcher on `Arc<Self>` supporting async background `start_backfill`.
    pub async fn execute_action_arc(
        self: &Arc<Self>,
        action_id: &str,
        params: &serde_json::Value,
    ) -> Result<SourceActionResponse> {
        let act = action_id.trim().to_ascii_lowercase();
        match act.as_str() {
            "start_backfill" | "backfill_history" => {
                let max_pages = params
                    .get("max_pages")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize;
                let reset = params
                    .get("reset")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let (started, snap) = self.start_backfill(max_pages, reset)?;
                let msg = if started {
                    format!(
                        "已启动后台历史回溯（共 {} 个频道，每频道最多 {} 页）",
                        snap.total_channels, snap.max_pages_per_channel
                    )
                } else {
                    format!(
                        "已有回溯任务正在运行（当前进度 {}/{} 频道，已新增 {} 条）",
                        snap.completed_channels, snap.total_channels, snap.items_indexed
                    )
                };
                Ok(SourceActionResponse {
                    ok: true,
                    message: msg,
                    data: serde_json::json!({
                        "started": started,
                        "backfill": snap,
                    }),
                })
            }
            _ => self.execute_action(action_id, params).await,
        }
    }

    /// Unified action dispatcher on `&self` (backwards-compatible with existing callers).
    pub async fn execute_action(
        &self,
        action_id: &str,
        params: &serde_json::Value,
    ) -> Result<SourceActionResponse> {
        let act = action_id.trim().to_ascii_lowercase();
        match act.as_str() {
            "sync_latest" => {
                let max_pages = params
                    .get("max_pages")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize;
                self.sync_public_channels(max_pages).await
            }
            "search_history" => {
                let query = params
                    .get("query")
                    .or_else(|| params.get("keyword"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let limit = params
                    .get("limit")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(40) as usize;
                let include_all = params
                    .get("all")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let items = self
                    .search_history_with_options(&TgHistorySearchOptions {
                        query: query.to_owned(),
                        tmdb_id: params
                            .get("tmdb_id")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(0),
                        imdb_id: params
                            .get("imdb_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        douban_id: params
                            .get("douban_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        providers: self.cloud_types.clone(),
                        channel_keys: self.channel_keys(),
                        include_all_channels: include_all,
                        limit,
                    })
                    .await?;
                Ok(SourceActionResponse {
                    ok: true,
                    message: format!("本地历史库命中 {} 条资源", items.len()),
                    data: serde_json::json!({ "count": items.len(), "items": items }),
                })
            }
            "history_status" | "index_stats" => self.history_status_action().await,
            "realtime_status" => Ok(self.realtime_status_action()),
            "status" => self.status_snapshot().await,
            "rebuild_fts" => {
                let total = self.rebuild_fts().await?;
                Ok(SourceActionResponse {
                    ok: true,
                    message: format!("已重建 FTS5 索引（共 {total} 条记录）"),
                    data: serde_json::json!({ "rebuilt_items": total }),
                })
            }
            "clear_history" => {
                let all = params
                    .get("all")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let removed = self.clear_history(all).await?;
                Ok(SourceActionResponse {
                    ok: true,
                    message: format!("已清空 {removed} 条本地历史索引记录并重置回溯游标"),
                    data: serde_json::json!({ "removed": removed }),
                })
            }
            "list_channels" => self.list_channels_action().await,
            "start_backfill" | "backfill_history" => {
                if self.history.is_none() {
                    return Err(HexError::Unsupported("当前实例未启用本地历史索引库".into()));
                }
                let max_pages = params
                    .get("max_pages")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize;
                let reset = params
                    .get("reset")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let pages = clamp_backfill_pages(max_pages, self.history_backfill_pages);
                let cancel = {
                    let mut g = self.backfill.inner.write();
                    if g.progress.running {
                        return Ok(SourceActionResponse {
                            ok: true,
                            message: format!(
                                "已有回溯任务正在运行（当前进度 {}/{} 频道，已新增 {} 条）",
                                g.progress.completed_channels,
                                g.progress.total_channels,
                                g.progress.items_indexed
                            ),
                            data: serde_json::json!({
                                "started": false,
                                "backfill": g.progress.clone(),
                            }),
                        });
                    }
                    let cancel = self.shutdown_token.child_token();
                    g.cancel = Some(cancel.clone());
                    g.done_notify = Arc::new(Notify::new());
                    g.progress = BackfillSnapshot {
                        running: true,
                        started_at: Utc::now().timestamp(),
                        max_pages_per_channel: pages,
                        total_channels: self.targets.len(),
                        ..Default::default()
                    };
                    cancel
                };
                self.run_history_backfill(cancel, pages, reset).await;
                let snap = self.backfill.snapshot();
                Ok(SourceActionResponse {
                    ok: true,
                    message: format!(
                        "历史回溯完成：扫描 {} 个频道（已翻 {} 页），新增 {} 条",
                        snap.completed_channels, snap.pages_fetched, snap.items_indexed
                    ),
                    data: serde_json::json!({
                        "started": true,
                        "backfill": snap,
                    }),
                })
            }
            "stop_backfill" => {
                let (was_running, snap) = self.stop_backfill();
                let msg = if was_running {
                    "已发送停止信号，历史回溯将在当前页完成后终止"
                } else {
                    "当前没有正在运行的回溯任务"
                };
                Ok(SourceActionResponse {
                    ok: true,
                    message: msg.into(),
                    data: serde_json::json!({
                        "stopped": was_running,
                        "backfill": snap,
                    }),
                })
            }
            other => Err(HexError::InvalidInput(format!(
                "unsupported TG action: {other}"
            ))),
        }
    }
}

#[async_trait]
impl ResourceSource for TgChannelSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "tg"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<CandidateInput>> {
        let resp = self.search_rich(query).await?;
        Ok(resp
            .items
            .into_iter()
            .map(|it| it.into_candidate_input_for(&self.id, "tg"))
            .collect())
    }

    async fn search_rich(&self, query: &SearchQuery) -> Result<SourceItemsResponse> {
        let limit = 40usize;
        let raw_query = query.keyword.trim();
        let variants = build_query_variants(raw_query);
        let primary_q = variants
            .first()
            .cloned()
            .unwrap_or_else(|| raw_query.to_owned());

        let tmdb_id = query.tmdb_id.unwrap_or(0);
        let imdb_id = query.imdb_id.as_deref().unwrap_or("");
        let allowed = self.allowed_provider_set();

        let mut merged: HashMap<String, (SourceItem, i32)> = HashMap::new();
        let mut seen_share: HashMap<String, String> = HashMap::new();

        let mut add_candidate = |it: SourceItem, base: i32| -> bool {
            if !allowed.is_empty() && !allowed.contains(&normalize_provider(&it.provider)) {
                return false;
            }
            if it.external_id.is_empty() {
                return false;
            }
            let (score, relevant) =
                score_tg_search_item(&it, raw_query, tmdb_id, imdb_id, "", base);
            if !relevant {
                return false;
            }
            let share_key = format!(
                "{}\0{}",
                normalize_provider(&it.provider),
                it.download_url.trim()
            );
            if let Some(existing_id) = seen_share.get(&share_key).cloned()
                && existing_id != it.external_id
            {
                if merged.get(&existing_id).is_some_and(|(_, sc)| score <= *sc) {
                    return true;
                }
                merged.remove(&existing_id);
            }
            if merged
                .get(&it.external_id)
                .is_none_or(|(_, sc)| score > *sc)
            {
                let ext = it.external_id.clone();
                merged.insert(ext.clone(), (it, score));
                if share_key != "\0" {
                    seen_share.insert(share_key, ext);
                }
            }
            true
        };

        // 1. Local SQLite FTS5 index first (millisecond latency)
        let mut local_hits = 0usize;
        if let Some(ref hist) = self.history {
            let hist_opts = TgHistorySearchOptions {
                query: raw_query.to_owned(),
                tmdb_id,
                imdb_id: imdb_id.to_owned(),
                douban_id: String::new(),
                providers: self.cloud_types.clone(),
                channel_keys: self.channel_keys(),
                include_all_channels: self.enable_global_search,
                limit: limit * 2,
            };
            if let Ok(hist_items) = hist.search(&hist_opts).await {
                for it in hist_items {
                    if add_candidate(it, 10) {
                        local_hits += 1;
                    }
                }
            }
        }

        // 2. Parallel MTProto global search (if enabled & MTProto available) + online per-channel search
        let global_handle: Option<JoinHandle<Result<Vec<TgGlobalSearchHit>>>> =
            if self.enable_global_search && !primary_q.is_empty() {
                self.mtproto.as_ref().map(|mgr| {
                    let mgr_c = Arc::clone(mgr);
                    let q = primary_q.clone();
                    let g_pages = self.search_pages.clamp(1, 2);
                    let allowed_c = allowed.clone();
                    tokio::spawn(async move {
                        mgr_c
                            .search_global_grouped(&q, g_pages, 40, &allowed_c)
                            .await
                    })
                })
            } else {
                None
            };

        let mut warnings = Vec::new();
        let mut online_failed_all = false;
        let mut online_matched = 0usize;
        let mut online_timed_out = false;

        // Cap online phase within an internal budget so a slow/blocked Telegram network never
        // causes outer callers (e.g. 30s subscription source search timeout) to cancel the entire
        // request and discard millisecond-latency local FTS5 index hits.
        let online_budget = if local_hits > 0 {
            self.timeout.min(Duration::from_secs(16))
        } else {
            self.timeout.min(Duration::from_secs(22))
        };
        let online_deadline = tokio::time::Instant::now() + online_budget;

        match tokio::time::timeout_at(
            online_deadline,
            self.collect_channels(&primary_q, 0, limit * 2, self.search_pages),
        )
        .await
        {
            Ok(Ok(resp)) => {
                warnings.extend(resp.warnings);
                for it in resp.items {
                    if add_candidate(it, 20) {
                        online_matched += 1;
                    }
                }
            }
            Ok(Err(e)) => {
                online_failed_all = true;
                warnings.push(e.to_string());
            }
            Err(_) => {
                online_timed_out = true;
                online_failed_all = true;
                warnings.push(if local_hits > 0 {
                    format!(
                        "Telegram 在线频道搜索超时（{}s），已返回 {local_hits} 条本地历史索引结果",
                        online_budget.as_secs()
                    )
                } else {
                    format!("Telegram 在线频道搜索超时（{}s）", online_budget.as_secs())
                });
            }
        }

        // Fallback query retry with shorter cleaned title when primary online query returned 0 hits
        // and we still have remaining online budget.
        if !online_timed_out
            && online_matched == 0
            && variants.len() > 1
            && tokio::time::Instant::now() + Duration::from_secs(1) < online_deadline
        {
            let fallback_q = variants.last().cloned().unwrap_or_default();
            if !fallback_q.is_empty()
                && fallback_q != primary_q
                && let Ok(Ok(fb_resp)) = tokio::time::timeout_at(
                    online_deadline,
                    self.collect_channels(&fallback_q, 0, limit * 2, self.search_pages.min(2)),
                )
                .await
            {
                online_failed_all = false;
                warnings.extend(fb_resp.warnings);
                for it in fb_resp.items {
                    add_candidate(it, 12);
                }
            }
        }

        // Merge MTProto SearchGlobal results & persist into local SQLite index (bounded by deadline)
        if let Some(mut gh) = global_handle {
            if online_timed_out || tokio::time::Instant::now() >= online_deadline {
                gh.abort();
            } else {
                match tokio::time::timeout_at(online_deadline, &mut gh).await {
                    Ok(Ok(Ok(hits))) if !hits.is_empty() => {
                        if let Some(ref hist) = self.history {
                            let batches: Vec<(String, String, Vec<SourceItem>)> = hits
                                .iter()
                                .filter(|h| !h.items.is_empty())
                                .map(|h| {
                                    (
                                        h.channel_key.clone(),
                                        h.channel_label.clone(),
                                        h.items.clone(),
                                    )
                                })
                                .collect();
                            if !batches.is_empty() {
                                let _ = hist.upsert_channel_batches(&batches).await;
                            }
                        }
                        for h in hits {
                            for it in h.items {
                                add_candidate(it, 16);
                            }
                        }
                    }
                    Ok(Ok(Err(e))) => {
                        warnings.push(format!("全局跨频道搜索提示: {e}"));
                    }
                    Err(_) => {
                        gh.abort();
                        warnings.push("全局跨频道搜索超时，已跳过等待".into());
                    }
                    _ => {}
                }
            }
        }

        if merged.is_empty() && online_failed_all && local_hits == 0 {
            return Err(HexError::Network(
                warnings
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "Telegram 频道搜索失败".into()),
            ));
        }

        let mut ranked: Vec<(SourceItem, i32)> = merged.into_values().collect();
        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.0.published_at.cmp(&a.0.published_at))
        });
        ranked.truncate(limit);
        Ok(SourceItemsResponse {
            items: ranked.into_iter().map(|(it, _)| it).collect(),
            warnings,
        })
    }

    async fn fetch_feed(&self, since_unix: i64, limit: usize) -> Result<SourceItemsResponse> {
        let cap = if limit == 0 { 60 } else { limit };
        let mut rt_items = self
            .realtime
            .buffered_items(&self.cloud_types, since_unix, cap);
        let ring_items = self.feed_ring.recent(&self.cloud_types, since_unix, cap);
        if !ring_items.is_empty() {
            let mut seen_pre: HashSet<String> =
                rt_items.iter().map(|i| i.external_id.clone()).collect();
            for it in ring_items {
                if seen_pre.insert(it.external_id.clone()) {
                    rt_items.push(it);
                }
            }
        }

        let feed_budget = self.timeout.min(Duration::from_secs(22));
        let online_feed =
            match tokio::time::timeout(feed_budget, self.collect_channels("", since_unix, cap, 1))
                .await
            {
                Ok(res) => res,
                Err(_) => Err(HexError::Network(format!(
                    "Telegram 频道 Feed 拉取超时（{}s）",
                    feed_budget.as_secs()
                ))),
            };

        match online_feed {
            Ok(mut res) => {
                if !rt_items.is_empty() {
                    let mut seen = HashSet::with_capacity(rt_items.len() + res.items.len());
                    let mut merged = Vec::with_capacity(rt_items.len() + res.items.len());
                    // Realtime buffered items prioritized first
                    for it in rt_items {
                        if seen.insert(it.external_id.clone()) {
                            merged.push(it);
                        }
                    }
                    for it in res.items {
                        if seen.insert(it.external_id.clone()) {
                            merged.push(it);
                        }
                    }
                    merged.sort_by_key(|a| std::cmp::Reverse(a.published_at));
                    merged.truncate(cap);
                    res.items = merged;
                }
                Ok(res)
            }
            Err(e) => {
                if !rt_items.is_empty() {
                    rt_items.sort_by_key(|a| std::cmp::Reverse(a.published_at));
                    rt_items.truncate(cap);
                    Ok(SourceItemsResponse {
                        items: rt_items,
                        warnings: vec![format!(
                            "常规频道拉取失败（已返回 {} 条实时监听缓存）: {e}",
                            self.realtime
                                .snapshot()
                                .buffered_items
                                .max(self.feed_ring.len())
                        )],
                    })
                } else {
                    Err(e)
                }
            }
        }
    }

    async fn diagnose(&self) -> Result<SourceDiagnoseResult> {
        let start = Instant::now();
        let probe_targets: Vec<&TgChannelTarget> =
            self.targets.iter().take(MAX_DIAGNOSE_CHANNELS).collect();
        let probe_count = probe_targets.len().max(1);
        let sem = Arc::new(Semaphore::new(self.concurrency.max(1)));
        let futs = probe_targets.into_iter().map(|target| {
            let sem_c = Arc::clone(&sem);
            async move {
                let _permit = sem_c.acquire().await;
                let res = self.fetch_target_pages(target, "", 25, 1).await;
                (target, res)
            }
        });
        let probe_results = futures_util::future::join_all(futs).await;

        let mut checks = Vec::with_capacity(probe_results.len());
        let mut ok_count = 0usize;
        let mut total_samples = 0usize;

        for (target, res) in probe_results {
            match res {
                Ok((items, blocks, _, _, via)) if blocks > 0 => {
                    let via_label = if via == "mtproto" {
                        "MTProto"
                    } else {
                        "网页"
                    };
                    ok_count += 1;
                    total_samples += items.len();
                    checks.push(DiagnoseCheck {
                        name: target.display.clone(),
                        ok: true,
                        message: format!(
                            "[{via_label}] 解析到 {} 条网盘资源（{blocks} 条消息）",
                            items.len()
                        ),
                    });
                }
                Ok((_, _, _, _, via)) => {
                    let hint = if via == "mtproto" {
                        "MTProto 连通成功，但该频道暂无历史消息"
                    } else {
                        "未检测到公开预览消息（频道可能不存在、已私密或未开启 t.me/s 预览；若需登录访问请配置 API ID/Hash 并扫码登录）"
                    };
                    checks.push(DiagnoseCheck {
                        name: target.display.clone(),
                        ok: false,
                        message: hint.into(),
                    });
                }
                Err(e) => {
                    checks.push(DiagnoseCheck {
                        name: target.display.clone(),
                        ok: false,
                        message: e.to_string(),
                    });
                }
            }
        }

        let latency_ms = start.elapsed().as_millis() as i64;
        let proxy_tag = self.proxy.summary();
        if ok_count == 0 {
            return Ok(SourceDiagnoseResult {
                ok: false,
                latency_ms,
                sample_count: 0,
                message: format!(
                    "所有探测频道均访问失败或无可见消息（当前网络：{proxy_tag}），请检查代理连通性、频道名或登录会话"
                ),
                checks,
            });
        }

        let mut login_tag = if self.mtproto.is_some() {
            "已启用 MTProto 登录态".to_owned()
        } else {
            "免登录".to_owned()
        };
        if self.mtproto.is_some() {
            if self.enable_global_search {
                login_tag.push_str("+全局搜");
            }
            if self.enable_realtime_monitor {
                let snap = self.realtime.snapshot();
                login_tag.push_str(&format!(
                    "+实时监听({}·已捕{}条)",
                    snap.state, snap.captured_items
                ));
            }
        }
        let hist_tag = if let Some(ref hist) = self.history {
            hist.stats()
                .await
                .map(|st| format!(" · 本地历史库 {} 条", st.total_items))
                .unwrap_or_default()
        } else {
            String::new()
        };

        Ok(SourceDiagnoseResult {
            ok: true,
            latency_ms,
            sample_count: total_samples,
            message: format!(
                "{}/{} 个探测频道连通正常（并发 {} · {} · {}{}），解析 {} 条资源",
                ok_count,
                checks.len(),
                self.concurrency.min(probe_count),
                proxy_tag,
                login_tag,
                hist_tag,
                total_samples
            ),
            checks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tg_index::TgIndexStore;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn extracts_ten_plus_cloud_links_and_proximity_passwords_without_archive_pwd() {
        let msg = r#"
        片名：三体 2023 4K TMDB:123456 tt12345678 douban.com/subject/26647087
        解压密码：9999
        115网盘：https://115cdn.com/s/sw3aaa 提取码: ab12
        夸克：https://pan.quark.cn/s/q111 密码: qk88
        123云盘：https://www.123865.com/s/p123#z9x8
        阿里云盘：https://www.alipan.com/s/ali123
        百度：https://pan.baidu.com/s/bd123?pwd=bd99
        UC：https://drive.uc.cn/s/uc123
        迅雷：https://pan.xunlei.com/s/xl123
        天翼：https://cloud.189.cn/t/ty123
        移动：https://caiyun.139.com/m/i?123
        PikPak：https://mypikpak.com/s/pk123
        磁力：magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567
        电驴：ed2k://|file|ThreeBody.S01E01.mkv|123456789|ABCDEF0123456789ABCDEF0123456789|
        "#;
        let links = extract_cloud_and_magnet_links(msg);
        assert_eq!(links.len(), 12);
        assert_eq!(links[0].1, "ab12");
        assert_eq!(links[1].1, "qk88");
        assert_eq!(links[2].1, "z9x8");
        assert_eq!(links[3].1, "");
        assert_eq!(links[4].1, "bd99");
        assert!(links[11].0.starts_with("ed2k://|file|"));
    }

    #[test]
    fn parses_tg_html_page_metadata_ids_time_and_pagination() {
        let html = r#"
        <a class="tme_messages_more" data-before="1040" href="/s/pan115?before=1040">Older</a>
        <div class="tgme_widget_message_wrap">
          <div class="tgme_widget_message" data-post="pan115/1045">
            <div class="tgme_widget_message_text">
              名称：Severance S02E03 2160p HDR<br/>
              TMDB: 95396 tt11280740<br/>
              <a href="https://115cdn.com/s/sw3ep03?password=ab12">点我转存</a>
            </div>
            <time datetime="2025-02-01T10:00:00+00:00"></time>
          </div>
        </div>"#;
        let page = parse_tg_channel_html_page("pan115", html);
        assert_eq!(page.message_blocks, 1);
        assert_eq!(page.next_before_id, 1040);
        assert_eq!(page.min_msg_id, 1045);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].tmdb_id, 95396);
        assert_eq!(page.items[0].imdb_id, "tt11280740");
        assert_eq!(page.items[0].receive_code, "ab12");
        assert!(page.items[0].published_at > 0);
    }

    #[test]
    fn validates_mtproto_mode_and_private_channel_rules() {
        // mtproto mode without session -> error
        let err = TgChannelSource::from_config_with_options(
            TgChannelConfig {
                id: "tg-val".into(),
                channels: vec!["Lsp115".into()],
                ..Default::default()
            },
            TgMtprotoOptions {
                fetch_mode: "mtproto".into(),
                ..Default::default()
            },
        )
        .err();
        assert!(err.is_some());

        // private invite without session -> error
        let err_priv = TgChannelSource::from_config_with_options(
            TgChannelConfig {
                id: "tg-priv".into(),
                channels: vec!["https://t.me/+SecretHash".into()],
                ..Default::default()
            },
            TgMtprotoOptions::default(),
        )
        .err();
        assert!(err_priv.is_some());

        // token without api_id / api_hash -> error
        let err_tok = TgChannelSource::from_config_with_options(
            TgChannelConfig {
                id: "tg-tok".into(),
                channels: vec!["Lsp115".into()],
                ..Default::default()
            },
            TgMtprotoOptions {
                token: "eyJob21lX2RjIjoyfQ==".into(),
                ..Default::default()
            },
        )
        .err();
        assert!(err_tok.is_some());
    }

    #[tokio::test]
    async fn single_channel_failure_does_not_abort_other_channels() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                if path.contains("badchan") {
                    let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let body = r#"<div class="tgme_widget_message_wrap"><div data-post="goodchan/10"><div class="tgme_widget_message_text">Good Movie 4K<br/>https://115cdn.com/s/sw3good?password=1234</div></div></div>"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let src = TgChannelSource::from_config(TgChannelConfig {
            id: "tg-test".into(),
            base_url: format!("http://{addr}"),
            channels: vec!["badchan".into(), "goodchan".into()],
            search_pages: 1,
            concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        let res = src
            .search_rich(&SearchQuery {
                keyword: "Good".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(res.items.len(), 1);
        assert_eq!(res.items[0].provider, "115");
        assert!(!res.warnings.is_empty());
    }

    #[tokio::test]
    async fn realtime_monitor_state_transitions_ring_buffer_caps_and_gap_cooldown() {
        let store = Arc::new(TgIndexStore::open_in_memory().await.unwrap());
        let targets = parse_channel_target_list(&["Lsp115".into()]);
        let rm = TgRealtimeMonitor::new(true, "configured", &targets, Some(store.clone()));

        assert_eq!(rm.snapshot().state, "connecting");
        rm.set_state("connected", "");
        assert_eq!(rm.snapshot().state, "connected");
        assert!(rm.snapshot().connected_at > 0);

        rm.inc_reconnect("net drop");
        assert_eq!(rm.snapshot().state, "reconnecting");
        assert_eq!(rm.snapshot().reconnects, 1);
        assert_eq!(rm.snapshot().last_error, "net drop");

        rm.set_tracked_channels(HashMap::from([(1001, true), (1002, false)]));
        let snap = rm.snapshot();
        assert_eq!(snap.tracked_channels, 2);
        assert_eq!(snap.joined_tracked_channels, 1);
        assert_eq!(snap.unjoined_tracked_channels, 1);

        // Push 220 distinct items -> ring buffer caps at 200 and recent_events caps at 20
        let mut bulk = Vec::new();
        for i in 0..220 {
            bulk.push(SourceItem {
                external_id: format!("rt-{i}"),
                source_kind: "cloud_share".into(),
                provider: "115".into(),
                title: format!("Realtime Movie {i}"),
                download_url: format!("https://115cdn.com/s/sw3rt{i}"),
                published_at: 1_740_000_000 + i,
                ..Default::default()
            });
        }
        rm.buffer_items(&bulk);
        assert_eq!(rm.snapshot().buffered_items, 200);
        // Deduplication check
        rm.buffer_items(&bulk[210..]);
        assert_eq!(rm.snapshot().buffered_items, 200);

        // Handle 25 live TL messages -> recent_events caps at 20 and persists to SQLite
        for i in 1..=25 {
            let msg = tl::types::Message {
                out: false,
                mentioned: false,
                media_unread: false,
                silent: false,
                post: true,
                from_scheduled: false,
                legacy: false,
                edit_hide: false,
                pinned: false,
                noforwards: false,
                invert_media: false,
                offline: false,
                video_processing_pending: false,
                paid_suggested_post_stars: false,
                paid_suggested_post_ton: false,
                id: 500 + i,
                from_id: None,
                from_boosts_applied: None,
                from_rank: None,
                peer_id: tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 1001 }),
                saved_peer_id: None,
                fwd_from: None,
                via_bot_id: None,
                via_business_bot_id: None,
                guestchat_via_from: None,
                reply_to: None,
                date: 1_741_000_000 + i,
                message: format!("实时新片 {i} 4K\nhttps://115cdn.com/s/sw3live{i}"),
                media: None,
                reply_markup: None,
                entities: None,
                views: None,
                forwards: None,
                replies: None,
                edit_date: None,
                post_author: None,
                grouped_id: None,
                reactions: None,
                restriction_reason: None,
                ttl_period: None,
                quick_reply_shortcut_id: None,
                effect: None,
                factcheck: None,
                report_delivery_until_date: None,
                paid_message_stars: None,
                suggested_post: None,
                schedule_repeat_period: None,
                summary_from_language: None,
                rich_message: None,
            };
            let n = rm
                .handle_tg_message(&msg, "Lsp115", "Lsp115", i == 25, false, &HashSet::new())
                .await;
            assert_eq!(n, 1);
        }
        let after = rm.snapshot();
        assert_eq!(after.captured_messages, 25);
        assert_eq!(after.captured_items, 25);
        assert_eq!(after.recent_events.len(), 20);
        assert!(after.recent_events[0].is_edit); // newest event first!
        assert_eq!(store.stats().await.unwrap().total_items, 25);

        // 20s per-channel gap cooldown check
        let sync_runner = SyncLatestRunner::new(true, 180);
        assert!(sync_runner.allow_gap_catchup(1001));
        assert!(!sync_runner.allow_gap_catchup(1001)); // blocked within 20s cooldown
        assert!(sync_runner.allow_gap_catchup(1002)); // different channel allowed
    }

    #[tokio::test]
    async fn async_backfill_newest_catchup_resume_cancellation_and_sync_latest() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let publish_newer = Arc::new(AtomicBool::new(false));
        let publish_newer_bg = Arc::clone(&publish_newer);

        // Multi-page mock web channel:
        // Page 1 (no before): msgs 300, 299 (plus 305 once publish_newer is toggled), next before=299
        // Page 2 (before=299): msgs 200, 199, next before=199
        // Page 3 (before=199): msgs 100, no next before (exhausted)
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = if path.contains("before=199") {
                    r#"<div class="tgme_widget_message_wrap"><div data-post="demo/100"><div class="tgme_widget_message_text">最老电影 100 4K<br/>https://115cdn.com/s/sw3m100</div><time datetime="2025-01-01T10:00:00+00:00"></time></div></div>"#
                } else if path.contains("before=299") {
                    r#"<a data-before="199" href="/s/demo?before=199">Older</a>
                       <div class="tgme_widget_message_wrap"><div data-post="demo/200"><div class="tgme_widget_message_text">中段电影 200 4K<br/>https://115cdn.com/s/sw3m200</div><time datetime="2025-02-01T10:00:00+00:00"></time></div></div>
                       <div class="tgme_widget_message_wrap"><div data-post="demo/199"><div class="tgme_widget_message_text">中段电影 199 4K<br/>https://115cdn.com/s/sw3m199</div><time datetime="2025-01-31T10:00:00+00:00"></time></div></div>"#
                } else if publish_newer_bg.load(Ordering::SeqCst) {
                    r#"<a data-before="299" href="/s/demo?before=299">Older</a>
                       <div class="tgme_widget_message_wrap"><div data-post="demo/305"><div class="tgme_widget_message_text">追新电影 305 4K<br/>https://115cdn.com/s/sw3m305</div><time datetime="2025-03-05T10:00:00+00:00"></time></div></div>
                       <div class="tgme_widget_message_wrap"><div data-post="demo/300"><div class="tgme_widget_message_text">最新电影 300 4K<br/>https://115cdn.com/s/sw3m300</div><time datetime="2025-03-01T10:00:00+00:00"></time></div></div>"#
                } else {
                    r#"<a data-before="299" href="/s/demo?before=299">Older</a>
                       <div class="tgme_widget_message_wrap"><div data-post="demo/300"><div class="tgme_widget_message_text">最新电影 300 4K<br/>https://115cdn.com/s/sw3m300</div><time datetime="2025-03-01T10:00:00+00:00"></time></div></div>
                       <div class="tgme_widget_message_wrap"><div data-post="demo/299"><div class="tgme_widget_message_text">最新电影 299 4K<br/>https://115cdn.com/s/sw3m299</div><time datetime="2025-02-28T10:00:00+00:00"></time></div></div>"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let store = Arc::new(TgIndexStore::open_in_memory().await.unwrap());
        let src = Arc::new(
            TgChannelSource::from_config_with_options(
                TgChannelConfig {
                    id: "tg-bf".into(),
                    base_url: format!("http://{addr}"),
                    channels: vec!["demo".into()],
                    concurrency: 2,
                    ..Default::default()
                },
                TgMtprotoOptions {
                    history_backfill_pages: 20,
                    history_sync_interval_sec: 180,
                    ..Default::default()
                },
            )
            .unwrap()
            .with_history(store.clone())
            .with_backfill_delay(Duration::from_millis(10)),
        );

        // 1. sync_latest on brand-new channel seeds ONLY 1 page (msgs 300 & 299, newest=300, oldest=299)
        let sync1 = src.run_sync_latest("manual", 5).await.unwrap();
        assert_eq!(sync1.last_reason, "manual");
        assert_eq!(sync1.last_new_items, 2);
        assert_eq!(sync1.total_runs, 1);
        assert_eq!(sync1.total_new_items, 2);
        let cur1 = store.get_cursor("public:demo").await.unwrap().unwrap();
        assert_eq!(cur1.newest_msg_id, 300);
        assert_eq!(cur1.oldest_msg_id, 299);
        assert!(!cur1.exhausted);

        // 2. sync_latest again with no newer posts -> stop_at_msg_id=300 cuts off immediately (0 new items)
        let sync2 = src.run_sync_latest("periodic", 5).await.unwrap();
        assert_eq!(sync2.last_new_items, 0);
        assert_eq!(sync2.total_runs, 2);

        // 3. Async start_backfill resumes from oldest_msg_id=299, fetches pages 2 & 3 -> exhausted!
        let (started, init_snap) = src.start_backfill(10, false).unwrap();
        assert!(started);
        assert!(init_snap.running);
        assert_eq!(init_snap.total_channels, 1);

        // Wait until background backfill finishes
        for _ in 0..100 {
            if !src.backfill_snapshot().running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let done_snap = src.backfill_snapshot();
        assert!(!done_snap.running);
        assert!(done_snap.done);
        assert!(!done_snap.canceled);
        assert_eq!(done_snap.completed_channels, 1);
        assert_eq!(store.stats().await.unwrap().total_items, 5); // 300, 299, 200, 199, 100
        let cur2 = store.get_cursor("public:demo").await.unwrap().unwrap();
        assert!(cur2.exhausted);
        assert_eq!(cur2.oldest_msg_id, 100);

        // 3b. Even when exhausted == true, start_backfill(reset=false) MUST catch up newer post 305!
        publish_newer.store(true, Ordering::SeqCst);
        let (st_new, _) = src.start_backfill(10, false).unwrap();
        assert!(st_new);
        for _ in 0..100 {
            if !src.backfill_snapshot().running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(store.stats().await.unwrap().total_items, 6);
        let cur3 = store.get_cursor("public:demo").await.unwrap().unwrap();
        assert_eq!(cur3.newest_msg_id, 305);
        assert!(cur3.exhausted);

        // 4. Verify exact history_status JSON schema matching TGHistoryIndexDialog!
        let hs = src
            .execute_action_arc("history_status", &serde_json::json!({}))
            .await
            .unwrap();
        assert!(hs.ok);
        assert_eq!(hs.data["enabled"], true);
        assert_eq!(hs.data["default_backfill_pages"], 20);
        assert_eq!(hs.data["configured_channels"], 1);
        assert!(hs.data["stats"].is_object());
        assert_eq!(hs.data["stats"]["total_items"], 6);
        assert!(hs.data["backfill"].is_object());
        assert_eq!(hs.data["backfill"]["done"], true);
        assert!(hs.data["realtime"].is_object());
        assert_eq!(hs.data["realtime"]["state"], "disabled");
        assert!(hs.data["sync"].is_object());
        assert_eq!(hs.data["sync"]["enabled"], true);
        assert_eq!(hs.data["sync"]["interval_sec"], 180);

        // 5. Verify cancellation via stop_backfill on slow reset backfill
        let slow_src = Arc::new(
            TgChannelSource::from_config(TgChannelConfig {
                id: "tg-cancel".into(),
                base_url: format!("http://{addr}"),
                channels: vec!["demo".into()],
                ..Default::default()
            })
            .unwrap()
            .with_history(store.clone())
            .with_backfill_delay(Duration::from_millis(500)),
        );
        let (st_c, _) = slow_src.start_backfill(10, true).unwrap();
        assert!(st_c);
        // Duplicate start while running returns started=false
        let (st_dup, _) = slow_src.start_backfill(10, false).unwrap();
        assert!(!st_dup);

        tokio::time::sleep(Duration::from_millis(30)).await;
        let (stopped, stop_snap) = slow_src.stop_backfill();
        assert!(stopped);
        assert!(stop_snap.canceled);
        slow_src
            .stop_backfill_and_wait(Duration::from_secs(2))
            .await;
        assert!(!slow_src.backfill_snapshot().running);
        assert!(slow_src.backfill_snapshot().canceled);

        server_task.abort();
    }

    #[tokio::test]
    async fn with_arc_history_indexes_merges_dedups_and_supports_all_actions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = r#"
                <div class="tgme_widget_message_wrap">
                  <div data-post="pan115/200">
                    <div class="tgme_widget_message_text">
                      沙丘2 4K REMUX 直播新资源<br/>
                      https://115cdn.com/s/sw3live?password=aaaa
                    </div>
                    <time datetime="2025-03-01T10:00:00+00:00"></time>
                  </div>
                </div>
                <div class="tgme_widget_message_wrap">
                  <div data-post="pan115/199">
                    <div class="tgme_widget_message_text">
                      沙丘2 4K 同链去重测试<br/>
                      https://115cdn.com/s/sw3dup?password=bbbb
                    </div>
                    <time datetime="2025-02-28T10:00:00+00:00"></time>
                  </div>
                </div>"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let store = Arc::new(TgIndexStore::open_in_memory().await.unwrap());
        store
            .upsert_items(
                "pan115",
                "@pan115",
                &[
                    SourceItem {
                        external_id: "hist-old-only".into(),
                        source_kind: "cloud_share".into(),
                        provider: "115".into(),
                        title: "沙丘2 历史索引旧资源 4K".into(),
                        download_url: "https://115cdn.com/s/sw3histonly".into(),
                        published_at: 1_730_000_000,
                        ..Default::default()
                    },
                    SourceItem {
                        external_id: "hist-dup-different-ext-id".into(),
                        source_kind: "cloud_share".into(),
                        provider: "115".into(),
                        title: "沙丘2 历史同链".into(),
                        download_url: "https://115cdn.com/s/sw3dup?password=bbbb".into(),
                        published_at: 1_730_000_100,
                        ..Default::default()
                    },
                ],
            )
            .await
            .unwrap();

        let src = TgChannelSource::from_config(TgChannelConfig {
            id: "tg-hist".into(),
            base_url: format!("http://{addr}"),
            channels: vec!["pan115".into()],
            search_pages: 1,
            concurrency: 2,
            ..Default::default()
        })
        .unwrap()
        .with_history(store.clone());

        let hits = src
            .search(&SearchQuery {
                keyword: "沙丘2".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(hits.len(), 3);

        // 1. sync_latest
        let sync_res = src
            .execute_action("sync_latest", &serde_json::json!({ "max_pages": 1 }))
            .await
            .unwrap();
        assert!(sync_res.ok);
        assert!(sync_res.data["sync"].is_object());
        assert!(sync_res.data["stats"].is_object());

        // 2. search_history
        let sh_res = src
            .execute_action(
                "search_history",
                &serde_json::json!({ "query": "沙丘2", "limit": 10 }),
            )
            .await
            .unwrap();
        assert!(sh_res.ok);
        assert!(sh_res.data["count"].as_u64().unwrap_or(0) >= 3);

        // 3. history_status
        let st_res = src
            .execute_action("history_status", &serde_json::json!({}))
            .await
            .unwrap();
        assert!(st_res.ok);
        assert_eq!(st_res.data["enabled"], true);
        assert!(st_res.data["backfill"].is_object());
        assert!(st_res.data["realtime"].is_object());
        assert!(st_res.data["sync"].is_object());

        // 4. rebuild_fts
        let rb_res = src
            .execute_action("rebuild_fts", &serde_json::json!({}))
            .await
            .unwrap();
        assert!(rb_res.ok);
        assert!(rb_res.data["rebuilt_items"].as_u64().unwrap_or(0) >= 3);

        // 5. list_channels (frontend JoinedTgChannel contract!)
        let lc_res = src
            .execute_action("list_channels", &serde_json::json!({}))
            .await
            .unwrap();
        assert!(lc_res.ok);
        assert_eq!(lc_res.data["channels"][0]["target"], "pan115");
        assert_eq!(lc_res.data["channels"][0]["private"], false);

        // 6. realtime_status
        let rt_res = src
            .execute_action("realtime_status", &serde_json::json!({}))
            .await
            .unwrap();
        assert!(rt_res.ok);
        assert_eq!(rt_res.data["realtime"]["state"], "disabled");

        // 7. clear_history
        let clr_res = src
            .execute_action("clear_history", &serde_json::json!({ "all": false }))
            .await
            .unwrap();
        assert!(clr_res.ok);
        assert!(clr_res.data["removed"].as_u64().unwrap_or(0) >= 3);
        assert_eq!(src.index_stats().await.unwrap().total_items, 0);
    }

    #[tokio::test]
    async fn fetch_feed_prioritizes_realtime_buffer_and_survives_channel_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let src = TgChannelSource::from_config(TgChannelConfig {
            id: "tg-rt-feed".into(),
            base_url: format!("http://{addr}"),
            channels: vec!["downchan".into()],
            ..Default::default()
        })
        .unwrap();

        src.realtime_monitor().buffer_items(&[SourceItem {
            external_id: "rt-live-1".into(),
            source_kind: "cloud_share".into(),
            provider: "115".into(),
            title: "实时捕获资源 4K".into(),
            download_url: "https://115cdn.com/s/sw3rtlive1".into(),
            published_at: 1_750_000_000,
            ..Default::default()
        }]);

        let feed = src.fetch_feed(0, 20).await.unwrap();
        assert_eq!(feed.items.len(), 1);
        assert_eq!(feed.items[0].external_id, "rt-live-1");
        assert!(!feed.warnings.is_empty());
    }

    #[tokio::test]
    async fn tg_search_preserves_metadata_case_sensitive_share_key_and_concurrent_diagnose() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inflight_srv = Arc::clone(&inflight);
        let max_inflight_srv = Arc::clone(&max_inflight);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let inf = Arc::clone(&inflight_srv);
                let max_inf = Arc::clone(&max_inflight_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path.contains("diag") {
                        let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
                        max_inf.fetch_max(cur, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        inf.fetch_sub(1, Ordering::SeqCst);
                    }
                    let body = if path.contains("casechan") {
                        r#"
                        <div class="tgme_widget_message_wrap">
                          <div data-post="casechan/101">
                            <div class="tgme_widget_message_text">
                              星际穿越 4K 版本A<br/>
                              https://115cdn.com/s/sw3AbC123
                            </div>
                            <time datetime="2025-04-01T10:00:00+00:00"></time>
                          </div>
                        </div>
                        <div class="tgme_widget_message_wrap">
                          <div data-post="casechan/102">
                            <div class="tgme_widget_message_text">
                              星际穿越 4K 版本B<br/>
                              https://115cdn.com/s/sw3abc123
                            </div>
                            <time datetime="2025-04-01T11:00:00+00:00"></time>
                          </div>
                        </div>"#
                    } else {
                        r#"
                        <div class="tgme_widget_message_wrap">
                          <div data-post="diag/1">
                            <div class="tgme_widget_message_text">
                              Diag Movie 4K<br/>
                              https://115cdn.com/s/sw3diag01
                            </div>
                            <time datetime="2025-04-01T10:00:00+00:00"></time>
                          </div>
                        </div>"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 1. Case-sensitive Base62 share_key dedup + source_kind / published_at / source_instance_id
        let src = TgChannelSource::from_config(TgChannelConfig {
            id: "tg-case-inst".into(),
            base_url: format!("http://{addr}"),
            channels: vec!["casechan".into()],
            search_pages: 1,
            concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        let cands = src
            .search(&SearchQuery {
                keyword: "星际穿越".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            cands.len(),
            2,
            "distinct Base62 case share URLs must NOT be deduplicated"
        );
        for c in &cands {
            assert_eq!(c.source_instance_id, "tg-case-inst");
            assert_eq!(c.source_kind, "cloud_share");
            assert!(!c.published_at.is_empty());
        }

        // 2. Concurrent diagnose across multiple channels
        let diag_src = TgChannelSource::from_config(TgChannelConfig {
            id: "tg-diag-conc".into(),
            base_url: format!("http://{addr}"),
            channels: vec!["diag1".into(), "diag2".into(), "diag3".into()],
            concurrency: 3,
            ..Default::default()
        })
        .unwrap();
        let diag = diag_src.diagnose().await.unwrap();
        assert!(diag.ok);
        assert_eq!(diag.checks.len(), 3);
        assert!(
            max_inflight.load(Ordering::SeqCst) >= 2,
            "diagnose must probe channels concurrently, max_inflight={}",
            max_inflight.load(Ordering::SeqCst)
        );

        srv.abort();
    }

    #[tokio::test]
    async fn wave22_a2_shutdown_with_timeout_shares_single_budget_and_aborts_hanging_workers() {
        use std::sync::atomic::AtomicUsize;

        struct AbortDropGuard(Arc<AtomicUsize>);
        impl Drop for AbortDropGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let mut src = TgChannelSource::from_config(TgChannelConfig {
            id: "tg-w22-shutdown".into(),
            channels: vec!["demo".into()],
            ..Default::default()
        })
        .unwrap();
        src.enable_realtime_monitor = true;

        // Simulate an active backfill that ignores cancellation and never notifies done_notify
        {
            let mut g = src.backfill.inner.write();
            g.progress.running = true;
            g.cancel = Some(src.shutdown_token.child_token());
            g.done_notify = Arc::new(Notify::new());
        }

        // Spawn 3 hanging workers that ignore shutdown_token
        let dropped_count = Arc::new(AtomicUsize::new(0));
        {
            let mut handles = src.worker_handles.write();
            for _ in 0..3 {
                let counter = Arc::clone(&dropped_count);
                handles.push(tokio::spawn(async move {
                    let _guard = AbortDropGuard(counter);
                    futures_util::future::pending::<()>().await;
                }));
            }
        }
        // Let spawned tasks start executing so their drop guards are live on the task stack
        tokio::task::yield_now().await;

        let budget = Duration::from_millis(150);
        let started = Instant::now();
        src.shutdown_with_timeout(budget).await;
        let elapsed = started.elapsed();

        assert!(src.shutdown_token.is_cancelled());
        assert!(src.worker_handles.read().is_empty());
        assert_eq!(src.realtime_snapshot().state, "stopped");
        assert_eq!(
            dropped_count.load(Ordering::SeqCst),
            3,
            "all 3 hanging workers must be explicitly aborted and dropped"
        );
        // Shared budget must complete near 150ms (well below 4 * 150ms = 600ms serial stacking)
        assert!(
            elapsed < Duration::from_millis(400),
            "shutdown_with_timeout should share a single 150ms budget instead of stacking serially, elapsed={elapsed:?}"
        );
    }

    #[tokio::test]
    async fn backfill_stop_and_wait_does_not_lose_fast_notify_wakeup() {
        let runner = Arc::new(BackfillRunner::new());
        let timeout = Duration::from_secs(3);

        // Repeat across 30 rapid cycles where the worker completes immediately upon cancellation
        // (and calls `notify_waiters()` in the tight window right after `stop_and_wait` drops its
        // write lock) to verify the double-checked `enable()` protocol never misses a wakeup and
        // never stalls for the 3s timeout budget.
        for _ in 0..30 {
            let cancel = CancellationToken::new();
            let done_notify = Arc::new(Notify::new());
            {
                let mut g = runner.inner.write();
                g.progress.running = true;
                g.progress.canceled = false;
                g.cancel = Some(cancel.clone());
                g.done_notify = Arc::clone(&done_notify);
            }

            let runner_c = Arc::clone(&runner);
            let worker = tokio::spawn(async move {
                cancel.cancelled().await;
                let notify = {
                    let mut g = runner_c.inner.write();
                    g.progress.running = false;
                    g.progress.done = true;
                    g.cancel = None;
                    Arc::clone(&g.done_notify)
                };
                notify.notify_waiters();
            });
            tokio::task::yield_now().await;

            let started = Instant::now();
            runner.stop_and_wait(timeout).await;
            let elapsed = started.elapsed();
            worker.await.unwrap();

            assert!(
                elapsed < Duration::from_millis(500),
                "stop_and_wait must return immediately on fast worker completion without waiting for 3s timeout, elapsed={elapsed:?}"
            );
            assert!(!runner.is_running());
        }
    }

    #[tokio::test]
    async fn search_rich_preserves_local_fts_hits_when_online_channel_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>",
                        )
                        .await;
                });
            }
        });

        let hist = Arc::new(TgIndexStore::open_in_memory().await.unwrap());
        hist.upsert_items(
            "slowchan",
            "@slowchan",
            &[SourceItem {
                external_id: "tg:slowchan:101".into(),
                source_kind: "cloud_share".into(),
                provider: "115".into(),
                title: "三体 Three-Body 2023 4K 115分享".into(),
                download_url: "https://115cdn.com/s/swlocalhit1?password=abcd".into(),
                published_at: 1_700_000_100,
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let src = TgChannelSource::from_config_with_options(
            TgChannelConfig {
                id: "tg-timeout-test".into(),
                base_url: format!("http://{addr}"),
                channels: vec!["slowchan".into()],
                timeout_sec: 2,
                ..Default::default()
            },
            TgMtprotoOptions {
                fetch_mode: "web".into(),
                enable_history_index: true,
                ..Default::default()
            },
        )
        .unwrap()
        .with_history(hist);

        let started = Instant::now();
        let resp = src
            .search_rich(&SearchQuery {
                keyword: "三体".into(),
                ..Default::default()
            })
            .await
            .expect("local FTS5 hits must be returned even when online channel times out");
        let elapsed = started.elapsed();

        assert_eq!(resp.items.len(), 1);
        assert!(resp.items[0].download_url.contains("swlocalhit1"));
        assert!(
            resp.warnings
                .iter()
                .any(|w| w.contains("超时") || w.contains("timeout")),
            "expected timeout warning, got {:?}",
            resp.warnings
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "search_rich must finish within internal online budget instead of waiting 10s, elapsed={elapsed:?}"
        );

        srv.abort();
    }
}
