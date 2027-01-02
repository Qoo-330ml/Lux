//! Anime / public BT RSS source supporting Mikan (蜜柑计划), Nyaa, and DMHY (动漫花园)
//! (aligned with Go `sources/anime/main.go`).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, NaiveDateTime, TimeZone as _, Utc};
use hexgate_core::{HexError, Result};
use hexgate_subscription::CandidateInput;
use quick_xml::Reader;
use quick_xml::events::Event;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::bencode::{MAX_TORRENT_BYTES, extract_magnet_info_hash, parse_torrent_metadata};
use crate::{
    DiagnoseCheck, ResourceSource, SearchQuery, SourceDiagnoseResult, SourceItem,
    SourceItemsResponse, SourcePayload, make_fingerprint,
};

fn re_mikan_hash() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)/([0-9a-f]{40})\.torrent(?:[?#]|$)").unwrap())
}

/// Supported built-in anime/public BT site presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnimeSite {
    #[default]
    Mikan,
    Nyaa,
    Dmhy,
}

impl AnimeSite {
    pub fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nyaa" | "nyaa.si" => Self::Nyaa,
            "dmhy" | "share.dmhy.org" => Self::Dmhy,
            _ => Self::Mikan,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Mikan => "mikan",
            Self::Nyaa => "nyaa",
            Self::Dmhy => "dmhy",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Mikan => "蜜柑计划 (Mikan)",
            Self::Nyaa => "Nyaa",
            Self::Dmhy => "动漫花园 (DMHY)",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Mikan => "https://mikanani.me",
            Self::Nyaa => "https://nyaa.si",
            Self::Dmhy => "https://share.dmhy.org",
        }
    }
}

/// Configuration for an `AnimeRssSource` instance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnimeRssConfig {
    pub id: String,
    #[serde(default)]
    pub site: AnimeSite,
    /// Optional site base URL or mirror (e.g. `https://mikanime.tv`). Leave empty for site default.
    #[serde(default)]
    pub base_url: String,
    /// Optional custom RSS subscription link used for passive `fetch_feed`.
    #[serde(default)]
    pub custom_rss_url: String,
    /// Optional subgroup/release group whitelist (case-insensitive substring match).
    #[serde(default)]
    pub subgroups: Vec<String>,
    /// Optional exclude keywords (case-insensitive substring match).
    #[serde(default)]
    pub exclude_keywords: Vec<String>,
    /// Nyaa category code (default `"1_0"`).
    #[serde(default)]
    pub nyaa_category: String,
    /// Nyaa filter (`"0"` | `"1"` | `"2"`, default `"0"`).
    #[serde(default)]
    pub nyaa_filter: String,
    /// Optional proxy (`http://...`, `socks5://...`, or `"direct"`).
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub insecure_tls: bool,
    #[serde(default)]
    pub timeout_sec: u64,
}

#[derive(Clone)]
struct CachedRssFeed {
    etag: String,
    last_modified: String,
    raw_count: usize,
    items: Vec<SourceItem>,
}

/// Anime RSS / Mikan / DMHY / Nyaa feed source.
pub struct AnimeRssSource {
    id: String,
    site: AnimeSite,
    base_url: String,
    /// Optional legacy explicit `{query}` template passed to `AnimeRssSource::new`.
    explicit_search_template: Option<String>,
    custom_rss_url: String,
    subgroups: Vec<String>,
    exclude_keywords: Vec<String>,
    nyaa_category: String,
    nyaa_filter: String,
    http: reqwest::Client,
    rss_cache: Mutex<HashMap<String, CachedRssFeed>>,
}

impl AnimeRssSource {
    /// Backwards-compatible constructor.
    /// Accepts:
    /// - Legacy `{query}` template (e.g. `"https://mikanani.me/RSS/Search?searchstr={query}"`)
    /// - Bare base URL without `{query}` (auto-detects mikan/nyaa/dmhy and builds search/classic URLs)
    /// - Empty string (defaults to Mikan `https://mikanani.me`)
    pub fn new(id: impl Into<String>, search_url_template: impl Into<String>) -> Self {
        let raw = search_url_template.into();
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        let site = if lower.contains("nyaa") {
            AnimeSite::Nyaa
        } else if lower.contains("dmhy") {
            AnimeSite::Dmhy
        } else {
            AnimeSite::Mikan
        };

        let (base_url, explicit_search_template) = if trimmed.is_empty() {
            (site.default_base_url().to_owned(), None)
        } else if trimmed.contains("{query}") {
            let inferred_base = reqwest::Url::parse(trimmed)
                .ok()
                .map(|u| {
                    let mut b = format!("{}://{}", u.scheme(), u.host_str().unwrap_or(""));
                    if let Some(p) = u.port() {
                        b.push_str(&format!(":{p}"));
                    }
                    b
                })
                .filter(|b| !b.ends_with("://"))
                .unwrap_or_else(|| site.default_base_url().to_owned());
            (inferred_base, Some(trimmed.to_owned()))
        } else {
            (trimmed.trim_end_matches('/').to_owned(), None)
        };

        let http = build_anime_http(25, None, false).unwrap_or_default();
        Self {
            id: id.into(),
            site,
            base_url,
            explicit_search_template,
            custom_rss_url: String::new(),
            subgroups: Vec::new(),
            exclude_keywords: Vec::new(),
            nyaa_category: "1_0".into(),
            nyaa_filter: "0".into(),
            http,
            rss_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Construct a full-featured `AnimeRssSource` from `AnimeRssConfig`.
    pub fn from_config(cfg: AnimeRssConfig) -> Result<Self> {
        let base_url = if cfg.base_url.trim().is_empty() {
            cfg.site.default_base_url().to_owned()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|e| HexError::InvalidInput(format!("站点地址无效 {base_url:?}: {e}")))?;
        if parsed.host_str().is_none() {
            return Err(HexError::InvalidInput(format!("站点地址无效: {base_url}")));
        }
        let custom_rss = cfg.custom_rss_url.trim().to_owned();
        if !custom_rss.is_empty() {
            reqwest::Url::parse(&custom_rss)
                .map_err(|e| HexError::InvalidInput(format!("自定义 RSS 链接无效: {e}")))?;
        }
        let nyaa_category = if cfg.nyaa_category.trim().is_empty() {
            "1_0".into()
        } else {
            cfg.nyaa_category.trim().to_owned()
        };
        let nyaa_filter = match cfg.nyaa_filter.trim() {
            "1" => "1",
            "2" => "2",
            _ => "0",
        }
        .to_owned();
        let timeout = if cfg.timeout_sec == 0 {
            25
        } else {
            cfg.timeout_sec
        };
        let proxy = (!cfg.proxy_url.trim().is_empty()).then_some(cfg.proxy_url.as_str());
        let http = build_anime_http(timeout, proxy, cfg.insecure_tls)?;

        let subgroups = cfg
            .subgroups
            .into_iter()
            .flat_map(|s| split_keywords(&s))
            .collect();
        let exclude_keywords = cfg
            .exclude_keywords
            .into_iter()
            .flat_map(|s| split_keywords(&s))
            .collect();

        Ok(Self {
            id: if cfg.id.trim().is_empty() {
                cfg.site.id().into()
            } else {
                cfg.id.trim().to_owned()
            },
            site: cfg.site,
            base_url,
            explicit_search_template: None,
            custom_rss_url: custom_rss,
            subgroups,
            exclude_keywords,
            nyaa_category,
            nyaa_filter,
            http,
            rss_cache: Mutex::new(HashMap::new()),
        })
    }

    /// Build the passive feed URL for the configured site preset (or `custom_rss_url`).
    pub fn build_feed_url(&self) -> String {
        if !self.custom_rss_url.is_empty() {
            return self.custom_rss_url.clone();
        }
        match self.site {
            AnimeSite::Mikan => format!("{}/RSS/Classic", self.base_url),
            AnimeSite::Nyaa => format!(
                "{}/?page=rss&c={}&f={}",
                self.base_url,
                urlencoding::encode(&self.nyaa_category),
                urlencoding::encode(&self.nyaa_filter)
            ),
            AnimeSite::Dmhy => format!("{}/topics/rss/rss.xml", self.base_url),
        }
    }

    /// Build the active search URL for the configured site preset (or `{query}` template).
    pub fn build_search_url(&self, query: &str) -> String {
        let q = query.trim();
        if let Some(ref tpl) = self.explicit_search_template {
            return tpl.replace("{query}", &urlencoding::encode(q));
        }
        if q.is_empty() {
            return self.build_feed_url();
        }
        match self.site {
            AnimeSite::Mikan => {
                format!(
                    "{}/RSS/Search?searchstr={}",
                    self.base_url,
                    urlencoding::encode(q)
                )
            }
            AnimeSite::Nyaa => format!(
                "{}/?page=rss&q={}&c={}&f={}",
                self.base_url,
                urlencoding::encode(q),
                urlencoding::encode(&self.nyaa_category),
                urlencoding::encode(&self.nyaa_filter)
            ),
            AnimeSite::Dmhy => format!(
                "{}/topics/rss/rss.xml?keyword={}",
                self.base_url,
                urlencoding::encode(q)
            ),
        }
    }

    fn matches_filter(&self, title: &str, author: &str) -> bool {
        if self.subgroups.is_empty() && self.exclude_keywords.is_empty() {
            return true;
        }
        let haystack = format!("{title} {author}").to_ascii_lowercase();
        if !self.subgroups.is_empty() && !self.subgroups.iter().any(|kw| haystack.contains(kw)) {
            return false;
        }
        !self.exclude_keywords.iter().any(|ex| haystack.contains(ex))
    }

    async fn fetch_and_parse_rss(
        &self,
        target_url: &str,
        limit: usize,
    ) -> Result<(usize, Vec<SourceItem>)> {
        let cached = self
            .rss_cache
            .lock()
            .ok()
            .and_then(|m| m.get(target_url).cloned());

        let mut req = self
            .http
            .get(target_url)
            .header("User-Agent", "Hexgate-AnimeBT/1.0")
            .header(
                "Accept",
                "application/rss+xml, application/xml, text/xml;q=0.9, */*;q=0.8",
            );
        if let Some(ref c) = cached {
            if !c.etag.is_empty() {
                req = req.header("If-None-Match", &c.etag);
            }
            if !c.last_modified.is_empty() {
                req = req.header("If-Modified-Since", &c.last_modified);
            }
        }

        let resp = req.send().await.map_err(|e| {
            HexError::Network(format!("请求 {} RSS 失败: {e}", self.site.display_name()))
        })?;
        let status = resp.status().as_u16();
        if status == 304
            && let Some(c) = cached
        {
            let mut items = c.items;
            if limit > 0 && items.len() > limit {
                items.truncate(limit);
            }
            return Ok((c.raw_count, items));
        }
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!("站点拒绝访问: HTTP {status}")));
        }
        if status == 429 {
            return Err(HexError::RateLimited("触发站点限流: HTTP 429".into()));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!("站点返回 HTTP {status}")));
        }

        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_owned();
        let last_modified = resp
            .headers()
            .get("last-modified")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_owned();

        let xml = resp
            .text()
            .await
            .map_err(|e| HexError::Network(format!("读取 RSS 内容失败: {e}")))?;

        let raw_items = parse_anime_rss_items_with_author(&xml, self.site)?;
        let raw_count = raw_items.len();
        let filtered: Vec<SourceItem> = raw_items
            .into_iter()
            .filter(|(it, author)| self.matches_filter(&it.title, author))
            .map(|(it, _)| it)
            .collect();

        if (!etag.is_empty() || !last_modified.is_empty())
            && let Ok(mut map) = self.rss_cache.lock()
        {
            if map.len() >= 64 && !map.contains_key(target_url) {
                map.clear();
            }
            map.insert(
                target_url.to_owned(),
                CachedRssFeed {
                    etag,
                    last_modified,
                    raw_count,
                    items: filtered.clone(),
                },
            );
        }

        let mut out = filtered;
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok((raw_count, out))
    }

    /// Download and validate a `.torrent` payload (or return magnet directly including 3xx -> `magnet:?`).
    pub async fn fetch_torrent_payload(&self, download_url: &str) -> Result<SourcePayload> {
        let dl_url = download_url.trim();
        if dl_url.is_empty() {
            return Err(HexError::InvalidInput("download_url 不能为空".into()));
        }
        if dl_url.to_ascii_lowercase().starts_with("magnet:?") {
            return Ok(SourcePayload {
                kind: "magnet".into(),
                info_hash: extract_magnet_info_hash(dl_url).unwrap_or_default(),
                magnet: dl_url.to_owned(),
                ..Default::default()
            });
        }
        let mut cur_url = dl_url.to_owned();
        for hop in 0..=10 {
            let resp = self
                .http
                .get(&cur_url)
                .header("User-Agent", "Hexgate-AnimeBT/1.0")
                .send()
                .await
                .map_err(|e| HexError::Network(format!("下载种子失败: {e}")))?;
            let status = resp.status().as_u16();
            if (300..400).contains(&status) {
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .trim();
                if loc.to_ascii_lowercase().starts_with("magnet:?") {
                    return Ok(SourcePayload {
                        kind: "magnet".into(),
                        info_hash: extract_magnet_info_hash(loc).unwrap_or_default(),
                        magnet: loc.to_owned(),
                        ..Default::default()
                    });
                }
                if hop >= 10 || loc.is_empty() {
                    return Err(HexError::upstream(format!(
                        "下载种子遇到未处理重定向 HTTP {status}"
                    )));
                }
                cur_url = reqwest::Url::parse(&cur_url)
                    .and_then(|b| b.join(loc))
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| loc.to_owned());
                continue;
            }
            if status == 401 || status == 403 {
                return Err(HexError::Auth(format!("站点拒绝下载种子: HTTP {status}")));
            }
            if status == 429 {
                return Err(HexError::RateLimited("触发站点限流: HTTP 429".into()));
            }
            if status >= 400 {
                return Err(HexError::upstream(format!("下载种子失败: HTTP {status}")));
            }
            let raw = resp
                .bytes()
                .await
                .map_err(|e| HexError::Network(format!("读取种子内容失败: {e}")))?;
            if raw.len() > MAX_TORRENT_BYTES {
                return Err(HexError::InvalidInput("种子文件超过 8 MiB 安全上限".into()));
            }
            let meta = parse_torrent_metadata(&raw).map_err(|e| {
                HexError::Parse(format!("种子 Bencode 校验失败（可能返回了验证页）: {e}"))
            })?;
            return Ok(SourcePayload {
                kind: "torrent".into(),
                payload_b64: base64::engine::general_purpose::STANDARD.encode(&raw),
                info_hash: meta.info_hash,
                file_name: meta.name,
                size_bytes: meta.total_size,
                ..Default::default()
            });
        }
        Err(HexError::Network("stopped after 10 redirects".into()))
    }
}

fn build_anime_http(
    timeout_secs: u64,
    proxy_url: Option<&str>,
    insecure_tls: bool,
) -> Result<reqwest::Client> {
    // Disable automatic redirect following so we intercept 3xx -> magnet:? cleanly in fetch_torrent_payload
    // while normal RSS GETs rarely redirect; use custom redirect policy that stops on magnet:.
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.url().scheme().eq_ignore_ascii_case("magnet") {
            attempt.stop()
        } else if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    });
    let mut builder = reqwest::Client::builder()
        .redirect(policy)
        .timeout(Duration::from_secs(timeout_secs.max(5)))
        .user_agent("Hexgate-AnimeBT/1.0");
    if insecure_tls {
        builder = builder.danger_accept_invalid_certs(true);
    }
    if let Some(p) = proxy_url {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            match trimmed.to_ascii_lowercase().as_str() {
                "direct" | "none" | "off" => builder = builder.no_proxy(),
                _ => {
                    let proxy = reqwest::Proxy::all(trimmed).map_err(|e| {
                        HexError::InvalidInput(format!("无效代理地址 {trimmed:?}: {e}"))
                    })?;
                    builder = builder.proxy(proxy);
                }
            }
        }
    }
    builder
        .build()
        .map_err(|e| HexError::Network(e.to_string()))
}

fn split_keywords(raw: &str) -> Vec<String> {
    raw.replace(['，', '、', '\n', '\r', ';', '；'], ",")
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse human-readable size strings used by Nyaa (`"1.4 GiB"`, `"512.0 MiB"`, `"850 MB"`).
pub fn parse_anime_human_size(raw: &str) -> i64 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    let mut num_end = 0usize;
    let mut dot_seen = false;
    for (i, b) in s.bytes().enumerate() {
        if b.is_ascii_digit() {
            num_end = i + 1;
        } else if b == b'.' && !dot_seen && i > 0 {
            dot_seen = true;
            num_end = i + 1;
        } else {
            break;
        }
    }
    if num_end == 0 || s.as_bytes()[num_end - 1] == b'.' {
        return 0;
    }
    let Ok(val) = s[..num_end].parse::<f64>() else {
        return 0;
    };
    if val <= 0.0 {
        return 0;
    }
    let mult: f64 = match s[num_end..].trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kib" => 1024.0,
        "kb" => 1000.0,
        "mib" => 1024.0 * 1024.0,
        "mb" => 1000.0 * 1000.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "gb" => 1000.0 * 1000.0 * 1000.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "tb" => 1000.0 * 1000.0 * 1000.0 * 1000.0,
        _ => return 0,
    };
    (val * mult).round() as i64
}

fn parse_flexible_pubdate(raw: &str) -> i64 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return dt.timestamp();
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.timestamp();
    }
    if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S %z") {
        return dt.timestamp();
    }
    if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%:z") {
        return dt.timestamp();
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Utc.from_utc_datetime(&ndt).timestamp();
        }
    }
    0
}

/// Parse Mikan / Nyaa / DMHY RSS XML into rich `SourceItem`s, extracting Mikan `<torrent>`
/// and Nyaa `<nyaa:seeders>/<nyaa:leechers>/<nyaa:infoHash>/<nyaa:size>/<nyaa:categoryId>`,
/// and marking all public anime BT items with `download_factor = Some(0.0)` & `hit_and_run = Some(false)`.
pub fn parse_anime_rss_items(xml: &str, site: AnimeSite) -> Result<Vec<SourceItem>> {
    Ok(parse_anime_rss_items_with_author(xml, site)?
        .into_iter()
        .map(|(it, _)| it)
        .collect())
}

fn parse_anime_rss_items_with_author(
    xml: &str,
    site: AnimeSite,
) -> Result<Vec<(SourceItem, String)>> {
    let mut reader = Reader::from_str(xml);

    let mut out = Vec::new();
    let mut saw_feed_root = false;
    let mut in_item = false;
    let mut in_torrent = false;
    let mut cur_tag = String::new();

    let mut title = String::new();
    let mut guid = String::new();
    let mut link = String::new();
    let mut author = String::new();
    let mut pub_date = String::new();
    let mut cur_category = String::new();
    let mut categories: Vec<String> = Vec::new();
    let mut enclosures: Vec<(String, i64, String)> = Vec::new();
    let mut torrent_link = String::new();
    let mut torrent_len_str = String::new();
    let mut torrent_pubdate = String::new();
    let mut nyaa_seeders = String::new();
    let mut nyaa_leechers = String::new();
    let mut nyaa_infohash = String::new();
    let mut nyaa_cat_id = String::new();
    let mut nyaa_cat = String::new();
    let mut nyaa_size = String::new();

    let mut buf = Vec::new();
    loop {
        let text_chunk: Option<String> = match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let raw_name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local_name = raw_name.rsplit(':').next().unwrap_or(&raw_name);
                if matches!(local_name, "rss" | "feed" | "rdf") {
                    saw_feed_root = true;
                }
                if raw_name == "item" {
                    in_item = true;
                    in_torrent = false;
                    title.clear();
                    guid.clear();
                    link.clear();
                    author.clear();
                    pub_date.clear();
                    cur_category.clear();
                    categories.clear();
                    enclosures.clear();
                    torrent_link.clear();
                    torrent_len_str.clear();
                    torrent_pubdate.clear();
                    nyaa_seeders.clear();
                    nyaa_leechers.clear();
                    nyaa_infohash.clear();
                    nyaa_cat_id.clear();
                    nyaa_cat.clear();
                    nyaa_size.clear();
                } else if in_item {
                    if raw_name == "torrent" {
                        in_torrent = true;
                    } else if raw_name == "enclosure" {
                        enclosures.push(extract_enclosure(&e));
                    } else if raw_name == "category" && !in_torrent {
                        cur_category.clear();
                    }
                    cur_tag = raw_name;
                }
                None
            }
            Ok(Event::Empty(e)) => {
                let raw_name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local_name = raw_name.rsplit(':').next().unwrap_or(&raw_name);
                if matches!(local_name, "rss" | "feed" | "rdf") {
                    saw_feed_root = true;
                }
                if in_item && raw_name == "enclosure" {
                    enclosures.push(extract_enclosure(&e));
                }
                None
            }
            Ok(Event::Text(e)) if in_item => {
                let raw = e.decode().unwrap_or_default();
                Some(
                    quick_xml::escape::unescape(&raw)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| raw.into_owned()),
                )
            }
            Ok(Event::GeneralRef(e)) if in_item => {
                let resolved = match e.resolve_char_ref() {
                    Ok(Some(ch)) => ch.to_string(),
                    _ => match e.decode().unwrap_or_default().as_ref() {
                        "amp" => "&".to_owned(),
                        "lt" => "<".to_owned(),
                        "gt" => ">".to_owned(),
                        "quot" => "\"".to_owned(),
                        "apos" => "'".to_owned(),
                        other => format!("&{other};"),
                    },
                };
                Some(resolved)
            }
            Ok(Event::CData(e)) if in_item => Some(String::from_utf8_lossy(&e).into_owned()),
            Ok(Event::End(e)) => {
                let raw_name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if raw_name == "category" && in_item && !in_torrent {
                    let t = cur_category.trim();
                    if !t.is_empty() {
                        categories.push(t.to_owned());
                    }
                    cur_category.clear();
                } else if raw_name == "torrent" {
                    in_torrent = false;
                } else if raw_name == "item" && in_item {
                    in_item = false;
                    let title_trim = title.trim().to_owned();
                    let mut dl_url = String::new();
                    let mut size_bytes: i64 = 0;

                    for (u, len, ty) in &enclosures {
                        if *len > 0 && size_bytes == 0 {
                            size_bytes = *len;
                        }
                        if !u.is_empty() {
                            let ul = u.to_ascii_lowercase();
                            if ty.contains("bittorrent")
                                || ul.starts_with("magnet:?")
                                || ul.contains(".torrent")
                            {
                                dl_url = u.clone();
                                break;
                            }
                            if dl_url.is_empty() {
                                dl_url = u.clone();
                            }
                        }
                    }
                    if dl_url.is_empty() {
                        if site == AnimeSite::Nyaa {
                            dl_url = link.trim().to_owned();
                        } else if !torrent_link.trim().is_empty() {
                            dl_url = torrent_link.trim().to_owned();
                        } else {
                            dl_url = link.trim().to_owned();
                        }
                    }

                    if !title_trim.is_empty() && !dl_url.is_empty() {
                        let torrent_len = torrent_len_str.trim().parse::<i64>().unwrap_or(0).max(0);
                        if size_bytes <= 0 && torrent_len > 0 {
                            size_bytes = torrent_len;
                        }
                        if size_bytes <= 0 && !nyaa_size.trim().is_empty() {
                            size_bytes = parse_anime_human_size(&nyaa_size);
                        }

                        let guid_trim = guid.trim();
                        let link_trim = link.trim();
                        let guid_is_http = guid_trim.to_ascii_lowercase().starts_with("http");
                        let detail_url = if site == AnimeSite::Nyaa && guid_is_http {
                            guid_trim.to_owned()
                        } else if !link_trim.is_empty() && link_trim != dl_url {
                            link_trim.to_owned()
                        } else if guid_is_http {
                            guid_trim.to_owned()
                        } else {
                            String::new()
                        };

                        let source_kind = if dl_url.to_ascii_lowercase().starts_with("magnet:?") {
                            "magnet"
                        } else {
                            "torrent"
                        };
                        let mut info_hash = nyaa_infohash.trim().to_ascii_lowercase();
                        if info_hash.is_empty() && source_kind == "magnet" {
                            info_hash = extract_magnet_info_hash(&dl_url).unwrap_or_default();
                        }
                        if info_hash.is_empty()
                            && site == AnimeSite::Mikan
                            && let Some(c) = re_mikan_hash().captures(&dl_url)
                        {
                            info_hash = c[1].to_ascii_lowercase();
                        }

                        let seeders = nyaa_seeders.trim().parse::<i32>().ok().filter(|&v| v >= 0);
                        let leechers = nyaa_leechers.trim().parse::<i32>().ok().filter(|&v| v >= 0);
                        let mut published_at = parse_flexible_pubdate(&pub_date);
                        if published_at == 0 && !torrent_pubdate.is_empty() {
                            published_at = parse_flexible_pubdate(&torrent_pubdate);
                        }

                        let external_id = if !guid_trim.is_empty() {
                            guid_trim.to_owned()
                        } else if !info_hash.is_empty() {
                            info_hash.clone()
                        } else {
                            let mut h = Sha256::new();
                            h.update(format!("{}|{}|{}", site.id(), dl_url, title_trim).as_bytes());
                            format!("{}-{}", site.id(), hex::encode(&h.finalize()[..8]))
                        };

                        let author_trim = author.trim().to_owned();
                        let subtitle = if !author_trim.is_empty() {
                            author_trim.clone()
                        } else {
                            nyaa_cat.trim().to_owned()
                        };

                        let category = infer_anime_category(site, &nyaa_cat_id, &categories);

                        out.push((
                            SourceItem {
                                external_id,
                                source_kind: source_kind.into(),
                                provider: site.id().into(),
                                category,
                                title: title_trim,
                                subtitle,
                                detail_url,
                                download_url: dl_url,
                                info_hash,
                                size_bytes,
                                seeders,
                                leechers,
                                published_at,
                                download_factor: Some(0.0),
                                hit_and_run: Some(false),
                                ..Default::default()
                            },
                            author_trim,
                        ));
                    }
                }
                cur_tag.clear();
                None
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(HexError::Parse(format!("rss xml parse: {e}"))),
            _ => None,
        };

        if let Some(txt) = text_chunk {
            if in_torrent {
                match cur_tag.as_str() {
                    "link" => torrent_link.push_str(&txt),
                    "contentlength" => torrent_len_str.push_str(&txt),
                    "pubdate" => torrent_pubdate.push_str(&txt),
                    _ => {}
                }
            } else {
                match cur_tag.as_str() {
                    "title" => title.push_str(&txt),
                    "guid" => guid.push_str(&txt),
                    "link" => link.push_str(&txt),
                    "author" => author.push_str(&txt),
                    "pubdate" => pub_date.push_str(&txt),
                    "category" => cur_category.push_str(&txt),
                    "nyaa:seeders" | "seeders" => nyaa_seeders.push_str(&txt),
                    "nyaa:leechers" | "leechers" => nyaa_leechers.push_str(&txt),
                    "nyaa:infohash" | "infohash" => nyaa_infohash.push_str(&txt),
                    "nyaa:categoryid" | "categoryid" => nyaa_cat_id.push_str(&txt),
                    "nyaa:category" => nyaa_cat.push_str(&txt),
                    "nyaa:size" => nyaa_size.push_str(&txt),
                    _ => {}
                }
            }
        }
        buf.clear();
    }
    if !saw_feed_root {
        return Err(HexError::Parse(
            "rss xml parse: missing <rss>/<feed>/<rdf> root element".into(),
        ));
    }
    Ok(out)
}

fn extract_enclosure(e: &quick_xml::events::BytesStart<'_>) -> (String, i64, String) {
    let mut url = String::new();
    let mut len: i64 = 0;
    let mut ty = String::new();
    for attr in e.attributes().flatten() {
        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
        let v = attr
            .unescape_value()
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
        match k.as_str() {
            "url" => url = v.trim().to_owned(),
            "length" => len = v.trim().parse::<i64>().unwrap_or(0),
            "type" => ty = v.trim().to_ascii_lowercase(),
            _ => {}
        }
    }
    (url, len, ty)
}

fn infer_anime_category(site: AnimeSite, nyaa_cat_id: &str, categories: &[String]) -> String {
    if site == AnimeSite::Nyaa {
        let cid = nyaa_cat_id.trim();
        if cid.starts_with("1_") {
            return "anime".into();
        }
        if cid.starts_with("4_") {
            return "tv".into();
        }
        if !cid.is_empty() {
            return "other".into();
        }
    }
    for c in categories {
        let cl = c.trim().to_ascii_lowercase();
        if cl.contains("日劇") || cl.contains("日剧") || cl.contains("特攝") || cl.contains("特摄")
        {
            return "tv".into();
        }
    }
    "anime".into()
}

/// Backwards-compatible RSS parser returning `CandidateInput` (now preserving Nyaa/Mikan metadata,
/// and setting `download_factor = Some(0.0)` and `hit_and_run = Some(false)` for anime feeds).
pub fn parse_rss_items(xml: &str, source_kind: &str) -> Result<Vec<CandidateInput>> {
    let site = if xml.contains("nyaa.si") || xml.contains("nyaa:") {
        AnimeSite::Nyaa
    } else if xml.contains("dmhy") {
        AnimeSite::Dmhy
    } else {
        AnimeSite::Mikan
    };
    let items = parse_anime_rss_items(xml, site)?;
    Ok(items
        .into_iter()
        .map(|it| CandidateInput {
            fingerprint: make_fingerprint(source_kind, &it.download_url),
            source_instance_id: String::new(),
            source_kind: source_kind.to_owned(),
            provider: it.provider,
            category: it.category,
            external_id: it.external_id,
            title: it.title,
            subtitle: it.subtitle,
            download_url: it.download_url,
            receive_code: String::new(),
            info_hash: it.info_hash,
            size_bytes: it.size_bytes,
            seeders: it.seeders,
            hit_and_run: if source_kind == "anime" {
                Some(false)
            } else {
                it.hit_and_run
            },
            download_factor: if source_kind == "anime" {
                Some(0.0)
            } else {
                it.download_factor
            },
            ..Default::default()
        })
        .collect())
}

#[async_trait]
impl ResourceSource for AnimeRssSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "anime"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<CandidateInput>> {
        let resp = self.search_rich(query).await?;
        Ok(resp
            .items
            .into_iter()
            .map(|it| {
                let mut cand = it.into_candidate_input_for(&self.id, "torrent");
                cand.download_factor = Some(0.0);
                cand.hit_and_run = Some(false);
                cand
            })
            .collect())
    }

    async fn search_rich(&self, query: &SearchQuery) -> Result<SourceItemsResponse> {
        let url = self.build_search_url(&query.keyword);
        let (_, items) = self.fetch_and_parse_rss(&url, 40).await?;
        Ok(SourceItemsResponse {
            items,
            warnings: Vec::new(),
        })
    }

    async fn fetch_feed(&self, since_unix: i64, limit: usize) -> Result<SourceItemsResponse> {
        let lim = if limit == 0 { 50 } else { limit };
        let (_, mut items) = self
            .fetch_and_parse_rss(&self.build_feed_url(), lim)
            .await?;
        if since_unix > 0 {
            items.retain(|it| it.published_at == 0 || it.published_at >= since_unix);
        }
        Ok(SourceItemsResponse {
            items,
            warnings: Vec::new(),
        })
    }

    async fn diagnose(&self) -> Result<SourceDiagnoseResult> {
        let start = Instant::now();
        let target_url = self.build_feed_url();
        match self.fetch_and_parse_rss(&target_url, 10).await {
            Ok((raw_count, items)) => Ok(SourceDiagnoseResult {
                ok: true,
                latency_ms: start.elapsed().as_millis() as i64,
                message: format!(
                    "{} 连通正常，拉取 {} 条，过滤后 {} 条",
                    self.site.display_name(),
                    raw_count,
                    items.len()
                ),
                sample_count: items.len(),
                checks: vec![
                    DiagnoseCheck {
                        name: "site".into(),
                        ok: true,
                        message: format!("{} · {target_url}", self.site.display_name()),
                    },
                    DiagnoseCheck {
                        name: "rss_fetch".into(),
                        ok: true,
                        message: format!("原始 {raw_count} 条，匹配过滤规则 {} 条", items.len()),
                    },
                ],
            }),
            Err(e) => Ok(SourceDiagnoseResult {
                ok: false,
                latency_ms: start.elapsed().as_millis() as i64,
                message: format!("{} 连通失败: {e}", self.site.display_name()),
                sample_count: 0,
                checks: vec![DiagnoseCheck {
                    name: "rss_fetch".into(),
                    ok: false,
                    message: e.to_string(),
                }],
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_urls_for_mikan_nyaa_dmhy_without_query_placeholder() {
        let mikan = AnimeRssSource::from_config(AnimeRssConfig {
            id: "m1".into(),
            site: AnimeSite::Mikan,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mikan.build_feed_url(), "https://mikanani.me/RSS/Classic");
        assert_eq!(
            mikan.build_search_url("葬送的芙莉莲"),
            "https://mikanani.me/RSS/Search?searchstr=%E8%91%AC%E9%80%81%E7%9A%84%E8%8A%99%E8%8E%89%E8%8E%B2"
        );

        let nyaa = AnimeRssSource::from_config(AnimeRssConfig {
            id: "n1".into(),
            site: AnimeSite::Nyaa,
            nyaa_category: "1_2".into(),
            nyaa_filter: "2".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(nyaa.build_feed_url(), "https://nyaa.si/?page=rss&c=1_2&f=2");
        assert_eq!(
            nyaa.build_search_url("Frieren"),
            "https://nyaa.si/?page=rss&q=Frieren&c=1_2&f=2"
        );

        let dmhy = AnimeRssSource::from_config(AnimeRssConfig {
            id: "d1".into(),
            site: AnimeSite::Dmhy,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dmhy.build_feed_url(),
            "https://share.dmhy.org/topics/rss/rss.xml"
        );
        assert_eq!(
            dmhy.build_search_url("Frieren"),
            "https://share.dmhy.org/topics/rss/rss.xml?keyword=Frieren"
        );

        // Bare mirror URL via backwards-compatible new() without {query}
        let mirror = AnimeRssSource::new("m2", "https://mikanime.tv");
        assert_eq!(
            mirror.build_search_url("test"),
            "https://mikanime.tv/RSS/Search?searchstr=test"
        );
    }

    #[test]
    fn parses_mikan_torrent_block_and_nyaa_namespace_attrs() {
        let mikan_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0"><channel>
          <item>
            <title>[ANi] Frieren - 12 [1080P][CHT].mp4</title>
            <link>https://mikanani.me/Home/Episode/0123456789abcdef0123456789abcdef01234567</link>
            <torrent xmlns="https://mikanani.me/0.1/">
              <link>https://mikanani.me/Download/20250101/0123456789abcdef0123456789abcdef01234567.torrent</link>
              <contentLength>524288000</contentLength>
              <pubDate>2025-01-01T12:00:00</pubDate>
            </torrent>
          </item>
        </channel></rss>"#;
        let items = parse_anime_rss_items(mikan_xml, AnimeSite::Mikan).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].size_bytes, 524_288_000);
        assert_eq!(
            items[0].info_hash,
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(items[0].download_factor, Some(0.0));
        assert_eq!(items[0].hit_and_run, Some(false));

        let nyaa_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel>
          <item>
            <title>[LoliHouse] Frieren - 01 [WebRip 1080p]</title>
            <link>https://nyaa.si/download/12345.torrent</link>
            <guid isPermaLink="true">https://nyaa.si/view/12345</guid>
            <nyaa:seeders>312</nyaa:seeders>
            <nyaa:leechers>25</nyaa:leechers>
            <nyaa:infoHash>abcdef0123456789abcdef0123456789abcdef01</nyaa:infoHash>
            <nyaa:categoryId>1_2</nyaa:categoryId>
            <nyaa:category>Anime - English-translated</nyaa:category>
            <nyaa:size>1.5 GiB</nyaa:size>
          </item>
        </channel></rss>"#;
        let nyaa_items = parse_anime_rss_items(nyaa_xml, AnimeSite::Nyaa).unwrap();
        assert_eq!(nyaa_items.len(), 1);
        assert_eq!(nyaa_items[0].seeders, Some(312));
        assert_eq!(nyaa_items[0].leechers, Some(25));
        assert_eq!(nyaa_items[0].category, "anime");
        assert_eq!(nyaa_items[0].size_bytes, 1_610_612_736);
        assert_eq!(nyaa_items[0].download_factor, Some(0.0));
        assert_eq!(nyaa_items[0].hit_and_run, Some(false));
    }

    #[test]
    fn anime_rss_unescapes_xml_entities_in_text_and_enclosure_url() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0"><channel>
          <item>
            <title>Tom &amp; Jerry - 01 [1080p]</title>
            <link>https://example.org/view?id=10&amp;passkey=secret123</link>
            <enclosure url="https://example.org/dl.torrent?id=10&amp;passkey=secret123" length="123456" type="application/x-bittorrent" />
          </item>
        </channel></rss>"#;
        let items = parse_anime_rss_items(xml, AnimeSite::Mikan).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Tom & Jerry - 01 [1080p]");
        assert_eq!(
            items[0].download_url,
            "https://example.org/dl.torrent?id=10&passkey=secret123"
        );
        assert_eq!(
            items[0].detail_url,
            "https://example.org/view?id=10&passkey=secret123"
        );
    }

    #[test]
    fn anime_rss_rejects_html_error_pages_and_parses_dmhy_cdata_author_and_category() {
        // 1. HTML error / challenge page (HTTP 200) must fail with Parse error
        let html_err =
            "<html><head><title>Just a moment...</title></head><body>Blocked</body></html>";
        assert!(matches!(
            parse_anime_rss_items(html_err, AnimeSite::Dmhy),
            Err(HexError::Parse(_))
        ));
        assert!(matches!(
            parse_anime_rss_items("plain text error", AnimeSite::Mikan),
            Err(HexError::Parse(_))
        ));

        // 2. DMHY CDATA in <author>, <category>, <guid>, <pubDate>, and split entity in <category>
        let dmhy_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0"><channel>
          <item>
            <title><![CDATA[[LoliHouse] 葬送的芙莉莲 - 01]]></title>
            <link><![CDATA[https://share.dmhy.org/topics/view/12345.html]]></link>
            <author><![CDATA[LoliHouse]]></author>
            <category><![CDATA[特攝]]>&amp;日劇</category>
            <guid><![CDATA[dmhy-guid-12345]]></guid>
            <pubDate><![CDATA[2025-03-01T12:00:00Z]]></pubDate>
            <enclosure url="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567" type="application/x-bittorrent" />
          </item>
        </channel></rss>"#;
        let items = parse_anime_rss_items(dmhy_xml, AnimeSite::Dmhy).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].subtitle, "LoliHouse");
        assert_eq!(items[0].category, "tv");
        assert_eq!(items[0].external_id, "dmhy-guid-12345");
        assert!(items[0].published_at > 0);
    }

    #[tokio::test]
    async fn anime_subgroups_and_exclude_keywords_do_not_match_nyaa_category_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let nyaa_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel>
          <item>
            <title>[SubsPlease] Frieren - 01 (1080p).mkv</title>
            <link>https://nyaa.si/download/99.torrent</link>
            <guid isPermaLink="true">https://nyaa.si/view/99</guid>
            <nyaa:categoryId>1_4</nyaa:categoryId>
            <nyaa:category>Anime - Raw</nyaa:category>
          </item>
        </channel></rss>"#;

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    nyaa_xml.len(),
                    nyaa_xml
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        // exclude_keywords=["raw"] must NOT exclude item whose title has no "raw" even though nyaa:category is "Anime - Raw"
        let src_ex = AnimeRssSource::from_config(AnimeRssConfig {
            id: "nyaa-ex".into(),
            site: AnimeSite::Nyaa,
            base_url: format!("http://{addr}"),
            exclude_keywords: vec!["raw".into()],
            ..Default::default()
        })
        .unwrap();
        let res_ex = src_ex.fetch_feed(0, 10).await.unwrap();
        assert_eq!(res_ex.items.len(), 1);
        assert_eq!(res_ex.items[0].subtitle, "Anime - Raw");

        // subgroups=["raw"] must NOT false-match nyaa:category="Anime - Raw"
        let src_sg = AnimeRssSource::from_config(AnimeRssConfig {
            id: "nyaa-sg".into(),
            site: AnimeSite::Nyaa,
            base_url: format!("http://{addr}"),
            subgroups: vec!["raw".into()],
            ..Default::default()
        })
        .unwrap();
        let res_sg = src_sg.fetch_feed(0, 10).await.unwrap();
        assert!(
            res_sg.items.is_empty(),
            "subgroups must match strictly against title + author, not nyaa:category"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn anime_search_preserves_torrent_source_kind_published_at_and_routes_without_torrent_ext()
     {
        use hexgate_subscription::{
            DeliveryCapabilities, DeliveryRoute, ResourceLinkKind, classify_resource_link,
            effective_delivery_order, route_candidate_input,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let custom_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0"><channel>
          <item>
            <title>[LoliHouse] Frieren - 01 [WebRip 1080p]</title>
            <link>https://custom-anime.example.com/download?id=98765</link>
            <guid>custom-anime-98765</guid>
            <pubDate>Sat, 01 Mar 2025 12:00:00 +0000</pubDate>
          </item>
        </channel></rss>"#;

        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    custom_xml.len(),
                    custom_xml
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let src = AnimeRssSource::from_config(AnimeRssConfig {
            id: "custom-anime-1".into(),
            site: AnimeSite::Mikan,
            base_url: format!("http://{addr}"),
            ..Default::default()
        })
        .unwrap();

        let cands = src
            .search(&SearchQuery {
                keyword: "Frieren".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(cands.len(), 1);
        let cand = &cands[0];
        assert_eq!(cand.source_instance_id, "custom-anime-1");
        assert_eq!(cand.source_kind, "torrent");
        assert_eq!(cand.download_factor, Some(0.0));
        assert_eq!(cand.hit_and_run, Some(false));
        assert!(
            cand.published_at.starts_with("2025-03-01T12:00:00"),
            "expected RFC3339 published_at, got: {}",
            cand.published_at
        );

        // Non-.torrent HTTP URL MUST classify as Torrent (not OtherHttps) and route to PtUpload
        assert_eq!(
            classify_resource_link(&cand.download_url, &cand.source_kind),
            ResourceLinkKind::Torrent
        );
        let caps = DeliveryCapabilities {
            has_downloader: true,
            ..Default::default()
        };
        let order = effective_delivery_order(&[], &[]);
        let (route, _) = route_candidate_input(cand, &order, &caps, "anime");
        assert_eq!(
            route,
            DeliveryRoute::PtUpload {
                download_url: "https://custom-anime.example.com/download?id=98765".into(),
            }
        );

        srv.abort();
    }
}
