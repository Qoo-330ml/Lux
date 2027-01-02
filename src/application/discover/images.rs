use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::Duration;

use reqwest::{Client, Url};
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::sync::{Notify, futures::OwnedNotified};

use super::cn_hotlists::CN_BROWSER_UA;

const ALLOWED_TMDB_SIZES: &[&str] = &["w185", "w300", "w342", "w500", "w780", "w1280"];
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_REMOTE_REGISTRY_ENTRIES: usize = 4096;
const MAX_INFLIGHT_IMAGE_FETCHES: usize = 256;
const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_IMAGE_BUFFER_CAPACITY: usize = 16 * 1024;

/// Allowed CDN host suffixes for server-registered domestic chart posters.
const ALLOWED_REMOTE_HOST_SUFFIXES: &[&str] = &[
    "doubanio.com",
    "hdslb.com",
    "iqiyipic.com",
    "qiyipic.com",
    "gtimg.com",
    "qpic.cn",
    "qq.com",
    "ykimg.com",
    "alicdn.com",
    "mgtv.com",
    "hunantv.com",
    "tmdb.org",
];

#[derive(Clone, Debug)]
struct RemoteImageTarget {
    url: String,
    referer: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CachedDiscoverImage {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoverImageError {
    InvalidRequest,
    NotFound,
    UpstreamFailed,
}

struct ImageInflightSlot {
    notify: Arc<Notify>,
    outcome: StdMutex<Option<Result<CachedDiscoverImage, DiscoverImageError>>>,
}

impl ImageInflightSlot {
    fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
            outcome: StdMutex::new(None),
        }
    }

    fn set_outcome(&self, result: Result<CachedDiscoverImage, DiscoverImageError>) {
        let mut guard = self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(result);
    }

    fn get_outcome(&self) -> Option<Result<CachedDiscoverImage, DiscoverImageError>> {
        self.outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

struct ImageInflightGuard {
    in_flight: Arc<StdMutex<HashMap<String, Arc<ImageInflightSlot>>>>,
    key: String,
    slot: Arc<ImageInflightSlot>,
}

impl Drop for ImageInflightGuard {
    fn drop(&mut self) {
        {
            let mut guard = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.slot))
            {
                guard.remove(&self.key);
            }
        }
        self.slot.notify.notify_waiters();
    }
}

/// Safe, SSRF-hardened image proxy and disk cache for Discover charts.
///
/// - TMDb images only accept allowlisted sizes and single-segment image filenames.
/// - Domestic CDN posters are only addressable via server-issued SHA-256 tokens registered when
///   charts are built or loaded from cache, and additionally constrained to known CDN hosts.
#[derive(Clone)]
pub(crate) struct DiscoverImageProxy {
    cache_dir: Option<PathBuf>,
    remote_registry: Arc<RwLock<HashMap<String, RemoteImageTarget>>>,
    in_flight: Arc<StdMutex<HashMap<String, Arc<ImageInflightSlot>>>>,
}

impl DiscoverImageProxy {
    pub(crate) fn new(config_dir: Option<&PathBuf>) -> Self {
        let cache_dir = config_dir.map(|dir| dir.join("cache").join("discover").join("images"));
        Self {
            cache_dir,
            remote_registry: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    async fn coalesce_fetch<F, Fut>(
        &self,
        key: String,
        mut fetch: F,
    ) -> Result<CachedDiscoverImage, DiscoverImageError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<CachedDiscoverImage, DiscoverImageError>>,
    {
        enum CoalesceRole {
            Leader(ImageInflightGuard),
            Follower {
                slot: Arc<ImageInflightSlot>,
                notified: Pin<Box<OwnedNotified>>,
            },
            Bypass,
        }

        loop {
            let role = {
                let mut guard = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(existing) = guard.get(&key) {
                    let slot = Arc::clone(existing);
                    let mut notified = Box::pin(Arc::clone(&slot.notify).notified_owned());
                    notified.as_mut().enable();
                    CoalesceRole::Follower { slot, notified }
                } else if guard.len() >= MAX_INFLIGHT_IMAGE_FETCHES {
                    CoalesceRole::Bypass
                } else {
                    let slot = Arc::new(ImageInflightSlot::new());
                    guard.insert(key.clone(), Arc::clone(&slot));
                    CoalesceRole::Leader(ImageInflightGuard {
                        in_flight: Arc::clone(&self.in_flight),
                        key: key.clone(),
                        slot,
                    })
                }
            };

            match role {
                CoalesceRole::Follower { slot, notified } => {
                    notified.await;
                    if let Some(outcome) = slot.get_outcome() {
                        return outcome;
                    }
                }
                CoalesceRole::Leader(guard) => {
                    let result = fetch().await;
                    guard.slot.set_outcome(result.clone());
                    drop(guard);
                    return result;
                }
                CoalesceRole::Bypass => return fetch().await,
            }
        }
    }

    /// Validates a TMDb size + path and returns the local proxy URL.
    pub(crate) fn tmdb_proxy_url(size: &str, raw_path: &str) -> Option<String> {
        let clean_name = validate_tmdb_size_and_path(size, raw_path)?;
        Some(format!("/api/v1/discover/images/tmdb/{size}/{clean_name}"))
    }

    /// Registers a domestic poster URL in the allowlist registry and returns its local proxy URL.
    pub(crate) fn register_remote_url(
        &self,
        raw_url: &str,
        referer: Option<&str>,
    ) -> Option<String> {
        let canonical = validate_remote_image_url(raw_url)?;
        let token = hash_token(&canonical);
        let mut guard = self
            .remote_registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_REMOTE_REGISTRY_ENTRIES && !guard.contains_key(&token) {
            guard.clear();
        }
        guard.insert(
            token.clone(),
            RemoteImageTarget {
                url: canonical,
                referer: referer.map(ToOwned::to_owned),
            },
        );
        Some(format!("/api/v1/discover/images/remote/{token}"))
    }

    /// Fetches (or serves from disk cache) a TMDb image, acquiring the outbound proxy-aware HTTP
    /// client lazily only on a disk cache miss (and coalescing concurrent identical fetches).
    pub(crate) async fn fetch_tmdb_image_with<F, Fut>(
        &self,
        size: &str,
        raw_path: &str,
        mut get_client: F,
    ) -> Result<CachedDiscoverImage, DiscoverImageError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Client, DiscoverImageError>>,
    {
        let clean_name = validate_tmdb_size_and_path(size, raw_path)
            .ok_or(DiscoverImageError::InvalidRequest)?;
        let cache_path = self
            .cache_dir
            .as_ref()
            .map(|dir| dir.join("tmdb").join(size).join(&clean_name));

        if let Some(ref path) = cache_path
            && let Some(cached) = read_cached_image(path).await
        {
            return Ok(cached);
        }

        let flight_key = format!("tmdb:{size}:{clean_name}");
        let upstream_url = format!("https://image.tmdb.org/t/p/{size}/{clean_name}");
        self.coalesce_fetch(flight_key, || {
            let cache_path = cache_path.clone();
            let upstream_url = upstream_url.clone();
            let client_fut = get_client();
            async move {
                if let Some(ref path) = cache_path
                    && let Some(cached) = read_cached_image(path).await
                {
                    return Ok(cached);
                }
                let client = client_fut.await?;
                let bytes = fetch_image_bytes(&client, &upstream_url, None).await?;
                let content_type =
                    detect_image_content_type(&bytes).ok_or(DiscoverImageError::UpstreamFailed)?;

                if let Some(ref path) = cache_path {
                    let _ = write_cached_image_atomic(path, &bytes).await;
                }
                Ok(CachedDiscoverImage {
                    bytes,
                    content_type,
                })
            }
        })
        .await
    }

    /// Fetches (or serves from disk cache) a registered domestic CDN poster image, acquiring the
    /// direct HTTP client lazily only on a disk cache miss (and coalescing concurrent fetches).
    pub(crate) async fn fetch_remote_image_with<F, Fut>(
        &self,
        token: &str,
        mut get_client: F,
    ) -> Result<CachedDiscoverImage, DiscoverImageError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Client, DiscoverImageError>>,
    {
        if !is_valid_token(token) {
            return Err(DiscoverImageError::InvalidRequest);
        }

        let cache_path = self
            .cache_dir
            .as_ref()
            .map(|dir| dir.join("remote").join(format!("{token}.img")));

        if let Some(ref path) = cache_path
            && let Some(cached) = read_cached_image(path).await
        {
            return Ok(cached);
        }

        let target = {
            let guard = self
                .remote_registry
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.get(token).cloned()
        }
        .ok_or(DiscoverImageError::NotFound)?;

        let flight_key = format!("remote:{token}");
        self.coalesce_fetch(flight_key, || {
            let cache_path = cache_path.clone();
            let target = target.clone();
            let client_fut = get_client();
            async move {
                if let Some(ref path) = cache_path
                    && let Some(cached) = read_cached_image(path).await
                {
                    return Ok(cached);
                }
                let direct_client = client_fut.await?;
                let bytes =
                    fetch_image_bytes(&direct_client, &target.url, target.referer.as_deref())
                        .await?;
                let content_type =
                    detect_image_content_type(&bytes).ok_or(DiscoverImageError::UpstreamFailed)?;

                if let Some(ref path) = cache_path {
                    let _ = write_cached_image_atomic(path, &bytes).await;
                }
                Ok(CachedDiscoverImage {
                    bytes,
                    content_type,
                })
            }
        })
        .await
    }
}

pub(crate) fn validate_tmdb_size_and_path(size: &str, raw_path: &str) -> Option<String> {
    if !ALLOWED_TMDB_SIZES.contains(&size) {
        return None;
    }
    let trimmed = raw_path.trim().trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".webp"))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(crate) fn validate_remote_image_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let allowed = ALLOWED_REMOTE_HOST_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
    if !allowed {
        return None;
    }
    Some(parsed.to_string())
}

fn is_valid_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hash_token(url: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(url.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn detect_image_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

async fn fetch_image_bytes(
    client: &Client,
    url: &str,
    referer: Option<&str>,
) -> Result<Vec<u8>, DiscoverImageError> {
    let mut req = client
        .get(url)
        .timeout(IMAGE_FETCH_TIMEOUT)
        .header("User-Agent", CN_BROWSER_UA);
    if let Some(referer) = referer {
        req = req.header("Referer", referer);
    }
    let mut resp = req
        .send()
        .await
        .map_err(|_| DiscoverImageError::UpstreamFailed)?;
    if !resp.status().is_success() {
        return Err(DiscoverImageError::UpstreamFailed);
    }
    let initial_cap = match resp.content_length() {
        Some(len) => {
            if len > MAX_IMAGE_BYTES as u64 {
                return Err(DiscoverImageError::UpstreamFailed);
            }
            usize::try_from(len)
                .unwrap_or(DEFAULT_IMAGE_BUFFER_CAPACITY)
                .min(MAX_IMAGE_BYTES)
        }
        None => DEFAULT_IMAGE_BUFFER_CAPACITY,
    };

    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| DiscoverImageError::UpstreamFailed)?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
            return Err(DiscoverImageError::UpstreamFailed);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_cached_image(path: &PathBuf) -> Option<CachedDiscoverImage> {
    let bytes = fs::read(path).await.ok()?;
    let content_type = detect_image_content_type(&bytes)?;
    Some(CachedDiscoverImage {
        bytes,
        content_type,
    })
}

async fn write_cached_image_atomic(path: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("img"),
        uuid::Uuid::new_v4()
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes).await?;
    if let Err(err) = fs::rename(&tmp_path, path).await {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tmdb_sizes_and_rejects_traversal() {
        assert_eq!(
            validate_tmdb_size_and_path("w500", "/abc123.jpg").as_deref(),
            Some("abc123.jpg")
        );
        assert_eq!(validate_tmdb_size_and_path("original", "/abc.jpg"), None);
        assert_eq!(validate_tmdb_size_and_path("w500", "../etc/passwd"), None);
        assert_eq!(validate_tmdb_size_and_path("w500", "/sub/abc.jpg"), None);
        assert_eq!(validate_tmdb_size_and_path("w500", "/abc.svg"), None);
    }

    #[test]
    fn validates_remote_host_allowlist_and_blocks_ssrf() {
        assert!(validate_remote_image_url("https://img1.doubanio.com/view/photo/a.jpg").is_some());
        assert!(validate_remote_image_url("https://i0.hdslb.com/bfs/bangumi/a.png").is_some());
        assert!(validate_remote_image_url("http://127.0.0.1:8080/secret.jpg").is_none());
        assert!(validate_remote_image_url("http://169.254.169.254/latest/meta-data").is_none());
        assert!(validate_remote_image_url("https://evil.example.com/a.jpg").is_none());
        assert!(validate_remote_image_url("https://user:pass@img1.doubanio.com/a.jpg").is_none());
    }

    #[test]
    fn detects_supported_image_magic_bytes() {
        assert_eq!(
            detect_image_content_type(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_image_content_type(b"\x89PNG\r\n\x1a\nxxxx"),
            Some("image/png")
        );
        assert_eq!(
            detect_image_content_type(b"RIFF\x00\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(detect_image_content_type(b"<svg></svg>"), None);
    }

    #[tokio::test]
    async fn disk_cache_hit_skips_client_builder_and_coalesce_runs_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().expect("tempdir");
        let config_dir = temp.path().to_path_buf();
        let proxy = DiscoverImageProxy::new(Some(&config_dir));
        let cached_path = config_dir
            .join("cache")
            .join("discover")
            .join("images")
            .join("tmdb")
            .join("w500")
            .join("cached.jpg");
        let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        write_cached_image_atomic(&cached_path, &jpeg_bytes)
            .await
            .expect("write cached image");

        let client_builds = Arc::new(AtomicUsize::new(0));
        let builds_clone = Arc::clone(&client_builds);
        let hit = proxy
            .fetch_tmdb_image_with("w500", "/cached.jpg", move || {
                let builds = Arc::clone(&builds_clone);
                async move {
                    builds.fetch_add(1, Ordering::SeqCst);
                    Err(DiscoverImageError::UpstreamFailed)
                }
            })
            .await
            .expect("disk cache hit should succeed without building client");
        assert_eq!(hit.bytes, jpeg_bytes);
        assert_eq!(hit.content_type, "image/jpeg");
        assert_eq!(client_builds.load(Ordering::SeqCst), 0);

        let fetch_calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let p1 = proxy.clone();
        let p2 = proxy.clone();
        let c1 = Arc::clone(&fetch_calls);
        let c2 = Arc::clone(&fetch_calls);
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);
        let (r1, r2) = tokio::join!(
            p1.coalesce_fetch("tmdb:w500:same.jpg".to_owned(), move || {
                let calls = Arc::clone(&c1);
                let _b = Arc::clone(&b1);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Ok(CachedDiscoverImage {
                        bytes: vec![0xFF, 0xD8, 0xFF, 0xE0],
                        content_type: "image/jpeg",
                    })
                }
            }),
            async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let _ = b2;
                p2.coalesce_fetch("tmdb:w500:same.jpg".to_owned(), move || {
                    let calls = Arc::clone(&c2);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(CachedDiscoverImage {
                            bytes: vec![0xFF, 0xD8, 0xFF, 0xE0],
                            content_type: "image/jpeg",
                        })
                    }
                })
                .await
            }
        );
        assert!(r1.is_ok());
        assert!(r2.is_ok());
        assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
    }
}
