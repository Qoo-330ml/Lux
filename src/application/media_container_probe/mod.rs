//! Pure-Rust, zero-FFmpeg container header probe over HTTP Range requests and local files.
//!
//! Designed for STRM playback and background probing where downloading multi-gigabyte media files
//! is unacceptable: each probe reads only small header (and, when needed, tail) byte windows
//! within a strict total byte budget to extract container metadata, duration, bitrate, video
//! geometry/HDR/Dolby Vision, audio codec/channels/language, and subtitle streams.

mod helpers;
mod mkv;
mod mp4;
mod ts;

#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use reqwest::{Client, StatusCode, header};
use url::Url;

use crate::{
    application::{
        probe::MediaProbeResult,
        strm_target::{StrmTargetKind, classify_strm_target},
    },
    network::client_builder_from_env_or,
};

/// Default User-Agent when no client playback User-Agent is forwarded.
const DEFAULT_PROBE_USER_AGENT: &str = "Lux-RangeProbe/1.0";
/// Initial header window fetched for format detection and primary header parsing.
pub(crate) const INITIAL_HEAD_WINDOW_BYTES: usize = 256 * 1024;
/// Maximum bytes read by a single Range call.
pub(crate) const MAX_SINGLE_RANGE_BYTES: usize = 2 * 1024 * 1024;
/// Total byte budget across all Range requests for a single probe.
const MAX_TOTAL_PROBE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of Range requests issued for a single probe.
const MAX_RANGE_REQUESTS: usize = 5;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CACHED_PROXIED_PROBE_CLIENTS: usize = 16;

#[derive(Debug)]
pub enum ContainerProbeError {
    InvalidUrl(&'static str),
    UnsupportedProtocol(&'static str),
    RateLimited,
    UpstreamUnauthorized,
    UpstreamForbidden,
    UpstreamNotFound,
    UpstreamServerError(u16),
    HttpStatus(u16),
    Timeout,
    Network(String),
    Io(String),
    UnsupportedContainer(&'static str),
    InvalidMedia(String),
    BudgetExceeded,
}

impl ContainerProbeError {
    /// Maps probe failures to the exact plugin RPC error codes that `StrmProbeService` recognizes
    /// for 429 host cooldowns, 5xx retries, timeout status, and permanent failure cooldowns.
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidUrl(_) => "MEDIA_PROBE_INVALID_URL",
            Self::UnsupportedProtocol(_) => "MEDIA_PROBE_UNSUPPORTED_PROTOCOL",
            Self::RateLimited => "MEDIA_PROBE_HTTP_429",
            Self::UpstreamUnauthorized => "MEDIA_PROBE_HTTP_401",
            Self::UpstreamForbidden => "MEDIA_PROBE_HTTP_403",
            Self::UpstreamNotFound => "MEDIA_PROBE_HTTP_404",
            Self::UpstreamServerError(_) => "MEDIA_PROBE_HTTP_5XX",
            Self::HttpStatus(_) | Self::Network(_) | Self::Io(_) | Self::BudgetExceeded => {
                "MEDIA_PROBE_NETWORK_ERROR"
            }
            Self::Timeout => "MEDIA_PROBE_TIMEOUT",
            Self::UnsupportedContainer(_) | Self::InvalidMedia(_) => "MEDIA_PROBE_INVALID_MEDIA",
        }
    }
}

impl fmt::Display for ContainerProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(reason) => write!(formatter, "invalid media URL: {reason}"),
            Self::UnsupportedProtocol(protocol) => {
                write!(
                    formatter,
                    "unsupported media protocol for range probe: {protocol}"
                )
            }
            Self::RateLimited => {
                formatter.write_str("upstream media host rate-limited probe (429)")
            }
            Self::UpstreamUnauthorized => {
                formatter.write_str("upstream media host rejected probe (401)")
            }
            Self::UpstreamForbidden => {
                formatter.write_str("upstream media host forbade probe (403)")
            }
            Self::UpstreamNotFound => {
                formatter.write_str("upstream media resource was not found (404)")
            }
            Self::UpstreamServerError(status) => {
                write!(
                    formatter,
                    "upstream media host returned server error ({status})"
                )
            }
            Self::HttpStatus(status) => {
                write!(formatter, "upstream media host returned HTTP {status}")
            }
            Self::Timeout => formatter.write_str("media container probe timed out"),
            Self::Network(detail) => {
                write!(formatter, "media container probe network error: {detail}")
            }
            Self::Io(detail) => write!(formatter, "local media file read failed: {detail}"),
            Self::UnsupportedContainer(kind) => {
                write!(formatter, "unsupported media container format: {kind}")
            }
            Self::InvalidMedia(detail) => write!(formatter, "invalid media container: {detail}"),
            Self::BudgetExceeded => {
                formatter.write_str("media container header exceeded range probe byte budget")
            }
        }
    }
}

impl std::error::Error for ContainerProbeError {}

#[derive(Clone, Debug)]
pub(crate) struct RangeChunk {
    pub(crate) data: Vec<u8>,
    pub(crate) total_size: Option<u64>,
}

#[async_trait]
pub(crate) trait RangeSource: Send + Sync {
    async fn read_range(&self, start: u64, len: usize) -> Result<RangeChunk, ContainerProbeError>;
    fn total_size(&self) -> Option<u64>;
    fn hint_extension(&self) -> Option<&str>;
}

/// Shared HTTP client reused across default (no-explicit-proxy) range probes so TLS handshakes
/// and HTTP/2 connection pools are not rebuilt per probed STRM source.
fn shared_default_probe_client() -> Result<Client, ContainerProbeError> {
    static DEFAULT_CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    let result = DEFAULT_CLIENT.get_or_init(|| {
        client_builder_from_env_or(None)
            .map_err(|error| error.to_string())?
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .map_err(|error| error.to_string())
    });
    result.clone().map_err(ContainerProbeError::Network)
}

#[derive(Default)]
struct ProxiedProbeClientCache {
    entries: HashMap<String, Client>,
    lru: VecDeque<String>,
}

impl ProxiedProbeClientCache {
    fn get(&mut self, key: &str) -> Option<Client> {
        let client = self.entries.get(key)?.clone();
        if let Some(pos) = self.lru.iter().position(|existing| existing == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key.to_owned());
        Some(client)
    }

    fn insert(&mut self, key: String, client: Client) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = client;
            if let Some(pos) = self.lru.iter().position(|existing| existing == &key) {
                self.lru.remove(pos);
            }
            self.lru.push_back(key);
            return;
        }
        while self.entries.len() >= MAX_CACHED_PROXIED_PROBE_CLIENTS {
            let Some(evicted) = self.lru.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }
        self.lru.push_back(key.clone());
        self.entries.insert(key, client);
    }
}

fn shared_proxied_probe_client(proxy_url: &str) -> Result<Client, ContainerProbeError> {
    static PROXIED_CLIENTS: OnceLock<StdMutex<ProxiedProbeClientCache>> = OnceLock::new();
    let cache = PROXIED_CLIENTS.get_or_init(|| StdMutex::new(ProxiedProbeClientCache::default()));
    let key = proxy_url.trim();
    {
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(client) = guard.get(key) {
            return Ok(client);
        }
    }
    let client = client_builder_from_env_or(Some(key))
        .map_err(|error| ContainerProbeError::Network(error.to_string()))?
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|error| ContainerProbeError::Network(error.to_string()))?;
    {
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(key.to_owned(), client.clone());
    }
    Ok(client)
}

struct HttpRangeSource {
    client: Client,
    url: Url,
    user_agent: String,
    extra_headers: Vec<(String, String)>,
    extension_hint: Option<String>,
    total_size: tokio::sync::RwLock<Option<u64>>,
    total_size_cached: std::sync::atomic::AtomicU64,
    bytes_read: AtomicUsize,
    request_count: AtomicUsize,
}

impl HttpRangeSource {
    fn new(
        url: Url,
        user_agent: Option<&str>,
        extra_headers: &[(String, String)],
        proxy_url: Option<&str>,
    ) -> Result<Self, ContainerProbeError> {
        let client = match proxy_url.map(str::trim).filter(|p| !p.is_empty()) {
            None => shared_default_probe_client()?,
            Some(proxy) => shared_proxied_probe_client(proxy)?,
        };
        let extension_hint = extension_from_url(&url);
        let user_agent = user_agent
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_PROBE_USER_AGENT)
            .to_owned();
        Ok(Self {
            client,
            url,
            user_agent,
            extra_headers: extra_headers.to_vec(),
            extension_hint,
            total_size: tokio::sync::RwLock::new(None),
            total_size_cached: std::sync::atomic::AtomicU64::new(0),
            bytes_read: AtomicUsize::new(0),
            request_count: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl RangeSource for HttpRangeSource {
    async fn read_range(&self, start: u64, len: usize) -> Result<RangeChunk, ContainerProbeError> {
        let len = len.clamp(1, MAX_SINGLE_RANGE_BYTES);
        let prior_requests = self.request_count.fetch_add(1, Ordering::AcqRel);
        if prior_requests >= MAX_RANGE_REQUESTS {
            return Err(ContainerProbeError::BudgetExceeded);
        }
        let used = self.bytes_read.load(Ordering::Acquire);
        if used >= MAX_TOTAL_PROBE_BYTES {
            return Err(ContainerProbeError::BudgetExceeded);
        }
        let allowed_len = len.min(MAX_TOTAL_PROBE_BYTES - used);
        let end_inclusive = start.saturating_add(allowed_len.saturating_sub(1) as u64);
        let range_header = format!("bytes={start}-{end_inclusive}");

        let mut req = self
            .client
            .get(self.url.clone())
            .header(header::USER_AGENT, &self.user_agent)
            .header(header::RANGE, range_header);
        for (name, value) in &self.extra_headers {
            if name.eq_ignore_ascii_case("user-agent") || name.eq_ignore_ascii_case("range") {
                continue;
            }
            if let (Ok(header_name), Ok(header_value)) = (
                header::HeaderName::from_bytes(name.as_bytes()),
                header::HeaderValue::from_str(value),
            ) {
                req = req.header(header_name, header_value);
            }
        }
        let mut response = req.send().await.map_err(|error| {
            if error.is_timeout() {
                ContainerProbeError::Timeout
            } else {
                ContainerProbeError::Network(error.without_url().to_string())
            }
        })?;

        let status = response.status();
        match status {
            StatusCode::PARTIAL_CONTENT | StatusCode::OK => {}
            StatusCode::TOO_MANY_REQUESTS => return Err(ContainerProbeError::RateLimited),
            StatusCode::UNAUTHORIZED => return Err(ContainerProbeError::UpstreamUnauthorized),
            StatusCode::FORBIDDEN => return Err(ContainerProbeError::UpstreamForbidden),
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                return Err(ContainerProbeError::UpstreamNotFound);
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                if let Some(total) = parse_content_range_total(response.headers()) {
                    *self.total_size.write().await = Some(total);
                    self.total_size_cached.store(total, Ordering::Release);
                }
                return Ok(RangeChunk {
                    data: Vec::new(),
                    total_size: self.total_size(),
                });
            }
            code if code.is_server_error() => {
                return Err(ContainerProbeError::UpstreamServerError(code.as_u16()));
            }
            code => return Err(ContainerProbeError::HttpStatus(code.as_u16())),
        }

        let discovered_total = if status == StatusCode::PARTIAL_CONTENT {
            parse_content_range_total(response.headers())
        } else {
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
        };
        if let Some(total) = discovered_total {
            *self.total_size.write().await = Some(total);
            self.total_size_cached.store(total, Ordering::Release);
        }

        // If upstream ignored Range and returned 200 OK for a non-zero start, fail cleanly instead
        // of reading from byte 0 into a non-zero offset.
        if status == StatusCode::OK && start > 0 {
            return Err(ContainerProbeError::InvalidMedia(
                "upstream media server does not support HTTP Range requests".to_owned(),
            ));
        }

        let mut data = Vec::with_capacity(allowed_len.min(INITIAL_HEAD_WINDOW_BYTES));
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            if error.is_timeout() {
                ContainerProbeError::Timeout
            } else {
                ContainerProbeError::Network(error.without_url().to_string())
            }
        })? {
            let remaining = allowed_len.saturating_sub(data.len());
            if remaining == 0 {
                break;
            }
            let take = chunk.len().min(remaining);
            data.extend_from_slice(&chunk[..take]);
            if data.len() >= allowed_len {
                break;
            }
        }
        self.bytes_read.fetch_add(data.len(), Ordering::AcqRel);
        Ok(RangeChunk {
            data,
            total_size: self.total_size(),
        })
    }

    fn total_size(&self) -> Option<u64> {
        let cached = self.total_size_cached.load(Ordering::Acquire);
        (cached > 0).then_some(cached)
    }

    fn hint_extension(&self) -> Option<&str> {
        self.extension_hint.as_deref()
    }
}

struct LocalFileRangeSource {
    #[cfg(unix)]
    file: Arc<std::fs::File>,
    #[cfg(not(unix))]
    file: Arc<StdMutex<std::fs::File>>,
    total_size: u64,
    extension_hint: Option<String>,
}

impl LocalFileRangeSource {
    async fn open(path: PathBuf) -> Result<Self, ContainerProbeError> {
        let extension_hint = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase());
        let (file, total_size) = tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(&path)?;
            let metadata = file.metadata()?;
            Ok::<_, std::io::Error>((file, metadata.len()))
        })
        .await
        .map_err(|error| ContainerProbeError::Io(error.to_string()))?
        .map_err(|error| ContainerProbeError::Io(error.to_string()))?;
        #[cfg(unix)]
        let file = Arc::new(file);
        #[cfg(not(unix))]
        let file = Arc::new(StdMutex::new(file));
        Ok(Self {
            file,
            total_size,
            extension_hint,
        })
    }
}

#[async_trait]
impl RangeSource for LocalFileRangeSource {
    async fn read_range(&self, start: u64, len: usize) -> Result<RangeChunk, ContainerProbeError> {
        if start >= self.total_size {
            return Ok(RangeChunk {
                data: Vec::new(),
                total_size: Some(self.total_size),
            });
        }
        let len = len
            .clamp(1, MAX_SINGLE_RANGE_BYTES)
            .min((self.total_size - start) as usize);
        let file = Arc::clone(&self.file);
        let data = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut data = vec![0_u8; len];
            let mut filled = 0_usize;
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                while filled < len {
                    let read = file.read_at(&mut data[filled..], start + filled as u64)?;
                    if read == 0 {
                        break;
                    }
                    filled += read;
                }
            }
            #[cfg(not(unix))]
            {
                use std::io::{Read, Seek, SeekFrom};
                let mut guard = file
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.seek(SeekFrom::Start(start))?;
                while filled < len {
                    let read = guard.read(&mut data[filled..])?;
                    if read == 0 {
                        break;
                    }
                    filled += read;
                }
            }
            data.truncate(filled);
            Ok(data)
        })
        .await
        .map_err(|error| ContainerProbeError::Io(error.to_string()))?
        .map_err(|error| ContainerProbeError::Io(error.to_string()))?;
        Ok(RangeChunk {
            data,
            total_size: Some(self.total_size),
        })
    }

    fn total_size(&self) -> Option<u64> {
        Some(self.total_size)
    }

    fn hint_extension(&self) -> Option<&str> {
        self.extension_hint.as_deref()
    }
}

struct MemoryRangeSource {
    data: Vec<u8>,
    extension_hint: Option<String>,
}

#[async_trait]
impl RangeSource for MemoryRangeSource {
    async fn read_range(&self, start: u64, len: usize) -> Result<RangeChunk, ContainerProbeError> {
        let total = self.data.len() as u64;
        if start >= total {
            return Ok(RangeChunk {
                data: Vec::new(),
                total_size: Some(total),
            });
        }
        let start_usize = start as usize;
        let end_usize = start_usize
            .saturating_add(len.min(MAX_SINGLE_RANGE_BYTES))
            .min(self.data.len());
        Ok(RangeChunk {
            data: self.data[start_usize..end_usize].to_vec(),
            total_size: Some(total),
        })
    }

    fn total_size(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }

    fn hint_extension(&self) -> Option<&str> {
        self.extension_hint.as_deref()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContainerKind {
    Mkv,
    Mp4,
    MpegTs,
    M2ts,
}

/// Probes a remote HTTP/HTTPS URL or local media file using pure-Rust container header parsing.
pub async fn probe_media_target(
    target: &str,
    user_agent: Option<&str>,
    proxy_url: Option<&str>,
) -> Result<MediaProbeResult, ContainerProbeError> {
    probe_media_target_with_headers(target, user_agent, &[], proxy_url).await
}

/// Probes a remote HTTP/HTTPS URL (with optional driver-supplied headers such as `Cookie`/`Referer`)
/// or local media file using pure-Rust container header parsing.
pub async fn probe_media_target_with_headers(
    target: &str,
    user_agent: Option<&str>,
    extra_headers: &[(String, String)],
    proxy_url: Option<&str>,
) -> Result<MediaProbeResult, ContainerProbeError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(ContainerProbeError::InvalidUrl("target is empty"));
    }
    let classified = classify_strm_target(trimmed);
    match classified.kind {
        StrmTargetKind::Url => {
            let url = Url::parse(trimmed)
                .map_err(|_| ContainerProbeError::InvalidUrl("malformed HTTP(S) URL"))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(ContainerProbeError::UnsupportedProtocol(
                    "only http/https and local file paths are supported",
                ));
            }
            let source = HttpRangeSource::new(url, user_agent, extra_headers, proxy_url)?;
            probe_from_source(&source).await
        }
        StrmTargetKind::Path => {
            let path = if trimmed.starts_with("file://") {
                Url::parse(trimmed)
                    .ok()
                    .and_then(|url| url.to_file_path().ok())
                    .ok_or(ContainerProbeError::InvalidUrl("malformed file:// URI"))?
            } else {
                PathBuf::from(trimmed)
            };
            let source = LocalFileRangeSource::open(path).await?;
            probe_from_source(&source).await
        }
        StrmTargetKind::Empty => Err(ContainerProbeError::InvalidUrl("empty media target")),
        StrmTargetKind::Smb => Err(ContainerProbeError::UnsupportedProtocol("smb")),
        StrmTargetKind::Ftp => Err(ContainerProbeError::UnsupportedProtocol("ftp")),
        StrmTargetKind::Plugin => Err(ContainerProbeError::UnsupportedProtocol("lux-plugin")),
        StrmTargetKind::Unsupported => Err(ContainerProbeError::UnsupportedProtocol("unsupported")),
    }
}

/// Probes an in-memory media byte buffer (useful for unit tests and local fixture checks).
#[allow(dead_code)]
pub async fn probe_media_bytes(
    bytes: Vec<u8>,
    extension_hint: Option<&str>,
) -> Result<MediaProbeResult, ContainerProbeError> {
    let source = MemoryRangeSource {
        data: bytes,
        extension_hint: extension_hint.map(|ext| ext.to_ascii_lowercase()),
    };
    probe_from_source(&source).await
}

async fn probe_from_source(
    source: &dyn RangeSource,
) -> Result<MediaProbeResult, ContainerProbeError> {
    let head = source.read_range(0, INITIAL_HEAD_WINDOW_BYTES).await?;
    if head.data.len() < 12 {
        return Err(ContainerProbeError::InvalidMedia(
            "media stream is too short to contain a container header".to_owned(),
        ));
    }
    let kind = detect_container(&head.data, source.hint_extension()).ok_or(
        ContainerProbeError::UnsupportedContainer("expected MKV/WebM, MP4/MOV, or MPEG-TS/M2TS"),
    )?;

    let mut result = match kind {
        ContainerKind::Mkv => mkv::parse_mkv(source, &head).await?,
        ContainerKind::Mp4 => mp4::parse_mp4(source, &head).await?,
        ContainerKind::MpegTs => ts::parse_ts(source, &head, false).await?,
        ContainerKind::M2ts => ts::parse_ts(source, &head, true).await?,
    };

    if result.source_size.is_none() {
        result.source_size = source
            .total_size()
            .and_then(|size| i64::try_from(size).ok());
    }
    if result.bitrate.is_none() {
        result.bitrate =
            helpers::compute_overall_bitrate(result.source_size, result.duration_ticks);
    }
    if result.streams.is_empty() {
        return Err(ContainerProbeError::InvalidMedia(
            "container header contained no recognizable media streams".to_owned(),
        ));
    }
    Ok(result)
}

fn detect_container(head: &[u8], ext_hint: Option<&str>) -> Option<ContainerKind> {
    // 1. EBML / Matroska / WebM signature: 0x1A 0x45 0xDF 0xA3
    if head.len() >= 4 && head[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some(ContainerKind::Mkv);
    }
    // 2. ISO BMFF (MP4 / MOV / M4V): top-level box fourcc at bytes [4..8]
    if head.len() >= 12 {
        let box_type = &head[4..8];
        if matches!(
            box_type,
            b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pdin" | b"moof"
        ) {
            return Some(ContainerKind::Mp4);
        }
    }
    // 3. MPEG-TS (188-byte packets with 0x47 sync byte)
    if ts::find_sync_offset(head, 188, 0).is_some() {
        return Some(ContainerKind::MpegTs);
    }
    // 4. BDAV / M2TS (192-byte packets: 4-byte timestamp + 0x47 sync byte)
    if ts::find_sync_offset(head, 192, 4).is_some() {
        return Some(ContainerKind::M2ts);
    }
    // 5. Extension fallback
    match ext_hint {
        Some("mkv" | "mka" | "mks" | "webm") => Some(ContainerKind::Mkv),
        Some("mp4" | "m4v" | "m4a" | "mov" | "3gp") => Some(ContainerKind::Mp4),
        Some("ts" | "mts") => Some(ContainerKind::MpegTs),
        Some("m2ts") => Some(ContainerKind::M2ts),
        _ => None,
    }
}

fn parse_content_range_total(headers: &header::HeaderMap) -> Option<u64> {
    let raw = headers.get(header::CONTENT_RANGE)?.to_str().ok()?.trim();
    let (_, total_part) = raw.split_once('/')?;
    if total_part == "*" {
        return None;
    }
    total_part.trim().parse::<u64>().ok()
}

fn extension_from_url(url: &Url) -> Option<String> {
    let path = url.path();
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}
