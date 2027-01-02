//! Cloud subtitle discovery & on-demand byte cache backed by Hexgate's `remote_file_cache`.
//!
//! When a Lux media source is a Hexgate-managed `.strm` file (`STRM_URL`), sibling cloud subtitles
//! (`.srt`, `.ass`, `.ssa`, `.vtt`, `.sup`) in the same cloud directory are discovered directly from
//! Hexgate's local SQLite `remote_file_cache` with **zero cloud API calls** during item detail or
//! `PlaybackInfo` requests. Actual subtitle bytes are downloaded only on-demand when a player
//! requests that subtitle stream index (`>= CLOUD_SUBTITLE_INDEX_BASE`).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

use crate::application::{
    catalog::{CatalogItem, CatalogSource, CatalogStream},
    hexgate::EmbeddedHexgateHandle,
};

/// Virtual stream index base for cloud sidecar subtitles so they never collide with embedded or
/// local sidecar stream indices.
pub(crate) const CLOUD_SUBTITLE_INDEX_BASE: i64 = 9000;
const MAX_CLOUD_SUBTITLES_PER_SOURCE: usize = 16;
const MAX_CLOUD_SUBTITLE_BYTES: usize = 32 * 1024 * 1024;
const MAX_CLOUD_SUBTITLE_CACHE_ENTRIES: usize = 32;
const CLOUD_SUBTITLE_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CloudSubtitleDescriptor {
    pub(crate) stream_index: i64,
    pub(crate) driver_name: String,
    pub(crate) remote_path: String,
    pub(crate) pick_code: String,
    pub(crate) file_name: String,
    pub(crate) codec: &'static str,
    pub(crate) content_type: &'static str,
    pub(crate) language: Option<String>,
    pub(crate) title: String,
    pub(crate) is_forced: bool,
    pub(crate) is_default: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct CloudSubtitlePayload {
    pub(crate) bytes: Vec<u8>,
    pub(crate) content_type: &'static str,
    pub(crate) language: Option<String>,
    pub(crate) etag: String,
}

#[derive(Clone)]
struct CachedSubtitleEntry {
    payload: CloudSubtitlePayload,
    inserted_at: Instant,
}

fn subtitle_cache() -> &'static Mutex<HashMap<String, CachedSubtitleEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedSubtitleEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn subtitle_http_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .connect_timeout(Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::limited(5))
                .build()
                .ok()
        })
        .as_ref()
}

/// Discovers matching cloud sidecar subtitles for a single STRM `external_url` from Hexgate's local
/// SQLite `remote_file_cache` (zero upstream cloud calls).
pub(crate) async fn discover_cloud_subtitles_for_url(
    hexgate: &EmbeddedHexgateHandle,
    external_url: &str,
) -> Vec<CloudSubtitleDescriptor> {
    let system_host = hexgate.state().config.read().system.host.clone();
    let Some(target) =
        hexgate_server::redirect302::parse_embedded_playback_target(external_url, &system_host)
    else {
        return Vec::new();
    };

    let store = &hexgate.state().store;
    let mut resolved_row = None;
    if let Some(pc) = target.pick_code.as_deref().filter(|s| !s.trim().is_empty()) {
        resolved_row = store.get_remote_file_by_pick_code(pc).await.ok().flatten();
    }
    if resolved_row.is_none() && !target.path.trim().is_empty() {
        let driver = if target.storage.trim().is_empty() {
            "115"
        } else {
            target.storage.trim()
        };
        let normalized = hexgate_core::normalize_cloud_path(&target.path);
        resolved_row = store
            .get_remote_file_by_path(driver, &normalized)
            .await
            .ok()
            .flatten();
    }

    let (driver_name, parent_path, video_name) = if let Some(row) = resolved_row {
        let parent = if !row.parent_path.trim().is_empty() {
            row.parent_path
        } else {
            parent_dir_of_cloud_path(&row.path)
        };
        let name = if !row.name.trim().is_empty() {
            row.name
        } else {
            file_name_of_cloud_path(&row.path)
        };
        (row.driver_name, parent, name)
    } else if !target.path.trim().is_empty() {
        let driver = if target.storage.trim().is_empty() {
            "115".to_owned()
        } else {
            target.storage.trim().to_owned()
        };
        let normalized = hexgate_core::normalize_cloud_path(&target.path);
        (
            driver,
            parent_dir_of_cloud_path(&normalized),
            file_name_of_cloud_path(&normalized),
        )
    } else {
        return Vec::new();
    };

    if driver_name.trim().is_empty()
        || parent_path.trim().is_empty()
        || video_name.trim().is_empty()
    {
        return Vec::new();
    }

    let Some(video_stem) = file_stem_str(&video_name) else {
        return Vec::new();
    };
    let children = match store
        .list_remote_file_children(&driver_name, &parent_path)
        .await
    {
        Ok(rows) => rows,
        Err(_) => return Vec::new(),
    };

    let mut matched: Vec<hexgate_db::RemoteFileCacheRow> = children
        .into_iter()
        .filter(|row| {
            !row.is_dir
                && subtitle_format_from_name(&row.name).is_some()
                && is_matching_cloud_subtitle(video_stem, &row.name)
        })
        .collect();
    matched.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    matched.truncate(MAX_CLOUD_SUBTITLES_PER_SOURCE);

    matched
        .into_iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let (codec, content_type) = subtitle_format_from_name(&row.name)?;
            let (language, title, is_forced, is_default) =
                infer_subtitle_metadata(video_stem, &row.name);
            Some(CloudSubtitleDescriptor {
                stream_index: CLOUD_SUBTITLE_INDEX_BASE + idx as i64,
                driver_name: row.driver_name,
                remote_path: row.path,
                pick_code: row.pick_code,
                file_name: row.name,
                codec,
                content_type,
                language,
                title,
                is_forced,
                is_default,
            })
        })
        .collect()
}

/// Enriches all `STRM_URL` sources on a [`CatalogItem`] with virtual cloud sidecar subtitle
/// streams (`index >= CLOUD_SUBTITLE_INDEX_BASE`) from Hexgate's local `remote_file_cache`.
pub(crate) async fn enrich_item_cloud_subtitles(
    hexgate: &EmbeddedHexgateHandle,
    item: &mut CatalogItem,
) {
    for source in &mut item.media_sources {
        enrich_source_cloud_subtitles(hexgate, source).await;
    }
}

pub(crate) async fn enrich_source_cloud_subtitles(
    hexgate: &EmbeddedHexgateHandle,
    source: &mut CatalogSource,
) {
    if !source.source_kind.eq_ignore_ascii_case("STRM_URL") {
        return;
    }
    if source
        .streams
        .iter()
        .any(|stream| stream.index >= CLOUD_SUBTITLE_INDEX_BASE)
    {
        return;
    }
    let Some(external_url) = source.external_url.as_deref() else {
        return;
    };
    let descriptors = discover_cloud_subtitles_for_url(hexgate, external_url).await;
    for desc in descriptors {
        let mut details = BTreeMap::new();
        details.insert(
            "source".to_owned(),
            serde_json::Value::String("hexgate_cloud".to_owned()),
        );
        details.insert(
            "fileName".to_owned(),
            serde_json::Value::String(desc.file_name),
        );
        source.streams.push(CatalogStream {
            index: desc.stream_index,
            stream_type: "SUBTITLE".to_owned(),
            codec: Some(desc.codec.to_owned()),
            language: desc.language,
            title: Some(desc.title),
            is_external: true,
            is_default: desc.is_default,
            is_forced: desc.is_forced,
            details,
        });
    }
}

/// Fetches a virtual cloud subtitle's bytes on demand via Hexgate's direct-link resolver with
/// bounded in-memory LRU caching.
pub(crate) async fn fetch_cloud_subtitle_bytes(
    hexgate: &EmbeddedHexgateHandle,
    source_external_url: &str,
    stream_index: i64,
) -> Result<Option<CloudSubtitlePayload>, String> {
    if stream_index < CLOUD_SUBTITLE_INDEX_BASE {
        return Ok(None);
    }
    let descriptors = discover_cloud_subtitles_for_url(hexgate, source_external_url).await;
    let Some(desc) = descriptors
        .into_iter()
        .find(|d| d.stream_index == stream_index)
    else {
        return Ok(None);
    };

    let cache_key = format!(
        "{}|{}|{}",
        desc.driver_name, desc.remote_path, desc.pick_code
    );
    if let Ok(mut guard) = subtitle_cache().lock() {
        let now = Instant::now();
        if let Some(entry) = guard.get(&cache_key) {
            if now.saturating_duration_since(entry.inserted_at) < CLOUD_SUBTITLE_CACHE_TTL {
                return Ok(Some(entry.payload.clone()));
            }
            guard.remove(&cache_key);
        }
    }

    let sub_target_url = build_cloud_subtitle_target_url(
        &desc.driver_name,
        &desc.remote_path,
        &desc.pick_code,
        &desc.file_name,
    );

    let resolved = match hexgate_server::redirect302::resolve_direct_url_for_probe(
        hexgate.state(),
        &sub_target_url,
        "Mozilla/5.0",
    )
    .await
    {
        Some(Ok(target)) => target,
        Some(Err(err)) => return Err(err),
        None => return Ok(None),
    };

    let Some(client) = subtitle_http_client() else {
        return Err("subtitle HTTP client unavailable".to_owned());
    };
    let mut req = client.get(&resolved.url);
    for (k, v) in &resolved.headers {
        req = req.header(k, v);
    }
    let resp = req
        .send()
        .await
        .map_err(|err| format!("cloud subtitle fetch failed: {err}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "cloud subtitle upstream returned {}",
            resp.status()
        ));
    }
    let bytes = read_bounded_subtitle_response(resp, MAX_CLOUD_SUBTITLE_BYTES).await?;

    let digest = Sha256::digest(&bytes);
    let etag = format!("\"hexsub-{}\"", encode_lower_hex(&digest[..12]));
    let payload = CloudSubtitlePayload {
        bytes,
        content_type: desc.content_type,
        language: desc.language,
        etag,
    };

    if let Ok(mut guard) = subtitle_cache().lock() {
        let now = Instant::now();
        if guard.len() >= MAX_CLOUD_SUBTITLE_CACHE_ENTRIES && !guard.contains_key(&cache_key) {
            guard.retain(|_, entry| {
                now.saturating_duration_since(entry.inserted_at) < CLOUD_SUBTITLE_CACHE_TTL
            });
            if guard.len() >= MAX_CLOUD_SUBTITLE_CACHE_ENTRIES
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, entry)| entry.inserted_at)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            cache_key,
            CachedSubtitleEntry {
                payload: payload.clone(),
                inserted_at: now,
            },
        );
    }

    Ok(Some(payload))
}

fn build_cloud_subtitle_target_url(
    driver_name: &str,
    remote_path: &str,
    pick_code: &str,
    file_name: &str,
) -> String {
    let is_115 = driver_name.is_empty()
        || driver_name.eq_ignore_ascii_case("115")
        || driver_name.eq_ignore_ascii_case("115open")
        || driver_name.eq_ignore_ascii_case("dual115");
    if is_115 && !pick_code.trim().is_empty() {
        return format!(
            "lux://pickcode/{}/{}",
            percent_encode_segment(pick_code.trim()),
            percent_encode_segment(file_name)
        );
    }
    let encoded_driver = percent_encode_segment(driver_name.trim());
    let encoded_path = remote_path
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("lux://d/{encoded_driver}/{encoded_path}")
}

async fn read_bounded_subtitle_response(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err("cloud subtitle exceeds maximum allowed size".to_owned());
    }
    let initial_capacity = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes).min(64 * 1024));
    let mut bytes = Vec::with_capacity(initial_capacity);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| format!("cloud subtitle read failed: {err}"))?
    {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err("cloud subtitle exceeds maximum allowed size".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parent_dir_of_cloud_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some(("", _)) => "/".to_owned(),
        Some((parent, _)) => parent.to_owned(),
        None => String::new(),
    }
}

fn file_name_of_cloud_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((_, name)) => name.to_owned(),
        None => trimmed.to_owned(),
    }
}

fn file_stem_str(file_name: &str) -> Option<&str> {
    let trimmed = file_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => Some(stem),
        _ => Some(trimmed),
    }
}

pub(crate) fn subtitle_format_from_name(file_name: &str) -> Option<(&'static str, &'static str)> {
    let ext = file_name.trim().rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "srt" => Some(("subrip", "text/plain; charset=utf-8")),
        "ass" => Some(("ass", "text/x-ass; charset=utf-8")),
        "ssa" => Some(("ssa", "text/x-ass; charset=utf-8")),
        "vtt" => Some(("webvtt", "text/vtt; charset=utf-8")),
        "sup" => Some(("hdmv_pgs_subtitle", "application/octet-stream")),
        _ => None,
    }
}

pub(crate) fn is_matching_cloud_subtitle(video_stem: &str, candidate_name: &str) -> bool {
    let Some(candidate_stem) = file_stem_str(candidate_name) else {
        return false;
    };
    let v = video_stem.to_ascii_lowercase();
    let c = candidate_stem.to_ascii_lowercase();
    if c == v {
        return true;
    }
    let Some(rest) = c.strip_prefix(&v) else {
        return false;
    };
    if !(rest.starts_with('.') || rest.starts_with('_') || rest.starts_with('-')) {
        return false;
    }
    let tokens: Vec<&str> = rest
        .split(['.', '_', '-', ' ', '&', '+'])
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }
    tokens.iter().all(|tok| is_subtitle_suffix_token(tok))
}

fn is_subtitle_suffix_token(token: &str) -> bool {
    if !token.is_ascii() {
        // CJK / localized subtitle descriptors such as 简体、繁体、双语、特效、中英.
        return true;
    }
    if token.chars().all(|ch| ch.is_ascii_digit()) {
        return true;
    }
    matches!(
        token,
        "chs"
            | "cht"
            | "sc"
            | "tc"
            | "zh"
            | "cn"
            | "tw"
            | "hk"
            | "chi"
            | "zho"
            | "hans"
            | "hant"
            | "gb"
            | "big5"
            | "en"
            | "eng"
            | "english"
            | "ja"
            | "jp"
            | "jpn"
            | "japanese"
            | "ko"
            | "kr"
            | "kor"
            | "korean"
            | "fr"
            | "fra"
            | "fre"
            | "de"
            | "deu"
            | "ger"
            | "es"
            | "spa"
            | "ru"
            | "rus"
            | "it"
            | "ita"
            | "pt"
            | "por"
            | "ar"
            | "ara"
            | "th"
            | "tha"
            | "vi"
            | "vie"
            | "und"
            | "default"
            | "forced"
            | "force"
            | "sdh"
            | "cc"
            | "hi"
            | "sub"
            | "subs"
            | "srt"
            | "ass"
            | "ssa"
            | "vtt"
            | "bilingual"
            | "dual"
            | "commentary"
            | "signs"
            | "songs"
            | "full"
            | "chseng"
            | "chteng"
            | "scjp"
            | "tcjp"
            | "jpsc"
            | "jptc"
            | "chsen"
            | "chten"
    )
}

pub(crate) fn infer_subtitle_metadata(
    video_stem: &str,
    file_name: &str,
) -> (Option<String>, String, bool, bool) {
    let stem = file_stem_str(file_name).unwrap_or(file_name);
    let suffix = if stem.len() > video_stem.len()
        && stem
            .to_ascii_lowercase()
            .starts_with(&video_stem.to_ascii_lowercase())
    {
        &stem[video_stem.len()..]
    } else {
        ""
    };
    let lower = suffix.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(['.', '_', '-', ' '])
        .filter(|t| !t.is_empty())
        .collect();

    let is_forced = tokens.iter().any(|t| *t == "forced" || *t == "force");
    let is_default = tokens.contains(&"default");

    let (lang, label) = if tokens.iter().any(|t| {
        matches!(
            *t,
            "chs" | "sc" | "zh-cn" | "zh-hans" | "hans" | "gb" | "简体" | "简中" | "简英"
        )
    }) || lower.contains("简体")
        || lower.contains("简中")
    {
        (Some("chi".to_owned()), "简体中文 (云盘)".to_owned())
    } else if tokens.iter().any(|t| {
        matches!(
            *t,
            "cht" | "tc" | "zh-tw" | "zh-hk" | "zh-hant" | "hant" | "big5" | "繁体" | "繁中"
        )
    }) || lower.contains("繁体")
        || lower.contains("繁體")
    {
        (Some("chi".to_owned()), "繁體中文 (云盘)".to_owned())
    } else if tokens
        .iter()
        .any(|t| matches!(*t, "zh" | "chi" | "zho" | "cn"))
    {
        (Some("chi".to_owned()), "中文 (云盘)".to_owned())
    } else if tokens
        .iter()
        .any(|t| matches!(*t, "en" | "eng" | "english"))
    {
        (Some("eng".to_owned()), "English (云盘)".to_owned())
    } else if tokens
        .iter()
        .any(|t| matches!(*t, "ja" | "jp" | "jpn" | "japanese"))
    {
        (Some("jpn".to_owned()), "日本語 (云盘)".to_owned())
    } else if tokens.iter().any(|t| matches!(*t, "ko" | "kor" | "korean")) {
        (Some("kor".to_owned()), "한국어 (云盘)".to_owned())
    } else {
        let trimmed_suffix = suffix.trim_start_matches(['.', '_', '-']);
        let label = if trimmed_suffix.is_empty() {
            "云盘字幕".to_owned()
        } else {
            format!("{trimmed_suffix} (云盘)")
        };
        (Some("und".to_owned()), label)
    };

    (lang, label, is_forced, is_default)
}

fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(byte as char);
        } else {
            out.push('%');
            let hi = (byte >> 4) & 0x0f;
            let lo = byte & 0x0f;
            out.push(HEX_UPPER[usize::from(hi)] as char);
            out.push(HEX_UPPER[usize::from(lo)] as char);
        }
    }
    out
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

fn encode_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX_LOWER[usize::from((byte >> 4) & 0x0f)] as char);
        out.push(HEX_LOWER[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_cloud_subtitle_stems_and_infers_language() {
        assert!(is_matching_cloud_subtitle(
            "Dune.2021.2160p",
            "Dune.2021.2160p.chs.ass"
        ));
        assert!(is_matching_cloud_subtitle(
            "Dune.2021.2160p",
            "Dune.2021.2160p.srt"
        ));
        assert!(!is_matching_cloud_subtitle(
            "Dune.2021.2160p",
            "Dune.2021.2160p.Part2.chs.ass"
        ));
        assert_eq!(
            subtitle_format_from_name("Dune.chs.ass"),
            Some(("ass", "text/x-ass; charset=utf-8"))
        );
        assert_eq!(subtitle_format_from_name("Dune.mkv"), None);

        let (lang, title, forced, default) =
            infer_subtitle_metadata("Dune.2021", "Dune.2021.chs.default.ass");
        assert_eq!(lang.as_deref(), Some("chi"));
        assert!(title.contains("简体中文"));
        assert!(!forced);
        assert!(default);

        let (en_lang, en_title, en_forced, _) =
            infer_subtitle_metadata("Dune.2021", "Dune.2021.eng.forced.srt");
        assert_eq!(en_lang.as_deref(), Some("eng"));
        assert!(en_title.contains("English"));
        assert!(en_forced);
    }

    #[test]
    fn build_cloud_subtitle_target_url_percent_encodes_driver_and_remote_path_segments() {
        let url = build_cloud_subtitle_target_url(
            "my drive#1",
            "/Movies 4K/Dune #1?v=2/Dune 简体.chs.ass",
            "",
            "Dune 简体.chs.ass",
        );
        assert_eq!(
            url,
            "lux://d/my%20drive%231/Movies%204K/Dune%20%231%3Fv%3D2/Dune%20%E7%AE%80%E4%BD%93.chs.ass"
        );

        let pickcode_url =
            build_cloud_subtitle_target_url("115", "/ignored", "abc123", "Dune #1.srt");
        assert_eq!(pickcode_url, "lux://pickcode/abc123/Dune%20%231.srt");
    }

    #[tokio::test]
    async fn read_bounded_subtitle_response_enforces_cap_on_chunked_stream() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0_u8; 1024];
                let _ = stream.read(&mut req_buf).await;
                let response = concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Transfer-Encoding: chunked\r\n",
                    "Content-Type: text/plain\r\n",
                    "\r\n",
                    "8\r\n",
                    "12345678\r\n",
                    "8\r\n",
                    "abcdefgh\r\n",
                    "0\r\n\r\n",
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");

        // Within limit succeeds and returns full body.
        let ok_resp = client
            .get(format!("http://{addr}/sub.srt"))
            .send()
            .await
            .expect("send ok");
        let body = read_bounded_subtitle_response(ok_resp, 16)
            .await
            .expect("within limit should succeed");
        assert_eq!(body, b"12345678abcdefgh");

        // Exceeding limit aborts with size error even without Content-Length header.
        let err_resp = client
            .get(format!("http://{addr}/sub.srt"))
            .send()
            .await
            .expect("send err");
        let err = read_bounded_subtitle_response(err_resp, 12)
            .await
            .expect_err("exceeding limit must fail");
        assert!(err.contains("exceeds maximum allowed size"), "{err}");

        let _ = server.await;
    }
}
