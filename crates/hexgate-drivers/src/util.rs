use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::io::{Read, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use futures_util::stream::{FuturesUnordered, StreamExt};
use hexgate_core::{HexError, PluginInstanceConfig, Result, VfsFile, normalize_cloud_path};
use md5::{Digest as _, Md5};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha1::Sha1;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

const STREAM_CHUNK_CAP: usize = 256 * 1024;
static RNG_COUNTER: AtomicU64 = AtomicU64::new(1);

pub(crate) const FLAT_TREE_CONCURRENCY_CLOUD: usize = 4;
pub(crate) const FLAT_TREE_CONCURRENCY_LAN: usize = 8;
pub(crate) const FLAT_TREE_DEFAULT_MAX_DEPTH: usize = 64;

/// Bounded-concurrency BFS flat-tree walker for non-115 storage drivers.
///
/// Fans out up to `concurrency` concurrent directory listings via `FuturesUnordered`,
/// enforcing cycle detection (via visited directory keys) and a maximum recursion depth guard.
/// Every directory listing still flows through the caller's existing `ApiPacer` / rate limiter.
pub(crate) async fn walk_flat_tree_concurrent<K, F, Fut, E>(
    root_key: K,
    root_path: String,
    concurrency: usize,
    max_depth: usize,
    mut fetch_children: F,
    mut child_key: E,
) -> Result<Vec<VfsFile>>
where
    K: Eq + Hash + Clone,
    F: FnMut(K, String) -> Fut,
    Fut: Future<Output = Result<Vec<VfsFile>>>,
    E: FnMut(&VfsFile) -> Option<K>,
{
    let max_conc = concurrency.max(1);
    let mut visited = HashSet::new();
    visited.insert(root_key.clone());
    let mut queue = VecDeque::from([(root_key, root_path, 0usize)]);
    let mut in_flight = FuturesUnordered::new();
    let mut out = Vec::new();

    loop {
        while in_flight.len() < max_conc {
            let Some((cid, cpath, depth)) = queue.pop_front() else {
                break;
            };
            let fut = fetch_children(cid, cpath.clone());
            in_flight.push(async move {
                let res = fut.await;
                (cpath, depth, res)
            });
        }
        let Some((cpath, depth, res)) = in_flight.next().await else {
            break;
        };
        for mut entry in res? {
            if entry.path.is_empty() {
                entry.path = normalize_cloud_path(&format!("{cpath}/{}", entry.name));
            }
            if entry.is_dir {
                if depth < max_depth
                    && let Some(next_key) = child_key(&entry)
                    && visited.insert(next_key.clone())
                {
                    queue.push_back((next_key, entry.path, depth + 1));
                }
            } else {
                out.push(entry);
            }
        }
    }

    Ok(out)
}

/// Generate `N` cryptographically strong random bytes via `/dev/urandom`,
/// falling back to SHA-1 mixed time/pid/counter entropy if unavailable.
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut out).is_ok()
    {
        return out;
    }
    let mut offset = 0usize;
    while offset < N {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = RNG_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let mut h = Sha1::new();
        h.update(now.to_le_bytes());
        h.update(seq.to_le_bytes());
        h.update(pid.to_le_bytes());
        let digest = h.finalize();
        let take = (N - offset).min(digest.len());
        out[offset..offset + take].copy_from_slice(&digest[..take]);
        offset += take;
    }
    out
}

pub(crate) fn random_hex_16() -> String {
    hex::encode(random_bytes::<16>())
}

pub(crate) fn random_hex_8() -> String {
    hex::encode(random_bytes::<8>())
}

pub(crate) fn random_uuid_v4() -> String {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

pub(crate) fn random_u64_below(max_val: u64) -> u64 {
    if max_val == 0 {
        return 0;
    }
    let b = random_bytes::<8>();
    u64::from_le_bytes(b) % max_val
}

/// Go-compatible SHA-256 truncated 12-byte (24 hex chars) token state filename hash,
/// byte-for-byte identical to Go `hex.EncodeToString(sha256.Sum256([]byte(key))[:12])`.
pub(crate) fn state_key_hash(key: &str) -> String {
    let sum = hexgate_core::sha256(key.as_bytes());
    hex::encode(&sum[..12])
}

/// Legacy Rust SHA-1 truncated 12-byte hash used prior to Wave 13 Go SHA-256 migration.
pub(crate) fn legacy_state_key_hash(key: &str) -> String {
    let sum = Sha1::digest(key.as_bytes());
    hex::encode(&sum[..12])
}

/// Resolved token state persistence paths: Go-compatible SHA-256 primary path plus
/// optional legacy Rust SHA-1 fallback path for seamless migration.
#[derive(Debug, Clone)]
pub(crate) struct StatePathSet {
    pub(crate) primary: PathBuf,
    pub(crate) legacy: Option<PathBuf>,
}

/// Resolve primary (Go SHA-256) and optional legacy (Rust SHA-1) state file paths for a driver.
pub(crate) fn resolve_driver_state_paths(
    explicit_path: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    subdir: &str,
    key: &str,
) -> Option<StatePathSet> {
    if let Some(p) = explicit_path {
        return Some(StatePathSet {
            primary: p,
            legacy: None,
        });
    }
    let dir = state_dir.or_else(|| {
        std::env::var("HEXGATE_PLUGIN_STATE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
    })?;
    let base = dir.join(subdir);
    let primary = base.join(format!("{}.json", state_key_hash(key)));
    let legacy_path = base.join(format!("{}.json", legacy_state_key_hash(key)));
    let legacy = (legacy_path != primary).then_some(legacy_path);
    Some(StatePathSet { primary, legacy })
}

/// Apply an optional HTTP/SOCKS proxy URL to a `reqwest::ClientBuilder`,
/// recognizing `"direct"`/`"none"`/`"off"` as explicit no-proxy overrides,
/// ignoring empty strings, and warning on invalid URLs.
pub fn apply_optional_proxy(
    mut builder: reqwest::ClientBuilder,
    proxy_url: Option<&str>,
) -> reqwest::ClientBuilder {
    if let Some(raw_proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        match raw_proxy.to_ascii_lowercase().as_str() {
            "direct" | "none" | "off" => {
                builder = builder.no_proxy();
            }
            _ => match reqwest::Proxy::all(raw_proxy) {
                Ok(proxy) => {
                    builder = builder.proxy(proxy);
                }
                Err(err) => {
                    tracing::warn!(
                        proxy = %raw_proxy,
                        error = %err,
                        "ignoring invalid storage driver proxy_url"
                    );
                }
            },
        }
    }
    builder
}

/// Build a reqwest client with optional timeout, TLS skip-verify, and redirect policy.
#[allow(dead_code)]
pub(crate) fn build_http_client(
    timeout: Option<Duration>,
    insecure_tls: bool,
    redirect: reqwest::redirect::Policy,
) -> reqwest::Client {
    build_http_client_with_proxy(timeout, insecure_tls, redirect, None)
}

/// Build a reqwest client with optional timeout, TLS skip-verify, redirect policy, and proxy URL.
pub(crate) fn build_http_client_with_proxy(
    timeout: Option<Duration>,
    insecure_tls: bool,
    redirect: reqwest::redirect::Policy,
    proxy_url: Option<&str>,
) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .danger_accept_invalid_certs(insecure_tls)
        .redirect(redirect)
        .pool_max_idle_per_host(16);
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder = apply_optional_proxy(builder, proxy_url);
    builder.build().unwrap_or_default()
}

/// Stream an entire local file into a `reqwest::Body` without buffering the whole file in memory.
pub(crate) async fn stream_file_body(path: &Path) -> Result<(reqwest::Body, u64)> {
    let file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    let stream = ReaderStream::with_capacity(file, STREAM_CHUNK_CAP);
    Ok((reqwest::Body::wrap_stream(stream), size))
}

/// Stream a byte range `[offset, offset + len)` of a local file into a `reqwest::Body` with O(1) RAM.
pub(crate) async fn stream_file_range_body(
    path: &Path,
    offset: u64,
    len: u64,
) -> Result<reqwest::Body> {
    if len == 0 {
        return Ok(reqwest::Body::from(Vec::<u8>::new()));
    }
    let mut file = tokio::fs::File::open(path).await?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).await?;
    }
    let limited = file.take(len);
    let stream = ReaderStream::with_capacity(limited, STREAM_CHUNK_CAP);
    Ok(reqwest::Body::wrap_stream(stream))
}

/// Compute MD5 digest of an entire file by streaming 256 KiB chunks (O(1) RAM).
pub(crate) async fn hash_file_md5_hex(path: &Path, uppercase: bool) -> Result<(String, u64)> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; STREAM_CHUNK_CAP];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest = hasher.finalize();
    let encoded = if uppercase {
        hex::encode_upper(digest)
    } else {
        hex::encode(digest)
    };
    Ok((encoded, total))
}

/// Compute SHA-1 digest of an entire file by streaming 256 KiB chunks (O(1) RAM).
pub(crate) async fn hash_file_sha1_hex(path: &Path, uppercase: bool) -> Result<(String, u64)> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; STREAM_CHUNK_CAP];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest = hasher.finalize();
    let encoded = if uppercase {
        hex::encode_upper(digest)
    } else {
        hex::encode(digest)
    };
    Ok((encoded, total))
}

/// Compute raw 16-byte MD5 digest of `[offset, offset + len)` by streaming chunks (O(1) RAM).
pub(crate) async fn hash_file_range_md5(path: &Path, offset: u64, len: u64) -> Result<[u8; 16]> {
    let mut file = tokio::fs::File::open(path).await?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).await?;
    }
    let mut hasher = Md5::new();
    let mut remaining = len;
    let mut buf = vec![0u8; STREAM_CHUNK_CAP.min(len.max(1) as usize)];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..want]).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest);
    Ok(out)
}

/// Percent-encode each segment of a normalized cloud path while preserving `/` separators.
/// Spaces are encoded as `%20` (never `+`).
pub(crate) fn escape_url_path_segments(raw_path: &str) -> String {
    let clean = normalize_cloud_path(raw_path);
    if clean == "/" {
        return "/".to_owned();
    }
    let parts: Vec<String> = clean
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| urlencoding::encode(seg).into_owned())
        .collect();
    if parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Query-escape a string compatible with Go's `url.QueryEscape` (spaces as `+`).
pub(crate) fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

pub(crate) fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Determine whether an `Authorization` header must be stripped when following a redirect
/// from `orig` to `target` (cross-origin OR HTTPS -> non-HTTPS downgrade).
pub(crate) fn should_strip_auth(orig: &reqwest::Url, target: &reqwest::Url) -> bool {
    !same_origin(orig, target)
        || (orig.scheme().eq_ignore_ascii_case("https")
            && !target.scheme().eq_ignore_ascii_case("https"))
}

pub(crate) fn load_json_state<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = std::fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Load JSON state preferring the Go-compatible SHA-256 `primary` filename FIRST,
/// falling back to the legacy Rust SHA-1 `legacy` filename if present.
/// Returns `(state, loaded_from_legacy)`.
pub(crate) fn load_json_state_with_legacy<T: DeserializeOwned>(
    paths: &StatePathSet,
) -> Option<(T, bool)> {
    if let Some(val) = load_json_state::<T>(&paths.primary) {
        return Some((val, false));
    }
    if let Some(ref legacy) = paths.legacy
        && let Some(val) = load_json_state::<T>(legacy)
    {
        return Some((val, true));
    }
    None
}

/// Load JSON state checking SHA-256 first, falling back to legacy SHA-1 and migrating
/// (persisting) to the SHA-256 primary path cleanly when loaded from legacy.
pub(crate) fn load_json_state_migrating<T: DeserializeOwned + Serialize>(
    paths: &StatePathSet,
) -> Option<T> {
    let (val, from_legacy) = load_json_state_with_legacy::<T>(paths)?;
    if from_legacy {
        save_json_state(&paths.primary, &val);
    }
    Some(val)
}

pub(crate) fn save_json_state<T: Serialize>(path: &Path, val: &T) {
    let Ok(raw) = serde_json::to_vec_pretty(val) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &raw).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Unwrap Go `vfsplugin.AuthStartRequest` (`{ "params": { ... } }`) if present,
/// falling back to the top-level JSON object for flat callers.
pub(crate) fn unwrap_auth_params(raw: &Value) -> &Value {
    raw.get("params").filter(|v| v.is_object()).unwrap_or(raw)
}

pub(crate) fn json_param_str(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn json_param_bool(v: &Value, key: &str, default: bool) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                default
            } else {
                trimmed.eq_ignore_ascii_case("true") || trimmed == "1"
            }
        }
        _ => default,
    }
}

pub(crate) fn extra_map_json(inst: &PluginInstanceConfig) -> Value {
    serde_json::to_value(&inst.extra).unwrap_or(Value::Null)
}

/// Resolve an access token from `PluginInstanceConfig` matching Go driver parity:
/// checks `extra.access_token` first, then top-level `inst.token`, then `extra.token`.
pub(crate) fn resolve_plugin_access_token(inst: &PluginInstanceConfig, extra: &Value) -> String {
    let from_extra = json_param_str(extra, "access_token");
    if !from_extra.is_empty() {
        return from_extra;
    }
    let from_top = inst.token.trim();
    if !from_top.is_empty() {
        return from_top.to_owned();
    }
    json_param_str(extra, "token")
}

pub(crate) fn resolve_plugin_root_path(inst: &PluginInstanceConfig, extra: &Value) -> String {
    let top = inst.root_path.trim();
    if !top.is_empty() {
        return top.to_owned();
    }
    let from_extra = json_param_str(extra, "root_path");
    if from_extra.is_empty() {
        "/".to_owned()
    } else {
        from_extra
    }
}

/// Resolve an optional proxy URL from a plugin `extra` map (`extra.proxy_url` then `extra.proxy`).
pub(crate) fn resolve_plugin_proxy_url(extra: &Value) -> String {
    let p = json_param_str(extra, "proxy_url");
    if !p.is_empty() {
        return p;
    }
    json_param_str(extra, "proxy")
}

pub(crate) fn unix_to_datetime(raw: i64) -> Option<DateTime<Utc>> {
    if raw <= 0 {
        return None;
    }
    let sec = if raw > 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    };
    Utc.timestamp_opt(sec, 0).single()
}

pub(crate) fn parse_flexible_datetime(raw: &str) -> Option<DateTime<Utc>> {
    let s = raw.trim().trim_matches('"');
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return Some(dt.with_timezone(&Utc));
    }
    // RFC 1123 with "GMT" suffix (standard HTTP-date)
    if let Some(stripped) = s.strip_suffix(" GMT") {
        let with_tz = format!("{stripped} +0000");
        if let Ok(dt) = DateTime::parse_from_rfc2822(&with_tz) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(Utc.from_utc_datetime(&ndt));
        }
    }
    None
}

pub(crate) fn format_http_date(dt: DateTime<Utc>) -> String {
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

pub(crate) fn guess_mime_type(file_name: &str) -> &'static str {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mkv" => "video/x-matroska",
        "mp4" | "m4v" => "video/mp4",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "ts" | "m2ts" => "video/mp2t",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "aac" | "m4a" => "audio/mp4",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "srt" => "application/x-subrip",
        "ass" | "ssa" | "nfo" | "txt" | "strm" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

/// Simple bounded TTL map for caching resolved links, negative flags, or entry metadata.
pub(crate) struct TtlMap<K, V> {
    inner: std::sync::RwLock<HashMap<K, (V, Instant)>>,
    max_entries: usize,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> TtlMap<K, V> {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            inner: std::sync::RwLock::new(HashMap::new()),
            max_entries: max_entries.max(16),
        }
    }

    pub(crate) fn get(&self, key: &K) -> Option<V> {
        let now = Instant::now();
        let guard = self.inner.read().ok()?;
        let (val, exp) = guard.get(key)?;
        if now <= *exp { Some(val.clone()) } else { None }
    }

    pub(crate) fn insert(&self, key: K, val: V, ttl: Duration) {
        if ttl.is_zero() {
            return;
        }
        let now = Instant::now();
        let exp = now + ttl;
        if let Ok(mut guard) = self.inner.write() {
            if guard.len() >= self.max_entries {
                guard.retain(|_, (_, e)| now <= *e);
                if guard.len() >= self.max_entries {
                    guard.clear();
                }
            }
            guard.insert(key, (val, exp));
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut guard) = self.inner.write() {
            guard.clear();
        }
    }
}

/// Ensure a non-empty single path segment (no `/`, `\`, `.`, `..`, or NUL).
pub(crate) fn validate_entry_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(HexError::InvalidInput(format!("invalid name: {name}")));
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
pub(crate) mod mock_http {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    pub(crate) struct RecordedRequest {
        pub method: String,
        pub path: String,
        pub headers: HashMap<String, String>,
        pub body: Vec<u8>,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct MockResponse {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl MockResponse {
        pub(crate) fn json(status: u16, val: serde_json::Value) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: serde_json::to_vec(&val).unwrap_or_default(),
            }
        }

        pub(crate) fn text(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".into(), content_type.into())],
                body: body.into(),
            }
        }

        pub(crate) fn with_header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
            self.headers.push((k.into(), v.into()));
            self
        }
    }

    #[allow(dead_code)]
    pub(crate) struct MockServer {
        pub base_url: String,
        pub recorded: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl MockServer {
        pub(crate) async fn start<F>(handler: F) -> Self
        where
            F: Fn(RecordedRequest) -> MockResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let base_url = format!("http://127.0.0.1:{}", addr.port());
            let recorded: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
            let rec_clone = recorded.clone();
            let handler = Arc::new(handler);

            let handle = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let rec = rec_clone.clone();
                    let h = handler.clone();
                    tokio::spawn(async move {
                        let _ = handle_conn(stream, rec, h).await;
                    });
                }
            });

            Self {
                base_url,
                recorded,
                handle,
            }
        }

        #[allow(dead_code)]
        pub(crate) fn requests(&self) -> Vec<RecordedRequest> {
            self.recorded.lock().unwrap().clone()
        }
    }

    async fn handle_conn<F>(
        stream: tokio::net::TcpStream,
        recorded: Arc<Mutex<Vec<RecordedRequest>>>,
        handler: Arc<F>,
    ) -> std::io::Result<()>
    where
        F: Fn(RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let mut reader = BufReader::new(stream);
        loop {
            let mut req_line = String::new();
            let n = reader.read_line(&mut req_line).await?;
            if n == 0 {
                break;
            }
            let req_line = req_line.trim_end_matches(['\r', '\n']);
            if req_line.is_empty() {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("GET").to_owned();
            let path = parts.next().unwrap_or("/").to_owned();

            let mut headers = HashMap::new();
            loop {
                let mut line = String::new();
                let hn = reader.read_line(&mut line).await?;
                if hn == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }

            let mut body = Vec::new();
            if headers
                .get("transfer-encoding")
                .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
            {
                loop {
                    let mut size_line = String::new();
                    reader.read_line(&mut size_line).await?;
                    let hex_len = size_line.trim().split(';').next().unwrap_or("0").trim();
                    let chunk_len = usize::from_str_radix(hex_len, 16).unwrap_or(0);
                    if chunk_len == 0 {
                        let mut crlf = String::new();
                        let _ = reader.read_line(&mut crlf).await;
                        break;
                    }
                    let mut chunk = vec![0u8; chunk_len];
                    reader.read_exact(&mut chunk).await?;
                    body.extend_from_slice(&chunk);
                    let mut crlf = [0u8; 2];
                    let _ = reader.read_exact(&mut crlf).await;
                }
            } else if let Some(cl) = headers
                .get("content-length")
                .and_then(|v| v.parse::<usize>().ok())
                && cl > 0
            {
                body.resize(cl, 0);
                reader.read_exact(&mut body).await?;
            }

            let req = RecordedRequest {
                method,
                path,
                headers: headers.clone(),
                body,
            };
            recorded.lock().unwrap().push(req.clone());
            let resp = handler(req);

            let reason = match resp.status {
                200 => "OK",
                201 => "Created",
                204 => "No Content",
                207 => "Multi-Status",
                301 => "Moved Permanently",
                302 => "Found",
                307 => "Temporary Redirect",
                400 => "Bad Request",
                401 => "Unauthorized",
                403 => "Forbidden",
                404 => "Not Found",
                405 => "Method Not Allowed",
                409 => "Conflict",
                429 => "Too Many Requests",
                _ => "Status",
            };
            let mut raw = format!(
                "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                resp.status,
                reason,
                resp.body.len()
            );
            for (k, v) in &resp.headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str("\r\n");
            let stream = reader.get_mut();
            stream.write_all(raw.as_bytes()).await?;
            stream.write_all(&resp.body).await?;
            stream.flush().await?;
            break;
        }
        Ok(())
    }
}

#[cfg(test)]
mod state_migration_tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct DummyState {
        token: String,
    }

    #[test]
    fn state_key_hash_matches_go_sha256_prefix_12_bytes() {
        // Go: sum := sha256.Sum256([]byte("abc")); hex.EncodeToString(sum[:12])
        // SHA-256("abc") = ba7816bf8f01cfea414140de5dae2223...
        assert_eq!(state_key_hash("abc"), "ba7816bf8f01cfea414140de");
        assert_ne!(state_key_hash("abc"), legacy_state_key_hash("abc"));
    }

    #[test]
    fn loads_sha256_first_and_migrates_legacy_sha1_state_files() {
        let tmp = tempfile::tempdir().unwrap();
        let paths =
            resolve_driver_state_paths(None, Some(tmp.path().to_path_buf()), "alipan", "inst-1")
                .unwrap();
        let legacy_path = paths.legacy.as_ref().unwrap();
        assert_ne!(&paths.primary, legacy_path);

        // 1. Only legacy SHA-1 exists -> falls back and migrates to SHA-256 primary!
        save_json_state(
            legacy_path,
            &DummyState {
                token: "from-legacy-sha1".into(),
            },
        );
        assert!(!paths.primary.exists());

        let loaded: DummyState = load_json_state_migrating(&paths).unwrap();
        assert_eq!(loaded.token, "from-legacy-sha1");
        assert!(paths.primary.exists());

        // 2. When Go SHA-256 primary exists alongside legacy SHA-1 -> SHA-256 ALWAYS wins!
        save_json_state(
            &paths.primary,
            &DummyState {
                token: "from-go-sha256".into(),
            },
        );
        let preferred: DummyState = load_json_state_migrating(&paths).unwrap();
        assert_eq!(preferred.token, "from-go-sha256");
    }

    #[tokio::test]
    async fn build_http_client_with_proxy_routes_requests_through_proxy_and_ignores_empty_or_invalid()
     {
        let proxy_server = mock_http::MockServer::start(|_req| {
            mock_http::MockResponse::text(200, "text/plain", b"proxied-ok".to_vec())
        })
        .await;

        let client = build_http_client_with_proxy(
            Some(Duration::from_secs(5)),
            false,
            reqwest::redirect::Policy::limited(5),
            Some(&proxy_server.base_url),
        );
        // Request targets a non-routable hostname; success proves traffic went via proxy_server!
        let resp = client
            .get("http://storage-proxy-target.invalid/test-path")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(resp.text().await.unwrap(), "proxied-ok");
        let reqs = proxy_server.requests();
        assert_eq!(reqs.len(), 1);
        assert!(
            reqs[0]
                .path
                .contains("storage-proxy-target.invalid/test-path")
        );

        // Empty and invalid proxy strings degrade safely without panicking
        let _empty = build_http_client_with_proxy(
            Some(Duration::from_secs(5)),
            false,
            reqwest::redirect::Policy::none(),
            Some("   "),
        );
        let _invalid = build_http_client_with_proxy(
            Some(Duration::from_secs(5)),
            false,
            reqwest::redirect::Policy::none(),
            Some("://not-a-valid-proxy"),
        );
    }

    #[tokio::test]
    async fn wave22_a2_apply_optional_proxy_direct_none_off_builds_direct_client() {
        let direct_server = mock_http::MockServer::start(|_req| {
            mock_http::MockResponse::text(200, "text/plain", b"direct-ok".to_vec())
        })
        .await;

        for directive in ["direct", "NONE", "off", "  Direct  ", "Off"] {
            let client = apply_optional_proxy(
                reqwest::Client::builder().timeout(Duration::from_secs(5)),
                Some(directive),
            )
            .build()
            .expect("direct proxy override should build valid reqwest::Client");

            let resp = client
                .get(format!("{}/ping", direct_server.base_url))
                .send()
                .await
                .expect("direct client should reach local server without proxy");
            assert_eq!(resp.status().as_u16(), 200);
            assert_eq!(resp.text().await.unwrap(), "direct-ok");
        }
        assert_eq!(direct_server.requests().len(), 5);
    }

    #[tokio::test]
    async fn perf_h5_walk_flat_tree_concurrent_caps_concurrency_and_guards_cycles() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));

        let files = walk_flat_tree_concurrent(
            "/".to_owned(),
            "/".to_owned(),
            4,
            8,
            |dir, _| {
                let in_flight = Arc::clone(&in_flight);
                let max_seen = Arc::clone(&max_seen);
                async move {
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);

                    let out = if dir == "/" {
                        (0..8)
                            .map(|i| VfsFile {
                                id: format!("/d{i}"),
                                name: format!("d{i}"),
                                path: format!("/d{i}"),
                                is_dir: true,
                                ..Default::default()
                            })
                            .collect()
                    } else {
                        vec![
                            // Deliberate cycle back to root must be ignored.
                            VfsFile {
                                id: "/".into(),
                                name: "root_cycle".into(),
                                path: "/".into(),
                                is_dir: true,
                                ..Default::default()
                            },
                            VfsFile {
                                id: format!("{dir}/f.mkv"),
                                name: "f.mkv".into(),
                                path: format!("{dir}/f.mkv"),
                                is_dir: false,
                                ..Default::default()
                            },
                        ]
                    };
                    Ok(out)
                }
            },
            |entry| Some(entry.path.clone()),
        )
        .await
        .unwrap();

        assert_eq!(files.len(), 8);
        assert!(max_seen.load(Ordering::SeqCst) >= 2);
        assert!(max_seen.load(Ordering::SeqCst) <= 4);
    }
}
