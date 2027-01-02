//! Complete PT site engine:
//! - Full Torznab XML (`<torznab:attr>` seeders/peers/size/downloadvolumefactor/hitandrun/imdbid/category)
//! - NexusPHP HTML search/feed/detail engine (IMDb/Douban/Title `search_area`, Free/50%/30% badges, tri-state H&R, passkey)
//! - M-Team official API engine (`/api/torrent/search`, `/api/torrent/detail`, `/api/torrent/genDlToken`)
//! - RSS auto-discovery from `/usercp.php` & `/getrss.php` + ETag/304 conditional cache + detail lazy hydration
//! - Mandatory announcement auto-confirm (non-CAPTCHA preset/jQuery/fetch/form/link)
//! - Secure `.torrent` binary fetch (same-origin cookie protection + Bencode validation)
//! - Low-frequency keepalive & optional check-in engine (`PtKeepaliveEngine`) with M-Team `manual_only` guardrail.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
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
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::bencode::{MAX_TORRENT_BYTES, extract_magnet_info_hash, parse_torrent_metadata};
use crate::ptadapter::{
    self, AdapterCredentials, AdapterItem, AdapterPackage, ExecutionInput, RuntimeOptions,
};
use crate::ptcatalog::{
    AUTH_API_KEY, AUTH_COOKIE, DRIVER_CUSTOM_SCRIPT, DRIVER_MTEAM_API, DRIVER_NEXUSPHP,
    DRIVER_TORZNAB, KEEPALIVE_MODE_MANUAL_ONLY, SitePreset, load_site_config,
};
use crate::{
    DiagnoseCheck, ResourceSource, SearchQuery, SourceActionResponse, SourceDiagnoseResult,
    SourceItem, SourceItemsResponse, SourcePayload, configure_http_client,
};

/// Structured result for PT RSS discovery (`discover_rss` / `discover_passkey` actions),
/// aligned with Go `internal/server/pt_rss_autofill.go`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtRssDiscoverResult {
    pub supported: bool,
    pub auto_rss_disabled: bool,
    pub passkey: String,
    pub auto_rss_url: String,
    pub custom_rss_url: String,
    pub effective_rss_url: String,
    pub feed_channel: String,
    pub discovered: bool,
    pub message: String,
}

/// Normalized PT RSS/Atom feed item parsed by [`parse_pt_rss_xml`] and [`fetch_pt_rss_feed`],
/// supporting RSS 2.0, Atom 1.0, NexusPHP, and M-Team/Torznab feeds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PtRssFeedItem {
    pub site_id: String,
    pub site_name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subtitle: String,
    pub guid: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub torrent_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub magnet: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub info_hash: String,
    pub size_bytes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeders: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leechers: Option<i32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pub_date: String,
    pub published_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_factor: Option<f64>,
    #[serde(default)]
    pub is_freeleech: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hit_and_run: Option<bool>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub imdb_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub douban_id: String,
}

impl PtRssFeedItem {
    /// Convert this RSS feed item into a standard `SourceItem`.
    pub fn into_source_item(self) -> SourceItem {
        let download_url = if !self.torrent_url.is_empty() {
            self.torrent_url
        } else {
            self.magnet.clone()
        };
        let source_kind = if download_url.to_ascii_lowercase().starts_with("magnet:?") {
            "magnet"
        } else {
            "torrent"
        };
        SourceItem {
            external_id: self.guid,
            source_kind: source_kind.into(),
            provider: if self.site_id.is_empty() {
                self.site_name
            } else {
                self.site_id
            },
            category: self.category,
            title: self.title,
            subtitle: self.subtitle,
            detail_url: self.detail_url,
            download_url,
            info_hash: self.info_hash,
            imdb_id: self.imdb_id,
            douban_id: self.douban_id,
            size_bytes: self.size_bytes,
            seeders: self.seeders,
            leechers: self.leechers,
            published_at: self.published_at,
            download_factor: self.download_factor,
            hit_and_run: self.hit_and_run,
            ..Default::default()
        }
    }
}

fn re_rss_magnet() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?i)(magnet:\?xt=urn:btih:[a-z0-9]+[^\s"'<>]*)"#).unwrap())
}

fn re_rss_seeders_hint() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:seeders?|做种(?:数|人数)?|种子数)\s*[:：]?\s*(\d+)").unwrap()
    })
}

fn re_rss_leechers_hint() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:leechers?|下载(?:中|数|人数)?|吸血)\s*[:：]?\s*(\d+)").unwrap()
    })
}

fn redact_rss_url_credentials(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = reqwest::Url::parse(trimmed) else {
        return trimmed.to_owned();
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            let key = k.into_owned();
            let low = key.to_ascii_lowercase();
            if matches!(
                low.as_str(),
                "passkey" | "sign" | "authkey" | "token" | "apikey" | "api_key" | "key" | "secret"
            ) {
                (key, "***".to_owned())
            } else {
                (key, v.into_owned())
            }
        })
        .collect();
    if !pairs.is_empty() {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
    }
    parsed.to_string()
}

fn looks_like_torrent_download_url(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    low.ends_with(".torrent")
        || low.contains(".torrent?")
        || low.contains("download.php")
        || low.contains("download/")
        || low.contains("passkey=")
        || low.contains("gendltoken")
        || low.contains("action=download")
}

/// Parse RSS 2.0, Atom 1.0, NexusPHP, or M-Team/Torznab XML feeds into normalized [`PtRssFeedItem`]s.
pub fn parse_pt_rss_xml(xml: &str, site_id: &str, site_name: &str) -> Result<Vec<PtRssFeedItem>> {
    let mut reader = Reader::from_str(xml);

    let mut out = Vec::new();
    let mut saw_feed_root = false;
    let mut in_entry = false;
    let mut is_atom = false;
    let mut cur_tag = String::new();

    let mut title = String::new();
    let mut link = String::new();
    let mut alt_link = String::new();
    let mut guid = String::new();
    let mut description = String::new();
    let mut pub_date = String::new();
    let mut category = String::new();
    let mut enclosure_url = String::new();
    let mut enclosure_len: i64 = 0;
    let mut item_size: i64 = 0;
    let mut magnet_tag = String::new();

    let mut seeders: Option<i32> = None;
    let mut leechers: Option<i32> = None;
    let mut peers: Option<i32> = None;
    let mut download_factor: Option<f64> = None;
    let mut hit_and_run: Option<bool> = None;
    let mut imdb_id = String::new();
    let mut info_hash = String::new();
    let mut attr_categories: Vec<String> = Vec::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local_tag = tag.rsplit(':').next().unwrap_or(&tag).to_owned();
                if matches!(local_tag.as_str(), "rss" | "feed" | "rdf") {
                    saw_feed_root = true;
                }
                if local_tag == "item" || local_tag == "entry" {
                    in_entry = true;
                    is_atom = local_tag == "entry";
                    title.clear();
                    link.clear();
                    alt_link.clear();
                    guid.clear();
                    description.clear();
                    pub_date.clear();
                    category.clear();
                    enclosure_url.clear();
                    enclosure_len = 0;
                    item_size = 0;
                    magnet_tag.clear();
                    seeders = None;
                    leechers = None;
                    peers = None;
                    download_factor = None;
                    hit_and_run = None;
                    imdb_id.clear();
                    info_hash.clear();
                    attr_categories.clear();
                } else if in_entry {
                    if local_tag == "enclosure" {
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                            let v = attr
                                .unescape_value()
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(&attr.value).into_owned()
                                });
                            if k == "url" {
                                enclosure_url = v;
                            } else if k == "length" {
                                enclosure_len = v.trim().parse::<i64>().unwrap_or(0);
                            }
                        }
                    } else if is_atom && local_tag == "link" {
                        apply_atom_link(
                            &e,
                            &mut link,
                            &mut alt_link,
                            &mut enclosure_url,
                            &mut enclosure_len,
                        );
                    } else if is_atom && local_tag == "category" && category.is_empty() {
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                            if k == "term" || k == "label" {
                                let v = attr
                                    .unescape_value()
                                    .map(|c| c.trim().to_owned())
                                    .unwrap_or_else(|_| {
                                        String::from_utf8_lossy(&attr.value).trim().to_owned()
                                    });
                                if !v.is_empty() {
                                    category = v;
                                    break;
                                }
                            }
                        }
                    } else if tag == "torznab:attr"
                        || tag == "newznab:attr"
                        || tag == "mt:attr"
                        || local_tag == "attr"
                    {
                        apply_torznab_attr(
                            &e,
                            &mut seeders,
                            &mut leechers,
                            &mut peers,
                            &mut item_size,
                            &mut download_factor,
                            &mut hit_and_run,
                            &mut imdb_id,
                            &mut info_hash,
                            &mut attr_categories,
                        );
                    }
                    cur_tag = local_tag;
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local_tag = tag.rsplit(':').next().unwrap_or(&tag).to_owned();
                if matches!(local_tag.as_str(), "rss" | "feed" | "rdf") {
                    saw_feed_root = true;
                }
                if !in_entry {
                    buf.clear();
                    continue;
                }
                if local_tag == "enclosure" {
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = attr
                            .unescape_value()
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
                        if k == "url" {
                            enclosure_url = v;
                        } else if k == "length" {
                            enclosure_len = v.trim().parse::<i64>().unwrap_or(0);
                        }
                    }
                } else if is_atom && local_tag == "link" {
                    apply_atom_link(
                        &e,
                        &mut link,
                        &mut alt_link,
                        &mut enclosure_url,
                        &mut enclosure_len,
                    );
                } else if is_atom && local_tag == "category" && category.is_empty() {
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        if k == "term" || k == "label" {
                            let v = attr
                                .unescape_value()
                                .map(|c| c.trim().to_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(&attr.value).trim().to_owned()
                                });
                            if !v.is_empty() {
                                category = v;
                                break;
                            }
                        }
                    }
                } else if tag == "torznab:attr"
                    || tag == "newznab:attr"
                    || tag == "mt:attr"
                    || local_tag == "attr"
                {
                    apply_torznab_attr(
                        &e,
                        &mut seeders,
                        &mut leechers,
                        &mut peers,
                        &mut item_size,
                        &mut download_factor,
                        &mut hit_and_run,
                        &mut imdb_id,
                        &mut info_hash,
                        &mut attr_categories,
                    );
                }
            }
            Ok(Event::Text(e)) => {
                if in_entry {
                    let raw = e.decode().unwrap_or_default();
                    let txt = quick_xml::escape::unescape(&raw)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| raw.into_owned());
                    match cur_tag.as_str() {
                        "title" => title.push_str(&txt),
                        "link" if !is_atom => link.push_str(&txt),
                        "guid" | "id" => guid.push_str(&txt),
                        "description" | "summary" | "content" => description.push_str(&txt),
                        "pubdate" | "published" => pub_date.push_str(&txt),
                        "updated" if pub_date.is_empty() => pub_date.push_str(&txt),
                        "category" if category.is_empty() => {
                            let t = txt.trim();
                            if !t.is_empty() {
                                category.push_str(t);
                            }
                        }
                        "size" | "contentlength" => {
                            if let Ok(n) = txt.trim().parse::<i64>()
                                && n > 0
                            {
                                item_size = n;
                            }
                        }
                        "seeders" => {
                            if let Ok(n) = txt.trim().parse::<i32>()
                                && n >= 0
                            {
                                seeders = Some(n);
                            }
                        }
                        "leechers" => {
                            if let Ok(n) = txt.trim().parse::<i32>()
                                && n >= 0
                            {
                                leechers = Some(n);
                            }
                        }
                        "infohash" => {
                            let h = txt.trim().to_ascii_lowercase();
                            if !h.is_empty() {
                                info_hash = h;
                            }
                        }
                        "magneturi" => magnet_tag.push_str(txt.trim()),
                        "discount" if download_factor.is_none() => {
                            download_factor = parse_mteam_discount(&txt);
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_entry {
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
                    match cur_tag.as_str() {
                        "title" => title.push_str(&resolved),
                        "link" if !is_atom => link.push_str(&resolved),
                        "guid" | "id" => guid.push_str(&resolved),
                        "description" | "summary" | "content" => description.push_str(&resolved),
                        "magneturi" => magnet_tag.push_str(&resolved),
                        _ => {}
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_entry {
                    let txt = String::from_utf8_lossy(&e);
                    match cur_tag.as_str() {
                        "title" => title.push_str(&txt),
                        "description" | "summary" | "content" => description.push_str(&txt),
                        "link" if !is_atom => link.push_str(&txt),
                        "magneturi" => magnet_tag.push_str(txt.trim()),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local_tag = tag.rsplit(':').next().unwrap_or(&tag);
                if (local_tag == "item" || local_tag == "entry") && in_entry {
                    in_entry = false;
                    let raw_title = clean_space(&title);
                    let desc_plain = strip_html_plain(&description);
                    let combined = format!("{raw_title} {desc_plain}");

                    // Resolve magnet URI (explicit tag, enclosure/link, or description regex)
                    let mut magnet = String::new();
                    for cand in [&magnet_tag, &enclosure_url, &link] {
                        let t = cand.trim();
                        if t.to_ascii_lowercase().starts_with("magnet:?") {
                            magnet = t.to_owned();
                            break;
                        }
                    }
                    if magnet.is_empty()
                        && let Some(caps) = re_rss_magnet().captures(&description)
                    {
                        magnet = caps[1].trim().to_owned();
                    }

                    // Resolve .torrent URL
                    let torrent_url = if !enclosure_url.trim().is_empty()
                        && !enclosure_url
                            .trim()
                            .to_ascii_lowercase()
                            .starts_with("magnet:?")
                    {
                        enclosure_url.trim().to_owned()
                    } else if !link.trim().is_empty()
                        && !link.trim().to_ascii_lowercase().starts_with("magnet:?")
                        && (magnet.is_empty() || looks_like_torrent_download_url(&link))
                    {
                        link.trim().to_owned()
                    } else {
                        String::new()
                    };

                    if !raw_title.is_empty() && (!torrent_url.is_empty() || !magnet.is_empty()) {
                        let (main_title, subtitle) = split_rss_title_and_subtitle(&raw_title);
                        let mut size_bytes = if item_size > 0 {
                            item_size
                        } else {
                            enclosure_len
                        };
                        if size_bytes <= 0 {
                            size_bytes = parse_human_size(&combined);
                        }
                        if seeders.is_none()
                            && let Some(c) = re_rss_seeders_hint().captures(&combined)
                        {
                            seeders = c[1].parse::<i32>().ok();
                        }
                        if leechers.is_none()
                            && let Some(c) = re_rss_leechers_hint().captures(&combined)
                        {
                            leechers = c[1].parse::<i32>().ok();
                        }
                        let final_leechers = leechers.or_else(|| match (peers, seeders) {
                            (Some(p), Some(s)) if p >= s => Some(p - s),
                            (Some(p), _) => Some(p),
                            _ => None,
                        });
                        if imdb_id.is_empty()
                            && let Some(caps) = re_imdb().captures(&combined)
                        {
                            imdb_id = caps[1].to_ascii_lowercase();
                        }
                        let douban_id = re_douban()
                            .captures(&combined)
                            .map(|c| c[1].to_owned())
                            .unwrap_or_default();
                        if download_factor.is_none() {
                            if re_rss_free_tag().is_match(&combined) {
                                download_factor = Some(0.0);
                            } else if re_rss_half_tag().is_match(&combined) {
                                download_factor = Some(0.5);
                            }
                        }
                        if hit_and_run.is_none() && re_rss_hr_tag().is_match(&combined) {
                            hit_and_run = Some(true);
                        }
                        if info_hash.is_empty() && !magnet.is_empty() {
                            info_hash = extract_magnet_info_hash(&magnet).unwrap_or_default();
                        }

                        let detail_url = if !alt_link.trim().is_empty() {
                            alt_link.trim().to_owned()
                        } else if !link.trim().is_empty() && link.trim() != torrent_url {
                            link.trim().to_owned()
                        } else if guid.trim().starts_with("http") && guid.trim() != torrent_url {
                            guid.trim().to_owned()
                        } else {
                            String::new()
                        };
                        let resolved_guid = if !guid.trim().is_empty() {
                            guid.trim().to_owned()
                        } else {
                            re_torrent_id()
                                .captures(&detail_url)
                                .or_else(|| re_torrent_id().captures(&torrent_url))
                                .map(|c| c[1].to_owned())
                                .unwrap_or_else(|| {
                                    if !torrent_url.is_empty() {
                                        torrent_url.clone()
                                    } else {
                                        magnet.clone()
                                    }
                                })
                        };
                        let final_cat = infer_torznab_category(&category, &attr_categories);
                        let pub_raw = pub_date.trim().to_owned();
                        let published_at = parse_rss_pubdate(&pub_raw);
                        let is_freeleech =
                            download_factor.is_some_and(|f| (f - 0.0).abs() < f64::EPSILON);

                        out.push(PtRssFeedItem {
                            site_id: site_id.trim().to_owned(),
                            site_name: site_name.trim().to_owned(),
                            title: main_title,
                            subtitle,
                            guid: resolved_guid,
                            detail_url,
                            torrent_url,
                            magnet,
                            info_hash: std::mem::take(&mut info_hash),
                            size_bytes,
                            seeders,
                            leechers: final_leechers,
                            pub_date: pub_raw,
                            published_at,
                            category: final_cat,
                            download_factor,
                            is_freeleech,
                            hit_and_run,
                            imdb_id: std::mem::take(&mut imdb_id),
                            douban_id,
                        });
                    }
                }
                cur_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(HexError::Parse(format!("pt rss xml parse: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    if !saw_feed_root {
        return Err(HexError::Parse(
            "pt rss xml parse: missing <rss>/<feed>/<rdf> root element".into(),
        ));
    }
    Ok(out)
}

fn apply_atom_link(
    e: &quick_xml::events::BytesStart<'_>,
    link: &mut String,
    alt_link: &mut String,
    enclosure_url: &mut String,
    enclosure_len: &mut i64,
) {
    let mut rel = String::new();
    let mut href = String::new();
    let mut typ = String::new();
    let mut length = 0i64;
    for attr in e.attributes().flatten() {
        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
        let v = attr
            .unescape_value()
            .map(|c| c.trim().to_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).trim().to_owned());
        match k.as_str() {
            "rel" => rel = v.to_ascii_lowercase(),
            "href" => href = v,
            "type" => typ = v.to_ascii_lowercase(),
            "length" => length = v.parse::<i64>().unwrap_or(0),
            _ => {}
        }
    }
    if href.is_empty() {
        return;
    }
    if rel == "enclosure" || typ.contains("bittorrent") {
        *enclosure_url = href;
        if length > 0 {
            *enclosure_len = length;
        }
    } else if rel == "alternate" || rel.is_empty() {
        if alt_link.is_empty() {
            *alt_link = href.clone();
        }
        if link.is_empty() {
            *link = href;
        }
    }
}

/// Default browser User-Agent used when a PT instance does not configure a custom `user_agent`.
pub const DEFAULT_PT_RSS_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

fn is_same_or_sub_host(target_host: &str, base_host: &str) -> bool {
    let t = target_host.trim().to_ascii_lowercase();
    let b = base_host.trim().to_ascii_lowercase();
    if t.is_empty() || b.is_empty() {
        return false;
    }
    if t == b {
        return true;
    }
    fn strip_www(h: &str) -> &str {
        h.strip_prefix("www.").unwrap_or(h)
    }
    let tb = strip_www(&t);
    let bb = strip_www(&b);
    tb == bb || tb.ends_with(&format!(".{bb}")) || bb.ends_with(&format!(".{tb}"))
}

fn is_cookie_safe_target(target: &reqwest::Url, trusted_base: &reqwest::Url) -> bool {
    if trusted_base.scheme().eq_ignore_ascii_case("https")
        && !target.scheme().eq_ignore_ascii_case("https")
    {
        return false;
    }
    matches!(
        (target.host_str(), trusted_base.host_str()),
        (Some(th), Some(bh)) if is_same_or_sub_host(th, bh)
    )
}

async fn send_get_following_safe_redirects(
    client: &reqwest::Client,
    initial_url: &reqwest::Url,
    accept: &str,
    referer: Option<&str>,
    cookie: Option<&str>,
    trusted_base: Option<&reqwest::Url>,
) -> Result<reqwest::Response> {
    let mut cur_url = initial_url.clone();
    for hop in 0..=10 {
        let mut req = client.get(cur_url.clone()).header("Accept", accept);
        let safe_origin = trusted_base
            .map(|b| is_cookie_safe_target(&cur_url, b))
            .unwrap_or_else(|| same_url_origin(initial_url, &cur_url));
        if safe_origin {
            if let Some(r) = referer {
                req = req.header("Referer", r);
            }
            if let Some(c) = cookie.map(str::trim).filter(|s| !s.is_empty()) {
                req = req.header("Cookie", c);
            }
        }
        let resp = req.send().await.map_err(|e| {
            HexError::Network(format!(
                "请求 PT 端点 ({}) 失败: {}",
                redact_rss_url_credentials(cur_url.as_str()),
                e.without_url()
            ))
        })?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == 10 {
                return Err(HexError::Network("PT 重定向次数超过上限".into()));
            }
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(resp);
            };
            let next = cur_url
                .join(loc)
                .map_err(|e| HexError::Network(format!("无效的重定向地址: {e}")))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(HexError::InvalidInput("PT 重定向目标协议无效".into()));
            }
            cur_url = next;
            continue;
        }
        return Ok(resp);
    }
    Err(HexError::Network("PT 重定向次数超过上限".into()))
}

/// Fetch and parse a PT RSS/Atom feed (RSS 2.0 / Atom / NexusPHP / M-Team).
/// When `passkey_redacted` is `true`, sensitive URL query params (`passkey`, `sign`, `token`,
/// `authkey`, `apikey`, `key`) are masked as `***` on the returned items for safe UI/log display.
pub async fn fetch_pt_rss_feed(
    client: &reqwest::Client,
    rss_url: &str,
    site_id: &str,
    site_name: &str,
    passkey_redacted: bool,
) -> Result<Vec<PtRssFeedItem>> {
    fetch_pt_rss_feed_with_auth(
        client,
        rss_url,
        site_id,
        site_name,
        None,
        None,
        passkey_redacted,
    )
    .await
}

/// Fetch and parse a PT RSS/Atom feed with optional same-origin Cookie fallback on HTTP 401/403
/// (matching [`PtSource::fetch_rss_feed`]).
pub async fn fetch_pt_rss_feed_with_auth(
    client: &reqwest::Client,
    rss_url: &str,
    site_id: &str,
    site_name: &str,
    cookie: Option<&str>,
    trusted_base_url: Option<&str>,
    passkey_redacted: bool,
) -> Result<Vec<PtRssFeedItem>> {
    let target = rss_url.trim();
    let parsed = reqwest::Url::parse(target)
        .map_err(|e| HexError::InvalidInput(format!("无效的 PT RSS 地址: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(HexError::InvalidInput(
            "PT RSS 仅支持 http/https 协议".into(),
        ));
    }
    let accept =
        "application/rss+xml, application/atom+xml, application/xml, text/xml;q=0.9, */*;q=0.8";
    let trusted_base = trusted_base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|base| reqwest::Url::parse(base).ok())
        .filter(|base_u| is_cookie_safe_target(&parsed, base_u));
    let origin_referer = trusted_base
        .as_ref()
        .map(|base_u| format!("{}/", base_u.as_str().trim_end_matches('/')));

    let mut resp = send_get_following_safe_redirects(
        client,
        &parsed,
        accept,
        origin_referer.as_deref(),
        None,
        trusted_base.as_ref(),
    )
    .await?;
    let mut status = resp.status().as_u16();
    // Require a non-empty, scheme-safe `trusted_base` before sending Cookie on 401/403 retry
    // (never downgrade https -> http or leak cookies to arbitrary hosts when base_url is empty).
    let can_retry_cookie = (status == 401 || status == 403)
        && cookie.is_some_and(|c| !c.trim().is_empty())
        && trusted_base.is_some();
    if can_retry_cookie {
        resp = send_get_following_safe_redirects(
            client,
            &parsed,
            accept,
            origin_referer.as_deref(),
            cookie,
            trusted_base.as_ref(),
        )
        .await?;
        status = resp.status().as_u16();
    }
    if status == 401 || status == 403 {
        return Err(HexError::Auth(format!("PT RSS 鉴权失败: HTTP {status}")));
    }
    if status == 429 {
        return Err(HexError::RateLimited("PT RSS 触发限流: HTTP 429".into()));
    }
    if status >= 400 {
        return Err(HexError::upstream(format!(
            "PT RSS 异常状态: HTTP {status}"
        )));
    }
    let raw = resp
        .bytes()
        .await
        .map_err(|e| HexError::Network(format!("读取 PT RSS 响应失败: {}", e.without_url())))?;
    let xml = String::from_utf8_lossy(&raw);
    let mut items = parse_pt_rss_xml(&xml, site_id, site_name)?;
    if passkey_redacted {
        for it in &mut items {
            if !it.torrent_url.is_empty() {
                it.torrent_url = redact_rss_url_credentials(&it.torrent_url);
            }
            if !it.detail_url.is_empty() {
                it.detail_url = redact_rss_url_credentials(&it.detail_url);
            }
            if it.guid.starts_with("http://") || it.guid.starts_with("https://") {
                it.guid = redact_rss_url_credentials(&it.guid);
            }
        }
    }
    Ok(items)
}

/// Declarative `.hexgate-site.json` v1 custom PT site adapter definition (backwards-compatible).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomPtAdapterDef {
    pub id: String,
    pub name: String,
    pub version: String,
    pub base_url: String,
    pub search_url: String,
    #[serde(default)]
    pub cookie: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub keepalive_url: String,
}

// ============================================================================
// Regex helpers
// ============================================================================

fn re_torrent_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[?&]id=(\d+)").unwrap())
}

fn re_cat_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[?&]cat=(\d+)").unwrap())
}

fn re_imdb() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)\b(tt\d{6,9})\b").unwrap())
}

fn re_douban() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)douban\.com/subject/(\d{5,10})").unwrap())
}

fn re_size() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*(tib|gib|mib|kib|tb|gb|mb|kb|b)\b").unwrap()
    })
}

fn re_datetime() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}(?::\d{2})?").unwrap())
}

fn re_pure_digits() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\d+(?:,\d{3})*$").unwrap())
}

fn re_passkey_param() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)passkey=([a-f0-9]{16,64})").unwrap())
}

fn re_passkey_label() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?is)(?:密钥|密匙|passkey)(?:\s*[\(（][^)）]{0,40}[\)）])?[^a-z0-9]{0,40}\b([a-f0-9]{32,64})\b").unwrap()
    })
}

fn re_detail_seeder() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(\d+)\s*(?:个做种者|个做种|做种者|做种中|seeders?|seeding)").unwrap()
    })
}

fn re_detail_leech() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(\d+)\s*(?:个下载者|个下载|下载者|leechers?)").unwrap())
}

fn re_peer_pair() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?is)(?:同伴|peers?)\D{0,40}(\d+)\s*(?:个做种者|seeders?)\D{0,30}(\d+)\s*(?:个下载者|leechers?)").unwrap()
    })
}

fn re_rss_free_tag() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:\[(?:2x\s*)?free\]|\[免费\]|\[2x免费\]|pro_free)").unwrap()
    })
}

fn re_rss_half_tag() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(?:\[(?:2x\s*)?50%\]|\[半价\]|pro_50pctdown)").unwrap())
}

fn re_rss_hr_tag() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(?:\[h&r\]|hit\s*(?:and|&)\s*run|hitandrun)").unwrap())
}

fn re_html_tags() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}

fn re_html_attr() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?i)([a-zA-Z_:][a-zA-Z0-9_.:-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))"#,
        )
        .unwrap()
    })
}

fn re_jquery_post() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?is)(?:jQuery|\$)\.post\(\s*['"]([^'"]+)['"]\s*,\s*\{([^}]{1,400})\}"#)
            .unwrap()
    })
}

fn re_jquery_ajax() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)(?:jQuery|\$)\.ajax\(\s*\{").unwrap())
}

fn re_fetch_call() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?is)\bfetch\(\s*['"]([^'"]+)['"]\s*(,)?"#).unwrap())
}

fn re_script_block() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<script\b[^>]*>([\s\S]*?)</script>").unwrap())
}

fn re_js_kv() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"['"]?([a-zA-Z0-9_-]+)['"]?\s*:\s*(?:'([^']*)'|"([^"]*)"|(\d+(?:\.\d+)?|true|false))"#)
            .unwrap()
    })
}

fn re_js_prop_str() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?is)\b(url|type|method)\s*:\s*['"]([^'"]+)['"]"#).unwrap())
}

fn re_js_data_obj() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)\bdata\s*:\s*\{([^}]{1,400})\}").unwrap())
}

fn re_js_data_str() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?is)\bdata\s*:\s*['"]([^'"]{1,400})['"]"#).unwrap())
}

fn re_js_body_urlparams() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?is)\bbody\s*:\s*new\s+URLSearchParams\(\s*(?:\{([^}]{1,400})\}|['"]([^'"]{1,400})['"])\s*\)"#)
            .unwrap()
    })
}

fn re_js_body_json() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?is)\bbody\s*:\s*JSON\.stringify\(\s*\{([^}]{1,400})\}\s*\)").unwrap()
    })
}

fn re_checkin_points() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:获得|奖励|签到得|got|awarded|bonus\s*[:：+])\s*[+]?\s*(\d+(?:\.\d+)?)\s*(?:个|点|魔力|积分|karma|bonus|猫粮|克|枚)?").unwrap()
    })
}

fn re_checkin_streak() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:连续签到|已连续签到|continuous(?:ly)?\s*signed?\s*in\s*for|streak\s*[:：]?)\s*(?:第?\s*)?(\d+)\s*(?:天|日|days?)?").unwrap()
    })
}

fn re_checkin_total() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:这是您的第|累计签到|total\s*sign)\s*(\d+)\s*(?:次|天)").unwrap()
    })
}

fn re_html_title() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<title[^>]*>([\s\S]*?)</title>").unwrap())
}

// ============================================================================
// Shared text / URL / HTML utilities
// ============================================================================

pub(crate) fn clean_space(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn unescape_html(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn strip_html_plain(s: &str) -> String {
    clean_space(&unescape_html(&re_html_tags().replace_all(s, " ")))
}

fn has_class_word(class_attr: &str, needle: &str) -> bool {
    if class_attr.is_empty() || needle.is_empty() {
        return false;
    }
    class_attr
        .split_whitespace()
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn resolve_url(base_url: &str, href: &str) -> String {
    let href = href.trim();
    if href.is_empty() {
        return String::new();
    }
    let lower = href.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("magnet:?")
    {
        return href.to_owned();
    }
    if let Ok(base) = reqwest::Url::parse(base_url)
        && let Ok(joined) = base.join(href)
    {
        return joined.to_string();
    }
    href.to_owned()
}

fn same_url_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str().map(|s| s.to_ascii_lowercase())
            == b.host_str().map(|s| s.to_ascii_lowercase())
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Parse human-readable size strings like `"14.5 GB"`, `"520 MiB"`, `"1.2 TB"`.
pub fn parse_human_size(s: &str) -> i64 {
    let Some(caps) = re_size().captures(s) else {
        return 0;
    };
    let Ok(val) = caps[1].parse::<f64>() else {
        return 0;
    };
    if val <= 0.0 {
        return 0;
    }
    let mult: f64 = match caps[2].to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" | "kib" => 1024.0,
        "mb" | "mib" => 1024.0 * 1024.0,
        "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return 0,
    };
    (val * mult).round() as i64
}

fn parse_rss_pubdate(raw: &str) -> i64 {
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
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%a, %d %b %Y %H:%M:%S %z",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            // Default Asia/Shanghai (+08:00) for NexusPHP naive timestamps
            let shanghai = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
            if let Some(dt) = shanghai.from_local_datetime(&ndt).single() {
                return dt.timestamp();
            }
            return Utc.from_utc_datetime(&ndt).timestamp();
        }
    }
    0
}

fn parse_attrs(tag_inner: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for caps in re_html_attr().captures_iter(tag_inner) {
        let k = caps[1].to_ascii_lowercase();
        let v = caps
            .get(2)
            .or_else(|| caps.get(3))
            .or_else(|| caps.get(4))
            .map(|m| unescape_html(m.as_str()))
            .unwrap_or_default();
        map.insert(k, v);
    }
    map
}

// ============================================================================
// 1. Torznab XML / PT RSS Parser (full <torznab:attr> support)
// ============================================================================

/// Parse Torznab or standard PT RSS XML into rich `SourceItem`s, extracting all `<torznab:attr>`
/// attributes (`seeders`, `peers`/`leechers`, `size`, `downloadvolumefactor`, `hitandrun`, `imdbid`, `category`, `infohash`).
pub fn parse_torznab_rss_items(xml: &str, provider: &str) -> Result<Vec<SourceItem>> {
    parse_torznab_rss_items_with_base(xml, provider, "", "", "")
}

/// Parse Torznab or NexusPHP PT RSS XML with optional site `base_url`, `download_hint`, and
/// `download_path` template so relative URLs are resolved via `Url::join`, `details.php` links
/// stay as `detail_url`, and missing `<enclosure>` download URLs are synthesized from numeric IDs.
pub fn parse_torznab_rss_items_with_base(
    xml: &str,
    provider: &str,
    base_url: &str,
    download_hint: &str,
    download_path: &str,
) -> Result<Vec<SourceItem>> {
    let mut reader = Reader::from_str(xml);

    let base_parsed = (!base_url.trim().is_empty())
        .then(|| reqwest::Url::parse(base_url.trim()).ok())
        .flatten();
    let resolve_rel = |raw: &str| -> String {
        let s = raw.trim();
        if s.is_empty() {
            return String::new();
        }
        if s.to_ascii_lowercase().starts_with("magnet:?") {
            return s.to_owned();
        }
        if let Some(ref base) = base_parsed {
            base.join(s)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| s.to_owned())
        } else {
            s.to_owned()
        }
    };
    let hint_low = download_hint.trim().to_ascii_lowercase();

    let mut out = Vec::new();
    let mut saw_feed_root = false;
    let mut in_item = false;
    let mut cur_tag = String::new();

    let mut title = String::new();
    let mut link = String::new();
    let mut guid = String::new();
    let mut description = String::new();
    let mut pub_date = String::new();
    let mut category = String::new();
    let mut enclosure_url = String::new();
    let mut enclosure_len: i64 = 0;
    let mut item_size: i64 = 0;

    let mut seeders: Option<i32> = None;
    let mut leechers: Option<i32> = None;
    let mut peers: Option<i32> = None;
    let mut download_factor: Option<f64> = None;
    let mut hit_and_run: Option<bool> = None;
    let mut imdb_id = String::new();
    let mut info_hash = String::new();
    let mut attr_categories: Vec<String> = Vec::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local_tag = tag.rsplit(':').next().unwrap_or(&tag);
                if matches!(local_tag, "rss" | "feed" | "rdf") {
                    saw_feed_root = true;
                }
                if tag == "item" {
                    in_item = true;
                    title.clear();
                    link.clear();
                    guid.clear();
                    description.clear();
                    pub_date.clear();
                    category.clear();
                    enclosure_url.clear();
                    enclosure_len = 0;
                    item_size = 0;
                    seeders = None;
                    leechers = None;
                    peers = None;
                    download_factor = None;
                    hit_and_run = None;
                    imdb_id.clear();
                    info_hash.clear();
                    attr_categories.clear();
                } else if in_item {
                    if tag == "enclosure" {
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                            let v = attr
                                .unescape_value()
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(&attr.value).into_owned()
                                });
                            if k == "url" {
                                enclosure_url = v;
                            } else if k == "length" {
                                enclosure_len = v.trim().parse::<i64>().unwrap_or(0);
                            }
                        }
                    } else if tag == "torznab:attr" || tag == "newznab:attr" || tag == "attr" {
                        apply_torznab_attr(
                            &e,
                            &mut seeders,
                            &mut leechers,
                            &mut peers,
                            &mut item_size,
                            &mut download_factor,
                            &mut hit_and_run,
                            &mut imdb_id,
                            &mut info_hash,
                            &mut attr_categories,
                        );
                    }
                    cur_tag = tag;
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local_tag = tag.rsplit(':').next().unwrap_or(&tag);
                if matches!(local_tag, "rss" | "feed" | "rdf") {
                    saw_feed_root = true;
                }
                if !in_item {
                    buf.clear();
                    continue;
                }
                if tag == "enclosure" {
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = attr
                            .unescape_value()
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
                        if k == "url" {
                            enclosure_url = v;
                        } else if k == "length" {
                            enclosure_len = v.trim().parse::<i64>().unwrap_or(0);
                        }
                    }
                } else if tag == "torznab:attr" || tag == "newznab:attr" || tag == "attr" {
                    apply_torznab_attr(
                        &e,
                        &mut seeders,
                        &mut leechers,
                        &mut peers,
                        &mut item_size,
                        &mut download_factor,
                        &mut hit_and_run,
                        &mut imdb_id,
                        &mut info_hash,
                        &mut attr_categories,
                    );
                }
            }
            Ok(Event::Text(e)) => {
                if in_item {
                    let raw = e.decode().unwrap_or_default();
                    let txt = quick_xml::escape::unescape(&raw)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| raw.into_owned());
                    match cur_tag.as_str() {
                        "title" => title.push_str(&txt),
                        "link" => link.push_str(&txt),
                        "guid" => guid.push_str(&txt),
                        "description" => description.push_str(&txt),
                        "pubdate" => pub_date.push_str(&txt),
                        "category" => {
                            if category.is_empty() {
                                let t = txt.trim();
                                if !t.is_empty() {
                                    category.push_str(t);
                                }
                            }
                        }
                        "size" => {
                            if let Ok(n) = txt.trim().parse::<i64>()
                                && n > 0
                            {
                                item_size = n;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_item {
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
                    match cur_tag.as_str() {
                        "title" => title.push_str(&resolved),
                        "link" => link.push_str(&resolved),
                        "guid" => guid.push_str(&resolved),
                        "description" => description.push_str(&resolved),
                        _ => {}
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_item {
                    let txt = String::from_utf8_lossy(&e);
                    match cur_tag.as_str() {
                        "title" => title.push_str(&txt),
                        "description" => description.push_str(&txt),
                        "link" => link.push_str(&txt),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "item" && in_item {
                    in_item = false;
                    let enc_trim = enclosure_url.trim();
                    let link_trim = link.trim();
                    let guid_trim = guid.trim();

                    let mut dl_url = if !enc_trim.is_empty() {
                        resolve_rel(enc_trim)
                    } else {
                        String::new()
                    };
                    let mut detail_url = String::new();
                    if !link_trim.is_empty() {
                        let resolved_link = resolve_rel(link_trim);
                        let link_low = link_trim.to_ascii_lowercase();
                        let is_details_page = link_low.contains("details.php");
                        let is_download_link = link_low.starts_with("magnet:?")
                            || (!hint_low.is_empty() && link_low.contains(&hint_low))
                            || (hint_low.is_empty() && looks_like_torrent_download_url(link_trim));
                        if is_download_link && !is_details_page {
                            if dl_url.is_empty() {
                                dl_url = resolved_link;
                            }
                        } else if !hint_low.is_empty() || is_details_page {
                            detail_url = resolved_link;
                        } else if dl_url.is_empty() {
                            dl_url = resolved_link;
                        } else if resolved_link != dl_url {
                            detail_url = resolved_link;
                        }
                    }

                    let ext_id = [detail_url.as_str(), dl_url.as_str(), link_trim, guid_trim]
                        .into_iter()
                        .find_map(|cand| re_torrent_id().captures(cand).map(|c| c[1].to_owned()))
                        .unwrap_or_else(|| {
                            if !guid_trim.is_empty() {
                                guid_trim.to_owned()
                            } else {
                                dl_url.clone()
                            }
                        });

                    let is_pure_digits =
                        !ext_id.is_empty() && ext_id.bytes().all(|b| b.is_ascii_digit());
                    if detail_url.is_empty() && is_pure_digits && base_parsed.is_some() {
                        detail_url = resolve_rel(&format!("/details.php?id={ext_id}"));
                    }
                    if dl_url.is_empty() && is_pure_digits && base_parsed.is_some() {
                        let dl_tpl = if !download_path.trim().is_empty() {
                            download_path.trim()
                        } else {
                            "/download.php?id=%s"
                        };
                        if dl_tpl.contains("%s") {
                            dl_url = resolve_rel(&dl_tpl.replace("%s", &ext_id));
                        }
                    }
                    if detail_url.is_empty() && guid_trim.starts_with("http") && guid_trim != dl_url
                    {
                        detail_url = guid_trim.to_owned();
                    }

                    let raw_title = clean_space(&title);
                    if !dl_url.is_empty() && !raw_title.is_empty() {
                        let (main_title, subtitle) = split_rss_title_and_subtitle(&raw_title);
                        let desc_plain = strip_html_plain(&description);
                        let combined = format!("{raw_title} {desc_plain}");

                        let mut size_bytes = if item_size > 0 {
                            item_size
                        } else {
                            enclosure_len
                        };
                        if size_bytes <= 0 {
                            size_bytes = parse_human_size(&combined);
                        }

                        if imdb_id.is_empty()
                            && let Some(caps) = re_imdb().captures(&combined)
                        {
                            imdb_id = caps[1].to_ascii_lowercase();
                        }
                        let douban_id = re_douban()
                            .captures(&combined)
                            .map(|c| c[1].to_owned())
                            .unwrap_or_default();

                        if download_factor.is_none() {
                            if re_rss_free_tag().is_match(&combined) {
                                download_factor = Some(0.0);
                            } else if re_rss_half_tag().is_match(&combined) {
                                download_factor = Some(0.5);
                            }
                        }
                        if hit_and_run.is_none() && re_rss_hr_tag().is_match(&combined) {
                            hit_and_run = Some(true);
                        }

                        let final_leechers = leechers.or_else(|| match (peers, seeders) {
                            (Some(p), Some(s)) if p >= s => Some(p - s),
                            (Some(p), _) => Some(p),
                            _ => None,
                        });

                        let final_cat = infer_torznab_category(&category, &attr_categories);
                        let source_kind = if dl_url.to_ascii_lowercase().starts_with("magnet:?") {
                            "magnet"
                        } else {
                            "torrent"
                        };
                        if info_hash.is_empty() && source_kind == "magnet" {
                            info_hash = extract_magnet_info_hash(&dl_url).unwrap_or_default();
                        }

                        out.push(SourceItem {
                            external_id: ext_id,
                            source_kind: source_kind.into(),
                            provider: provider.to_owned(),
                            category: final_cat,
                            title: main_title,
                            subtitle,
                            detail_url,
                            download_url: dl_url,
                            info_hash: std::mem::take(&mut info_hash),
                            imdb_id: std::mem::take(&mut imdb_id),
                            douban_id,
                            size_bytes,
                            seeders,
                            leechers: final_leechers,
                            published_at: parse_rss_pubdate(&pub_date),
                            download_factor,
                            hit_and_run,
                            ..Default::default()
                        });
                    }
                }
                cur_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(HexError::Parse(format!("torznab rss xml parse: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    if !saw_feed_root {
        return Err(HexError::Parse(
            "torznab rss xml parse: missing <rss>/<feed>/<rdf> root element".into(),
        ));
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn apply_torznab_attr(
    e: &quick_xml::events::BytesStart<'_>,
    seeders: &mut Option<i32>,
    leechers: &mut Option<i32>,
    peers: &mut Option<i32>,
    item_size: &mut i64,
    download_factor: &mut Option<f64>,
    hit_and_run: &mut Option<bool>,
    imdb_id: &mut String,
    info_hash: &mut String,
    attr_categories: &mut Vec<String>,
) {
    let mut name = String::new();
    let mut value = String::new();
    for attr in e.attributes().flatten() {
        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
        let v = attr
            .unescape_value()
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
        if k == "name" {
            name = v.trim().to_ascii_lowercase();
        } else if k == "value" {
            value = v.trim().to_owned();
        }
    }
    if name.is_empty() || value.is_empty() {
        return;
    }
    match name.as_str() {
        "seeders" => {
            if let Ok(v) = value.parse::<i32>()
                && v >= 0
            {
                *seeders = Some(v);
            }
        }
        "leechers" => {
            if let Ok(v) = value.parse::<i32>()
                && v >= 0
            {
                *leechers = Some(v);
            }
        }
        "peers" => {
            if let Ok(v) = value.parse::<i32>()
                && v >= 0
            {
                *peers = Some(v);
            }
        }
        "size" => {
            if let Ok(v) = value.parse::<i64>()
                && v > 0
            {
                *item_size = v;
            }
        }
        "downloadvolumefactor" => {
            if let Ok(v) = value.parse::<f64>()
                && v >= 0.0
            {
                *download_factor = Some(v);
            }
        }
        "hitandrun" | "hr" => match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => *hit_and_run = Some(true),
            "0" | "false" | "no" => *hit_and_run = Some(false),
            _ => {}
        },
        "imdbid" | "imdb" => {
            let trimmed = value.trim();
            if trimmed.to_ascii_lowercase().starts_with("tt") {
                *imdb_id = trimmed.to_ascii_lowercase();
            } else if trimmed.chars().all(|c| c.is_ascii_digit()) && trimmed.len() >= 6 {
                *imdb_id = format!("tt{trimmed}");
            }
        }
        "infohash" => {
            let low = value.to_ascii_lowercase();
            if low.len() == 40 {
                *info_hash = low;
            }
        }
        "category" => {
            attr_categories.push(value);
        }
        _ => {}
    }
}

fn infer_torznab_category(cat_text: &str, attr_cats: &[String]) -> String {
    for raw in attr_cats {
        if let Ok(num) = raw.parse::<i32>() {
            match num {
                2000..=2999 => return "movie".into(),
                5070 => return "anime".into(),
                5000..=5999 => return "tv".into(),
                _ => {}
            }
        }
    }
    let low = cat_text.trim().to_ascii_lowercase();
    if low.contains("movie") || low.contains("电影") {
        "movie".into()
    } else if low.contains("anime") || low.contains("动漫") || low.contains("动画") {
        "anime".into()
    } else if low.contains("doc") || low.contains("纪录") {
        "documentary".into()
    } else if low.contains("tv")
        || low.contains("series")
        || low.contains("剧")
        || low.contains("综艺")
    {
        "tv".into()
    } else if !low.is_empty() {
        low
    } else {
        attr_cats.first().cloned().unwrap_or_default()
    }
}

/// Split NexusPHP `ismalldescr=1` titles like `"Movie.2025.2160p[中文名 / 副标题]"`.
pub fn split_rss_title_and_subtitle(raw: &str) -> (String, String) {
    let s = raw.trim();
    if !s.ends_with(']') {
        return (s.to_owned(), String::new());
    }
    let Some(open_idx) = s.rfind('[') else {
        return (s.to_owned(), String::new());
    };
    if open_idx == 0 {
        return (s.to_owned(), String::new());
    }
    let main_part = s[..open_idx].trim();
    let bracket_part = s[open_idx + 1..s.len() - 1].trim();
    if main_part.is_empty() || bracket_part.is_empty() {
        return (s.to_owned(), String::new());
    }
    let has_non_ascii = !bracket_part.is_ascii();
    if has_non_ascii || bracket_part.contains([' ', '/', '|']) {
        (main_part.to_owned(), bracket_part.to_owned())
    } else {
        (s.to_owned(), String::new())
    }
}

// ============================================================================
// 2. Backwards-compatible PtTorznabSource (now with full <torznab:attr>!)
// ============================================================================

/// PT source supporting Torznab XML feeds (with full `<torznab:attr>` extraction)
/// and site keepalive pings.
pub struct PtTorznabSource {
    id: String,
    endpoint: String,
    api_key: String,
    cookie: String,
    http: reqwest::Client,
}

impl PtTorznabSource {
    pub fn new(
        id: impl Into<String>,
        endpoint: impl Into<String>,
        api_key: impl Into<String>,
        cookie: impl Into<String>,
    ) -> Self {
        let http = configure_http_client(25, None, false, Some("Hexgate-PT/1.0"), false)
            .unwrap_or_default();
        Self {
            id: id.into(),
            endpoint: endpoint.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
            cookie: cookie.into(),
            http,
        }
    }

    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    pub async fn keepalive_ping(&self, url: &str) -> Result<u16> {
        let mut req = self.http.get(url);
        if !self.cookie.is_empty() {
            req = req.header("Cookie", &self.cookie);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        Ok(resp.status().as_u16())
    }

    pub async fn search_torznab_items(&self, query: &SearchQuery) -> Result<Vec<SourceItem>> {
        let sep = if self.endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        let imdb_opt = query
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let torznab_t = if imdb_opt.is_some() {
            match query.media_type.trim().to_ascii_lowercase().as_str() {
                "movie" => "movie",
                "tv" | "series" | "anime" => "tvsearch",
                _ => "search",
            }
        } else {
            "search"
        };
        let mut url = format!(
            "{}{sep}t={torznab_t}&q={}",
            self.endpoint,
            urlencoding::encode(&query.keyword)
        );
        if !self.api_key.is_empty() {
            url.push_str(&format!("&apikey={}", urlencoding::encode(&self.api_key)));
        }
        if let Some(imdb) = imdb_opt {
            url.push_str(&format!("&imdbid={}", urlencoding::encode(imdb)));
        }
        if torznab_t == "tvsearch" {
            if let Some(s) = query.season.filter(|&v| v >= 0) {
                url.push_str(&format!("&season={s}"));
            }
            if let Some(e) = query.episode.filter(|&v| v > 0) {
                url.push_str(&format!("&ep={e}"));
            }
        }
        let parsed_url = reqwest::Url::parse(&url)
            .map_err(|e| HexError::InvalidInput(format!("Invalid Torznab URL: {e}")))?;
        let resp = send_get_following_safe_redirects(
            &self.http,
            &parsed_url,
            "application/rss+xml, application/xml, text/xml;q=0.9, */*;q=0.8",
            None,
            (!self.cookie.is_empty()).then_some(self.cookie.as_str()),
            Some(&parsed_url),
        )
        .await?;
        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(HexError::Auth(format!(
                "Torznab auth failed: HTTP {status}"
            )));
        }
        if status.as_u16() == 429 {
            return Err(HexError::RateLimited(
                "Torznab rate limited (HTTP 429)".into(),
            ));
        }
        let xml = resp
            .error_for_status()
            .map_err(|e| HexError::upstream(e.to_string()))?
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        parse_torznab_rss_items(&xml, &self.id)
    }
}

#[async_trait]
impl ResourceSource for PtTorznabSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "pt"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<CandidateInput>> {
        let items = self.search_torznab_items(query).await?;
        Ok(items
            .into_iter()
            .map(|it| it.into_candidate_input_for(&self.id, "pt"))
            .collect())
    }

    async fn search_rich(&self, query: &SearchQuery) -> Result<SourceItemsResponse> {
        let items = self.search_torznab_items(query).await?;
        Ok(SourceItemsResponse {
            items,
            warnings: Vec::new(),
        })
    }
}

// ============================================================================
// 3. NexusPHP HTML Parser (nesting-aware table/row/cell/badge extractor)
// ============================================================================

/// Extract inner HTML of matching elements at nesting depth 0 for a given tag (case-insensitive).
fn find_tag_blocks<'a>(html: &'a str, tag_name: &str) -> Vec<(String, &'a str)> {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let open_pat = format!("<{tag_name}");
    let close_pat = format!("</{tag_name}");
    let mut out = Vec::new();
    let mut pos = 0usize;

    while let Some(rel) = lower[pos..].find(&open_pat) {
        let start = pos + rel;
        let after_name = start + open_pat.len();
        if let Some(&ch) = bytes.get(after_name)
            && !matches!(ch, b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')
        {
            pos = after_name;
            continue;
        }
        let Some(gt_rel) = lower[after_name..].find('>') else {
            break;
        };
        let open_end = after_name + gt_rel;
        let attr_str = html[after_name..open_end].to_owned();
        let inner_start = open_end + 1;

        // Track nested <tag_name> ... </tag_name>
        let mut depth = 1usize;
        let mut cur = inner_start;
        let mut end_idx = html.len();
        while cur < html.len() {
            let next_open = lower[cur..].find(&open_pat).map(|o| cur + o);
            let next_close = lower[cur..].find(&close_pat).map(|o| cur + o);
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    let an = o + open_pat.len();
                    if bytes
                        .get(an)
                        .is_some_and(|&ch| matches!(ch, b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/'))
                    {
                        depth += 1;
                    }
                    cur = an;
                }
                (_, Some(c)) => {
                    let cn = c + close_pat.len();
                    if let Some(gt) = lower[cn..].find('>') {
                        depth -= 1;
                        if depth == 0 {
                            end_idx = c;
                            pos = cn + gt + 1;
                            break;
                        }
                        cur = cn + gt + 1;
                    } else {
                        pos = html.len();
                        break;
                    }
                }
                _ => {
                    pos = html.len();
                    break;
                }
            }
        }
        out.push((attr_str, &html[inner_start..end_idx]));
        if depth != 0 {
            break;
        }
    }
    out
}

/// Extract direct `<tr>` rows inside a `<table>` (ignoring `<tr>` inside nested `<table>`s).
fn collect_direct_table_rows(table_inner: &str) -> Vec<&str> {
    let lower = table_inner.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut rows = Vec::new();
    let mut pos = 0usize;
    let mut nested_table_depth = 0usize;

    while pos < table_inner.len() {
        let Some(lt_rel) = lower[pos..].find('<') else {
            break;
        };
        let lt = pos + lt_rel;
        let rest = &lower[lt..];

        if rest.starts_with("<table")
            && bytes
                .get(lt + 6)
                .is_some_and(|&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'>'))
        {
            nested_table_depth += 1;
            pos = lt + 6;
            continue;
        }
        if rest.starts_with("</table") {
            nested_table_depth = nested_table_depth.saturating_sub(1);
            pos = lt + 7;
            continue;
        }
        if nested_table_depth == 0
            && rest.starts_with("<tr")
            && bytes
                .get(lt + 3)
                .is_some_and(|&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'>'))
        {
            let Some(gt_rel) = lower[lt..].find('>') else {
                break;
            };
            let tr_start = lt + gt_rel + 1;
            // Find matching </tr> at depth 0
            let mut tr_depth = 1usize;
            let mut cur = tr_start;
            let mut tr_end = table_inner.len();
            while cur < table_inner.len() {
                let Some(next_lt_rel) = lower[cur..].find('<') else {
                    pos = table_inner.len();
                    break;
                };
                let nlt = cur + next_lt_rel;
                let nrest = &lower[nlt..];
                if nrest.starts_with("<tr")
                    && bytes
                        .get(nlt + 3)
                        .is_some_and(|&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'>'))
                {
                    tr_depth += 1;
                    cur = nlt + 3;
                } else if nrest.starts_with("</tr") {
                    tr_depth -= 1;
                    if let Some(gt) = lower[nlt..].find('>') {
                        if tr_depth == 0 {
                            tr_end = nlt;
                            pos = nlt + gt + 1;
                            break;
                        }
                        cur = nlt + gt + 1;
                    } else {
                        pos = table_inner.len();
                        break;
                    }
                } else {
                    cur = nlt + 1;
                }
            }
            rows.push(&table_inner[tr_start..tr_end]);
            continue;
        }
        pos = lt + 1;
    }
    rows
}

/// Extract direct `<td>` cells of a `<tr>` (ignoring `<td>` inside nested `<table>`s).
fn collect_direct_td_cells(row_inner: &str) -> Vec<&str> {
    let lower = row_inner.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut cells = Vec::new();
    let mut pos = 0usize;
    let mut nested_table_depth = 0usize;

    while pos < row_inner.len() {
        let Some(lt_rel) = lower[pos..].find('<') else {
            break;
        };
        let lt = pos + lt_rel;
        let rest = &lower[lt..];

        if rest.starts_with("<table")
            && bytes
                .get(lt + 6)
                .is_some_and(|&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'>'))
        {
            nested_table_depth += 1;
            pos = lt + 6;
            continue;
        }
        if rest.starts_with("</table") {
            nested_table_depth = nested_table_depth.saturating_sub(1);
            pos = lt + 7;
            continue;
        }
        if nested_table_depth == 0
            && rest.starts_with("<td")
            && bytes
                .get(lt + 3)
                .is_some_and(|&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'>'))
        {
            let Some(gt_rel) = lower[lt..].find('>') else {
                break;
            };
            let td_start = lt + gt_rel + 1;
            let mut td_depth = 1usize;
            let mut cur = td_start;
            let mut td_end = row_inner.len();
            while cur < row_inner.len() {
                let Some(next_lt_rel) = lower[cur..].find('<') else {
                    pos = row_inner.len();
                    break;
                };
                let nlt = cur + next_lt_rel;
                let nrest = &lower[nlt..];
                if nrest.starts_with("<td")
                    && bytes
                        .get(nlt + 3)
                        .is_some_and(|&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'>'))
                {
                    td_depth += 1;
                    cur = nlt + 3;
                } else if nrest.starts_with("</td") {
                    td_depth -= 1;
                    if let Some(gt) = lower[nlt..].find('>') {
                        if td_depth == 0 {
                            td_end = nlt;
                            pos = nlt + gt + 1;
                            break;
                        }
                        cur = nlt + gt + 1;
                    } else {
                        pos = row_inner.len();
                        break;
                    }
                } else {
                    cur = nlt + 1;
                }
            }
            cells.push(&row_inner[td_start..td_end]);
            continue;
        }
        pos = lt + 1;
    }
    cells
}

fn re_opening_tag() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<([a-zA-Z0-9]+)(\s[^>]*)?>").unwrap())
}

fn match_site_category(cat_map: &BTreeMap<String, Vec<i32>>, cat_id: i32) -> String {
    for key in ["anime", "documentary", "movie", "tv"] {
        if let Some(ids) = cat_map.get(key)
            && ids.contains(&cat_id)
        {
            return key.to_owned();
        }
    }
    for (key, ids) in cat_map {
        if ids.contains(&cat_id) {
            return key.clone();
        }
    }
    String::new()
}

/// Inspect badge elements (`img`, `span`, `b`, `font`, `td`, `strong`) for Free/50%/30% promo & H&R.
/// Strictly ignores `<a>` torrent title links so words like "Free" in movie titles never false-trigger!
fn inspect_badges(
    html: &str,
    preset: &SitePreset,
    download_factor: &mut Option<f64>,
    hit_and_run: &mut Option<bool>,
) {
    for caps in re_opening_tag().captures_iter(html) {
        let tag = caps[1].to_ascii_lowercase();
        let is_badge = matches!(
            tag.as_str(),
            "img" | "span" | "b" | "font" | "td" | "strong"
        );
        if !is_badge {
            continue;
        }
        let attr_raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let attrs = parse_attrs(attr_raw);
        let cls = attrs
            .get("class")
            .map(String::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let alt = attrs
            .get("alt")
            .map(String::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let ttl = attrs
            .get("title")
            .map(String::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();

        if download_factor.is_none() {
            for fc in &preset.selectors.free_classes {
                let fcl = fc.trim().to_ascii_lowercase();
                if !fcl.is_empty()
                    && (has_class_word(&cls, &fcl)
                        || (tag == "img" && (alt.contains(&fcl) || ttl.contains(&fcl))))
                {
                    *download_factor = Some(0.0);
                    break;
                }
            }
        }
        if download_factor.is_none() {
            for hc in &preset.selectors.half_classes {
                let hcl = hc.trim().to_ascii_lowercase();
                if !hcl.is_empty()
                    && (has_class_word(&cls, &hcl)
                        || (tag == "img" && (alt.contains(&hcl) || ttl.contains(&hcl))))
                {
                    *download_factor = Some(0.5);
                    break;
                }
            }
        }
        if download_factor.is_none()
            && (has_class_word(&cls, "pro_30pctdown") || (tag == "img" && alt.contains("30%")))
        {
            *download_factor = Some(0.3);
        }

        if hit_and_run.is_none() {
            for hrc in &preset.selectors.hr_classes {
                let hrcl = hrc.trim().to_ascii_lowercase();
                if !hrcl.is_empty() && has_class_word(&cls, &hrcl) {
                    *hit_and_run = Some(true);
                    break;
                }
            }
        }
        if hit_and_run.is_none() && tag == "img" {
            let meta = format!("{alt} {ttl}");
            for hint in &preset.selectors.hr_text_hints {
                if !hint.is_empty() && meta.contains(&hint.to_ascii_lowercase()) {
                    *hit_and_run = Some(true);
                    break;
                }
            }
        }
    }

    // Also inspect inner text of <span>, <font>, <b>, <strong> for HR text hints.
    if hit_and_run.is_none() {
        for tag in ["span", "font", "b", "strong"] {
            for (attr_raw, inner) in find_tag_blocks(html, tag) {
                let attrs = parse_attrs(&attr_raw);
                let meta = format!(
                    "{} {} {}",
                    attrs.get("alt").map(String::as_str).unwrap_or(""),
                    attrs.get("title").map(String::as_str).unwrap_or(""),
                    strip_html_plain(inner)
                )
                .to_ascii_lowercase();
                for hint in &preset.selectors.hr_text_hints {
                    if !hint.is_empty() && meta.contains(&hint.to_ascii_lowercase()) {
                        *hit_and_run = Some(true);
                        return;
                    }
                }
            }
        }
    }
}

/// Parse a NexusPHP torrents listing HTML page into `SourceItem`s.
pub fn parse_nexusphp_html_list(
    html: &str,
    base_url: &str,
    preset: &SitePreset,
    passkey: &str,
    limit: usize,
) -> Result<Vec<SourceItem>> {
    let tables = find_tag_blocks(html, "table");
    let target_class = preset.selectors.table_class.trim().to_ascii_lowercase();
    let table_inner = tables
        .iter()
        .find(|(attr_raw, _)| {
            if target_class.is_empty() {
                return true;
            }
            let attrs = parse_attrs(attr_raw);
            let cls = attrs.get("class").map(String::as_str).unwrap_or("");
            has_class_word(cls, &target_class)
        })
        .map(|(_, inner)| *inner);

    let Some(table_inner) = table_inner else {
        let lower = html.to_ascii_lowercase();
        for hint in &preset.auth_hints {
            if !hint.is_empty() && lower.contains(&hint.to_ascii_lowercase()) {
                return Err(HexError::Auth(format!(
                    "未发现种子表格且检测到登录提示（{hint}），请检查 Cookie"
                )));
            }
        }
        return Ok(Vec::new());
    };

    let rows = collect_direct_table_rows(table_inner);
    let mut out = Vec::new();
    for row in rows {
        if limit > 0 && out.len() >= limit {
            break;
        }
        if let Some(item) = parse_nexus_row(row, base_url, preset, passkey) {
            out.push(item);
        }
    }
    Ok(out)
}

fn parse_nexus_row(
    row_html: &str,
    base_url: &str,
    preset: &SitePreset,
    passkey: &str,
) -> Option<SourceItem> {
    let cells = collect_direct_td_cells(row_html);
    if cells.len() < 3 {
        return None;
    }

    let mut detail_href = String::new();
    let mut download_href = String::new();
    let mut title = String::new();
    let mut subtitle = String::new();
    let mut torrent_id = String::new();
    let mut category = String::new();
    let mut imdb_id = String::new();
    let mut douban_id = String::new();
    let mut download_factor: Option<f64> = None;
    let mut hit_and_run: Option<bool> = None;

    inspect_badges(row_html, preset, &mut download_factor, &mut hit_and_run);

    let title_hint = preset.selectors.title_link_hint.to_ascii_lowercase();
    let dl_hint = preset.selectors.download_hint.to_ascii_lowercase();

    // Check <form action="download.php...">
    for caps in re_opening_tag().captures_iter(row_html) {
        if caps[1].eq_ignore_ascii_case("form") && download_href.is_empty() {
            let attrs = parse_attrs(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
            if let Some(action) = attrs.get("action")
                && action.to_ascii_lowercase().contains(&dl_hint)
            {
                download_href = action.trim().to_owned();
                if torrent_id.is_empty()
                    && let Some(c) = re_torrent_id().captures(action)
                {
                    torrent_id = c[1].to_owned();
                }
            }
        }
    }

    // Scan <a> links across the row
    for (attr_raw, inner) in find_tag_blocks(row_html, "a") {
        let attrs = parse_attrs(&attr_raw);
        let Some(href) = attrs.get("href").map(|s| s.trim()) else {
            continue;
        };
        if href.is_empty() {
            continue;
        }
        let href_low = href.to_ascii_lowercase();

        if category.is_empty()
            && !preset.categories.is_empty()
            && let Some(c) = re_cat_id().captures(&href_low)
            && let Ok(cid) = c[1].parse::<i32>()
        {
            category = match_site_category(&preset.categories, cid);
        }
        if imdb_id.is_empty()
            && let Some(c) = re_imdb().captures(href)
        {
            imdb_id = c[1].to_ascii_lowercase();
        }
        if douban_id.is_empty()
            && let Some(c) = re_douban().captures(href)
        {
            douban_id = c[1].to_owned();
        }
        if detail_href.is_empty() && !title_hint.is_empty() && href_low.contains(&title_hint) {
            let cand_title = attrs
                .get("title")
                .map(|s| clean_space(s))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| strip_html_plain(inner));
            if !cand_title.is_empty() {
                detail_href = href.to_owned();
                title = cand_title;
                if let Some(c) = re_torrent_id().captures(href) {
                    torrent_id = c[1].to_owned();
                }
            }
        }
        if download_href.is_empty() && !dl_hint.is_empty() && href_low.contains(&dl_hint) {
            download_href = href.to_owned();
            if torrent_id.is_empty()
                && let Some(c) = re_torrent_id().captures(href)
            {
                torrent_id = c[1].to_owned();
            }
        }
    }

    if title.is_empty() {
        return None;
    }

    // Extract subtitle right after <br> in the title cell (usually cell 1)
    if let Some(title_cell) = cells.get(1) {
        let lower_cell = title_cell.to_ascii_lowercase();
        if let Some(br_pos) = lower_cell.find("<br")
            && let Some(gt_rel) = lower_cell[br_pos..].find('>')
        {
            let after_br = &title_cell[br_pos + gt_rel + 1..];
            // Stop at next </td> or </tr>
            let sub_raw = after_br.split("</td>").next().unwrap_or(after_br);
            let sub = strip_html_plain(sub_raw);
            if !sub.is_empty() && sub != title {
                subtitle = sub;
            }
        }
    }

    if download_href.is_empty() && !torrent_id.is_empty() && !preset.download_path.is_empty() {
        download_href = preset.download_path.replace("%s", &torrent_id);
    }
    if download_href.is_empty() {
        return None;
    }

    let detail_url = resolve_url(base_url, &detail_href);
    let mut download_url = resolve_url(base_url, &download_href);
    let pk = passkey.trim();
    if !pk.is_empty() && !download_url.to_ascii_lowercase().contains("passkey=") {
        let sep = if download_url.contains('?') { '&' } else { '?' };
        download_url.push_str(&format!("{sep}passkey={}", urlencoding::encode(pk)));
    }

    // Parse size, published_at, seeders, leechers from row cells
    let mut size_bytes: i64 = 0;
    let mut pub_at: i64 = 0;
    let mut numeric_tail: Vec<i32> = Vec::new();
    let mut size_cell_idx: Option<usize> = None;

    for (i, td) in cells.iter().enumerate() {
        let txt = strip_html_plain(td);
        if pub_at == 0 {
            // Check title attribute inside cell first (NexusPHP puts exact timestamp in <span title="2026-01-01 12:00:00">)
            for caps in re_opening_tag().captures_iter(td) {
                let attrs = parse_attrs(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
                if let Some(t) = attrs.get("title")
                    && let Some(m) = re_datetime().find(t)
                {
                    let ts = parse_rss_pubdate(m.as_str());
                    if ts > 0 {
                        pub_at = ts;
                        break;
                    }
                }
            }
            if pub_at == 0
                && let Some(m) = re_datetime().find(&txt)
            {
                pub_at = parse_rss_pubdate(m.as_str());
            }
        }
        if size_bytes == 0 && i >= 2 {
            let sz = parse_human_size(&txt);
            if sz > 0 {
                size_bytes = sz;
                size_cell_idx = Some(i);
                continue;
            }
        }
        if let Some(sidx) = size_cell_idx
            && i > sidx
        {
            let clean_num = txt.replace(',', "");
            if re_pure_digits().is_match(&clean_num)
                && let Ok(v) = clean_num.parse::<i32>()
                && v >= 0
            {
                numeric_tail.push(v);
            }
        }
    }

    let seeders = numeric_tail.first().copied();
    let leechers = numeric_tail.get(1).copied();
    let download_factor = Some(download_factor.unwrap_or(1.0));
    let external_id = if !torrent_id.is_empty() {
        torrent_id
    } else {
        detail_url.clone()
    };

    Some(SourceItem {
        external_id,
        source_kind: "torrent".into(),
        provider: preset.id.clone(),
        category,
        title,
        subtitle,
        detail_url,
        download_url,
        imdb_id,
        douban_id,
        size_bytes,
        seeders,
        leechers,
        published_at: pub_at,
        download_factor,
        hit_and_run,
        ..Default::default()
    })
}

/// Parse a NexusPHP torrent detail page HTML to hydrate exact Free/H&R/seeders/IMDb/Douban metadata.
pub fn parse_nexusphp_detail_html(
    html: &str,
    base_url: &str,
    detail_url: &str,
    ext_id: &str,
    preset: &SitePreset,
) -> Result<SourceItem> {
    let lower = html.to_ascii_lowercase();
    if !lower.contains("download.php") && !lower.contains("id=") {
        for hint in &preset.auth_hints {
            if !hint.is_empty() && lower.contains(&hint.to_ascii_lowercase()) {
                return Err(HexError::Auth(format!(
                    "详情页检测到登录提示（{hint}），请更新 Cookie"
                )));
            }
        }
    }

    let mut title = find_tag_blocks(html, "h1")
        .into_iter()
        .map(|(_, inner)| strip_html_plain(inner))
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let mut download_href = String::new();
    let mut imdb_id = String::new();
    let mut douban_id = String::new();
    let mut download_factor: Option<f64> = None;
    let mut hit_and_run: Option<bool> = None;

    inspect_badges(html, preset, &mut download_factor, &mut hit_and_run);

    let dl_hint = preset.selectors.download_hint.to_ascii_lowercase();
    for (attr_raw, _) in find_tag_blocks(html, "a") {
        let attrs = parse_attrs(&attr_raw);
        let Some(href) = attrs.get("href").map(|s| s.trim()) else {
            continue;
        };
        if href.is_empty() {
            continue;
        }
        if download_href.is_empty() && href.to_ascii_lowercase().contains(&dl_hint) {
            download_href = href.to_owned();
        }
        if imdb_id.is_empty()
            && let Some(c) = re_imdb().captures(href)
        {
            imdb_id = c[1].to_ascii_lowercase();
        }
        if douban_id.is_empty()
            && let Some(c) = re_douban().captures(href)
        {
            douban_id = c[1].to_owned();
        }
    }

    // Confirmed clean detail page: set normal download_factor=1.0 and hit_and_run=false if no badges found.
    let download_factor = Some(download_factor.unwrap_or(1.0));
    let hit_and_run = Some(hit_and_run.unwrap_or(false));

    let plain = strip_html_plain(html);
    if imdb_id.is_empty()
        && let Some(c) = re_imdb().captures(&plain)
    {
        imdb_id = c[1].to_ascii_lowercase();
    }
    if douban_id.is_empty()
        && let Some(c) = re_douban().captures(&plain)
    {
        douban_id = c[1].to_owned();
    }

    let (seeders, leechers) = if let Some(c) = re_peer_pair().captures(&plain) {
        (c[1].parse::<i32>().ok(), c[2].parse::<i32>().ok())
    } else {
        (
            re_detail_seeder()
                .captures(&plain)
                .and_then(|c| c[1].parse::<i32>().ok()),
            re_detail_leech()
                .captures(&plain)
                .and_then(|c| c[1].parse::<i32>().ok()),
        )
    };

    let final_ext = if !ext_id.trim().is_empty() {
        ext_id.trim().to_owned()
    } else {
        re_torrent_id()
            .captures(detail_url)
            .map(|c| c[1].to_owned())
            .unwrap_or_default()
    };
    if title.is_empty() {
        title = format!("torrent-{final_ext}");
    }

    Ok(SourceItem {
        external_id: final_ext,
        source_kind: "torrent".into(),
        provider: preset.id.clone(),
        title,
        detail_url: detail_url.to_owned(),
        download_url: resolve_url(base_url, &download_href),
        imdb_id,
        douban_id,
        seeders,
        leechers,
        download_factor,
        hit_and_run,
        ..Default::default()
    })
}

// ============================================================================
// 4. Mandatory Announcement Detection & Auto-Confirm (non-CAPTCHA only)
// ============================================================================

#[derive(Debug, Clone)]
pub struct ResolvedConfirmRequest {
    pub method: String,
    pub url: String,
    pub form_body: BTreeMap<String, String>,
    pub json_body: Option<String>,
    pub is_ajax: bool,
}

/// Detect whether an HTML response is a mandatory site-wide announcement page blocking access.
pub fn is_mandatory_announcement_page(final_url: &str, body: &str) -> bool {
    if body.is_empty() {
        return false;
    }
    let url_low = final_url.to_ascii_lowercase();
    let body_low = body.to_ascii_lowercase();
    if url_low.contains("login.php")
        || url_low.contains("signup.php")
        || url_low.contains("recover.php")
        || body_low.contains("takelogin.php")
        || body_low.contains("takesignup.php")
    {
        return false;
    }

    const EXPLICIT_MARKERS: &[&str] = &[
        "我已知悉以上公告内容",
        "请阅读完公告后点击",
        "confirm-news",
        "confirm_news",
        "confirm_announcement",
        "confirm-announcement",
        "read_announcement",
        "read_notify",
        "confirm_notify_select",
        "please read the site news",
    ];
    if EXPLICIT_MARKERS
        .iter()
        .any(|m| body_low.contains(&m.to_ascii_lowercase()))
    {
        return true;
    }

    if (body.contains("我已完整阅读并同意") || body.contains("我已阅读并同意"))
        && (body.contains("公告")
            || body_low.contains("notify_confirm")
            || body_low.contains("klappe_news"))
    {
        return true;
    }

    url_low.contains("index.php")
        && url_low.contains("returnto=")
        && body.contains("公告")
        && (body.contains("已知悉") || body.contains("我已阅读") || body_low.contains("confirm"))
}

/// Detect whether an HTML page contains a CAPTCHA / Turnstile / anti-bot challenge.
pub fn has_verification_challenge(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "g-recaptcha",
        "cf-turnstile",
        "h-captcha",
        "cf-challenge",
        "image.php?action=regimage",
        "name=\"imagestring\"",
        "name='imagestring'",
        "name=\"captcha\"",
        "name='captcha'",
    ];
    MARKERS.iter().any(|m| lower.contains(m))
}

pub fn is_challenge_or_anti_bot_page(status: u16, server_header: &str, body: &str) -> bool {
    if has_verification_challenge(body) {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    const CF_MARKERS: &[&str] = &[
        "just a moment...",
        "cf-browser-verification",
        "checking your browser before accessing",
        "attention required! | cloudflare",
        "cdn-cgi/challenge-platform",
        "__cf_chl_",
        "ddos-guard",
        "verify you are human",
    ];
    if CF_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    if (status == 403 || status == 503)
        && server_header.to_ascii_lowercase().contains("cloudflare")
        && (lower.contains("cloudflare") || lower.contains("challenge"))
    {
        return true;
    }
    false
}

fn is_disallowed_confirm_path(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    if low.is_empty()
        || low.starts_with("javascript:")
        || low.starts_with('#')
        || low.starts_with("mailto:")
    {
        return true;
    }
    const DISALLOWED: &[&str] = &[
        "login",
        "logout",
        "signup",
        "recover",
        "torrents.php",
        "search",
        "confirm_resend",
        "post-like",
        "post-reward",
        "sticky-promotion",
        "action=edit",
        "action=delete",
    ];
    DISALLOWED.iter().any(|t| low.contains(t))
}

fn has_announcement_confirm_semantic(text: &str) -> bool {
    let low = text.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    const STRONG: &[&str] = &[
        "confirm-news",
        "confirm_news",
        "confirm_announce",
        "confirm-announce",
        "read_notify",
        "notify_id",
        "read_announce",
        "readed",
    ];
    if STRONG.iter().any(|h| low.contains(h)) {
        return true;
    }
    let has_action = low.contains("confirm") || low.contains("read") || low.contains("ack");
    let has_target = low.contains("news")
        || low.contains("announce")
        || low.contains("notice")
        || low.contains("notify");
    has_action && has_target
}

fn parse_js_object_pairs(obj_body: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for caps in re_js_kv().captures_iter(obj_body) {
        let key = caps[1].trim().to_owned();
        if key.is_empty() {
            continue;
        }
        let val = caps
            .get(2)
            .or_else(|| caps.get(3))
            .or_else(|| caps.get(4))
            .map(|m| m.as_str().trim().to_owned())
            .unwrap_or_default();
        map.insert(key, val);
    }
    map
}

fn parse_query_kv_string(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let s = raw.trim().trim_start_matches('?');
    for pair in s.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let k = urlencoding::decode(k.trim())
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| k.trim().to_owned());
            let v = urlencoding::decode(v.trim())
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| v.trim().to_owned());
            if !k.is_empty() {
                map.insert(k, v);
            }
        }
    }
    map
}

fn extract_balanced_braces(s: &str, open_idx: usize, max_len: usize) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.get(open_idx) != Some(&b'{') {
        return None;
    }
    let limit = if max_len > 0 {
        (open_idx + max_len).min(bytes.len())
    } else {
        bytes.len()
    };
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (i, &ch) in bytes.iter().enumerate().take(limit).skip(open_idx) {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == b'\\' {
                escaped = true;
                continue;
            }
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            b'\'' | b'"' | b'`' => quote = Some(ch),
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&s[open_idx + 1..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Resolve how to confirm a non-CAPTCHA mandatory announcement page.
pub fn resolve_announcement_confirm_action(
    preset: &SitePreset,
    base_url: &str,
    page_url: &str,
    body: &str,
) -> Option<ResolvedConfirmRequest> {
    let page_base = if page_url.is_empty() {
        base_url
    } else {
        page_url
    };

    // 1. Preset declarative announcement_confirm
    if let Some(ac) = &preset.announcement_confirm
        && !ac.path.trim().is_empty()
    {
        let method = if ac.method.trim().is_empty() {
            "POST".to_owned()
        } else {
            ac.method.trim().to_ascii_uppercase()
        };
        return Some(ResolvedConfirmRequest {
            method,
            url: resolve_url(base_url, &ac.path),
            form_body: ac.body.clone(),
            json_body: None,
            is_ajax: true,
        });
    }

    // 2. jQuery $.post('index.php', { do: "confirm-news" })
    for caps in re_jquery_post().captures_iter(body) {
        let raw_path = caps[1].trim();
        if is_disallowed_confirm_path(raw_path) {
            continue;
        }
        let obj = &caps[2];
        let low = obj.to_ascii_lowercase();
        if !has_announcement_confirm_semantic(&format!("{raw_path} {obj}"))
            && !low.contains("confirm")
            && !low.contains("news")
            && !low.contains("announce")
            && !low.contains("read")
        {
            continue;
        }
        let vals = parse_js_object_pairs(obj);
        if !vals.is_empty() {
            return Some(ResolvedConfirmRequest {
                method: "POST".into(),
                url: resolve_url(page_base, raw_path),
                form_body: vals,
                json_body: None,
                is_ajax: true,
            });
        }
    }

    // Extract <script> blocks
    let scripts: Vec<&str> = re_script_block()
        .captures_iter(body)
        .filter_map(|c| c.get(1).map(|m| m.as_str()))
        .collect();
    let script_pool: Vec<&str> = if scripts.is_empty() {
        vec![body]
    } else {
        scripts
    };

    // 3. jQuery $.ajax({ url, type/method, data })
    for script in &script_pool {
        for m in re_jquery_ajax().find_iter(script) {
            let open_brace = m.end() - 1;
            let Some(opts) = extract_balanced_braces(script, open_brace, 4096) else {
                continue;
            };
            let mut raw_url = String::new();
            let mut method = String::new();
            for pc in re_js_prop_str().captures_iter(opts) {
                match pc[1].to_ascii_lowercase().as_str() {
                    "url" if raw_url.is_empty() => raw_url = pc[2].trim().to_owned(),
                    "type" | "method" if method.is_empty() => {
                        method = pc[2].trim().to_ascii_uppercase()
                    }
                    _ => {}
                }
            }
            if raw_url.is_empty() || is_disallowed_confirm_path(&raw_url) {
                continue;
            }
            let (raw_data, vals) = if let Some(c) = re_js_data_obj().captures(opts) {
                (c[1].to_owned(), parse_js_object_pairs(&c[1]))
            } else if let Some(c) = re_js_data_str().captures(opts) {
                (c[1].to_owned(), parse_query_kv_string(&c[1]))
            } else {
                (String::new(), BTreeMap::new())
            };
            if !has_announcement_confirm_semantic(&format!("{raw_url} {raw_data}")) {
                continue;
            }
            if method.is_empty() {
                method = if vals.is_empty() { "GET" } else { "POST" }.into();
            }
            return Some(ResolvedConfirmRequest {
                method,
                url: resolve_url(page_base, &raw_url),
                form_body: vals,
                json_body: None,
                is_ajax: true,
            });
        }
    }

    // 4. fetch('read.php', { method: 'post', body: ... })
    for script in &script_pool {
        for caps in re_fetch_call().captures_iter(script) {
            let raw_url = caps[1].trim();
            if raw_url.is_empty() || is_disallowed_confirm_path(raw_url) {
                continue;
            }
            let opts = if let Some(comma) = caps.get(2) {
                let after = script[comma.end()..].trim_start();
                let offset = script.len() - after.len();
                extract_balanced_braces(script, offset, 2048).unwrap_or("")
            } else {
                ""
            };
            let mut method = String::new();
            for pc in re_js_prop_str().captures_iter(opts) {
                if pc[1].eq_ignore_ascii_case("method") {
                    method = pc[2].trim().to_ascii_uppercase();
                    break;
                }
            }
            let mut form_body = BTreeMap::new();
            let mut json_body = None;
            let mut hint = String::new();
            if let Some(jm) = re_js_body_json().captures(opts) {
                hint = jm[1].to_owned();
                let pairs = parse_js_object_pairs(&jm[1]);
                if !pairs.is_empty() {
                    json_body = serde_json::to_string(&pairs).ok();
                }
            } else if let Some(um) = re_js_body_urlparams().captures(opts) {
                if let Some(m) = um.get(1) {
                    hint = m.as_str().to_owned();
                    form_body = parse_js_object_pairs(m.as_str());
                } else if let Some(m) = um.get(2) {
                    hint = m.as_str().to_owned();
                    form_body = parse_query_kv_string(m.as_str());
                }
            }
            if !has_announcement_confirm_semantic(&format!("{raw_url} {hint}")) {
                continue;
            }
            if method.is_empty() {
                method = if form_body.is_empty() && json_body.is_none() {
                    "GET"
                } else {
                    "POST"
                }
                .into();
            }
            return Some(ResolvedConfirmRequest {
                method,
                url: resolve_url(page_base, raw_url),
                form_body,
                json_body,
                is_ajax: true,
            });
        }
    }

    // 5. Generic non-CAPTCHA HTML <form>
    for (attr_raw, inner) in find_tag_blocks(body, "form") {
        let attrs = parse_attrs(&attr_raw);
        let action = attrs.get("action").map(String::as_str).unwrap_or("").trim();
        let method = attrs
            .get("method")
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "POST".into());
        let act_low = action.to_ascii_lowercase();
        if act_low.contains("login")
            || act_low.contains("logout")
            || act_low.contains("torrents.php")
            || act_low.contains("search")
        {
            continue;
        }
        let mut form_body = BTreeMap::new();
        let mut has_risk = false;
        let form_text = strip_html_plain(inner).to_ascii_lowercase();
        let mut has_confirm = act_low.contains("confirm")
            || act_low.contains("announce")
            || act_low.contains("news")
            || form_text.contains("已知悉")
            || form_text.contains("我已阅读")
            || form_text.contains("确认公告")
            || form_text.contains("confirm");

        for caps in re_opening_tag().captures_iter(inner) {
            let tag = caps[1].to_ascii_lowercase();
            if tag != "input" && tag != "button" {
                continue;
            }
            let ia = parse_attrs(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
            let itype = ia
                .get("type")
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let iname = ia.get("name").map(String::as_str).unwrap_or("").trim();
            let ival = ia.get("value").map(String::as_str).unwrap_or("").trim();
            let low_name = iname.to_ascii_lowercase();
            let low_val = ival.to_ascii_lowercase();
            if itype == "password"
                || low_name.contains("captcha")
                || low_name.contains("imagestring")
            {
                has_risk = true;
                break;
            }
            if low_name.contains("confirm")
                || low_name.contains("announce")
                || low_name.contains("readed")
                || low_val.contains("confirm")
                || ival.contains("已知悉")
            {
                has_confirm = true;
            }
            if !iname.is_empty() {
                match itype.as_str() {
                    "hidden" | "submit" => {
                        form_body.insert(iname.to_owned(), ival.to_owned());
                    }
                    "checkbox" => {
                        form_body.insert(
                            iname.to_owned(),
                            if ival.is_empty() {
                                "1".into()
                            } else {
                                ival.to_owned()
                            },
                        );
                    }
                    _ => {}
                }
            }
        }
        if !has_risk && has_confirm {
            let target = if action.is_empty() {
                page_base.to_owned()
            } else {
                resolve_url(page_base, action)
            };
            return Some(ResolvedConfirmRequest {
                method,
                url: target,
                form_body,
                json_body: None,
                is_ajax: false,
            });
        }
    }

    // 6. Generic GET <a href="..."> confirmation link
    for (attr_raw, inner) in find_tag_blocks(body, "a") {
        let attrs = parse_attrs(&attr_raw);
        let Some(href) = attrs.get("href").map(|s| s.trim()) else {
            continue;
        };
        if is_disallowed_confirm_path(href) {
            continue;
        }
        let href_low = href.to_ascii_lowercase();
        let text = strip_html_plain(inner);
        let text_low = text.to_ascii_lowercase();
        let href_ok = has_announcement_confirm_semantic(&href_low);
        let text_ok = (text.contains("我已知悉")
            || text.contains("我已阅读")
            || text.contains("确认公告")
            || text_low.contains("confirm announcement")
            || text_low.contains("confirm news"))
            && (href_low.contains(".php") || href_low.contains('?'));
        if href_ok || text_ok {
            return Some(ResolvedConfirmRequest {
                method: "GET".into(),
                url: resolve_url(page_base, href),
                form_body: BTreeMap::new(),
                json_body: None,
                is_ajax: false,
            });
        }
    }

    None
}

// ============================================================================
// 5. Full PtSource (NexusPHP + M-Team API + Torznab + RSS + Keepalive/Checkin)
// ============================================================================

/// Return `true` when `auth_type` explicitly specifies an API-key / token authentication mode
/// (`"apikey"`, `"api_key"`, or `"token"`, trimmed and ASCII case-insensitive).
pub fn is_api_key_auth_type(auth_type: &str) -> bool {
    let normalized = auth_type.trim();
    normalized.eq_ignore_ascii_case(AUTH_API_KEY)
        || normalized.eq_ignore_ascii_case("api_key")
        || normalized.eq_ignore_ascii_case("token")
}

/// Shared predicate to determine whether a PT source configuration uses API-key authentication
/// rather than browser Cookie authentication.
///
/// Matches:
/// - explicit API-key `auth_type` (`"apikey"` / `"api_key"` / `"token"`);
/// - inherently API-key drivers (`"mteam_api"` / `"torznab"`);
/// - custom/unspecified drivers when an explicit `api_key` is provided without an explicit
///   `cookie` and `auth_type` is not `"cookie"` (excluding cookie-only web drivers `nexusphp`
///   and `web_visit`).
pub fn is_api_key_pt_config(
    driver: &str,
    auth_type: &str,
    has_explicit_cookie: bool,
    has_explicit_api_key: bool,
) -> bool {
    if is_api_key_auth_type(auth_type) {
        return true;
    }
    let drv = driver.trim();
    if drv.eq_ignore_ascii_case(DRIVER_MTEAM_API) || drv.eq_ignore_ascii_case(DRIVER_TORZNAB) {
        return true;
    }
    if auth_type.trim().eq_ignore_ascii_case(AUTH_COOKIE) {
        return false;
    }
    let is_web_cookie_driver =
        drv.eq_ignore_ascii_case(DRIVER_NEXUSPHP) || drv.eq_ignore_ascii_case("web_visit");
    !is_web_cookie_driver && has_explicit_api_key && !has_explicit_cookie
}

/// Configuration for a full-featured PT site instance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtSourceConfig {
    pub id: String,
    #[serde(default)]
    pub site_id: String,
    /// Optional driver override: `"nexusphp"` | `"mteam_api"` | `"torznab"` | `"custom_script"`
    #[serde(default)]
    pub driver: String,
    /// Optional auth mode override: `"cookie"` | `"apikey"` | `"api_key"` | `"token"`.
    #[serde(default)]
    pub auth_type: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_url: String,
    /// Legacy credential fallback: Cookie for NexusPHP/web_visit, or API key for M-Team/Torznab.
    /// Prefer setting explicit [`Self::cookie`] and [`Self::api_key`] so API keys are never
    /// injected into HTTP `Cookie` headers on web-based drivers.
    #[serde(default)]
    pub token: String,
    /// Explicit HTTP Cookie header for NexusPHP / `web_visit` / `custom_script` / Torznab.
    #[serde(default)]
    pub cookie: String,
    /// Explicit API key (`x-api-key` for M-Team API, `apikey` for Torznab, or `custom_script`).
    /// Never injected into HTTP `Cookie` headers on `nexusphp` / `web_visit` drivers.
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub passkey: String,
    #[serde(default)]
    pub rss_url: String,
    /// `"auto"` | `"rss_only"` | `"web_only"`
    #[serde(default)]
    pub feed_mode: String,
    #[serde(default = "default_true")]
    pub auto_confirm_announcement: bool,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub insecure_tls: bool,
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    #[serde(default)]
    pub site_config_yaml: String,
}

fn default_true() -> bool {
    true
}

#[derive(Default)]
struct RssCacheState {
    discovered_passkey: String,
    passkey_tried_at: Option<Instant>,
    cached_url: String,
    etag: String,
    last_modified: String,
    cached_items: Vec<SourceItem>,
}

/// Unified PT source supporting NexusPHP, M-Team official API, Torznab XML,
/// custom JS script adapters (`custom_script`), RSS auto-discovery with ETag/304,
/// detail lazy hydration, mandatory announcement confirmation, `.torrent` binary payload fetch,
/// keepalive, and check-in.
pub struct PtSource {
    id: String,
    preset: SitePreset,
    base_url: String,
    api_url: String,
    cookie: String,
    authorization: String,
    api_key: String,
    passkey: String,
    rss_url: String,
    feed_mode: String,
    auto_confirm_announcement: bool,
    user_agent: String,
    custom_adapter: Option<AdapterPackage>,
    custom_settings: BTreeMap<String, String>,
    http: reqwest::Client,
    rss_state: Mutex<RssCacheState>,
    announce_lock: AsyncMutex<Option<Instant>>,
}

fn custom_adapter_dirs(state_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(sd) = state_dir {
        dirs.push(sd.join("custom-adapters"));
        if let Some(parent) = sd.parent() {
            dirs.push(parent.join("custom-adapters"));
            if let Some(grandparent) = parent.parent() {
                dirs.push(grandparent.join("custom-adapters"));
            }
        }
    }
    dirs.push(PathBuf::from("data").join("custom-adapters"));
    dirs
}

fn load_custom_adapter_from_disk(
    adapter_id: &str,
    state_dir: Option<&Path>,
) -> Option<Result<(AdapterPackage, BTreeMap<String, String>)>> {
    let id = adapter_id.trim().to_ascii_lowercase();
    if id.is_empty() {
        return None;
    }
    for dir in custom_adapter_dirs(state_dir) {
        let pkg_path = dir.join(format!("{id}.json"));
        let Ok(raw) = std::fs::read(&pkg_path) else {
            continue;
        };
        let pkg = match ptadapter::parse_package_json(&raw) {
            Ok(p) => p,
            Err(e) => {
                return Some(Err(HexError::InvalidInput(format!(
                    "解析自定义适配包 {} 失败: {e}",
                    pkg_path.display()
                ))));
            }
        };
        let mut settings = BTreeMap::new();
        let settings_path = dir.join(format!("{id}.settings.json"));
        if let Ok(s_raw) = std::fs::read(&settings_path)
            && !s_raw.is_empty()
            && let Ok(parsed) = serde_json::from_slice::<BTreeMap<String, String>>(&s_raw)
        {
            settings = parsed;
        }
        return Some(Ok((pkg, settings)));
    }
    None
}

fn parse_adapter_publish_time(raw: &str) -> i64 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if s.chars().all(|c| c.is_ascii_digit())
        && let Ok(n) = s.parse::<i64>()
    {
        return if n > 10_000_000_000 { n / 1000 } else { n };
    }
    let ts = parse_rss_pubdate(s);
    if ts > 0 {
        return ts;
    }
    // Tolerate RFC1123/RFC2822 strings with mismatched weekday names (matching Go time.Parse)
    let without_wd = s.split_once(", ").map(|(_, rest)| rest.trim()).unwrap_or(s);
    if let Ok(dt) = DateTime::parse_from_str(without_wd, "%d %b %Y %H:%M:%S %z") {
        return dt.timestamp();
    }
    if let Some(stripped) = without_wd
        .strip_suffix(" UTC")
        .or_else(|| without_wd.strip_suffix(" GMT"))
        && let Ok(ndt) = NaiveDateTime::parse_from_str(stripped.trim(), "%d %b %Y %H:%M:%S")
    {
        return Utc.from_utc_datetime(&ndt).timestamp();
    }
    0
}

enum CustomPayloadAction {
    Resolved(SourcePayload),
    UseDownloadUrl(String),
}

impl PtSource {
    pub fn from_config(cfg: PtSourceConfig) -> Result<Self> {
        Self::from_config_with_custom_adapter(cfg, None, BTreeMap::new(), String::new())
    }

    /// Construct a `PtSource` with optional pre-loaded custom JS adapter package, settings,
    /// and `Authorization` header (for `driver == "custom_script"`).
    /// When `custom_adapter` is `None` and `driver == "custom_script"`, attempts to auto-load
    /// `<state_dir>/custom-adapters/<site_id>.json` + `<site_id>.settings.json`.
    pub fn from_config_with_custom_adapter(
        cfg: PtSourceConfig,
        custom_adapter: Option<AdapterPackage>,
        custom_settings: BTreeMap<String, String>,
        authorization: impl Into<String>,
    ) -> Result<Self> {
        let site_id = if cfg.site_id.trim().is_empty() {
            cfg.id.trim()
        } else {
            cfg.site_id.trim()
        };
        let drv_override = (!cfg.driver.trim().is_empty()).then_some(cfg.driver.as_str());
        let inline_yaml =
            (!cfg.site_config_yaml.trim().is_empty()).then_some(cfg.site_config_yaml.as_str());
        let mut preset =
            load_site_config(site_id, drv_override, cfg.state_dir.as_deref(), inline_yaml)?;

        let is_custom_script = preset.driver.eq_ignore_ascii_case(DRIVER_CUSTOM_SCRIPT);
        if is_custom_script {
            preset.driver = DRIVER_CUSTOM_SCRIPT.to_owned();
        }

        let (resolved_adapter, resolved_settings) = if is_custom_script {
            if let Some(mut pkg) = custom_adapter {
                pkg.normalize_and_validate()?;
                (Some(pkg), custom_settings)
            } else if let Some(loaded) =
                load_custom_adapter_from_disk(site_id, cfg.state_dir.as_deref())
            {
                let (pkg, mut disk_settings) = loaded?;
                for (k, v) in custom_settings {
                    disk_settings.insert(k, v);
                }
                (Some(pkg), disk_settings)
            } else {
                (None, custom_settings)
            }
        } else {
            (custom_adapter, custom_settings)
        };

        let base_url = if !cfg.base_url.trim().is_empty() {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        } else if !preset.base_url.trim().is_empty() {
            preset.base_url.clone()
        } else if is_custom_script {
            resolved_adapter
                .as_ref()
                .map(AdapterPackage::primary_base_url)
                .unwrap_or_default()
        } else {
            String::new()
        };
        if !is_custom_script && base_url.is_empty() {
            return Err(HexError::InvalidInput("站点 Web 地址不能为空".into()));
        }
        let api_url = if cfg.api_url.trim().is_empty() {
            preset.api_url.clone()
        } else {
            cfg.api_url.trim().trim_end_matches('/').to_owned()
        };
        let ua = if cfg.user_agent.trim().is_empty() {
            "Mozilla/5.0 (compatible; Hexgate-PT/1.0)".to_owned()
        } else {
            cfg.user_agent.trim().to_owned()
        };

        let proxy = (!cfg.proxy_url.trim().is_empty()).then_some(cfg.proxy_url.as_str());
        // Disable automatic redirects in client so we strip credentials on cross-origin redirects!
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .user_agent(&ua);
        if cfg.insecure_tls {
            builder = builder.danger_accept_invalid_certs(true);
        }
        if let Some(p) = proxy {
            match p.trim().to_ascii_lowercase().as_str() {
                "direct" | "none" | "off" => builder = builder.no_proxy(),
                _ => {
                    let px = reqwest::Proxy::all(p)
                        .map_err(|e| HexError::InvalidInput(format!("无效代理地址 {p:?}: {e}")))?;
                    builder = builder.proxy(px);
                }
            }
        }
        let http = builder
            .build()
            .map_err(|e| HexError::Network(e.to_string()))?;

        let token = cfg.token.trim().to_owned();
        let explicit_cookie = cfg.cookie.trim().to_owned();
        let explicit_api_key = cfg.api_key.trim().to_owned();
        let cfg_auth_type = cfg.auth_type.trim();
        let is_mteam_api = preset.driver.eq_ignore_ascii_case(DRIVER_MTEAM_API);
        let is_torznab = preset.driver.eq_ignore_ascii_case(DRIVER_TORZNAB);
        let auth_type_for_detect = if !cfg_auth_type.is_empty() {
            cfg_auth_type
        } else if is_api_key_auth_type(&preset.auth_type) {
            preset.auth_type.trim()
        } else {
            ""
        };
        let is_api_key_mode = is_api_key_pt_config(
            &preset.driver,
            auth_type_for_detect,
            !explicit_cookie.is_empty(),
            !explicit_api_key.is_empty(),
        );
        if is_api_key_mode {
            preset.auth_type = AUTH_API_KEY.to_owned();
            preset.keepalive_mode = KEEPALIVE_MODE_MANUAL_ONLY.to_owned();
            if let Some(ck) = &mut preset.checkin {
                ck.supported = false;
            }
        } else if cfg_auth_type.eq_ignore_ascii_case(AUTH_COOKIE) {
            preset.auth_type = AUTH_COOKIE.to_owned();
        }

        let (cookie, api_key) = if is_torznab || (is_custom_script && is_api_key_mode) {
            // Torznab or API-key / token-based custom_script: `token` falls back ONLY to `api_key`,
            // never copied into `cookie` (while preserving any explicitly configured `cookie`).
            let resolved_api_key = if !explicit_api_key.is_empty() {
                explicit_api_key
            } else {
                token
            };
            (explicit_cookie, resolved_api_key)
        } else if is_custom_script {
            // Cookie-based (or unspecified auth_type without explicit api_key) custom_script:
            // `token` falls back ONLY to `cookie`, never copied into `api_key`.
            let resolved_cookie = if !explicit_cookie.is_empty() {
                explicit_cookie
            } else {
                token
            };
            (resolved_cookie, explicit_api_key)
        } else if is_mteam_api || is_api_key_mode {
            // M-Team API or non-preset API-key site (explicit auth_type = apikey/api_key/token):
            // NEVER inject `token` or `api_key` into HTTP `Cookie` header.
            let resolved_api_key = if !explicit_api_key.is_empty() {
                explicit_api_key
            } else {
                token
            };
            (String::new(), resolved_api_key)
        } else {
            // nexusphp / web_visit / cookie-based web drivers:
            // only read browser Cookie from `cookie` or fallback `token`, NEVER `api_key`.
            let resolved_cookie = if !explicit_cookie.is_empty() {
                explicit_cookie
            } else {
                token
            };
            (resolved_cookie, String::new())
        };

        let feed_mode = match cfg.feed_mode.trim().to_ascii_lowercase().as_str() {
            "rss_only" => "rss_only",
            "web_only" => "web_only",
            _ => "auto",
        }
        .to_owned();

        Ok(Self {
            id: if cfg.id.trim().is_empty() {
                preset.id.clone()
            } else {
                cfg.id.trim().to_owned()
            },
            preset,
            base_url,
            api_url,
            cookie,
            authorization: authorization.into().trim().to_owned(),
            api_key,
            passkey: cfg.passkey.trim().to_owned(),
            rss_url: cfg.rss_url.trim().to_owned(),
            feed_mode,
            auto_confirm_announcement: cfg.auto_confirm_announcement,
            user_agent: ua,
            custom_adapter: resolved_adapter,
            custom_settings: resolved_settings,
            http,
            rss_state: Mutex::new(RssCacheState::default()),
            announce_lock: AsyncMutex::new(None),
        })
    }

    /// Attach or override the custom JS adapter package, settings, and `Authorization` credential.
    pub fn with_custom_adapter(
        mut self,
        mut pkg: AdapterPackage,
        settings: BTreeMap<String, String>,
        authorization: impl Into<String>,
    ) -> Self {
        let _ = pkg.normalize_and_validate();
        if self.base_url.trim().is_empty() {
            self.base_url = pkg.primary_base_url();
        }
        self.custom_adapter = Some(pkg);
        self.custom_settings = settings;
        let auth = authorization.into();
        if !auth.trim().is_empty() {
            self.authorization = auth.trim().to_owned();
        }
        self
    }

    pub fn custom_adapter(&self) -> Option<&AdapterPackage> {
        self.custom_adapter.as_ref()
    }

    fn custom_script_opts(&self) -> RuntimeOptions {
        let mut settings = self.custom_settings.clone();
        if !self.passkey.is_empty()
            && settings
                .get("passkey")
                .map(String::as_str)
                .unwrap_or("")
                .is_empty()
        {
            settings.insert("passkey".into(), self.passkey.clone());
        }
        RuntimeOptions {
            base_url: self.base_url.clone(),
            credentials: AdapterCredentials {
                cookie: self.cookie.clone(),
                authorization: self.authorization.clone(),
                api_key: self.api_key.clone(),
                passkey: self.passkey.clone(),
                rss_url: self.rss_url.clone(),
                user_agent: self.user_agent.clone(),
                settings,
            },
            timeout: ptadapter::DEFAULT_EXEC_TIMEOUT,
            allow_http_local_ports: true,
        }
    }

    /// Convert custom adapter `AdapterItem` records into normalized `SourceItem`s.
    pub fn convert_adapter_items(&self, items: Vec<AdapterItem>) -> Vec<SourceItem> {
        let provider = if !self.preset.id.is_empty() {
            self.preset.id.clone()
        } else if let Some(ref pkg) = self.custom_adapter {
            pkg.id.clone()
        } else {
            self.id.clone()
        };

        let mut out = Vec::with_capacity(items.len());
        for it in items {
            let title = it.title.trim().to_owned();
            if title.is_empty() {
                continue;
            }
            let download_url = it.download_url.trim().to_owned();
            let is_magnet = download_url.to_ascii_lowercase().starts_with("magnet:?");
            let source_kind = if is_magnet { "magnet" } else { "torrent" };
            let info_hash = if is_magnet {
                extract_magnet_info_hash(&download_url).unwrap_or_default()
            } else {
                String::new()
            };
            let published_at = parse_adapter_publish_time(&it.publish_time);
            let download_factor = if it.free {
                Some(0.0)
            } else if it.free_factor > 0.0 {
                Some(it.free_factor)
            } else {
                Some(1.0)
            };
            out.push(SourceItem {
                external_id: it.torrent_id.trim().to_owned(),
                source_kind: source_kind.into(),
                provider: provider.clone(),
                category: it.category.trim().to_owned(),
                title,
                subtitle: it.subtitle.trim().to_owned(),
                detail_url: it.page_url.trim().to_owned(),
                download_url,
                info_hash,
                imdb_id: it.imdb_id.trim().to_owned(),
                size_bytes: it.size_bytes,
                seeders: Some(it.seeders),
                leechers: Some(it.leechers),
                published_at,
                download_factor,
                hit_and_run: Some(it.hr),
                ..Default::default()
            });
        }
        out
    }

    async fn search_custom_script(
        &self,
        query: &SearchQuery,
        limit: usize,
    ) -> Result<Vec<SourceItem>> {
        let Some(pkg) = self.custom_adapter.as_ref() else {
            return Err(HexError::InvalidInput("自定义脚本适配包未加载".into()));
        };
        let op = if pkg.supports_operation("search") {
            "search"
        } else if pkg.supports_operation("latest") {
            "latest"
        } else {
            return Err(HexError::Unsupported(format!(
                "适配包 {} 未实现 search 操作",
                pkg.id
            )));
        };
        let input = ExecutionInput {
            query: query.keyword.clone(),
            imdb_id: query.imdb_id.clone().unwrap_or_default(),
            tmdb_id: query.tmdb_id.unwrap_or(0),
            media_type: query.media_type.clone(),
            page: 1,
            max_pages: 2,
            limit: if limit == 0 { 50 } else { limit },
            torrent_id: String::new(),
            download_url: String::new(),
        };
        let items = ptadapter::execute_items_with_http_client(
            pkg,
            op,
            &input,
            &self.custom_script_opts(),
            Some(self.http.clone()),
        )
        .await?;
        Ok(self.convert_adapter_items(items))
    }

    async fn feed_custom_script(&self, since_unix: i64, limit: usize) -> Result<Vec<SourceItem>> {
        let Some(pkg) = self.custom_adapter.as_ref() else {
            return Err(HexError::InvalidInput("自定义脚本适配包未加载".into()));
        };
        let op = if self.feed_mode == "rss_only" && pkg.supports_operation("rss") {
            "rss"
        } else if self.feed_mode == "web_only" && pkg.supports_operation("latest") {
            "latest"
        } else if !self.rss_url.trim().is_empty() && pkg.supports_operation("rss") {
            "rss"
        } else if pkg.supports_operation("latest") {
            "latest"
        } else if pkg.supports_operation("rss") {
            "rss"
        } else {
            return Err(HexError::Unsupported(format!(
                "适配包 {} 未实现 latest 或 rss 操作",
                pkg.id
            )));
        };
        let input = ExecutionInput {
            page: 1,
            max_pages: 1,
            limit: if limit == 0 { 50 } else { limit },
            ..Default::default()
        };
        let items = ptadapter::execute_items_with_http_client(
            pkg,
            op,
            &input,
            &self.custom_script_opts(),
            Some(self.http.clone()),
        )
        .await?;
        let mut out = self.convert_adapter_items(items);
        if since_unix > 0 {
            out.retain(|it| it.published_at == 0 || it.published_at >= since_unix);
        }
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn payload_custom_script(
        &self,
        download_url: &str,
        external_id: &str,
    ) -> Result<Option<CustomPayloadAction>> {
        let Some(pkg) = self.custom_adapter.as_ref() else {
            return Ok(None);
        };
        if !pkg.supports_operation("download") {
            return Ok(None);
        }
        let res = ptadapter::execute_download_with_http_client(
            pkg,
            &ExecutionInput {
                torrent_id: external_id.trim().to_owned(),
                download_url: download_url.trim().to_owned(),
                ..Default::default()
            },
            &self.custom_script_opts(),
            Some(self.http.clone()),
        )
        .await?;
        let b64 = res.torrent_base64.trim();
        if !b64.is_empty() {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| {
                    HexError::InvalidInput(format!("脚本返回的 torrent_base64 解码失败: {e}"))
                })?;
            if raw.len() > ptadapter::MAX_TORRENT_BYTES {
                return Err(HexError::InvalidInput(
                    "种子载荷超过 10 MiB 安全上限".into(),
                ));
            }
            let meta = parse_torrent_metadata(&raw)
                .map_err(|e| HexError::Parse(format!("脚本返回的种子 Bencode 校验失败: {e}")))?;
            let file_name = if !res.file_name.trim().is_empty() {
                res.file_name.trim().to_owned()
            } else {
                meta.name
            };
            return Ok(Some(CustomPayloadAction::Resolved(SourcePayload {
                kind: "torrent".into(),
                payload_b64: b64.to_owned(),
                info_hash: meta.info_hash,
                file_name,
                size_bytes: meta.total_size,
                ..Default::default()
            })));
        }
        let dl = res.download_url.trim();
        if !dl.is_empty() {
            if dl.to_ascii_lowercase().starts_with("magnet:?") {
                return Ok(Some(CustomPayloadAction::Resolved(SourcePayload {
                    kind: "magnet".into(),
                    info_hash: extract_magnet_info_hash(dl).unwrap_or_default(),
                    magnet: dl.to_owned(),
                    ..Default::default()
                })));
            }
            return Ok(Some(CustomPayloadAction::UseDownloadUrl(dl.to_owned())));
        }
        Ok(None)
    }

    pub fn preset(&self) -> &SitePreset {
        &self.preset
    }

    pub fn is_trusted_origin(&self, raw_url: &str) -> bool {
        let Ok(target) = reqwest::Url::parse(raw_url) else {
            return false;
        };
        for base in [&self.base_url, &self.api_url] {
            if !base.is_empty()
                && let Ok(bu) = reqwest::Url::parse(base)
                && same_url_origin(&bu, &target)
            {
                return true;
            }
        }
        false
    }

    /// Build a NexusPHP search URL using IMDb / Douban / Title `search_area` mapping.
    pub fn build_nexus_search_url(
        &self,
        query: &SearchQuery,
        douban_id: Option<&str>,
    ) -> Result<String> {
        let path = if self.preset.search_path.starts_with('/') {
            self.preset.search_path.clone()
        } else {
            format!("/{}", self.preset.search_path)
        };
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.base_url))
            .map_err(|e| HexError::InvalidInput(format!("无效站点地址: {e}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in &self.preset.extra_query {
                pairs.append_pair(k, v);
            }
            let imdb = query.imdb_id.as_deref().unwrap_or("").trim();
            let douban = douban_id.unwrap_or("").trim();
            let kw = query.keyword.trim();

            if !imdb.is_empty() && !self.preset.imdb_area_val.is_empty() {
                pairs.append_pair(&self.preset.search_param, imdb);
                if !self.preset.search_area_key.is_empty() {
                    pairs.append_pair(&self.preset.search_area_key, &self.preset.imdb_area_val);
                }
            } else if !douban.is_empty() && !self.preset.douban_area_val.is_empty() {
                pairs.append_pair(&self.preset.search_param, douban);
                if !self.preset.search_area_key.is_empty() {
                    pairs.append_pair(&self.preset.search_area_key, &self.preset.douban_area_val);
                }
            } else if !kw.is_empty() {
                pairs.append_pair(&self.preset.search_param, kw);
                if !self.preset.search_area_key.is_empty() && !self.preset.title_area_val.is_empty()
                {
                    pairs.append_pair(&self.preset.search_area_key, &self.preset.title_area_val);
                }
            }
        }
        Ok(url.to_string())
    }

    /// Perform a GET request following up to 10 redirects while stripping credentials on cross-origin hops.
    async fn safe_get(
        &self,
        target_url: &str,
        include_cookie: bool,
        extra_headers: &[(&str, &str)],
    ) -> Result<(u16, String, reqwest::header::HeaderMap, Vec<u8>)> {
        let mut cur_url = reqwest::Url::parse(target_url)
            .map_err(|e| HexError::InvalidInput(format!("invalid url {target_url:?}: {e}")))?;
        let origin_url = cur_url.clone();

        for hop in 0..=10 {
            let mut req = self
                .http
                .get(cur_url.clone())
                .header("User-Agent", &self.user_agent);
            let trusted =
                same_url_origin(&origin_url, &cur_url) && self.is_trusted_origin(cur_url.as_str());
            if include_cookie && trusted && !self.cookie.is_empty() {
                req = req.header("Cookie", &self.cookie);
            }
            if trusted {
                for (k, v) in &self.preset.headers {
                    if !k.trim().is_empty() {
                        req = req.header(k.as_str(), v.as_str());
                    }
                }
            }
            for (k, v) in extra_headers {
                req = req.header(*k, *v);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("请求站点失败: {e}")))?;
            let status = resp.status();
            if status.is_redirection()
                && let Some(loc) = resp.headers().get(reqwest::header::LOCATION)
                && let Ok(loc_str) = loc.to_str()
            {
                let loc_trimmed = loc_str.trim();
                if loc_trimmed.to_ascii_lowercase().starts_with("magnet:?") {
                    return Ok((
                        status.as_u16(),
                        loc_trimmed.to_owned(),
                        resp.headers().clone(),
                        Vec::new(),
                    ));
                }
                if hop >= 10 {
                    return Err(HexError::Network("stopped after 10 redirects".into()));
                }
                cur_url = cur_url
                    .join(loc_trimmed)
                    .map_err(|_| HexError::InvalidInput("invalid redirect url".into()))?;
                continue;
            }
            let headers = resp.headers().clone();
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| HexError::Network(format!("读取响应失败: {e}")))?;
            return Ok((
                status.as_u16(),
                cur_url.to_string(),
                headers,
                bytes.to_vec(),
            ));
        }
        Err(HexError::Network("stopped after 10 redirects".into()))
    }

    async fn fetch_nexus_page(
        &self,
        target_url: &str,
    ) -> Result<(u16, String, reqwest::header::HeaderMap, Vec<u8>, bool)> {
        let (status, final_url, headers, raw) = self.safe_get(target_url, true, &[]).await?;
        if status >= 400 || !self.auto_confirm_announcement || self.cookie.is_empty() {
            return Ok((status, final_url, headers, raw, false));
        }
        let body = String::from_utf8_lossy(&raw);
        if !is_mandatory_announcement_page(&final_url, &body) || has_verification_challenge(&body) {
            return Ok((status, final_url, headers, raw, false));
        }
        if self.try_confirm_announcement(&final_url, &body).await? {
            let (s2, u2, h2, r2) = self.safe_get(target_url, true, &[]).await?;
            return Ok((s2, u2, h2, r2, true));
        }
        Ok((status, final_url, headers, raw, false))
    }

    async fn try_confirm_announcement(&self, page_url: &str, body: &str) -> Result<bool> {
        let mut last = self.announce_lock.lock().await;
        if let Some(ts) = *last
            && ts.elapsed() < Duration::from_secs(8)
        {
            return Ok(true);
        }
        let Some(action) =
            resolve_announcement_confirm_action(&self.preset, &self.base_url, page_url, body)
        else {
            return Ok(false);
        };
        if !self.is_trusted_origin(&action.url) {
            return Ok(false);
        }

        let method =
            reqwest::Method::from_bytes(action.method.as_bytes()).unwrap_or(reqwest::Method::POST);
        let mut req_url = action.url.clone();
        if method == reqwest::Method::GET
            && !action.form_body.is_empty()
            && let Ok(mut u) = reqwest::Url::parse(&req_url)
        {
            {
                let mut pairs = u.query_pairs_mut();
                for (k, v) in &action.form_body {
                    pairs.append_pair(k, v);
                }
            }
            req_url = u.to_string();
        }
        let mut req = self
            .http
            .request(method.clone(), &req_url)
            .header("User-Agent", &self.user_agent)
            .header("Referer", page_url);
        if !self.cookie.is_empty() {
            req = req.header("Cookie", &self.cookie);
        }
        if action.is_ajax {
            req = req.header("X-Requested-With", "XMLHttpRequest");
        }
        if method != reqwest::Method::GET {
            if let Some(json_body) = action.json_body {
                req = req
                    .header("Content-Type", "application/json; charset=UTF-8")
                    .body(json_body);
            } else {
                req = req.form(&action.form_body);
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("announcement confirm failed: {e}")))?;
        if resp.status().as_u16() >= 400 {
            return Ok(false);
        }
        *last = Some(Instant::now());
        Ok(true)
    }

    // ---- NexusPHP Search / Feed / Detail ----

    pub async fn search_nexusphp(
        &self,
        query: &SearchQuery,
        douban_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SourceItem>> {
        let target = self.build_nexus_search_url(query, douban_id)?;
        let (status, final_url, _hdrs, raw, _) = self.fetch_nexus_page(&target).await?;
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!(
                "站点 Cookie/认证失效: HTTP {status}"
            )));
        }
        if status == 429 {
            return Err(HexError::RateLimited("触发站点限流: HTTP 429".into()));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!(
                "站点返回异常状态: HTTP {status}"
            )));
        }
        if final_url.to_ascii_lowercase().contains("login.php") {
            return Err(HexError::Auth("站点已跳转登录页，请更新 Cookie".into()));
        }
        let html = String::from_utf8_lossy(&raw);
        let pk = self.effective_passkey_cached();
        parse_nexusphp_html_list(&html, &self.base_url, &self.preset, &pk, limit)
    }

    fn effective_passkey_cached(&self) -> String {
        if !self.passkey.is_empty() {
            return self.passkey.clone();
        }
        self.rss_state
            .lock()
            .map(|s| s.discovered_passkey.clone())
            .unwrap_or_default()
    }

    /// Discover passkey from `/usercp.php` and `/getrss.php` (cached for 30m on miss).
    pub async fn discover_passkey(&self, force: bool) -> Option<String> {
        if !force {
            if !self.passkey.is_empty() {
                return Some(self.passkey.clone());
            }
            if let Ok(st) = self.rss_state.lock() {
                if !st.discovered_passkey.is_empty() {
                    return Some(st.discovered_passkey.clone());
                }
                if let Some(tried) = st.passkey_tried_at
                    && tried.elapsed() < Duration::from_secs(1800)
                {
                    return None;
                }
            }
        }
        if self.cookie.is_empty() || self.preset.auto_rss_disabled {
            return (!self.passkey.is_empty()).then(|| self.passkey.clone());
        }

        let mut found = None;
        for page in ["/usercp.php", "/getrss.php"] {
            let url = format!("{}{page}", self.base_url);
            if let Ok((status, _u, _h, raw, _)) = self.fetch_nexus_page(&url).await
                && status < 400
            {
                let body = String::from_utf8_lossy(&raw);
                if let Some(pk) = extract_passkey_from_html(&body) {
                    found = Some(pk);
                    break;
                }
            }
        }
        if let Ok(mut st) = self.rss_state.lock() {
            st.passkey_tried_at = Some(Instant::now());
            if let Some(ref pk) = found {
                st.discovered_passkey = pk.clone();
            }
        }
        found.or_else(|| (!self.passkey.is_empty()).then(|| self.passkey.clone()))
    }

    /// Assemble standard NexusPHP `torrentrss.php` URL from passkey and preset.
    pub fn build_auto_rss_url(&self, passkey: &str, limit: usize) -> Result<String> {
        if self.preset.auto_rss_disabled {
            return Err(HexError::Unsupported(format!(
                "站点 {} 不支持标准 passkey RSS 自动拼接，请手填 rss_url",
                self.preset.id
            )));
        }
        let pk = passkey.trim();
        if pk.is_empty() {
            return Err(HexError::InvalidInput("缺少 passkey".into()));
        }
        let rss_path = if self.preset.rss_path.trim().is_empty() {
            "/torrentrss.php".to_owned()
        } else if self.preset.rss_path.starts_with('/') {
            self.preset.rss_path.clone()
        } else {
            format!("/{}", self.preset.rss_path)
        };
        let mut url = reqwest::Url::parse(&format!("{}{rss_path}", self.base_url))
            .map_err(|e| HexError::InvalidInput(format!("构造 RSS 链接失败: {e}")))?;
        let rows = if limit == 0 { 50 } else { limit.min(100) };
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("rows", &rows.to_string());
            pairs.append_pair("linktype", "dl");
            pairs.append_pair("ismalldescr", "1");
            for (k, v) in &self.preset.rss_query {
                if !k.trim().is_empty() {
                    pairs.append_pair(k.trim(), v);
                }
            }
            pairs.append_pair("passkey", pk);
        }
        Ok(url.to_string())
    }

    /// Discover NexusPHP passkey and compute automatic `torrentrss.php` URL without overwriting
    /// custom `rss_url` (aligned with Go `internal/server/pt_rss_autofill.go`).
    pub async fn discover_rss(&self, force: bool) -> PtRssDiscoverResult {
        let supported = !self.preset.auto_rss_disabled
            && self.preset.driver.eq_ignore_ascii_case(DRIVER_NEXUSPHP);
        let custom_rss_url = self.rss_url.clone();
        if !supported {
            let effective_rss_url = custom_rss_url.clone();
            let feed_channel = if !effective_rss_url.is_empty() {
                "custom_rss"
            } else {
                "web"
            };
            return PtRssDiscoverResult {
                supported: false,
                auto_rss_disabled: self.preset.auto_rss_disabled,
                passkey: self.passkey.clone(),
                auto_rss_url: String::new(),
                custom_rss_url,
                effective_rss_url,
                feed_channel: feed_channel.into(),
                discovered: false,
                message: format!(
                    "站点 {} ({}) 不支持自动提取 Passkey 拼接 RSS",
                    self.preset.id, self.preset.driver
                ),
            };
        }

        let discovered_pk = self.discover_passkey(force).await.unwrap_or_default();
        let auto_rss_url = if !discovered_pk.is_empty() {
            self.build_auto_rss_url(&discovered_pk, 50)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let effective_rss_url = if !custom_rss_url.is_empty() {
            custom_rss_url.clone()
        } else {
            auto_rss_url.clone()
        };
        let feed_channel = if !custom_rss_url.is_empty() {
            "custom_rss"
        } else if !auto_rss_url.is_empty() {
            "auto_rss"
        } else {
            "web"
        };
        let discovered = !discovered_pk.is_empty() || !auto_rss_url.is_empty();
        let message = if discovered {
            format!(
                "已发现站点 {} Passkey 并生成自动 RSS 订阅链接",
                self.preset.id
            )
        } else {
            format!("未能从站点 {} 提取到 Passkey", self.preset.id)
        };
        PtRssDiscoverResult {
            supported: true,
            auto_rss_disabled: false,
            passkey: discovered_pk,
            auto_rss_url,
            custom_rss_url,
            effective_rss_url,
            feed_channel: feed_channel.into(),
            discovered,
            message,
        }
    }

    /// Dispatch standard PT plugin actions: `discover_rss` (with `discover_passkey` alias),
    /// `keepalive`, `checkin`/`signin`, `diagnose`, and `fetch_rss`.
    pub async fn execute_action(
        &self,
        action_id: &str,
        params: &Value,
    ) -> Result<SourceActionResponse> {
        let act = action_id.trim().to_ascii_lowercase();
        match act.as_str() {
            "discover_rss" | "discover_passkey" => {
                let force = params.get("force").and_then(Value::as_bool).unwrap_or(true);
                let res = self.discover_rss(force).await;
                let mut data = serde_json::to_value(&res).unwrap_or(Value::Null);
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("found".into(), json!(!res.passkey.is_empty()));
                    obj.insert("passkey_length".into(), json!(res.passkey.len()));
                }
                Ok(SourceActionResponse {
                    ok: res.discovered || !res.effective_rss_url.is_empty(),
                    message: res.message,
                    data,
                })
            }
            "keepalive" => {
                let res = self.keepalive().await;
                Ok(SourceActionResponse {
                    ok: res.ok,
                    message: res.message.clone(),
                    data: serde_json::to_value(&res).unwrap_or(Value::Null),
                })
            }
            "checkin" | "signin" => {
                let res = self.checkin().await;
                Ok(SourceActionResponse {
                    ok: res.ok,
                    message: res.message.clone(),
                    data: serde_json::to_value(&res).unwrap_or(Value::Null),
                })
            }
            "diagnose" => {
                let d = self.diagnose().await?;
                Ok(SourceActionResponse {
                    ok: d.ok,
                    message: d.message.clone(),
                    data: serde_json::to_value(&d).unwrap_or(Value::Null),
                })
            }
            "fetch_rss" => {
                let url = params
                    .get("rss_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.rss_url.clone());
                let redact = params
                    .get("passkey_redacted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let items = fetch_pt_rss_feed_with_auth(
                    &self.http,
                    &url,
                    &self.preset.id,
                    &self.preset.name,
                    (!self.cookie.is_empty()).then_some(self.cookie.as_str()),
                    (!self.base_url.is_empty()).then_some(self.base_url.as_str()),
                    redact,
                )
                .await?;
                Ok(SourceActionResponse {
                    ok: true,
                    message: format!("解析到 {} 条 RSS 种子", items.len()),
                    data: json!({ "count": items.len(), "items": items }),
                })
            }
            other => Err(HexError::InvalidInput(format!(
                "unsupported PT action: {other}"
            ))),
        }
    }

    /// Fetch RSS feed with ETag / Last-Modified 304 conditional caching.
    pub async fn fetch_rss_feed(
        &self,
        rss_url: &str,
        since_unix: i64,
        limit: usize,
        use_conditional_cache: bool,
    ) -> Result<Vec<SourceItem>> {
        let mut extra_hdrs: Vec<(&str, String)> = vec![(
            "Accept",
            "application/rss+xml, application/xml, text/xml;q=0.9, */*;q=0.8".into(),
        )];
        if use_conditional_cache
            && let Ok(st) = self.rss_state.lock()
            && st.cached_url == rss_url
        {
            if !st.etag.is_empty() {
                extra_hdrs.push(("If-None-Match", st.etag.clone()));
            }
            if !st.last_modified.is_empty() {
                extra_hdrs.push(("If-Modified-Since", st.last_modified.clone()));
            }
        }
        let hdr_refs: Vec<(&str, &str)> =
            extra_hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();

        let (mut status, _u, mut hdrs, mut raw) = self.safe_get(rss_url, false, &hdr_refs).await?;
        if (status == 401 || status == 403)
            && !self.cookie.is_empty()
            && self.is_trusted_origin(rss_url)
        {
            let (s2, _u2, h2, r2) = self.safe_get(rss_url, true, &hdr_refs).await?;
            status = s2;
            hdrs = h2;
            raw = r2;
        }
        if status == 304 {
            if let Ok(st) = self.rss_state.lock()
                && st.cached_url == rss_url
            {
                let mut items = st.cached_items.clone();
                if since_unix > 0 {
                    items.retain(|it| it.published_at == 0 || it.published_at >= since_unix);
                }
                if limit > 0 && items.len() > limit {
                    items.truncate(limit);
                }
                return Ok(items);
            }
            return Ok(Vec::new());
        }
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!("RSS 鉴权失败: HTTP {status}")));
        }
        if status == 429 {
            return Err(HexError::RateLimited("RSS 触发限流: HTTP 429".into()));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!("RSS 异常状态: HTTP {status}")));
        }

        let xml = String::from_utf8_lossy(&raw);
        let effective_base = if !self.base_url.trim().is_empty() {
            self.base_url.as_str()
        } else {
            rss_url
        };
        let mut items = parse_torznab_rss_items_with_base(
            &xml,
            &self.preset.id,
            effective_base,
            &self.preset.selectors.download_hint,
            &self.preset.download_path,
        )?;
        let pk = self.effective_passkey_cached();
        for it in &mut items {
            if !it.download_url.is_empty()
                && !pk.is_empty()
                && self.is_trusted_origin(&it.download_url)
                && !it.download_url.to_ascii_lowercase().contains("passkey=")
            {
                let sep = if it.download_url.contains('?') {
                    '&'
                } else {
                    '?'
                };
                it.download_url
                    .push_str(&format!("{sep}passkey={}", urlencoding::encode(&pk)));
            }
        }

        if use_conditional_cache && let Ok(mut st) = self.rss_state.lock() {
            st.cached_url = rss_url.to_owned();
            st.etag = hdrs
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim()
                .to_owned();
            st.last_modified = hdrs
                .get("last-modified")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim()
                .to_owned();
            st.cached_items = items.clone();
        }

        if since_unix > 0 {
            items.retain(|it| it.published_at == 0 || it.published_at >= since_unix);
        }
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        Ok(items)
    }

    /// Lazily hydrate detail page metadata (Free/H&R/seeders/IMDb/Douban) for an RSS candidate.
    pub async fn fetch_detail(&self, external_id: &str, detail_url: &str) -> Result<SourceItem> {
        if self.preset.driver == DRIVER_MTEAM_API {
            return self.get_mteam_detail(external_id, detail_url).await;
        }
        let target = if !detail_url.trim().is_empty() {
            detail_url.trim().to_owned()
        } else if !external_id.trim().is_empty() {
            format!(
                "{}/details.php?id={}",
                self.base_url,
                urlencoding::encode(external_id.trim())
            )
        } else {
            return Err(HexError::InvalidInput(
                "缺少 detail_url 或 external_id".into(),
            ));
        };
        if !self.is_trusted_origin(&target) {
            return Err(HexError::InvalidInput(format!(
                "拒绝访问非本站详情地址: {target}"
            )));
        }
        if self.cookie.is_empty() {
            return Err(HexError::Auth(format!(
                "站点 {} 未配置 Cookie，无法拉取详情页",
                self.preset.id
            )));
        }
        let (status, final_url, _h, raw, _) = self.fetch_nexus_page(&target).await?;
        if status == 401 || status == 403 || final_url.to_ascii_lowercase().contains("login.php") {
            return Err(HexError::Auth(format!("详情页鉴权失败: HTTP {status}")));
        }
        if status == 429 {
            return Err(HexError::RateLimited("详情页触发限流: HTTP 429".into()));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!("详情页异常: HTTP {status}")));
        }
        let html = String::from_utf8_lossy(&raw);
        parse_nexusphp_detail_html(&html, &self.base_url, &target, external_id, &self.preset)
    }

    // ---- M-Team Official API Engine ----

    fn mteam_api_base(&self) -> &str {
        if !self.api_url.is_empty() {
            &self.api_url
        } else {
            &self.base_url
        }
    }

    pub async fn search_mteam_api(
        &self,
        query: &SearchQuery,
        douban_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SourceItem>> {
        let mut kw = query.keyword.trim().to_owned();
        if kw.is_empty() {
            if let Some(imdb) = &query.imdb_id
                && !imdb.trim().is_empty()
            {
                kw = imdb.trim().to_owned();
            } else if let Some(db) = douban_id
                && !db.trim().is_empty()
            {
                kw = db.trim().to_owned();
            }
        }
        let page_size = if limit == 0 || limit > 100 { 30 } else { limit };
        let mode = match query.media_type.trim().to_ascii_lowercase().as_str() {
            "movie" => "movie",
            "tv" => "tvshow",
            _ => "normal",
        };
        let mut payload = json!({
            "mode": mode,
            "pageNumber": 1,
            "pageSize": page_size,
            "visible": 1,
        });
        if !kw.is_empty() {
            payload["keyword"] = json!(kw);
        }
        self.query_mteam_search(payload).await
    }

    async fn send_mteam_post_json(
        &self,
        initial_url: &str,
        payload: &Value,
    ) -> Result<reqwest::Response> {
        let mut cur_url = reqwest::Url::parse(initial_url)
            .map_err(|e| HexError::InvalidInput(format!("无效 M-Team URL: {e}")))?;
        let origin_url = cur_url.clone();
        for hop in 0..=10 {
            let mut req = self
                .http
                .post(cur_url.clone())
                .header("User-Agent", &self.user_agent)
                .header("Accept", "application/json")
                .json(payload);
            if same_url_origin(&origin_url, &cur_url) && !self.api_key.is_empty() {
                req = req.header("x-api-key", &self.api_key);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("请求 M-Team API 失败: {e}")))?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == 10 {
                    return Err(HexError::Network("M-Team API 重定向次数超过上限".into()));
                }
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(resp);
                };
                cur_url = cur_url
                    .join(loc)
                    .map_err(|e| HexError::Network(format!("无效的 M-Team 重定向: {e}")))?;
                continue;
            }
            return Ok(resp);
        }
        Err(HexError::Network("M-Team API 重定向次数超过上限".into()))
    }

    async fn send_mteam_post_form(
        &self,
        initial_url: &str,
        form: &[(&str, &str)],
    ) -> Result<reqwest::Response> {
        let mut cur_url = reqwest::Url::parse(initial_url)
            .map_err(|e| HexError::InvalidInput(format!("无效 M-Team URL: {e}")))?;
        let origin_url = cur_url.clone();
        for hop in 0..=10 {
            let mut req = self
                .http
                .post(cur_url.clone())
                .header("User-Agent", &self.user_agent)
                .header("Accept", "application/json")
                .form(form);
            if same_url_origin(&origin_url, &cur_url) && !self.api_key.is_empty() {
                req = req.header("x-api-key", &self.api_key);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("请求 M-Team API 失败: {e}")))?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == 10 {
                    return Err(HexError::Network("M-Team API 重定向次数超过上限".into()));
                }
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(resp);
                };
                cur_url = cur_url
                    .join(loc)
                    .map_err(|e| HexError::Network(format!("无效的 M-Team 重定向: {e}")))?;
                continue;
            }
            return Ok(resp);
        }
        Err(HexError::Network("M-Team API 重定向次数超过上限".into()))
    }

    async fn query_mteam_search(&self, payload: Value) -> Result<Vec<SourceItem>> {
        let url = format!("{}/api/torrent/search", self.mteam_api_base());
        let resp = self.send_mteam_post_json(&url, &payload).await?;
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!(
                "M-Team API Key 失效: HTTP {status}"
            )));
        }
        if status == 429 {
            return Err(HexError::RateLimited(
                "触发 M-Team API 限流: HTTP 429".into(),
            ));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!(
                "M-Team API 异常: HTTP {status}"
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("解析 M-Team JSON 失败: {e}")))?;
        let code = val.get("code").and_then(Value::as_str).unwrap_or("");
        if !code.is_empty() && code != "0" && code != "200" {
            let msg = val.get("message").and_then(Value::as_str).unwrap_or("");
            return Err(HexError::upstream(format!(
                "M-Team API 错误 [{code}]: {msg}"
            )));
        }
        let rows = val
            .pointer("/data/data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(rows
            .iter()
            .filter_map(|r| parse_mteam_torrent_row(r, &self.base_url, &self.preset.id))
            .collect())
    }

    pub async fn get_mteam_detail(&self, ext_id: &str, detail_url: &str) -> Result<SourceItem> {
        let mut tid = ext_id.trim().to_owned();
        if tid.is_empty() && !detail_url.trim().is_empty() {
            tid = detail_url
                .trim()
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_owned();
        }
        if tid.is_empty() {
            return Err(HexError::InvalidInput("缺少 M-Team 种子 ID".into()));
        }
        let url = format!("{}/api/torrent/detail", self.mteam_api_base());
        let resp = self
            .send_mteam_post_form(&url, &[("id", tid.as_str())])
            .await?;
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!(
                "M-Team API Key 失效: HTTP {status}"
            )));
        }
        if status == 429 {
            return Err(HexError::RateLimited(
                "M-Team 详情触发限流: HTTP 429".into(),
            ));
        }
        let val: Value = resp
            .error_for_status()
            .map_err(|e| HexError::upstream(e.to_string()))?
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        let code = val.get("code").and_then(Value::as_str).unwrap_or("");
        if !code.is_empty() && code != "0" {
            let msg = val.get("message").and_then(Value::as_str).unwrap_or("");
            return Err(HexError::upstream(format!(
                "M-Team 详情错误({code}): {msg}"
            )));
        }
        let data = val.get("data").unwrap_or(&Value::Null);
        let mut item = parse_mteam_torrent_row(data, &self.base_url, &self.preset.id)
            .ok_or_else(|| HexError::Parse("M-Team 详情缺少种子字段".into()))?;
        if item.hit_and_run.is_none() {
            item.hit_and_run = Some(false);
        }
        Ok(item)
    }

    pub async fn resolve_mteam_download_url(&self, torrent_id: &str) -> Result<String> {
        let url = format!("{}/api/torrent/genDlToken", self.mteam_api_base());
        let resp = self
            .send_mteam_post_form(&url, &[("id", torrent_id.trim())])
            .await?;
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!(
                "M-Team API Key 失效: HTTP {status}"
            )));
        }
        if status == 429 {
            return Err(HexError::RateLimited(
                "M-Team genDlToken 限流: HTTP 429".into(),
            ));
        }
        let val: Value = resp
            .error_for_status()
            .map_err(|e| HexError::upstream(e.to_string()))?
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        let code = val.get("code").and_then(Value::as_str).unwrap_or("");
        if !code.is_empty() && code != "0" {
            let msg = val.get("message").and_then(Value::as_str).unwrap_or("");
            return Err(HexError::upstream(format!(
                "M-Team genDlToken 错误({code}): {msg}"
            )));
        }
        let dl = val
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if dl.is_empty() {
            return Err(HexError::upstream("genDlToken 未返回下载链接"));
        }
        Ok(dl)
    }

    // ---- Secure .torrent binary payload fetch ----

    /// Download and validate a `.torrent` binary payload (same-origin cookie protection,
    /// redirect stripping, 8 MiB limit, mandatory announcement recovery, Bencode SHA-1 validation).
    pub async fn fetch_torrent_payload(
        &self,
        download_url: &str,
        external_id: &str,
    ) -> Result<SourcePayload> {
        let mut dl_url = download_url.trim().to_owned();
        if self.preset.driver == DRIVER_CUSTOM_SCRIPT
            && let Some(action) = self.payload_custom_script(&dl_url, external_id).await?
        {
            match action {
                CustomPayloadAction::Resolved(payload) => return Ok(payload),
                CustomPayloadAction::UseDownloadUrl(next_url) => dl_url = next_url,
            }
        }
        if let Some(tid) = dl_url.strip_prefix("mteam-id://") {
            dl_url = self.resolve_mteam_download_url(tid).await?;
        } else if dl_url.is_empty()
            && self.preset.driver == DRIVER_MTEAM_API
            && !external_id.trim().is_empty()
        {
            dl_url = self.resolve_mteam_download_url(external_id).await?;
        }
        if dl_url.is_empty() {
            return Err(HexError::InvalidInput("download_url 不能为空".into()));
        }
        if dl_url.to_ascii_lowercase().starts_with("magnet:?") {
            return Ok(SourcePayload {
                kind: "magnet".into(),
                info_hash: extract_magnet_info_hash(&dl_url).unwrap_or_default(),
                magnet: dl_url,
                ..Default::default()
            });
        }

        let trusted = self.is_trusted_origin(&dl_url);
        let (status, final_url, _hdrs, mut raw) = self.safe_get(&dl_url, trusted, &[]).await?;
        if (300..400).contains(&status) && final_url.to_ascii_lowercase().starts_with("magnet:?") {
            return Ok(SourcePayload {
                kind: "magnet".into(),
                info_hash: extract_magnet_info_hash(&final_url).unwrap_or_default(),
                magnet: final_url,
                ..Default::default()
            });
        }
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!("下载种子鉴权失败: HTTP {status}")));
        }
        if status == 429 {
            return Err(HexError::RateLimited("下载种子触发限流: HTTP 429".into()));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!("下载种子失败: HTTP {status}")));
        }
        if raw.len() > MAX_TORRENT_BYTES {
            return Err(HexError::InvalidInput("种子载荷超过 8 MiB 安全上限".into()));
        }

        let meta = match parse_torrent_metadata(&raw) {
            Ok(m) => m,
            Err(first_err) => {
                // Attempt single mandatory announcement confirm recovery when trusted origin returned HTML
                if trusted && self.auto_confirm_announcement && !self.cookie.is_empty() {
                    let body_str = String::from_utf8_lossy(&raw);
                    if is_mandatory_announcement_page(&final_url, &body_str)
                        && !has_verification_challenge(&body_str)
                        && self
                            .try_confirm_announcement(&final_url, &body_str)
                            .await
                            .unwrap_or(false)
                    {
                        let (s2, u2, _, r2) = self.safe_get(&dl_url, true, &[]).await?;
                        if (300..400).contains(&s2)
                            && u2.to_ascii_lowercase().starts_with("magnet:?")
                        {
                            return Ok(SourcePayload {
                                kind: "magnet".into(),
                                info_hash: extract_magnet_info_hash(&u2).unwrap_or_default(),
                                magnet: u2,
                                ..Default::default()
                            });
                        }
                        if s2 < 400 && r2.len() <= MAX_TORRENT_BYTES {
                            raw = r2;
                            parse_torrent_metadata(&raw).map_err(|e| {
                                HexError::Parse(format!(
                                    "种子 Bencode 校验失败（确认公告后仍无效）: {e}"
                                ))
                            })?
                        } else {
                            return Err(first_err);
                        }
                    } else {
                        return Err(HexError::Parse(format!(
                            "种子 Bencode 校验失败（可能 Cookie 失效返回了登录页）: {first_err}"
                        )));
                    }
                } else {
                    return Err(HexError::Parse(format!(
                        "种子 Bencode 校验失败（可能 Cookie 失效返回了登录页）: {first_err}"
                    )));
                }
            }
        };

        Ok(SourcePayload {
            kind: "torrent".into(),
            payload_b64: base64::engine::general_purpose::STANDARD.encode(&raw),
            info_hash: meta.info_hash,
            file_name: meta.name,
            size_bytes: meta.total_size,
            ..Default::default()
        })
    }

    // ---- Keepalive & Checkin ----

    /// Execute low-frequency keepalive with strict M-Team / `manual_only` guardrail.
    pub async fn keepalive(&self) -> PtKeepaliveResult {
        let now_rfc = Utc::now().to_rfc3339();
        let mode = self.preset.effective_keepalive_mode();
        let inactivity_days = self.preset.effective_inactivity_days();
        let checkin_supported = self.preset.supports_checkin();

        if mode == KEEPALIVE_MODE_MANUAL_ONLY
            || is_api_key_pt_config(
                &self.preset.driver,
                &self.preset.auth_type,
                !self.cookie.is_empty(),
                !self.api_key.is_empty(),
            )
        {
            return PtKeepaliveResult {
                ok: true,
                status: "manual_only".into(),
                mode: KEEPALIVE_MODE_MANUAL_ONLY.into(),
                site_id: self.preset.id.clone(),
                skipped: true,
                inactivity_days,
                checkin_supported: false,
                http_status: 0,
                announcement_confirmed: false,
                checked_at: now_rfc,
                message: format!(
                    "站点 {} 为仅人工登录模式，已跳过脚本保活（建议每 {} 天内使用浏览器手动登录一次）",
                    self.preset.id, inactivity_days
                ),
            };
        }

        if self.cookie.is_empty() {
            return PtKeepaliveResult {
                ok: false,
                status: "no_cookie".into(),
                mode: mode.into(),
                site_id: self.preset.id.clone(),
                skipped: false,
                inactivity_days,
                checkin_supported,
                http_status: 0,
                announcement_confirmed: false,
                checked_at: now_rfc,
                message: format!("站点 {} 未配置 Cookie，无法执行网页保活", self.preset.id),
            };
        }

        let keep_path = self.preset.effective_keepalive_path();
        let target_url = format!("{}{keep_path}", self.base_url);
        let (status, final_url, hdrs, raw, ann_confirmed) =
            match self.fetch_nexus_page(&target_url).await {
                Ok(v) => v,
                Err(e) => {
                    return PtKeepaliveResult {
                        ok: false,
                        status: "error".into(),
                        mode: mode.into(),
                        site_id: self.preset.id.clone(),
                        skipped: false,
                        inactivity_days,
                        checkin_supported,
                        http_status: 0,
                        announcement_confirmed: false,
                        checked_at: now_rfc,
                        message: format!("站点 {} 网页保活请求失败: {e}", self.preset.id),
                    };
                }
            };

        let server_hdr = hdrs
            .get("server")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let body = String::from_utf8_lossy(&raw);

        if is_challenge_or_anti_bot_page(status, server_hdr, &body) {
            return PtKeepaliveResult {
                ok: false,
                status: "challenge".into(),
                mode: mode.into(),
                site_id: self.preset.id.clone(),
                skipped: false,
                inactivity_days,
                checkin_supported,
                http_status: status,
                announcement_confirmed: ann_confirmed,
                checked_at: now_rfc,
                message: format!(
                    "站点 {} 触发人机验证/Cloudflare 防护，已中止自动保活",
                    self.preset.id
                ),
            };
        }

        if status == 401
            || status == 403
            || looks_like_login_redirect_or_page(&final_url, &body, &self.preset.auth_hints)
        {
            return PtKeepaliveResult {
                ok: false,
                status: "cookie_expired".into(),
                mode: mode.into(),
                site_id: self.preset.id.clone(),
                skipped: false,
                inactivity_days,
                checkin_supported,
                http_status: status,
                announcement_confirmed: ann_confirmed,
                checked_at: now_rfc,
                message: format!(
                    "站点 {} Cookie 已失效或未登录（HTTP {status}）",
                    self.preset.id
                ),
            };
        }

        if status == 429 {
            return PtKeepaliveResult {
                ok: false,
                status: "rate_limited".into(),
                mode: mode.into(),
                site_id: self.preset.id.clone(),
                skipped: false,
                inactivity_days,
                checkin_supported,
                http_status: status,
                announcement_confirmed: ann_confirmed,
                checked_at: now_rfc,
                message: format!("站点 {} 返回 HTTP 429 限流，已跳过本次保活", self.preset.id),
            };
        }

        if status >= 400 {
            return PtKeepaliveResult {
                ok: false,
                status: "error".into(),
                mode: mode.into(),
                site_id: self.preset.id.clone(),
                skipped: false,
                inactivity_days,
                checkin_supported,
                http_status: status,
                announcement_confirmed: ann_confirmed,
                checked_at: now_rfc,
                message: format!("站点 {} 网页保活异常 HTTP {status}", self.preset.id),
            };
        }

        if is_mandatory_announcement_page(&final_url, &body) {
            let st = if has_verification_challenge(&body) {
                "challenge"
            } else {
                "announcement_pending"
            };
            return PtKeepaliveResult {
                ok: false,
                status: st.into(),
                mode: mode.into(),
                site_id: self.preset.id.clone(),
                skipped: false,
                inactivity_days,
                checkin_supported,
                http_status: status,
                announcement_confirmed: ann_confirmed,
                checked_at: now_rfc,
                message: format!("站点 {} 存在未确认强制公告", self.preset.id),
            };
        }

        if !looks_logged_in_nexus_page(&body.to_ascii_lowercase()) {
            return PtKeepaliveResult {
                ok: false,
                status: "cookie_expired".into(),
                mode: mode.into(),
                site_id: self.preset.id.clone(),
                skipped: false,
                inactivity_days,
                checkin_supported,
                http_status: status,
                announcement_confirmed: ann_confirmed,
                checked_at: now_rfc,
                message: format!(
                    "站点 {} 返回页面未检测到登录态特征，Cookie 可能已失效",
                    self.preset.id
                ),
            };
        }

        PtKeepaliveResult {
            ok: true,
            status: "ok".into(),
            mode: mode.into(),
            site_id: self.preset.id.clone(),
            skipped: false,
            inactivity_days,
            checkin_supported,
            http_status: status,
            announcement_confirmed: ann_confirmed,
            checked_at: now_rfc,
            message: format!(
                "站点 {} 网页保活成功（访问 {keep_path}，登录态有效）",
                self.preset.id
            ),
        }
    }

    /// Execute optional daily attendance/check-in for sites that declare safe check-in support.
    pub async fn checkin(&self) -> PtCheckinResult {
        let now_rfc = Utc::now().to_rfc3339();
        let mode = self.preset.effective_keepalive_mode();
        if mode == KEEPALIVE_MODE_MANUAL_ONLY
            || is_api_key_pt_config(
                &self.preset.driver,
                &self.preset.auth_type,
                !self.cookie.is_empty(),
                !self.api_key.is_empty(),
            )
            || !self.preset.supports_checkin()
        {
            return PtCheckinResult {
                ok: false,
                status: "unsupported".into(),
                site_id: self.preset.id.clone(),
                already_signed: false,
                points_delta: 0,
                consecutive_signin: 0,
                http_status: 0,
                checked_at: now_rfc,
                message: format!("站点 {} 不支持自动签到", self.preset.id),
            };
        }
        if self.cookie.is_empty() {
            return PtCheckinResult {
                ok: false,
                status: "no_cookie".into(),
                site_id: self.preset.id.clone(),
                already_signed: false,
                points_delta: 0,
                consecutive_signin: 0,
                http_status: 0,
                checked_at: now_rfc,
                message: format!("站点 {} 未配置 Cookie，无法执行签到", self.preset.id),
            };
        }
        let ck = self.preset.checkin.as_ref().unwrap();
        let ck_path = if ck.path.trim().is_empty() {
            "/attendance.php"
        } else {
            ck.path.trim()
        };
        let target_url = format!("{}{ck_path}", self.base_url);

        let (status, final_url, hdrs, raw) = if ck.method.eq_ignore_ascii_case("POST") {
            let form_pairs: Vec<(String, String)> = ck
                .body
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            match self.safe_post_form(&target_url, &form_pairs).await {
                Ok(res) => res,
                Err(e) => {
                    return PtCheckinResult {
                        ok: false,
                        status: "error".into(),
                        site_id: self.preset.id.clone(),
                        already_signed: false,
                        points_delta: 0,
                        consecutive_signin: 0,
                        http_status: 0,
                        checked_at: now_rfc,
                        message: format!("站点 {} 签到请求失败: {e}", self.preset.id),
                    };
                }
            }
        } else {
            match self.fetch_nexus_page(&target_url).await {
                Ok((st, u, h, b, _)) => (st, u, h, b),
                Err(e) => {
                    return PtCheckinResult {
                        ok: false,
                        status: "error".into(),
                        site_id: self.preset.id.clone(),
                        already_signed: false,
                        points_delta: 0,
                        consecutive_signin: 0,
                        http_status: 0,
                        checked_at: now_rfc,
                        message: format!("站点 {} 签到请求失败: {e}", self.preset.id),
                    };
                }
            }
        };

        let server_hdr = hdrs
            .get("server")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let body = String::from_utf8_lossy(&raw);
        if is_challenge_or_anti_bot_page(status, server_hdr, &body) {
            return PtCheckinResult {
                ok: false,
                status: "challenge".into(),
                site_id: self.preset.id.clone(),
                already_signed: false,
                points_delta: 0,
                consecutive_signin: 0,
                http_status: status,
                checked_at: now_rfc,
                message: format!(
                    "站点 {} 签到页触发验证码/人机验证，已立即中止",
                    self.preset.id
                ),
            };
        }
        if status == 401
            || status == 403
            || looks_like_login_redirect_or_page(&final_url, &body, &self.preset.auth_hints)
        {
            return PtCheckinResult {
                ok: false,
                status: "cookie_expired".into(),
                site_id: self.preset.id.clone(),
                already_signed: false,
                points_delta: 0,
                consecutive_signin: 0,
                http_status: status,
                checked_at: now_rfc,
                message: format!(
                    "站点 {} Cookie 失效（HTTP {status}），签到失败",
                    self.preset.id
                ),
            };
        }
        if status == 429 {
            return PtCheckinResult {
                ok: false,
                status: "rate_limited".into(),
                site_id: self.preset.id.clone(),
                already_signed: false,
                points_delta: 0,
                consecutive_signin: 0,
                http_status: status,
                checked_at: now_rfc,
                message: format!("站点 {} 签到触发限流 HTTP 429", self.preset.id),
            };
        }
        if status >= 400 {
            return PtCheckinResult {
                ok: false,
                status: "error".into(),
                site_id: self.preset.id.clone(),
                already_signed: false,
                points_delta: 0,
                consecutive_signin: 0,
                http_status: status,
                checked_at: now_rfc,
                message: format!("站点 {} 签到异常 HTTP {status}", self.preset.id),
            };
        }

        let mut parsed = parse_checkin_response(&body);
        let mut final_http_status = status;
        // If GET attendance page displays a captcha-free confirmation form targeting attendance, submit once.
        if parsed.status == "unconfirmed"
            && !ck.method.eq_ignore_ascii_case("POST")
            && !has_verification_challenge(&body)
            && let Some((form_url, form_vals)) = detect_simple_attendance_form(&final_url, &body)
            && self.is_trusted_origin(&form_url)
            && let Ok((post_st, post_url, post_hdrs, post_raw)) =
                self.safe_post_form(&form_url, &form_vals).await
        {
            let post_srv = post_hdrs
                .get("server")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let post_body = String::from_utf8_lossy(&post_raw);
            if is_challenge_or_anti_bot_page(post_st, post_srv, &post_body) {
                return PtCheckinResult {
                    ok: false,
                    status: "challenge".into(),
                    site_id: self.preset.id.clone(),
                    already_signed: false,
                    points_delta: 0,
                    consecutive_signin: 0,
                    http_status: post_st,
                    checked_at: now_rfc,
                    message: format!(
                        "站点 {} 签到表单提交后触发验证码/人机验证，已中止",
                        self.preset.id
                    ),
                };
            }
            if post_st == 401
                || post_st == 403
                || looks_like_login_redirect_or_page(&post_url, &post_body, &self.preset.auth_hints)
            {
                return PtCheckinResult {
                    ok: false,
                    status: "cookie_expired".into(),
                    site_id: self.preset.id.clone(),
                    already_signed: false,
                    points_delta: 0,
                    consecutive_signin: 0,
                    http_status: post_st,
                    checked_at: now_rfc,
                    message: format!(
                        "站点 {} Cookie 失效（HTTP {post_st}），签到失败",
                        self.preset.id
                    ),
                };
            }
            if post_st < 400 {
                final_http_status = post_st;
                parsed = parse_checkin_response(&post_body);
            }
        }

        PtCheckinResult {
            ok: parsed.ok,
            status: parsed.status,
            site_id: self.preset.id.clone(),
            already_signed: parsed.already_signed,
            points_delta: parsed.points_delta,
            consecutive_signin: parsed.streak,
            http_status: final_http_status,
            checked_at: now_rfc,
            message: parsed.message,
        }
    }

    /// Perform a form POST following same-origin 30x redirects (switching to GET on redirect
    /// while detecting login redirects via `Location` header).
    async fn safe_post_form(
        &self,
        target_url: &str,
        form: &[(String, String)],
    ) -> Result<(u16, String, reqwest::header::HeaderMap, Vec<u8>)> {
        let cur_url = reqwest::Url::parse(target_url)
            .map_err(|e| HexError::InvalidInput(format!("invalid url {target_url:?}: {e}")))?;
        let trusted = self.is_trusted_origin(cur_url.as_str());
        let mut req = self
            .http
            .post(cur_url.clone())
            .header("User-Agent", &self.user_agent)
            .header("Referer", target_url);
        if trusted && !self.cookie.is_empty() {
            req = req.header("Cookie", &self.cookie);
        }
        if trusted {
            for (k, v) in &self.preset.headers {
                if !k.trim().is_empty() {
                    req = req.header(k.as_str(), v.as_str());
                }
            }
        }
        let resp = req
            .form(form)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("请求站点失败: {e}")))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if status.is_redirection()
            && let Some(loc) = headers.get(reqwest::header::LOCATION)
            && let Ok(loc_str) = loc.to_str()
            && let Ok(next_url) = cur_url.join(loc_str.trim())
        {
            if looks_like_login_redirect_or_page(next_url.as_str(), "", &self.preset.auth_hints) {
                let bytes = resp.bytes().await.unwrap_or_default().to_vec();
                return Ok((status.as_u16(), next_url.to_string(), headers, bytes));
            }
            if same_url_origin(&cur_url, &next_url) && self.is_trusted_origin(next_url.as_str()) {
                return self.safe_get(next_url.as_str(), true, &[]).await;
            }
            let bytes = resp.bytes().await.unwrap_or_default().to_vec();
            return Ok((status.as_u16(), next_url.to_string(), headers, bytes));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("读取响应失败: {e}")))?;
        Ok((
            status.as_u16(),
            cur_url.to_string(),
            headers,
            bytes.to_vec(),
        ))
    }
}

fn re_input_or_button_tag() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<(input|button)\b([^>]*)>").unwrap())
}

/// Detect a captcha-free confirmation `<form>` targeting an attendance/checkin/sign endpoint
/// (ported from Go `sources/pt/keepalive.go:detectSimpleAttendanceForm`).
pub fn detect_simple_attendance_form(
    page_url: &str,
    body: &str,
) -> Option<(String, Vec<(String, String)>)> {
    for (form_attrs_str, form_inner) in find_tag_blocks(body, "form") {
        let form_attrs = parse_attrs(&form_attrs_str);
        let action = form_attrs.get("action").map(|s| s.trim()).unwrap_or("");
        let lower_action = action.to_ascii_lowercase();
        if !action.is_empty()
            && !lower_action.contains("attendance")
            && !lower_action.contains("checkin")
            && !lower_action.contains("sign")
        {
            continue;
        }
        let mut vals: Vec<(String, String)> = Vec::new();
        let mut has_risk_input = false;
        let mut has_submit = false;
        for cap in re_input_or_button_tag().captures_iter(form_inner) {
            let tag = cap[1].to_ascii_lowercase();
            let attrs = parse_attrs(&cap[2]);
            if tag == "input" {
                let itype = attrs
                    .get("type")
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let name = attrs.get("name").map(|s| s.trim()).unwrap_or("");
                let lower_name = name.to_ascii_lowercase();
                if lower_name.contains("captcha")
                    || lower_name.contains("image")
                    || lower_name.contains("answer")
                    || lower_name.contains("question")
                {
                    has_risk_input = true;
                    break;
                }
                match itype.as_str() {
                    "" | "text" | "password" | "radio" | "checkbox" => {
                        has_risk_input = true;
                        break;
                    }
                    "hidden" => {
                        if !name.is_empty() {
                            vals.push((
                                name.to_owned(),
                                attrs.get("value").cloned().unwrap_or_default(),
                            ));
                        }
                    }
                    "submit" => {
                        has_submit = true;
                        if !name.is_empty() {
                            vals.push((
                                name.to_owned(),
                                attrs.get("value").cloned().unwrap_or_default(),
                            ));
                        }
                    }
                    _ => {}
                }
            } else if tag == "button" {
                let btype = attrs
                    .get("type")
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if btype.is_empty() || btype == "submit" {
                    has_submit = true;
                }
            }
        }
        if has_risk_input || !has_submit {
            continue;
        }
        let target = if action.is_empty() {
            page_url.to_owned()
        } else {
            resolve_url(page_url, action)
        };
        if !target.is_empty() {
            return Some((target, vals));
        }
    }
    None
}

#[async_trait]
impl ResourceSource for PtSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "pt"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<CandidateInput>> {
        let resp = self.search_rich(query).await?;
        Ok(resp
            .items
            .into_iter()
            .map(|it| it.into_candidate_input_for(&self.id, "pt"))
            .collect())
    }

    async fn search_rich(&self, query: &SearchQuery) -> Result<SourceItemsResponse> {
        let items = match self.preset.driver.as_str() {
            DRIVER_CUSTOM_SCRIPT => self.search_custom_script(query, 50).await?,
            DRIVER_MTEAM_API => self.search_mteam_api(query, None, 50).await?,
            DRIVER_TORZNAB => {
                let tz =
                    PtTorznabSource::new(&self.id, &self.base_url, &self.api_key, &self.cookie)
                        .with_http_client(self.http.clone());
                tz.search_torznab_items(query).await?
            }
            _ => self.search_nexusphp(query, None, 50).await?,
        };
        Ok(SourceItemsResponse {
            items,
            warnings: Vec::new(),
        })
    }

    async fn fetch_feed(&self, since_unix: i64, limit: usize) -> Result<SourceItemsResponse> {
        let mut warnings = Vec::new();
        if self.preset.driver == DRIVER_CUSTOM_SCRIPT {
            let items = self.feed_custom_script(since_unix, limit).await?;
            return Ok(SourceItemsResponse { items, warnings });
        }
        if self.preset.driver == DRIVER_TORZNAB {
            let tz = PtTorznabSource::new(&self.id, &self.base_url, &self.api_key, &self.cookie)
                .with_http_client(self.http.clone());
            let mut items = tz.search_torznab_items(&SearchQuery::default()).await?;
            if since_unix > 0 {
                items.retain(|it| it.published_at == 0 || it.published_at >= since_unix);
            }
            if limit > 0 && items.len() > limit {
                items.truncate(limit);
            }
            return Ok(SourceItemsResponse { items, warnings });
        }
        if self.preset.driver == DRIVER_MTEAM_API {
            if !self.rss_url.is_empty() && self.feed_mode != "web_only" {
                let items = self
                    .fetch_rss_feed(&self.rss_url, since_unix, limit, true)
                    .await?;
                return Ok(SourceItemsResponse { items, warnings });
            }
            let mut items = self
                .query_mteam_search(json!({
                    "mode": "normal",
                    "pageNumber": 1,
                    "pageSize": if limit == 0 || limit > 100 { 30 } else { limit },
                    "visible": 1
                }))
                .await?;
            if since_unix > 0 {
                items.retain(|it| it.published_at == 0 || it.published_at >= since_unix);
            }
            return Ok(SourceItemsResponse { items, warnings });
        }

        if self.feed_mode != "web_only" {
            let resolved_rss = if !self.rss_url.is_empty() {
                Some(self.rss_url.clone())
            } else if !self.preset.auto_rss_disabled {
                if let Some(pk) = self.discover_passkey(false).await {
                    self.build_auto_rss_url(&pk, limit).ok()
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(rss) = resolved_rss {
                match self.fetch_rss_feed(&rss, since_unix, limit, true).await {
                    Ok(items) => return Ok(SourceItemsResponse { items, warnings }),
                    Err(e) => {
                        if self.feed_mode == "rss_only" {
                            return Err(e);
                        }
                        if !self.cookie.is_empty() {
                            warnings.push(format!("RSS 拉取失败已回退网页列表: {e}"));
                        } else {
                            return Err(e);
                        }
                    }
                }
            } else if self.feed_mode == "rss_only" {
                return Err(HexError::InvalidInput(format!(
                    "站点 {} 设为仅 RSS 模式但缺少 rss_url / passkey",
                    self.preset.id
                )));
            }
        }

        let mut items = self
            .search_nexusphp(&SearchQuery::default(), None, limit)
            .await?;
        if since_unix > 0 {
            items.retain(|it| it.published_at == 0 || it.published_at >= since_unix);
        }
        Ok(SourceItemsResponse { items, warnings })
    }

    async fn diagnose(&self) -> Result<SourceDiagnoseResult> {
        let start = Instant::now();
        let mut checks = vec![DiagnoseCheck {
            name: "site_config".into(),
            ok: true,
            message: format!(
                "site_id={} driver={} tz={}",
                self.preset.id, self.preset.driver, self.preset.timezone
            ),
        }];
        if self.preset.driver == DRIVER_CUSTOM_SCRIPT {
            let Some(pkg) = self.custom_adapter.as_ref() else {
                let msg = "自定义脚本适配包未加载".to_owned();
                checks.push(DiagnoseCheck {
                    name: "custom_adapter".into(),
                    ok: false,
                    message: msg.clone(),
                });
                return Ok(SourceDiagnoseResult {
                    ok: false,
                    latency_ms: start.elapsed().as_millis() as i64,
                    message: msg,
                    sample_count: 0,
                    checks,
                });
            };
            checks.push(DiagnoseCheck {
                name: "custom_adapter".into(),
                ok: true,
                message: format!(
                    "id={} version={} ops={}",
                    pkg.id,
                    pkg.version,
                    pkg.operations.join(",")
                ),
            });
            if pkg.supports_operation("latest") || pkg.supports_operation("rss") {
                match self.fetch_feed(0, 10).await {
                    Ok(res) => {
                        checks.push(DiagnoseCheck {
                            name: "site_fetch".into(),
                            ok: true,
                            message: format!(
                                "通道=custom_script，成功解析 {} 条种子样本",
                                res.items.len()
                            ),
                        });
                        return Ok(SourceDiagnoseResult {
                            ok: true,
                            latency_ms: start.elapsed().as_millis() as i64,
                            message: format!(
                                "站点 {} (custom_script) 连接正常，解析 {} 条样本",
                                self.preset.id,
                                res.items.len()
                            ),
                            sample_count: res.items.len(),
                            checks,
                        });
                    }
                    Err(e) => {
                        checks.push(DiagnoseCheck {
                            name: "site_fetch".into(),
                            ok: false,
                            message: format!("[custom_script] {e}"),
                        });
                        return Ok(SourceDiagnoseResult {
                            ok: false,
                            latency_ms: start.elapsed().as_millis() as i64,
                            message: e.to_string(),
                            sample_count: 0,
                            checks,
                        });
                    }
                }
            } else if pkg.supports_operation("profile") {
                match ptadapter::execute_profile_with_http_client(
                    pkg,
                    &self.custom_script_opts(),
                    Some(self.http.clone()),
                )
                .await
                {
                    Ok(prof) => {
                        checks.push(DiagnoseCheck {
                            name: "site_fetch".into(),
                            ok: true,
                            message: format!(
                                "通道=custom_script/profile，用户={} 分享率={:.2}",
                                prof.username, prof.ratio
                            ),
                        });
                        return Ok(SourceDiagnoseResult {
                            ok: true,
                            latency_ms: start.elapsed().as_millis() as i64,
                            message: format!(
                                "站点 {} (custom_script/profile) 连接正常",
                                self.preset.id
                            ),
                            sample_count: 0,
                            checks,
                        });
                    }
                    Err(e) => {
                        checks.push(DiagnoseCheck {
                            name: "site_fetch".into(),
                            ok: false,
                            message: format!("[custom_script/profile] {e}"),
                        });
                        return Ok(SourceDiagnoseResult {
                            ok: false,
                            latency_ms: start.elapsed().as_millis() as i64,
                            message: e.to_string(),
                            sample_count: 0,
                            checks,
                        });
                    }
                }
            } else {
                let msg = format!("适配包 {} 未声明 latest/rss/profile 操作，无法诊断", pkg.id);
                checks.push(DiagnoseCheck {
                    name: "site_fetch".into(),
                    ok: false,
                    message: msg.clone(),
                });
                return Ok(SourceDiagnoseResult {
                    ok: false,
                    latency_ms: start.elapsed().as_millis() as i64,
                    message: msg,
                    sample_count: 0,
                    checks,
                });
            }
        }
        match self.fetch_feed(0, 10).await {
            Ok(res) => {
                checks.push(DiagnoseCheck {
                    name: "site_fetch".into(),
                    ok: true,
                    message: format!("成功解析 {} 条种子样本", res.items.len()),
                });
                Ok(SourceDiagnoseResult {
                    ok: true,
                    latency_ms: start.elapsed().as_millis() as i64,
                    message: format!(
                        "站点 {} ({}) 连接正常，解析 {} 条样本",
                        self.preset.id,
                        self.preset.driver,
                        res.items.len()
                    ),
                    sample_count: res.items.len(),
                    checks,
                })
            }
            Err(e) => {
                checks.push(DiagnoseCheck {
                    name: "site_fetch".into(),
                    ok: false,
                    message: e.to_string(),
                });
                Ok(SourceDiagnoseResult {
                    ok: false,
                    latency_ms: start.elapsed().as_millis() as i64,
                    message: e.to_string(),
                    sample_count: 0,
                    checks,
                })
            }
        }
    }
}

// ============================================================================
// M-Team row parser & Keepalive / Checkin helpers
// ============================================================================

pub fn parse_mteam_discount(raw: &str) -> Option<f64> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "FREE" | "_2X_FREE" | "2XFREE" => Some(0.0),
        "PERCENT_30" => Some(0.3),
        "PERCENT_50" | "_2X_PERCENT_50" => Some(0.5),
        "PERCENT_70" => Some(0.7),
        "" | "NORMAL" | "_2X" => Some(1.0),
        _ => None,
    }
}

fn json_any_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn json_any_bool(v: Option<&Value>) -> Option<bool> {
    match v {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub fn parse_mteam_torrent_row(row: &Value, web_base: &str, provider: &str) -> Option<SourceItem> {
    let id = row
        .get("id")
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    let name = row.get("name").and_then(Value::as_str).unwrap_or("").trim();
    if id.trim().is_empty() || name.is_empty() {
        return None;
    }
    let status = row.get("status").unwrap_or(&Value::Null);
    let seeders = json_any_i64(status.get("seeders"))
        .filter(|&v| v >= 0)
        .map(|v| v as i32);
    let leechers = json_any_i64(status.get("leechers"))
        .filter(|&v| v >= 0)
        .map(|v| v as i32);
    let discount = status.get("discount").and_then(Value::as_str).unwrap_or("");
    let download_factor = parse_mteam_discount(discount);
    let hit_and_run = json_any_bool(row.get("hr"));
    let size_bytes = json_any_i64(row.get("size")).unwrap_or(0).max(0);
    let created = row.get("createdDate").and_then(Value::as_str).unwrap_or("");
    let published_at = parse_rss_pubdate(created);
    let detail_url = if !web_base.is_empty() {
        format!(
            "{}/detail/{}",
            web_base.trim_end_matches('/'),
            urlencoding::encode(id.trim())
        )
    } else {
        String::new()
    };
    let imdb_raw = row.get("imdb").and_then(Value::as_str).unwrap_or("");
    let imdb_id = re_imdb()
        .captures(imdb_raw)
        .map(|c| c[1].to_ascii_lowercase())
        .unwrap_or_default();
    let douban_raw = row
        .get("douban")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let douban_id = re_douban()
        .captures(douban_raw)
        .map(|c| c[1].to_owned())
        .or_else(|| {
            (douban_raw.len() >= 5 && douban_raw.chars().all(|c| c.is_ascii_digit()))
                .then(|| douban_raw.to_owned())
        })
        .unwrap_or_default();

    Some(SourceItem {
        external_id: id.trim().to_owned(),
        source_kind: "torrent".into(),
        provider: provider.to_owned(),
        title: name.to_owned(),
        subtitle: row
            .get("smallDescr")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
        detail_url,
        download_url: format!("mteam-id://{}", id.trim()),
        imdb_id,
        douban_id,
        size_bytes,
        seeders,
        leechers,
        published_at,
        download_factor,
        hit_and_run,
        ..Default::default()
    })
}

pub fn extract_passkey_from_html(body: &str) -> Option<String> {
    if let Some(c) = re_passkey_param().captures(body) {
        return Some(c[1].trim().to_owned());
    }
    let plain = strip_html_plain(body);
    re_passkey_label()
        .captures(&plain)
        .map(|c| c[1].trim().to_owned())
}

pub fn looks_logged_in_nexus_page(lower_body: &str) -> bool {
    const MARKERS: &[&str] = &[
        "logout.php",
        "usercp.php",
        "userdetails.php",
        "mybonus.php",
        "messages.php",
        "torrents.php",
        "browse.php",
        "attendance.php",
        "action=logout",
        "signout",
    ];
    MARKERS.iter().filter(|&&m| lower_body.contains(m)).count() >= 2
}

pub fn looks_like_login_redirect_or_page(
    final_url: &str,
    body: &str,
    auth_hints: &[String],
) -> bool {
    let url_low = final_url.to_ascii_lowercase();
    if url_low.contains("login.php") || url_low.contains("/login") {
        return true;
    }
    let body_low = body.to_ascii_lowercase();
    if body_low.contains("takelogin.php") {
        return true;
    }
    if looks_logged_in_nexus_page(&body_low) {
        return false;
    }
    auth_hints
        .iter()
        .any(|h| !h.trim().is_empty() && body_low.contains(&h.trim().to_ascii_lowercase()))
}

struct ParsedCheckin {
    ok: bool,
    status: String,
    already_signed: bool,
    points_delta: i32,
    streak: i32,
    message: String,
}

fn extract_int_re(re: &Regex, s: &str) -> i32 {
    let Some(c) = re.captures(s) else {
        return 0;
    };
    let raw = c[1].trim().split('.').next().unwrap_or("");
    raw.parse::<i32>().unwrap_or(0).max(0)
}

fn classify_checkin_text(plain: &str) -> Option<ParsedCheckin> {
    let low = plain.to_ascii_lowercase();
    let points = extract_int_re(re_checkin_points(), plain);
    let streak = extract_int_re(re_checkin_streak(), plain);

    const ALREADY: &[&str] = &[
        "今日已签到",
        "今天已经签到",
        "您今天已经签到",
        "您今天已签到",
        "已经签到过了",
        "请勿重复签到",
        "重复签到",
        "已经打过卡",
        "already signed",
        "already checked in",
        "signed in today",
        "already attended",
    ];
    if ALREADY
        .iter()
        .any(|h| low.contains(&h.to_ascii_lowercase()))
    {
        let message = if streak > 0 {
            format!("今日已签到（连续 {streak} 天）")
        } else {
            "今日已签到".into()
        };
        return Some(ParsedCheckin {
            ok: true,
            status: "already_signed".into(),
            already_signed: true,
            points_delta: points,
            streak,
            message,
        });
    }

    const SUCCESS: &[&str] = &[
        "签到成功",
        "打卡成功",
        "这是您的第",
        "本次签到获得",
        "签到获得",
        "连续签到",
        "已连续签到",
        "successfully checked in",
        "attendance success",
    ];
    if SUCCESS
        .iter()
        .any(|h| low.contains(&h.to_ascii_lowercase()))
    {
        let mut parts = vec!["签到成功".to_owned()];
        if points > 0 {
            parts.push(format!("+{points} 魔力"));
        }
        if streak > 0 {
            parts.push(format!("连续 {streak} 天"));
        } else {
            let total = extract_int_re(re_checkin_total(), plain);
            if total > 0 {
                parts.push(format!("累计第 {total} 次"));
            }
        }
        return Some(ParsedCheckin {
            ok: true,
            status: "ok".into(),
            already_signed: false,
            points_delta: points,
            streak,
            message: parts.join(" · "),
        });
    }
    None
}

fn parse_checkin_response(body: &str) -> ParsedCheckin {
    let trimmed = body.trim();
    if trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        let mut msg = String::new();
        for k in ["message", "msg", "data", "info"] {
            if let Some(s) = val.get(k).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                msg = strip_html_plain(s);
                break;
            }
        }
        if let Some(res) = classify_checkin_text(&msg) {
            return res;
        }
        let st_raw = val
            .get("status")
            .map(|v| match v {
                Value::String(s) => s.to_ascii_lowercase(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if matches!(st_raw.as_str(), "1" | "ok" | "true" | "success") {
            let m = if msg.is_empty() {
                "签到成功".into()
            } else {
                msg.clone()
            };
            return ParsedCheckin {
                ok: true,
                status: "ok".into(),
                already_signed: false,
                points_delta: extract_int_re(re_checkin_points(), &m),
                streak: extract_int_re(re_checkin_streak(), &m),
                message: m,
            };
        }
    }

    let plain = strip_html_plain(body);
    if let Some(res) = classify_checkin_text(&plain) {
        return res;
    }

    let title = re_html_title()
        .captures(body)
        .map(|c| clean_space(&unescape_html(&c[1])))
        .unwrap_or_default();
    let msg = if !title.is_empty() {
        format!("已访问签到页（{title}），但未匹配到明确签到回执")
    } else {
        "已访问签到页，但未匹配到明确签到回执".into()
    };
    ParsedCheckin {
        ok: false,
        status: "unconfirmed".into(),
        already_signed: false,
        points_delta: 0,
        streak: 0,
        message: msg,
    }
}

/// Outcome of a single PT keepalive run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtKeepaliveResult {
    pub ok: bool,
    pub status: String,
    pub mode: String,
    pub site_id: String,
    pub skipped: bool,
    pub inactivity_days: i32,
    pub checkin_supported: bool,
    pub http_status: u16,
    pub announcement_confirmed: bool,
    pub checked_at: String,
    pub message: String,
}

/// Outcome of a single PT attendance/check-in run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtCheckinResult {
    pub ok: bool,
    pub status: String,
    pub site_id: String,
    pub already_signed: bool,
    pub points_delta: i32,
    pub consecutive_signin: i32,
    pub http_status: u16,
    pub checked_at: String,
    pub message: String,
}

/// Snapshot of a site's keepalive & check-in state managed by `PtKeepaliveEngine`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PtSiteKeepaliveSnapshot {
    pub instance_id: String,
    pub site_id: String,
    pub site_name: String,
    pub mode: String,
    pub inactivity_days: i32,
    pub checkin_supported: bool,
    pub last_keepalive: Option<PtKeepaliveResult>,
    pub last_checkin: Option<PtCheckinResult>,
}

/// Coordinates low-frequency keepalive & optional check-in across registered PT sites,
/// enforcing the `manual_only` guardrail for M-Team / API-key sites and exposing status snapshots.
#[derive(Default)]
pub struct PtKeepaliveEngine {
    snapshots: Mutex<BTreeMap<String, PtSiteKeepaliveSnapshot>>,
}

impl PtKeepaliveEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn run_keepalive(&self, source: &PtSource) -> PtKeepaliveResult {
        let res = source.keepalive().await;
        if let Ok(mut map) = self.snapshots.lock() {
            let entry = map
                .entry(source.id.clone())
                .or_insert_with(|| PtSiteKeepaliveSnapshot {
                    instance_id: source.id.clone(),
                    site_id: source.preset.id.clone(),
                    site_name: source.preset.name.clone(),
                    mode: source.preset.effective_keepalive_mode().into(),
                    inactivity_days: source.preset.effective_inactivity_days(),
                    checkin_supported: source.preset.supports_checkin(),
                    last_keepalive: None,
                    last_checkin: None,
                });
            entry.last_keepalive = Some(res.clone());
        }
        res
    }

    pub async fn run_checkin(&self, source: &PtSource) -> PtCheckinResult {
        let res = source.checkin().await;
        if let Ok(mut map) = self.snapshots.lock() {
            let entry = map
                .entry(source.id.clone())
                .or_insert_with(|| PtSiteKeepaliveSnapshot {
                    instance_id: source.id.clone(),
                    site_id: source.preset.id.clone(),
                    site_name: source.preset.name.clone(),
                    mode: source.preset.effective_keepalive_mode().into(),
                    inactivity_days: source.preset.effective_inactivity_days(),
                    checkin_supported: source.preset.supports_checkin(),
                    last_keepalive: None,
                    last_checkin: None,
                });
            entry.last_checkin = Some(res.clone());
        }
        res
    }

    pub fn snapshots(&self) -> Vec<PtSiteKeepaliveSnapshot> {
        self.snapshots
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptcatalog::find_builtin_by_id;

    #[test]
    fn parses_torznab_xml_with_all_attributes() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item>
              <title>Dune.Part.Two.2024.2160p.REMUX[沙丘2 / 中字]</title>
              <guid>https://hdsky.me/details.php?id=99887</guid>
              <link>https://hdsky.me/details.php?id=99887</link>
              <pubDate>Sat, 01 Mar 2025 12:00:00 +0800</pubDate>
              <enclosure url="https://hdsky.me/download.php?id=99887" length="42949672960" type="application/x-bittorrent" />
              <torznab:attr name="seeders" value="88" />
              <torznab:attr name="peers" value="100" />
              <torznab:attr name="size" value="42949672960" />
              <torznab:attr name="downloadvolumefactor" value="0" />
              <torznab:attr name="hitandrun" value="1" />
              <torznab:attr name="imdbid" value="15239678" />
              <torznab:attr name="category" value="2045" />
            </item>
          </channel>
        </rss>"#;

        let items = parse_torznab_rss_items(xml, "hdsky").unwrap();
        assert_eq!(items.len(), 1);
        let it = &items[0];
        assert_eq!(it.title, "Dune.Part.Two.2024.2160p.REMUX");
        assert_eq!(it.subtitle, "沙丘2 / 中字");
        assert_eq!(it.seeders, Some(88));
        assert_eq!(it.leechers, Some(12));
        assert_eq!(it.size_bytes, 42_949_672_960);
        assert_eq!(it.download_factor, Some(0.0));
        assert_eq!(it.hit_and_run, Some(true));
        assert_eq!(it.imdb_id, "tt15239678");
        assert_eq!(it.category, "movie");
    }

    #[test]
    fn parses_nexusphp_html_table_promo_hr_seeders_and_passkey() {
        let html = r#"
        <html><body>
        <table class="torrents">
          <tr><td>类型</td><td>标题</td><td>时间</td><td>大小</td><td>做种</td><td>下载</td></tr>
          <tr>
            <td><a href="?cat=401">Movie</a></td>
            <td>
              <table class="torrentname"><tr><td>
                <a href="details.php?id=12345" title="Free.Guy.2021.2160p.BluRay">Free.Guy.2021.2160p.BluRay</a>
                <img class="pro_50pctdown" alt="50%" />
                <span class="hitandrun">H&amp;R</span>
                <br/>失控玩家 / 简繁中字
              </td></tr></table>
              <a href="download.php?id=12345">DL</a>
              <a href="https://www.imdb.com/title/tt6264654/">IMDb</a>
            </td>
            <td><span title="2025-05-01 20:30:00">1 day</span></td>
            <td>18.5 GB</td>
            <td>142</td>
            <td>19</td>
          </tr>
          <tr>
            <td><a href="?cat=402">TV</a></td>
            <td>
              <a href="details.php?id=67890">Free.Solo.2018.1080p</a>
              <img class="pro_free2up" alt="2xFree" />
              <br/>徒手攀岩
            </td>
            <td>2025-05-02 09:00:00</td>
            <td>6.2 GiB</td>
            <td>55</td>
            <td>3</td>
          </tr>
        </table>
        </body></html>"#;

        let preset = find_builtin_by_id("hdsky").unwrap();
        let items =
            parse_nexusphp_html_list(html, "https://hdsky.me", &preset, "abc123pk", 10).unwrap();
        assert_eq!(items.len(), 2);

        // First row: title contains "Free" in <a>, MUST NOT false-trigger Free (badge is 50%!)
        assert_eq!(items[0].external_id, "12345");
        assert_eq!(items[0].download_factor, Some(0.5));
        assert_eq!(items[0].hit_and_run, Some(true));
        assert_eq!(items[0].seeders, Some(142));
        assert_eq!(items[0].leechers, Some(19));
        assert_eq!(items[0].imdb_id, "tt6264654");
        assert_eq!(items[0].category, "movie");
        assert!(items[0].subtitle.contains("失控玩家"));
        assert!(items[0].download_url.contains("passkey=abc123pk"));

        // Second row: 2xFree badge, no H&R badge -> tri-state None in list
        assert_eq!(items[1].external_id, "67890");
        assert_eq!(items[1].download_factor, Some(0.0));
        assert_eq!(items[1].hit_and_run, None);
        assert_eq!(items[1].seeders, Some(55));
        assert_eq!(items[1].leechers, Some(3));
        assert_eq!(items[1].category, "tv");
    }

    #[tokio::test]
    async fn mteam_keepalive_enforces_manual_only_guardrail() {
        let src = PtSource::from_config(PtSourceConfig {
            id: "mteam-1".into(),
            site_id: "mteam".into(),
            token: "fake-api-key".into(),
            ..Default::default()
        })
        .unwrap();

        let engine = PtKeepaliveEngine::new();
        let ka = engine.run_keepalive(&src).await;
        assert!(ka.ok);
        assert!(ka.skipped);
        assert_eq!(ka.status, "manual_only");
        assert_eq!(ka.inactivity_days, 40);
        assert!(!ka.checkin_supported);

        let ck = engine.run_checkin(&src).await;
        assert!(!ck.ok);
        assert_eq!(ck.status, "unsupported");

        assert_eq!(engine.snapshots().len(), 1);
    }

    #[test]
    fn parses_mteam_api_row_and_announcement_confirm() {
        let row = json!({
            "id": "884422",
            "name": "Inception.2010.2160p.UHD",
            "smallDescr": "盗梦空间",
            "size": "53687091200",
            "createdDate": "2025-02-01 10:00:00",
            "imdb": "https://www.imdb.com/title/tt1375666/",
            "douban": "https://movie.douban.com/subject/3541415/",
            "status": {
                "seeders": "210",
                "leechers": "15",
                "discount": "_2X_FREE"
            },
            "hr": false
        });
        let item = parse_mteam_torrent_row(&row, "https://kp.m-team.cc", "mteam").unwrap();
        assert_eq!(item.download_url, "mteam-id://884422");
        assert_eq!(item.download_factor, Some(0.0));
        assert_eq!(item.hit_and_run, Some(false));
        assert_eq!(item.seeders, Some(210));
        assert_eq!(item.imdb_id, "tt1375666");
        assert_eq!(item.douban_id, "3541415");

        let pter = find_builtin_by_id("pter").unwrap();
        let ann_html = "<div>我已知悉以上公告内容</div>";
        assert!(is_mandatory_announcement_page(
            "https://pterclub.net/index.php",
            ann_html
        ));
        let confirm = resolve_announcement_confirm_action(
            &pter,
            "https://pterclub.net",
            "https://pterclub.net/index.php",
            ann_html,
        )
        .unwrap();
        assert_eq!(confirm.method, "POST");
        assert_eq!(
            confirm.form_body.get("do").map(String::as_str),
            Some("confirm-news")
        );
    }

    #[test]
    fn parse_pt_rss_xml_supports_rss2_nexusphp_mteam_and_atom_feeds() {
        // 1. RSS 2.0 + NexusPHP + Torznab attributes + Free/H&R hints
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <title>TestPT RSS</title>
            <item>
              <title>Dune.Part.Two.2024.2160p.REMUX [沙丘2][Free][H&amp;R]</title>
              <link>https://pt.example.com/details.php?id=9001</link>
              <guid isPermaLink="false">https://pt.example.com/details.php?id=9001&amp;passkey=secretpk</guid>
              <enclosure url="https://pt.example.com/download.php?id=9001&amp;passkey=secretpk" length="64424509440" type="application/x-bittorrent" />
              <pubDate>Sat, 01 Feb 2025 12:30:00 +0800</pubDate>
              <description><![CDATA[大小: 60 GB | 做种: 120 | 下载: 8 | tt15239678 | magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567]]></description>
              <torznab:attr name="seeders" value="125" />
              <torznab:attr name="peers" value="135" />
              <torznab:attr name="downloadvolumefactor" value="0" />
            </item>
          </channel>
        </rss>"#;
        let items = parse_pt_rss_xml(rss_xml, "testpt", "TestPT").unwrap();
        assert_eq!(items.len(), 1);
        let it = &items[0];
        assert_eq!(it.site_id, "testpt");
        assert_eq!(it.site_name, "TestPT");
        assert!(it.title.starts_with("Dune.Part.Two.2024.2160p.REMUX"));
        assert!(
            it.torrent_url
                .contains("download.php?id=9001&passkey=secretpk")
        );
        assert!(it.guid.contains("details.php?id=9001&passkey=secretpk"));
        assert!(it.magnet.starts_with("magnet:?xt=urn:btih:"));
        assert_eq!(it.info_hash, "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(it.size_bytes, 64424509440);
        assert_eq!(it.seeders, Some(125));
        assert_eq!(it.leechers, Some(8)); // extracted from NexusPHP description
        assert_eq!(it.download_factor, Some(0.0));
        assert!(it.is_freeleech);
        assert_eq!(it.hit_and_run, Some(true));
        assert_eq!(it.imdb_id, "tt15239678");
        assert!(it.published_at > 0);

        // 2. Atom 1.0 feed
        let atom_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <title>AtomPT</title>
          <entry>
            <id>urn:torrent:777</id>
            <title>Severance.S02E01.2160p [50%]</title>
            <link rel="alternate" href="https://atom.example.com/details/777" />
            <link rel="enclosure" type="application/x-bittorrent" href="https://atom.example.com/dl/777.torrent?passkey=abc" length="4294967296" />
            <updated>2025-02-02T08:00:00Z</updated>
            <category term="TV" />
            <summary>Seeders: 42 Leechers: 3</summary>
          </entry>
        </feed>"#;
        let atom_items = parse_pt_rss_xml(atom_xml, "atompt", "AtomPT").unwrap();
        assert_eq!(atom_items.len(), 1);
        assert_eq!(atom_items[0].guid, "urn:torrent:777");
        assert_eq!(
            atom_items[0].detail_url,
            "https://atom.example.com/details/777"
        );
        assert_eq!(
            atom_items[0].torrent_url,
            "https://atom.example.com/dl/777.torrent?passkey=abc"
        );
        assert_eq!(atom_items[0].size_bytes, 4294967296);
        assert_eq!(atom_items[0].seeders, Some(42));
        assert_eq!(atom_items[0].leechers, Some(3));
        assert_eq!(atom_items[0].download_factor, Some(0.5));
        assert!(!atom_items[0].is_freeleech);
        assert!(atom_items[0].published_at > 0);
    }

    #[tokio::test]
    async fn fetch_pt_rss_feed_redacts_passkey_and_discover_rss_supports_alias() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..6 {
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
                let (ct, body) = if path.starts_with("/usercp.php") {
                    (
                        "text/html",
                        "<html><body>Passkey: abcdef0123456789abcdef0123456789</body></html>"
                            .to_owned(),
                    )
                } else {
                    (
                        "application/rss+xml",
                        r#"<rss version="2.0"><channel><item>
                            <title>Movie.2025.2160p [Free]</title>
                            <guid>https://pt.local/details.php?id=101&amp;passkey=topsecretkey</guid>
                            <enclosure url="https://pt.local/download.php?id=101&amp;passkey=topsecretkey" length="1024" type="application/x-bittorrent" />
                        </item></channel></rss>"#
                            .to_owned(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client = reqwest::Client::new();
        let rss_url = format!("http://{addr}/torrentrss.php?passkey=topsecretkey");
        let redacted = fetch_pt_rss_feed(&client, &rss_url, "demo", "DemoPT", true)
            .await
            .unwrap();
        assert_eq!(redacted.len(), 1);
        assert!(!redacted[0].torrent_url.contains("topsecretkey"));
        assert!(
            redacted[0].torrent_url.contains("passkey=%2A%2A%2A")
                || redacted[0].torrent_url.contains("passkey=***")
        );
        assert!(!redacted[0].guid.contains("topsecretkey"));

        let unredacted = fetch_pt_rss_feed(&client, &rss_url, "demo", "DemoPT", false)
            .await
            .unwrap();
        assert!(unredacted[0].torrent_url.contains("passkey=topsecretkey"));

        // Verify PtSource::execute_action supports BOTH `discover_rss` and `discover_passkey` alias
        let src = PtSource::from_config(PtSourceConfig {
            id: "pt-disc".into(),
            site_id: "hdsky".into(),
            driver: "nexusphp".into(),
            base_url: format!("http://{addr}"),
            token: "c_secure_uid=123; c_secure_pass=xyz".into(),
            ..Default::default()
        })
        .unwrap();

        let act1 = src
            .execute_action("discover_rss", &json!({ "force": true }))
            .await
            .unwrap();
        assert!(act1.ok);
        assert_eq!(
            act1.data.get("passkey").and_then(Value::as_str),
            Some("abcdef0123456789abcdef0123456789")
        );
        assert!(
            act1.data
                .get("auto_rss_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .contains("passkey=abcdef0123456789abcdef0123456789")
        );

        let act2 = src
            .execute_action("discover_passkey", &json!({ "force": false }))
            .await
            .unwrap();
        assert!(act2.ok);
        assert_eq!(act2.data.get("found").and_then(Value::as_bool), Some(true));
    }

    #[tokio::test]
    async fn custom_script_pt_source_end_to_end_search_feed_payload_diagnose_and_disk_autoload() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Valid minimal Bencode .torrent payload with `info` dict (name + length + piece length + pieces)
        let pieces_20 = [0xABu8; 20];
        let mut valid_torrent = Vec::new();
        valid_torrent.extend_from_slice(
            b"d8:announce22:http://tracker.local/a4:infod6:lengthi1048576e4:name14:Dune.2024.mkv!12:piece lengthi262144e6:pieces20:",
        );
        valid_torrent.extend_from_slice(&pieces_20);
        valid_torrent.extend_from_slice(b"ee");
        let torrent_bytes = std::sync::Arc::new(valid_torrent);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tb = std::sync::Arc::clone(&torrent_bytes);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let tb = std::sync::Arc::clone(&tb);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (ct, body): (&str, Vec<u8>) = if path.starts_with("/search") {
                        (
                            "text/html",
                            r#"<table>
                              <tr class="item" data-id="701">
                                <td class="t"><a href="/details/701">Dune.Part.Two.2024.2160p</a><span class="s">沙丘2</span></td>
                                <td class="seeds">64</td>
                              </tr>
                            </table>"#
                                .as_bytes()
                                .to_vec(),
                        )
                    } else if path.starts_with("/rss") {
                        (
                            "application/xml",
                            br#"<rss version="2.0"><channel>
                              <item>
                                <title>Feed.Item.2026.2160p</title>
                                <guid>702</guid>
                                <link>http://127.0.0.1/details/702</link>
                                <enclosure url="/dl/702.torrent" length="2147483648" type="application/x-bittorrent" />
                                <pubDate>Mon, 01 Jan 2026 00:00:00 +0000</pubDate>
                              </item>
                            </channel></rss>"#
                                .to_vec(),
                        )
                    } else if path.starts_with("/dl/") {
                        ("application/x-bittorrent", (*tb).clone())
                    } else {
                        ("text/plain", b"not found".to_vec())
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let base_url = format!("http://{addr}");
        let pkg = AdapterPackage {
            format_version: 1,
            id: "my-custom-pt".into(),
            name: "My Custom PT".into(),
            version: "1.2.0".into(),
            domains: vec!["127.0.0.1".into()],
            operations: vec![
                "search".into(),
                "latest".into(),
                "rss".into(),
                "download".into(),
            ],
            script: r#"
function search(ctx) {
  var resp = http_get(absolute_url("/search?q=" + url_encode(ctx.input.query) + "&pk=" + url_encode(ctx.settings.passkey || "")), { auth: "cookie" });
  return html_select(resp.body, "tr.item").map(function (row) {
    var a = row.select("td.t a")[0];
    var s = row.select("span.s")[0];
    var seeds = row.select("td.seeds")[0];
    return {
      torrent_id: row.attrs["data-id"],
      title: a.text,
      subtitle: s.text,
      page_url: absolute_url(a.attrs.href),
      download_url: absolute_url("/dl/" + row.attrs["data-id"] + ".torrent"),
      size_bytes: 10737418240,
      seeders: parseInt(seeds.text, 10),
      leechers: 4,
      publish_time: "2026-01-01T12:00:00Z",
      imdb_id: "tt15239678",
      free: true,
      free_factor: 0,
      hr: false,
      category: "movie"
    };
  });
}

function latest(ctx) {
  return search(ctx);
}

function rss(ctx) {
  var resp = http_get(ctx.rss_url || absolute_url("/rss"), { auth: "none" });
  return rss_items(resp.body).map(function (it) {
    return {
      torrent_id: it.guid,
      title: it.title,
      page_url: it.page_url,
      download_url: absolute_url(it.download_url),
      size_bytes: it.size,
      publish_time: it.publish_time,
      free: false,
      free_factor: 0
    };
  });
}

function download(ctx) {
  if (ctx.input.torrent_id === "mag-1") {
    return { download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567" };
  }
  var target = ctx.input.download_url || absolute_url("/dl/" + ctx.input.torrent_id + ".torrent");
  return {
    torrent_base64: torrent_get(target, { auth: "all" }),
    file_name: "custom-" + ctx.input.torrent_id + ".torrent"
  };
}
"#
            .into(),
            ..Default::default()
        };

        // 1. Test builder wiring with `with_custom_adapter`
        let src = PtSource::from_config(PtSourceConfig {
            id: "inst-custom-1".into(),
            site_id: "my-custom-pt".into(),
            driver: DRIVER_CUSTOM_SCRIPT.into(),
            base_url: base_url.clone(),
            token: "uid=99; pass=abc".into(),
            passkey: "pk-fallback-1".into(),
            rss_url: format!("{base_url}/rss"),
            feed_mode: "auto".into(),
            ..Default::default()
        })
        .unwrap()
        .with_custom_adapter(pkg.clone(), BTreeMap::new(), "Bearer auth-1");

        // search_rich
        let search_res = src
            .search_rich(&SearchQuery {
                keyword: "Dune".into(),
                imdb_id: Some("tt15239678".into()),
                media_type: "movie".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(search_res.items.len(), 1);
        let item = &search_res.items[0];
        assert_eq!(item.external_id, "701");
        assert_eq!(item.title, "Dune.Part.Two.2024.2160p");
        assert_eq!(item.subtitle, "沙丘2");
        assert_eq!(item.seeders, Some(64));
        assert_eq!(item.leechers, Some(4));
        assert_eq!(item.download_factor, Some(0.0));
        assert_eq!(item.hit_and_run, Some(false));
        assert_eq!(item.imdb_id, "tt15239678");
        assert!(item.published_at > 0);

        // fetch_feed (auto with rss_url -> picks rss op; free=false & free_factor=0 -> 1.0)
        let feed_res = src.fetch_feed(0, 10).await.unwrap();
        assert_eq!(feed_res.items.len(), 1);
        assert_eq!(feed_res.items[0].external_id, "702");
        assert_eq!(feed_res.items[0].title, "Feed.Item.2026.2160p");
        assert_eq!(feed_res.items[0].download_factor, Some(1.0));
        assert_eq!(feed_res.items[0].size_bytes, 2_147_483_648);
        assert!(feed_res.items[0].published_at > 0);

        // fetch_torrent_payload with torrent_base64 (validates Bencode metadata!)
        let payload = src
            .fetch_torrent_payload(&format!("{base_url}/dl/701.torrent"), "701")
            .await
            .unwrap();
        assert_eq!(payload.kind, "torrent");
        assert_eq!(payload.file_name, "custom-701.torrent");
        assert_eq!(payload.size_bytes, 1_048_576);
        assert_eq!(payload.info_hash.len(), 40);
        assert!(!payload.payload_b64.is_empty());

        // fetch_torrent_payload returning magnet:? from download(ctx)
        let mag = src.fetch_torrent_payload("", "mag-1").await.unwrap();
        assert_eq!(mag.kind, "magnet");
        assert_eq!(mag.info_hash, "0123456789abcdef0123456789abcdef01234567");

        // diagnose
        let diag = src.diagnose().await.unwrap();
        assert!(diag.ok);
        assert_eq!(diag.sample_count, 1);
        assert!(
            diag.checks
                .iter()
                .any(|c| c.name == "custom_adapter" && c.ok)
        );
        assert!(diag.checks.iter().any(|c| c.name == "site_fetch" && c.ok));

        // 2. Test auto-loading from `<state_dir>/custom-adapters/<site_id>.json` + `.settings.json`
        //    with empty base_url & empty token!
        let tmp_dir = tempfile::tempdir().unwrap();
        let adapters_dir = tmp_dir.path().join("custom-adapters");
        std::fs::create_dir_all(&adapters_dir).unwrap();
        std::fs::write(
            adapters_dir.join("my-custom-pt.json"),
            pkg.marshal_export_json().unwrap(),
        )
        .unwrap();
        std::fs::write(
            adapters_dir.join("my-custom-pt.settings.json"),
            r#"{"passkey":"disk-pk-99"}"#,
        )
        .unwrap();

        let disk_src = PtSource::from_config(PtSourceConfig {
            id: "inst-disk".into(),
            site_id: "my-custom-pt".into(),
            driver: DRIVER_CUSTOM_SCRIPT.into(),
            state_dir: Some(tmp_dir.path().to_path_buf()),
            ..Default::default()
        })
        .unwrap();
        assert!(disk_src.custom_adapter().is_some());
        assert_eq!(disk_src.base_url, "https://127.0.0.1");
        assert_eq!(
            disk_src.custom_settings.get("passkey").map(String::as_str),
            Some("disk-pk-99")
        );

        // 3. Test convert_adapter_items date parsing & factor mapping
        let converted = disk_src.convert_adapter_items(vec![
            AdapterItem {
                torrent_id: "1".into(),
                title: "FreeItem".into(),
                publish_time: "2026-01-01 12:30:00".into(),
                free: true,
                free_factor: 0.0,
                ..Default::default()
            },
            AdapterItem {
                torrent_id: "2".into(),
                title: "HalfItem".into(),
                publish_time: "1735689600".into(),
                free: false,
                free_factor: 0.5,
                ..Default::default()
            },
            AdapterItem {
                torrent_id: "3".into(),
                title: "NormalItem".into(),
                publish_time: "2026-01-01T00:00:00Z".into(),
                free: false,
                free_factor: 0.0,
                ..Default::default()
            },
        ]);
        assert_eq!(converted.len(), 3);
        assert_eq!(converted[0].download_factor, Some(0.0));
        assert!(converted[0].published_at > 0);
        assert_eq!(converted[1].download_factor, Some(0.5));
        assert_eq!(converted[1].published_at, 1_735_689_600);
        assert_eq!(converted[2].download_factor, Some(1.0));
        assert!(converted[2].published_at > 0);
    }

    #[tokio::test]
    async fn pt_xml_unescaping_torznab_fetch_feed_and_checkin_redirects_and_simple_form() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Torznab RSS unescapes XML entities (`&amp;passkey=`) in <enclosure url="..."> & <torznab:attr>
        let tz_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
          <item>
            <title>Dune.2024.2160p &amp; HDR</title>
            <guid>https://tracker.local/details.php?id=55&amp;hit=1</guid>
            <enclosure url="https://tracker.local/download.php?id=55&amp;passkey=abc999" length="987654321" type="application/x-bittorrent" />
            <torznab:attr name="seeders" value="42" />
            <torznab:attr name="downloadvolumefactor" value="0" />
          </item>
        </channel></rss>"#;
        let parsed_items = parse_torznab_rss_items(tz_xml, "tz-test").unwrap();
        assert_eq!(parsed_items.len(), 1);
        assert_eq!(parsed_items[0].title, "Dune.2024.2160p & HDR");
        assert_eq!(
            parsed_items[0].download_url,
            "https://tracker.local/download.php?id=55&passkey=abc999"
        );
        assert_eq!(parsed_items[0].seeders, Some(42));
        assert_eq!(parsed_items[0].download_factor, Some(0.0));

        // 2. detect_simple_attendance_form accepts clean hidden+submit form and rejects captcha/radio forms
        let safe_form = r#"<html><body>
            <form method="post" action="/attendance.php">
                <input type="hidden" name="csrf" value="tok123" />
                <input type="submit" name="confirm" value="签到" />
            </form></body></html>"#;
        let detected = detect_simple_attendance_form("http://pt.local/attendance.php", safe_form)
            .expect("simple confirmation form must be detected");
        assert_eq!(detected.0, "http://pt.local/attendance.php");
        assert!(detected.1.contains(&("csrf".into(), "tok123".into())));

        let quiz_form = r#"<html><body>
            <form method="post" action="/attendance.php">
                <input type="radio" name="choice" value="1" />
                <input type="submit" value="提交" />
            </form></body></html>"#;
        assert!(
            detect_simple_attendance_form("http://pt.local/attendance.php", quiz_form).is_none(),
            "radio/quiz form must be rejected"
        );

        // 3. Mock HTTP server testing:
        //    - Torznab `PtSource::fetch_feed`
        //    - POST check-in following same-origin 302 redirect to confirmation page
        //    - POST check-in detecting login redirect via Location -> cookie_expired
        //    - GET attendance page auto-submitting simple confirmation form
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");

                    let resp = if path.starts_with("/api?t=search") {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            tz_xml.len(),
                            tz_xml
                        )
                    } else if method == "POST" && path == "/checkin_302.php" {
                        "HTTP/1.1 302 Found\r\nLocation: /checkin_done.php\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                    } else if path == "/checkin_done.php" {
                        let body =
                            "<html><body>本次签到获得 20 魔力，已连续签到 7 天</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else if method == "POST" && path == "/checkin_login.php" {
                        "HTTP/1.1 302 Found\r\nLocation: /login.php\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                    } else if method == "GET" && path == "/attendance_form.php" {
                        let body = r#"<html><head><title>签到确认</title></head><body>
                            <form method="post" action="/attendance_form.php">
                                <input type="hidden" name="act" value="confirm" />
                                <button type="submit">确认签到</button>
                            </form></body></html>"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else if method == "POST" && path == "/attendance_form.php" {
                        let body = "<html><body>签到成功！本次签到获得 10 魔力</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 3a. Torznab fetch_feed
        let tz_src = PtSource::from_config(PtSourceConfig {
            id: "tz-feed-test".into(),
            driver: DRIVER_TORZNAB.into(),
            base_url: format!("http://{addr}/api"),
            token: "apikey123".into(),
            ..Default::default()
        })
        .unwrap();
        let feed = tz_src.fetch_feed(0, 10).await.unwrap();
        assert_eq!(feed.items.len(), 1);
        assert_eq!(
            feed.items[0].download_url,
            "https://tracker.local/download.php?id=55&passkey=abc999"
        );

        // 3b. POST checkin following same-origin 302 redirect
        let mut post_src = PtSource::from_config(PtSourceConfig {
            id: "pt-post-302".into(),
            base_url: format!("http://{addr}"),
            token: "c_secure_uid=1".into(),
            ..Default::default()
        })
        .unwrap();
        post_src.preset.checkin = Some(crate::ptcatalog::CheckinConfig {
            supported: true,
            method: "POST".into(),
            path: "/checkin_302.php".into(),
            ..Default::default()
        });
        let r302 = post_src.checkin().await;
        assert!(
            r302.ok,
            "302 redirect POST checkin must succeed: {:?}",
            r302
        );
        assert_eq!(r302.points_delta, 20);
        assert_eq!(r302.consecutive_signin, 7);

        // 3c. POST checkin detecting login redirect via Location -> cookie_expired
        post_src.preset.checkin = Some(crate::ptcatalog::CheckinConfig {
            supported: true,
            method: "POST".into(),
            path: "/checkin_login.php".into(),
            ..Default::default()
        });
        let r_login = post_src.checkin().await;
        assert!(!r_login.ok);
        assert_eq!(r_login.status, "cookie_expired");

        // 3d. GET attendance page auto-submitting simple confirmation form
        post_src.preset.checkin = Some(crate::ptcatalog::CheckinConfig {
            supported: true,
            method: "GET".into(),
            path: "/attendance_form.php".into(),
            ..Default::default()
        });
        let r_form = post_src.checkin().await;
        assert!(
            r_form.ok,
            "GET simple attendance form must auto-submit and succeed: {:?}",
            r_form
        );
        assert_eq!(r_form.points_delta, 10);

        srv.abort();
    }

    #[tokio::test]
    async fn pt_rss_root_validation_nexusphp_linktype_page_and_magnet_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Both parse_pt_rss_xml and parse_torznab_rss_items reject HTML/plain-text error pages
        let html_page = "<html><body><h1>Login Required</h1></body></html>";
        assert!(matches!(
            parse_pt_rss_xml(html_page, "s1", "Site1"),
            Err(HexError::Parse(_))
        ));
        assert!(matches!(
            parse_torznab_rss_items(html_page, "s1"),
            Err(HexError::Parse(_))
        ));
        assert!(matches!(
            parse_torznab_rss_items("invalid passkey", "s1"),
            Err(HexError::Parse(_))
        ));

        // 2. Mock server: NexusPHP linktype=page RSS with relative URLs + 302 -> magnet:? payload
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let nexus_rss = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0"><channel>
          <item>
            <title>Dune.2024.2160p.WEB-DL[沙丘2]</title>
            <link>details.php?id=88888&amp;hit=1</link>
            <guid isPermaLink="false">88888</guid>
          </item>
          <item>
            <title>Oppenheimer.2023.2160p.REMUX</title>
            <link>details.php?id=99999&amp;hit=1</link>
            <enclosure url="download.php?id=99999" length="5000000000" type="application/x-bittorrent" />
          </item>
        </channel></rss>"#;

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let resp = if path.starts_with("/torrentrss.php") {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            nexus_rss.len(),
                            nexus_rss
                        )
                    } else if path == "/dl/step1" {
                        "HTTP/1.1 302 Found\r\nLocation: /dl/step2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                    } else if path == "/dl/step2" {
                        "HTTP/1.1 302 Found\r\nLocation: MAGNET:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01&dn=Redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let src = PtSource::from_config(PtSourceConfig {
            id: "pt-linktype-test".into(),
            base_url: format!("http://{addr}"),
            rss_url: format!("http://{addr}/torrentrss.php?rows=50&linktype=page"),
            passkey: "pk_secret_123".into(),
            ..Default::default()
        })
        .unwrap();

        let items = src
            .fetch_rss_feed(
                &format!("http://{addr}/torrentrss.php?rows=50&linktype=page"),
                0,
                10,
                false,
            )
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        // Item 1: no <enclosure>, relative details.php -> detail_url preserved & download.php synthesized with passkey
        assert_eq!(
            items[0].detail_url,
            format!("http://{addr}/details.php?id=88888&hit=1")
        );
        assert_eq!(
            items[0].download_url,
            format!("http://{addr}/download.php?id=88888&passkey=pk_secret_123")
        );
        assert_eq!(items[0].external_id, "88888");
        // Item 2: relative enclosure resolved via Url::join + passkey appended
        assert_eq!(
            items[1].detail_url,
            format!("http://{addr}/details.php?id=99999&hit=1")
        );
        assert_eq!(
            items[1].download_url,
            format!("http://{addr}/download.php?id=99999&passkey=pk_secret_123")
        );

        // 3. 3xx -> magnet:? intercept in fetch_torrent_payload
        let payload = src
            .fetch_torrent_payload(&format!("http://{addr}/dl/step1"), "88888")
            .await
            .unwrap();
        assert_eq!(payload.kind, "magnet");
        assert_eq!(
            payload.info_hash,
            "abcdef0123456789abcdef0123456789abcdef01"
        );
        assert!(payload.magnet.to_ascii_lowercase().starts_with("magnet:?"));

        srv.abort();
    }

    #[tokio::test]
    async fn wave24_a1_pt_source_never_injects_api_key_into_web_cookie() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let captured_headers = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cap_srv = captured_headers.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let cap = cap_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    cap.lock().unwrap().push(req);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 1. nexusphp with only `api_key` set -> cookie MUST remain empty, never inject api_key as Cookie
        let nexus_only_key = PtSource::from_config(PtSourceConfig {
            id: "pt-nexus-key".into(),
            driver: DRIVER_NEXUSPHP.into(),
            base_url: format!("http://{addr}"),
            api_key: "secret-api-key-123".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(nexus_only_key.cookie.is_empty());
        assert!(nexus_only_key.api_key.is_empty());
        let ka = nexus_only_key.keepalive().await;
        assert!(
            !ka.ok,
            "keepalive without cookie must fail instead of sending api_key"
        );
        let _ = nexus_only_key
            .safe_get(&format!("http://{addr}/index.php"), true, &[])
            .await
            .unwrap();
        let reqs = captured_headers.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1);
        assert!(
            !reqs[0].to_ascii_lowercase().contains("cookie:")
                && !reqs[0].contains("secret-api-key-123"),
            "nexusphp must never inject api_key into Cookie header: {}",
            reqs[0]
        );

        // 2. web_visit with only `api_key` set -> cookie MUST remain empty
        let web_visit_only_key = PtSource::from_config(PtSourceConfig {
            id: "pt-webvisit-key".into(),
            driver: "web_visit".into(),
            base_url: format!("http://{addr}"),
            api_key: "secret-api-key-456".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(web_visit_only_key.cookie.is_empty());
        assert!(web_visit_only_key.api_key.is_empty());

        // 3. nexusphp/web_visit read explicit `cookie` (preferred over `token`), and fallback to `token`, never `api_key`
        let nexus_explicit_cookie = PtSource::from_config(PtSourceConfig {
            id: "pt-nexus-cookie".into(),
            driver: DRIVER_NEXUSPHP.into(),
            base_url: format!("http://{addr}"),
            cookie: "c_secure_uid=777".into(),
            token: "legacy-token".into(),
            api_key: "secret-api-key-789".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(nexus_explicit_cookie.cookie, "c_secure_uid=777");
        assert!(nexus_explicit_cookie.api_key.is_empty());

        let web_visit_token_fallback = PtSource::from_config(PtSourceConfig {
            id: "pt-webvisit-token".into(),
            driver: "web_visit".into(),
            base_url: format!("http://{addr}"),
            token: "c_secure_uid=888".into(),
            api_key: "secret-api-key-000".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(web_visit_token_fallback.cookie, "c_secure_uid=888");
        assert!(web_visit_token_fallback.api_key.is_empty());

        // 4. mteam_api & torznab prefer `api_key` over `token`, fallback to `token`
        let mt_explicit = PtSource::from_config(PtSourceConfig {
            id: "mteam-explicit".into(),
            site_id: "mteam".into(),
            driver: DRIVER_MTEAM_API.into(),
            base_url: format!("http://{addr}"),
            api_key: "mt-api-key".into(),
            token: "mt-legacy-token".into(),
            cookie: "should-not-attach".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mt_explicit.api_key, "mt-api-key");
        assert!(mt_explicit.cookie.is_empty());

        let mt_fallback = PtSource::from_config(PtSourceConfig {
            id: "mteam-fallback".into(),
            site_id: "mteam".into(),
            driver: DRIVER_MTEAM_API.into(),
            base_url: format!("http://{addr}"),
            token: "mt-legacy-token".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mt_fallback.api_key, "mt-legacy-token");
        assert!(mt_fallback.cookie.is_empty());

        let tz_explicit = PtSource::from_config(PtSourceConfig {
            id: "tz-explicit".into(),
            driver: DRIVER_TORZNAB.into(),
            base_url: format!("http://{addr}/api"),
            api_key: "tz-api-key".into(),
            token: "tz-legacy-token".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(tz_explicit.api_key, "tz-api-key");
        assert!(tz_explicit.cookie.is_empty());

        // 5. custom_script keeps explicit cookie/api_key separated while remaining backward-compatible with token
        let cs_separated = PtSource::from_config(PtSourceConfig {
            id: "cs-sep".into(),
            driver: DRIVER_CUSTOM_SCRIPT.into(),
            base_url: format!("http://{addr}"),
            api_key: "cs-key".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(cs_separated.cookie.is_empty());
        assert_eq!(cs_separated.api_key, "cs-key");

        srv.abort();
    }

    #[test]
    fn wave27_b4_custom_script_credential_isolation_and_auth_type_helpers() {
        // 1. Shared helper semantics
        assert!(is_api_key_auth_type("apikey"));
        assert!(is_api_key_auth_type("api_key"));
        assert!(is_api_key_auth_type("token"));
        assert!(is_api_key_auth_type("  API_KEY "));
        assert!(!is_api_key_auth_type("cookie"));
        assert!(!is_api_key_auth_type(""));

        assert!(is_api_key_pt_config(DRIVER_MTEAM_API, "", false, false));
        assert!(is_api_key_pt_config(DRIVER_TORZNAB, "", true, false));
        assert!(is_api_key_pt_config(
            DRIVER_CUSTOM_SCRIPT,
            "api_key",
            false,
            false
        ));
        assert!(is_api_key_pt_config(DRIVER_CUSTOM_SCRIPT, "", false, true));
        assert!(is_api_key_pt_config(DRIVER_NEXUSPHP, "token", false, false));
        assert!(!is_api_key_pt_config(DRIVER_NEXUSPHP, "", false, true));
        assert!(!is_api_key_pt_config(
            DRIVER_CUSTOM_SCRIPT,
            "cookie",
            false,
            true
        ));
        assert!(!is_api_key_pt_config(
            DRIVER_CUSTOM_SCRIPT,
            "",
            false,
            false
        ));

        // 2. Cookie-auth custom_script (unspecified or explicit cookie auth_type):
        //    token populates cookie ONLY, never api_key.
        let cs_cookie_default = PtSource::from_config(PtSourceConfig {
            id: "cs-cookie-default".into(),
            driver: DRIVER_CUSTOM_SCRIPT.into(),
            base_url: "https://example.invalid".into(),
            token: "uid=1; pass=abc".into(),
            api_key: String::new(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cs_cookie_default.cookie, "uid=1; pass=abc");
        assert!(cs_cookie_default.api_key.is_empty());
        let opts_cookie = cs_cookie_default.custom_script_opts();
        assert_eq!(opts_cookie.credentials.cookie, "uid=1; pass=abc");
        assert!(opts_cookie.credentials.api_key.is_empty());

        let cs_cookie_explicit = PtSource::from_config(PtSourceConfig {
            id: "cs-cookie-explicit".into(),
            driver: DRIVER_CUSTOM_SCRIPT.into(),
            auth_type: "cookie".into(),
            base_url: "https://example.invalid".into(),
            token: "uid=1; pass=abc".into(),
            api_key: String::new(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cs_cookie_explicit.cookie, "uid=1; pass=abc");
        assert!(cs_cookie_explicit.api_key.is_empty());

        // 3. API-Key-auth custom_script: token populates api_key ONLY, never cookie.
        let cs_api_key = PtSource::from_config(PtSourceConfig {
            id: "cs-api-key".into(),
            driver: DRIVER_CUSTOM_SCRIPT.into(),
            auth_type: "api_key".into(),
            base_url: "https://example.invalid".into(),
            token: "sk-secret".into(),
            cookie: String::new(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cs_api_key.api_key, "sk-secret");
        assert!(cs_api_key.cookie.is_empty());
        let opts_api = cs_api_key.custom_script_opts();
        assert_eq!(opts_api.credentials.api_key, "sk-secret");
        assert!(opts_api.credentials.cookie.is_empty());
    }

    #[tokio::test]
    async fn wave27_b4_non_preset_api_key_and_torznab_keepalive_never_send_cookie() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let captured = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cap_srv = captured.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let cap = cap_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    cap.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 1. Non-preset API-key site (default nexusphp driver overridden by auth_type = "api_key")
        let non_preset_api = PtSource::from_config(PtSourceConfig {
            id: "non-preset-api-pt".into(),
            auth_type: "api_key".into(),
            base_url: format!("http://{addr}"),
            token: "sk-nonpreset-secret".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(non_preset_api.cookie.is_empty());
        assert_eq!(non_preset_api.api_key, "sk-nonpreset-secret");
        let ka_api = non_preset_api.keepalive().await;
        assert!(ka_api.ok && ka_api.skipped);
        assert_eq!(ka_api.status, "manual_only");
        let ck_api = non_preset_api.checkin().await;
        assert!(!ck_api.ok);
        assert_eq!(ck_api.status, "unsupported");

        // 2. Torznab site (even with explicit cookie) must skip web keepalive / checkin
        let tz_src = PtSource::from_config(PtSourceConfig {
            id: "tz-keepalive-guard".into(),
            driver: DRIVER_TORZNAB.into(),
            base_url: format!("http://{addr}/api"),
            token: "tz-secret-key".into(),
            cookie: "cf_clearance=abc".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(tz_src.api_key, "tz-secret-key");
        let ka_tz = tz_src.keepalive().await;
        assert!(ka_tz.ok && ka_tz.skipped);
        assert_eq!(ka_tz.status, "manual_only");
        let ck_tz = tz_src.checkin().await;
        assert!(!ck_tz.ok);
        assert_eq!(ck_tz.status, "unsupported");

        // 3. API-key custom_script (auth_type = "token") must skip web keepalive
        let cs_token = PtSource::from_config(PtSourceConfig {
            id: "cs-token-guard".into(),
            driver: DRIVER_CUSTOM_SCRIPT.into(),
            auth_type: "token".into(),
            base_url: format!("http://{addr}"),
            token: "tok-secret".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(cs_token.cookie.is_empty());
        assert_eq!(cs_token.api_key, "tok-secret");
        let ka_cs = cs_token.keepalive().await;
        assert!(ka_cs.ok && ka_cs.skipped);
        assert_eq!(ka_cs.status, "manual_only");

        assert!(
            captured.lock().unwrap().is_empty(),
            "API-key / Torznab sites must never send HTTP keepalive or checkin requests"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn fetch_pt_rss_feed_with_auth_retries_cookie_on_403_and_blocks_cross_origin() {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let seen_cookies = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
        let sc = seen_cookies.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let sc = sc.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut ua_ok = false;
                    let mut ck: Option<String> = None;
                    for line in req.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("user-agent") && v.contains("Mozilla/5.0") {
                                ua_ok = true;
                            } else if k.eq_ignore_ascii_case("cookie") {
                                ck = Some(v.trim().to_owned());
                            }
                        }
                    }
                    sc.lock().unwrap().push(ck.clone());
                    let resp = if !ua_ok || ck.as_deref() != Some("c_secure_uid=42") {
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nforbidden".to_owned()
                    } else {
                        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Audiences</title>
<item>
  <title>Test.Show.S01E01.2160p.WEB-DL</title>
  <link>http://127.0.0.1/details.php?id=9001</link>
  <enclosure url="http://127.0.0.1/download.php?id=9001&amp;passkey=secret999" length="1073741824" type="application/x-bittorrent" />
  <guid>9001</guid>
</item>
</channel></rss>"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            xml.len(),
                            xml
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = reqwest::Client::builder()
            .user_agent(DEFAULT_PT_RSS_USER_AGENT)
            .build()
            .unwrap();
        let rss_url = format!("http://{addr}/torrentrss.php?passkey=secret999");

        // Same-origin trusted base: first request without cookie gets 403, second retries with cookie -> succeeds
        let items = fetch_pt_rss_feed_with_auth(
            &client,
            &rss_url,
            "audiences",
            "Audiences",
            Some("c_secure_uid=42"),
            Some(&format!("http://{addr}")),
            true,
        )
        .await
        .expect("403 should retry with same-origin cookie and succeed");
        assert_eq!(items.len(), 1);
        assert!(items[0].torrent_url.contains("passkey=***"));
        assert_eq!(
            seen_cookies.lock().unwrap().as_slice(),
            &[None, Some("c_secure_uid=42".to_owned())]
        );

        // Cross-origin trusted base must NOT send cookie on 403
        seen_cookies.lock().unwrap().clear();
        let err = fetch_pt_rss_feed_with_auth(
            &client,
            &rss_url,
            "audiences",
            "Audiences",
            Some("c_secure_uid=42"),
            Some("https://other-site.example.com"),
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, HexError::Auth(_)));
        assert_eq!(seen_cookies.lock().unwrap().as_slice(), &[None]);

        srv.abort();
    }
}
