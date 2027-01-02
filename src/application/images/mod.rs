use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    fmt,
    io::Cursor,
    net::{IpAddr, SocketAddr},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex as StdMutex, MutexGuard as StdMutexGuard, OnceLock},
    time::{Duration, Instant, UNIX_EPOCH},
};

use reqwest::{Client, ClientBuilder, Url, header::CONTENT_TYPE};
use sha2::{Digest, Sha256};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
    sync::{Notify, OwnedMutexGuard},
    time::sleep,
};
use uuid::Uuid;

use crate::{
    application::access::{AccessError, AccessPrincipal, MediaAccessService},
    application::{
        background_work::{BackgroundWorkStage, run_process_background_blocking},
        metadata::series_directory,
        metadata_paths::{library_item_directory_at_root, metadata_root},
        metadata_writeback::item_metadata_write_target,
        remote_body::{LimitedBodyError, read_response_body_limited},
        remote_url_policy::{
            AddressCheckError, HostResolutionError, HostResolver, LOCAL_HOST_SUFFIXES,
            OutboundHost, SystemHostResolver, domain_matches_any, is_private_or_reserved,
            pin_resolved_addresses, resolve_checked_addresses,
        },
        scraper::{
            ScraperError, ScraperImage, ScraperImageRequest, ScraperItemType, ScraperProvider,
            ScraperResolver,
        },
    },
    network::client_builder_from_env_or,
    observability::resources::ResourceMetrics,
    storage::{
        Database, ItemImageMetadata, MetadataImageAttemptUpdate, StorageError, StoredItemImage,
        StoredItemImageCandidate, StoredMediaWritebackContext,
    },
};

const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
pub const MAX_MANUAL_ITEM_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// Upper bound for a client-selected multi-image index on a manual upload. Multi-image artwork is
/// normally capped by [`MAX_IMAGE_VARIANTS`]; this only keeps an arbitrary Emby index from becoming
/// a file name, so a client can still replace a slot the scanner numbered above the cap.
pub(crate) const MAX_MANUAL_IMAGE_INDEX: i64 = 100;
const IMAGE_DOWNLOAD_MAX_RETRIES: u32 = 2;
/// Bound for the best-effort local lookup run before a remote-DNS proxy request. A name only the
/// proxy can resolve keeps working; the download never waits on a slow local resolver for long.
const IMAGE_PROXY_LOCAL_DNS_CHECK: Duration = Duration::from_secs(2);
const IMAGE_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const IMAGE_RETRY_MAX_DELAY: Duration = Duration::from_secs(4);
const IMAGE_ATTEMPT_LEASE: Duration = Duration::from_secs(5 * 60);
const IMAGE_RETRY_BASE_SECONDS: i64 = 60;
const IMAGE_RETRY_MAX_SECONDS: i64 = 6 * 60 * 60;
const IMAGE_GLOBAL_CONCURRENCY: usize = 16;
pub(crate) const MAX_IMAGE_VARIANTS: usize = 4;

static IMAGE_GLOBAL_DOWNLOAD_PERMITS: OnceLock<Arc<ImagePermitPool>> = OnceLock::new();
static IMAGE_GLOBAL_WRITE_PERMITS: OnceLock<Arc<ImagePermitPool>> = OnceLock::new();
static IMAGE_ITEM_WRITE_LOCKS: std::sync::LazyLock<
    crate::application::keyed_lock::KeyedAsyncLocks<String>,
> = std::sync::LazyLock::new(crate::application::keyed_lock::KeyedAsyncLocks::new);
struct ImagePermitPool {
    maximum: usize,
    active: std::sync::atomic::AtomicUsize,
    available: Notify,
}

struct ImagePermit {
    pool: Arc<ImagePermitPool>,
}

impl ImagePermitPool {
    fn new(maximum: usize) -> Arc<Self> {
        Arc::new(Self {
            maximum: maximum.max(1),
            active: std::sync::atomic::AtomicUsize::new(0),
            available: Notify::new(),
        })
    }

    fn try_acquire(self: &Arc<Self>, target: usize) -> Option<ImagePermit> {
        let limit = target.clamp(1, self.maximum);
        let mut active = self.active.load(std::sync::atomic::Ordering::Acquire);
        loop {
            if active >= limit {
                return None;
            }
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ImagePermit {
                        pool: Arc::clone(self),
                    });
                }
                Err(observed) => active = observed,
            }
        }
    }

    async fn acquire(
        self: &Arc<Self>,
        resources: Option<ResourceMetrics>,
        stage: &'static str,
    ) -> ImagePermit {
        let waiting_started = Instant::now();
        loop {
            let mut available = Box::pin(self.available.notified());
            available.as_mut().enable();
            let target = match resources.as_ref() {
                Some(resources) => resources.image_concurrency(self.maximum).await,
                None => self.maximum,
            };
            if let Some(permit) = self.try_acquire(target) {
                if let Some(resources) = &resources {
                    resources.record_metadata_stage(stage, waiting_started.elapsed());
                }
                return permit;
            }
            available.await;
        }
    }
}

impl Drop for ImagePermit {
    fn drop(&mut self) {
        self.pool
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.pool.available.notify_waiters();
    }
}

pub(crate) fn register_internal_image_write(path: &Path) {
    crate::application::internal_write::register(path);
}

fn finalize_internal_image_write(
    path: &Path,
    expected_stamp: Option<ImageFileStamp>,
    content: &[u8],
) {
    crate::application::internal_write::finalize(path, expected_stamp, content);
}

pub(crate) async fn should_suppress_internal_image_write(path: &Path) -> bool {
    crate::application::internal_write::should_suppress(path).await
}

fn global_image_download_permits() -> Arc<ImagePermitPool> {
    IMAGE_GLOBAL_DOWNLOAD_PERMITS
        .get_or_init(|| ImagePermitPool::new(IMAGE_GLOBAL_CONCURRENCY))
        .clone()
}

fn global_image_write_permits() -> Arc<ImagePermitPool> {
    IMAGE_GLOBAL_WRITE_PERMITS
        .get_or_init(|| ImagePermitPool::new(IMAGE_GLOBAL_CONCURRENCY))
        .clone()
}

pub(crate) async fn acquire_image_write_lock(item_id: &str) -> OwnedMutexGuard<()> {
    IMAGE_ITEM_WRITE_LOCKS.acquire(item_id).await
}

pub(crate) fn canonical_thumbnail_path(path: &Path) -> Option<PathBuf> {
    canonical_thumbnail_path_variant(path, 0)
}

pub(crate) fn canonical_thumbnail_path_variant(path: &Path, variant: usize) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?;
    let suffix = if variant == 0 {
        "thumbnail".to_owned()
    } else {
        format!("thumbnail-{variant}")
    };
    Some(path.with_file_name(format!("{stem}-{suffix}.jpg")))
}

pub(crate) fn first_available_thumbnail_path(
    media_path: &Path,
    indexed_images: &[StoredItemImage],
) -> Option<PathBuf> {
    (0..1000).find_map(|variant| {
        let candidate = canonical_thumbnail_path_variant(media_path, variant)?;
        (!image_path_is_owned_by_type(indexed_images, "FANART", &candidate)).then_some(candidate)
    })
}

pub(crate) fn image_path_is_owned_by_type(
    indexed_images: &[StoredItemImage],
    image_type: &str,
    path: &Path,
) -> bool {
    indexed_images.iter().any(|image| {
        image.image_type.eq_ignore_ascii_case(image_type) && Path::new(&image.local_path) == path
    })
}

pub(crate) async fn read_image_dimensions(path: &Path) -> Option<(i32, i32)> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        image::image_dimensions(path)
            .ok()
            .and_then(|(width, height)| {
                Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?))
            })
    })
    .await
    .ok()
    .flatten()
}

pub(crate) async fn read_image_dimensions_from_bytes(bytes: &[u8]) -> Option<(i32, i32)> {
    let bytes = bytes.to_owned();
    tokio::task::spawn_blocking(move || image_dimensions_from_bytes(&bytes))
        .await
        .ok()
        .flatten()
}

fn image_dimensions_from_bytes(bytes: &[u8]) -> Option<(i32, i32)> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?))
}

pub(crate) async fn image_content_tag_and_dimensions_from_bytes(
    bytes: Vec<u8>,
) -> Result<(String, Option<(i32, i32)>), std::io::Error> {
    tokio::task::spawn_blocking(move || image_content_tag_and_dimensions_sync(&bytes))
        .await
        .map_err(|error| std::io::Error::other(format!("image metadata worker failed: {error}")))?
}

pub(crate) async fn background_image_content_tag_and_dimensions_from_bytes(
    bytes: Vec<u8>,
) -> Result<(String, Option<(i32, i32)>), std::io::Error> {
    run_process_background_blocking(BackgroundWorkStage::LocalImage, move || {
        image_content_tag_and_dimensions_sync(&bytes)
    })
    .await
    .map_err(|error| std::io::Error::other(format!("image metadata worker failed: {error}")))?
}

fn image_content_tag_and_dimensions_sync(
    bytes: &[u8],
) -> Result<(String, Option<(i32, i32)>), std::io::Error> {
    let content_tag = format!("{:x}", Sha256::digest(bytes));
    let dimensions = image_dimensions_from_bytes(bytes);
    Ok((content_tag, dimensions))
}

#[derive(Clone, Debug)]
pub struct ImageDownloadConfig {
    pub timeout: Duration,
    pub max_bytes: u64,
    /// Allows plain-HTTP image downloads from loopback hosts. Only local test stubs need this;
    /// production downloads must never reach the loopback interface.
    pub allow_loopback_http: bool,
    /// Ignores the operating-system proxy. Tests use it so a developer's global proxy cannot
    /// intercept requests to their loopback stub servers.
    pub direct_connection_only: bool,
}

impl Default for ImageDownloadConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            max_bytes: MAX_IMAGE_BYTES,
            allow_loopback_http: false,
            direct_connection_only: false,
        }
    }
}

/// Bound for the pinned client cache. A scrape repeats a handful of image hosts, so their TLS
/// sessions and pooled connections stay reusable without unbounded growth.
const PINNED_CLIENT_CACHE_LIMIT: usize = 32;
const DIRECT_IMAGE_CLIENT_CACHE_LIMIT: usize = 16;

/// Shared direct (`.no_proxy()`) HTTP clients keyed by timeout so IP-literal requests that bypass
/// configured or system proxies keep pooling connections without rebuilding a client per request.
static DIRECT_IMAGE_CLIENTS: LazyLock<StdMutex<HashMap<Duration, Client>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn cached_direct_image_client(timeout: Duration) -> Result<Client, ImageWriteError> {
    if let Ok(cache) = DIRECT_IMAGE_CLIENTS.lock()
        && let Some(client) = cache.get(&timeout)
    {
        return Ok(client.clone());
    }
    let client = Client::builder()
        .timeout(timeout)
        // A redirect would bypass the URL checks done before the request.
        .redirect(reqwest::redirect::Policy::none())
        // Disables every explicit, environment and system proxy so direct routes stay direct.
        .no_proxy()
        .build()
        .map_err(|error| ImageWriteError::ClientBuild(error.to_string()))?;
    if let Ok(mut cache) = DIRECT_IMAGE_CLIENTS.lock() {
        if !cache.contains_key(&timeout) && cache.len() >= DIRECT_IMAGE_CLIENT_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(timeout, client.clone());
    }
    Ok(client)
}

/// The HTTP client shared by every image download plus the connection policy it was built with.
///
/// A direct download cannot reuse the shared client: the checked DNS answer has to be pinned onto
/// the client that opens the TCP connection, and `Client` is immutable once built. The policy
/// fields keep the pinned client identical to the shared one apart from the pin, except that a
/// direct route also disables every proxy on the pinned client so the pin decides the connection.
#[derive(Clone)]
pub(crate) struct ImageHttpClient {
    client: Client,
    proxy_url: Option<String>,
    timeout: Duration,
    direct_connection_only: bool,
    routing: ImageProxyRouting,
    pinned_clients: Arc<StdMutex<PinnedClientCache>>,
}

impl ImageHttpClient {
    pub(crate) fn new(
        proxy_url: Option<String>,
        timeout: Duration,
        direct_connection_only: bool,
    ) -> Result<Self, ImageWriteError> {
        let routing = ImageProxyRouting::from_environment(proxy_url.as_deref());
        let client = image_http_builder(proxy_url.as_deref(), timeout, direct_connection_only)?
            .build()
            .map_err(|error| ImageWriteError::ClientBuild(error.to_string()))?;
        Ok(Self {
            client,
            proxy_url,
            timeout,
            direct_connection_only,
            routing,
            pinned_clients: Arc::new(StdMutex::new(PinnedClientCache::new(
                PINNED_CLIENT_CACHE_LIMIT,
            ))),
        })
    }

    /// Checks an image target and returns the client that may fetch it.
    ///
    /// `http`, `https`, `socks4a` and `socks5h` proxies resolve the target themselves, so such a
    /// request is only pre-checked: a host-side pin could not reach the proxy connection. Every
    /// other request - no proxy, a `NO_PROXY` match, or a `socks4`/`socks5` proxy that still uses
    /// this process's resolver - is resolved here, every candidate address is validated and the
    /// client is pinned to exactly that set.
    pub(crate) async fn checked_request_client(
        &self,
        url: &Url,
        allow_loopback_http: bool,
    ) -> Result<Client, ImageWriteError> {
        self.checked_request_client_with(url, allow_loopback_http, &SystemHostResolver)
            .await
    }

    async fn checked_request_client_with(
        &self,
        url: &Url,
        allow_loopback_http: bool,
        lookup: &dyn HostResolver,
    ) -> Result<Client, ImageWriteError> {
        let route = self.routing.route(url, self.direct_connection_only);
        if route == ImageProxyRoute::RemoteDns {
            let host = check_proxied_image_host(url, allow_loopback_http)?;
            check_proxied_image_host_locally(url, host, allow_loopback_http, lookup).await?;
            return Ok(self.client.clone());
        }
        // `LocalDns` keeps the socks proxy on the pinned client: reqwest resolves through this
        // process there and the pin replaces that lookup with the checked addresses. A direct route
        // disables every proxy on the pinned client, including an operating-system proxy the host
        // cannot see, so the pin is authoritative there.
        let pinned = resolve_and_pin_image_host(url, allow_loopback_http, lookup).await?;
        self.pinned_client(&pinned, route.bypass_proxy())
    }

    /// How reqwest will connect this URL, including who resolves its name.
    #[cfg(test)]
    fn route(&self, url: &Url) -> ImageProxyRoute {
        self.routing.route(url, self.direct_connection_only)
    }

    /// Returns the client for one checked target, reusing the cached one when the checked address
    /// set repeats so keep-alive connections and TLS sessions survive across downloads.
    ///
    /// `bypass_proxy` builds the client with `no_proxy()`, which also turns off the operating-system
    /// proxy, so a direct route always connects to the checked address instead.
    fn pinned_client(
        &self,
        pinned: &PinnedImageHost,
        bypass_proxy: bool,
    ) -> Result<Client, ImageWriteError> {
        let PinnedImageHost::Resolved { host, addresses } = pinned else {
            if bypass_proxy || self.direct_connection_only {
                return cached_direct_image_client(self.timeout);
            }
            // A non-bypassed literal (e.g. local-DNS SOCKS proxy) keeps the shared client.
            return Ok(self.client.clone());
        };
        let mut key_addresses = addresses.clone();
        key_addresses.sort_unstable();
        let key = (host.clone(), key_addresses, bypass_proxy);
        if let Some(client) = self
            .pinned_clients
            .lock()
            .ok()
            .and_then(|mut cache| cache.get(&key))
        {
            return Ok(client);
        }
        let builder = image_http_builder(
            self.proxy_url.as_deref(),
            self.timeout,
            self.direct_connection_only || bypass_proxy,
        )?;
        let client = pin_resolved_addresses(builder, host, addresses)
            .build()
            .map_err(|error| ImageWriteError::ClientBuild(error.to_string()))?;
        if let Ok(mut cache) = self.pinned_clients.lock() {
            cache.insert(key, client.clone());
        }
        Ok(client)
    }

    #[cfg(test)]
    fn cached_pinned_client_count(&self) -> usize {
        self.pinned_clients
            .lock()
            .map(|cache| cache.len())
            .unwrap_or_default()
    }
}

/// A bounded LRU of pinned clients keyed by the host and the exact checked address set.
/// A pinned client only matches a request whose host, checked address set and proxy bypass agree.
type PinnedClientKey = (String, Vec<SocketAddr>, bool);
type PinnedClientCache = crate::network::PinnedClientCache<PinnedClientKey>;

/// How a proxy handles the target name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImageProxyDns {
    /// The proxy resolves the target itself (`http`, `https`, `socks4a`, `socks5h`).
    Remote,
    /// A `socks4`/`socks5` proxy still asks this process for the address, so the request has to be
    /// resolved, validated and pinned here while the socks proxy stays on the client.
    Local,
}

impl ImageProxyDns {
    /// Parses a configured proxy URL.
    ///
    /// Both `Url` and `http::Uri` must accept the value: reqwest builds explicit proxies from a
    /// `Url`, but the proxy environment variables go through its `http::Uri` matcher, which rejects
    /// non-ASCII userinfo and fragments. A value only one of them accepts is a config the host must
    /// not trust, so it is treated as unknown and the request pins a direct connection instead.
    fn from_url(value: &str) -> Option<Self> {
        if value.trim() != value || !value.is_ascii() {
            return None;
        }
        if value.contains('#') {
            return None;
        }
        value.parse::<axum::http::Uri>().ok()?;
        let url = Url::parse(value).ok()?;
        if url.host_str().is_none_or(str::is_empty) {
            return None;
        }
        Self::from_scheme(url.scheme())
    }

    fn from_scheme(scheme: &str) -> Option<Self> {
        match scheme {
            "http" | "https" | "socks4a" | "socks5h" => Some(Self::Remote),
            "socks4" | "socks5" => Some(Self::Local),
            _ => None,
        }
    }
}

/// Parses one proxy environment variable exactly like reqwest's proxy matcher.
///
/// The raw value is parsed as an `http::Uri`; a value without a scheme is an `http://` proxy (curl
/// and hyper-util do the same), and only the authority decides the destination. Anything reqwest
/// would ignore - whitespace, non-ASCII, a fragment, an unsupported scheme - is not a proxy here.
fn environment_proxy_dns(value: &str) -> Option<ImageProxyDns> {
    if value.trim() != value || value.is_empty() || !value.is_ascii() {
        return None;
    }
    if value.contains('#') {
        return None;
    }
    let uri = value.parse::<axum::http::Uri>().ok()?;
    uri.authority()?;
    let scheme = uri.scheme_str().unwrap_or("http");
    ImageProxyDns::from_scheme(scheme)
}

/// Where one image request is connected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImageProxyRoute {
    /// No proxy applies: resolve here, validate every address and pin the client.
    Direct,
    /// A proxy that resolves the target itself. Only the literal and reserved-name checks plus a
    /// best-effort local lookup run here; the proxy owns the final remote DNS boundary.
    RemoteDns,
    /// A `socks4`/`socks5` proxy still resolves locally: resolve, validate and pin while keeping the
    /// proxy on the client.
    LocalDns,
    /// A proxy may apply but cannot be interpreted, or `NO_PROXY` excludes the target: connect from
    /// this process with proxies disabled so the pin is guaranteed to take effect.
    DirectWithoutProxy,
}

impl ImageProxyRoute {
    /// Whether the pinned client must disable every proxy so the checked address is used.
    ///
    /// A direct route disables proxies, including the operating-system one reqwest's `system-proxy`
    /// feature would otherwise apply: the pin promise covers the whole direct path. A `LocalDns`
    /// socks proxy stays on the client, because there the pin travels through the socks resolver.
    fn bypass_proxy(self) -> bool {
        matches!(self, Self::Direct | Self::DirectWithoutProxy)
    }
}

/// The configured proxy URL, when one was given.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ImageExplicitProxy {
    #[default]
    None,
    Proxy(ImageProxyDns),
    /// A proxy URL is configured but does not survive the checks reqwest's proxy layers apply. The
    /// route then connects directly with proxies disabled, so the pin is never silently bypassed.
    Unknown,
}

/// Decides how one image request is connected.
///
/// The decision mirrors reqwest's proxy layer: an explicit proxy first, then the standard proxy
/// environment variables for the URL scheme, minus the `NO_PROXY` exclusions. It keeps reqwest's
/// distinction between proxies that resolve the target themselves and `socks4`/`socks5` proxies
/// that still use this process's resolver, because only the former may skip the pin.
#[derive(Clone, Debug, Default)]
struct ImageProxyRouting {
    explicit: ImageExplicitProxy,
    environment: ImageEnvironmentProxy,
    exclusions: ImageProxyExclusions,
}

impl ImageProxyRouting {
    fn from_environment(proxy_url: Option<&str>) -> Self {
        let explicit = match explicit_proxy_url(proxy_url) {
            None => ImageExplicitProxy::None,
            Some(url) => match ImageProxyDns::from_url(&url) {
                Some(dns) => ImageExplicitProxy::Proxy(dns),
                None => ImageExplicitProxy::Unknown,
            },
        };
        Self {
            explicit,
            environment: ImageEnvironmentProxy::from_env(),
            exclusions: ImageProxyExclusions::from_env(),
        }
    }

    /// How this URL is connected, including whether a proxy is trusted with its DNS lookup.
    fn route(&self, url: &Url, direct_connection_only: bool) -> ImageProxyRoute {
        // `direct_connection_only` builds the client with `no_proxy()`, which disables every
        // explicit, environment and system proxy, so the pin is guaranteed to take effect.
        if direct_connection_only {
            return ImageProxyRoute::Direct;
        }
        // A URL without a host is rejected by the host check; never claim it is proxied.
        let Some(host) = url.host_str() else {
            return ImageProxyRoute::Direct;
        };
        let proxy = match self.explicit {
            ImageExplicitProxy::Proxy(dns) => Some(dns),
            ImageExplicitProxy::Unknown => return ImageProxyRoute::DirectWithoutProxy,
            ImageExplicitProxy::None => match self.environment.for_scheme(url.scheme()) {
                ImageSchemeProxy::Proxy(dns) => Some(dns),
                ImageSchemeProxy::Unknown => return ImageProxyRoute::DirectWithoutProxy,
                ImageSchemeProxy::None => None,
            },
        };
        let Some(dns) = proxy else {
            return ImageProxyRoute::Direct;
        };
        // `NO_PROXY` keeps this target out of a configured proxy, so this process connects.
        if self.exclusions.matches(host) {
            return ImageProxyRoute::DirectWithoutProxy;
        }
        match dns {
            ImageProxyDns::Remote => ImageProxyRoute::RemoteDns,
            ImageProxyDns::Local => ImageProxyRoute::LocalDns,
        }
    }
}

/// The explicit proxy URL for this service: an explicit value wins, `None` falls back to
/// `LUX_PROXY_URL`, and a blank value disables both exactly like `client_builder_from_env_or`.
fn explicit_proxy_url(proxy_url: Option<&str>) -> Option<String> {
    match proxy_url.map(str::trim) {
        Some(value) => (!value.is_empty()).then(|| value.to_owned()),
        None => crate::network::proxy_url_from_env().ok().flatten(),
    }
}

/// What the proxy environment says about one URL scheme.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ImageSchemeProxy {
    /// No proxy variable applies.
    #[default]
    None,
    Proxy(ImageProxyDns),
    /// A non-blank proxy variable is set but cannot be parsed here. reqwest's URI parser accepts
    /// more shapes, so the route is unknown: connect directly with proxies disabled instead of
    /// trusting a proxy that might not be the one this process would validate against.
    Unknown,
}

/// The standard proxy environment variables, per URL scheme, as reqwest reads them.
#[derive(Clone, Copy, Debug, Default)]
struct ImageEnvironmentProxy {
    http: ImageSchemeProxy,
    https: ImageSchemeProxy,
}

impl ImageEnvironmentProxy {
    fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        // A CGI process ignores proxy environment variables; reqwest's proxy matcher does the same.
        if std::env::var_os("REQUEST_METHOD").is_some() {
            return Self::default();
        }
        let all = environment_proxy(&["ALL_PROXY", "all_proxy"], &lookup);
        Self {
            http: scheme_proxy(&["HTTP_PROXY", "http_proxy"], all, &lookup),
            https: scheme_proxy(&["HTTPS_PROXY", "https_proxy"], all, &lookup),
        }
    }

    fn for_scheme(self, scheme: &str) -> ImageSchemeProxy {
        match scheme {
            "http" => self.http,
            "https" => self.https,
            // reqwest only proxies http(s) destinations.
            _ => ImageSchemeProxy::None,
        }
    }
}

fn environment_proxy(names: &[&str], lookup: &impl Fn(&str) -> Option<String>) -> ImageSchemeProxy {
    let Some(value) = first_environment_value(names, lookup) else {
        return ImageSchemeProxy::None;
    };
    // A blank value is no proxy for reqwest either; it falls through to `ALL_PROXY`.
    if value.trim().is_empty() {
        return ImageSchemeProxy::None;
    }
    match environment_proxy_dns(&value) {
        Some(dns) => ImageSchemeProxy::Proxy(dns),
        None => ImageSchemeProxy::Unknown,
    }
}

/// Mirrors reqwest: the first *set* scheme variable is parsed first, and `ALL_PROXY` is the fallback
/// when that value is not a usable proxy either.
fn scheme_proxy(
    names: &[&str],
    all: ImageSchemeProxy,
    lookup: &impl Fn(&str) -> Option<String>,
) -> ImageSchemeProxy {
    let Some(value) = first_environment_value(names, lookup) else {
        return all;
    };
    // A blank scheme variable also falls back to `ALL_PROXY`, exactly like reqwest.
    if value.trim().is_empty() {
        return all;
    }
    match environment_proxy_dns(&value) {
        Some(dns) => ImageSchemeProxy::Proxy(dns),
        None => match all {
            ImageSchemeProxy::Proxy(dns) => ImageSchemeProxy::Proxy(dns),
            _ => ImageSchemeProxy::Unknown,
        },
    }
}

/// The first variable of `names` that is set, read without trimming, matching reqwest.
fn first_environment_value(
    names: &[&str],
    lookup: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    names.iter().find_map(|name| lookup(name))
}

/// The `NO_PROXY` exclusions reqwest applies, with the rules of curl's `--noproxy`.
///
/// Entries are comma-separated: `*`, an IP address, an IP network, or a domain that also matches
/// its subdomains. The host is compared exactly, without trailing-dot or IDNA folding, because that
/// is what reqwest's proxy matcher compares.
#[derive(Clone, Debug, Default)]
struct ImageProxyExclusions {
    raw: Option<String>,
}

impl ImageProxyExclusions {
    fn from_env() -> Self {
        Self {
            raw: std::env::var("NO_PROXY")
                .ok()
                .or_else(|| std::env::var("no_proxy").ok()),
        }
    }

    fn matches(&self, host: &str) -> bool {
        let Some(raw) = self.raw.as_deref() else {
            return false;
        };
        // Brackets are URL syntax, not part of the address the matcher compares.
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        match host.parse::<IpAddr>() {
            Ok(address) => raw
                .split(',')
                .map(str::trim)
                .any(|entry| address_entry_excludes(entry, address)),
            Err(_) => raw
                .split(',')
                .map(str::trim)
                .any(|entry| domain_entry_excludes(entry, host)),
        }
    }
}

fn address_entry_excludes(entry: &str, address: IpAddr) -> bool {
    let (base, prefix) = match entry.split_once('/') {
        Some((base, prefix)) => match (base.parse::<IpAddr>(), prefix.parse::<u8>()) {
            (Ok(base), Ok(prefix)) => (base, Some(prefix)),
            _ => return false,
        },
        None => match entry.parse::<IpAddr>() {
            Ok(base) => (base, None),
            Err(_) => return false,
        },
    };
    if base.is_ipv4() != address.is_ipv4() {
        return false;
    }
    let Some(prefix) = prefix else {
        return base == address;
    };
    match (base, address) {
        (IpAddr::V4(base), IpAddr::V4(address)) => {
            let mask = u32::MAX
                .checked_shl(32 - u32::from(prefix.min(32)))
                .unwrap_or(0);
            u32::from(base) & mask == u32::from(address) & mask
        }
        (IpAddr::V6(base), IpAddr::V6(address)) => {
            let mask = u128::MAX
                .checked_shl(128 - u32::from(prefix.min(128)))
                .unwrap_or(0);
            u128::from(base) & mask == u128::from(address) & mask
        }
        _ => false,
    }
}

fn domain_entry_excludes(entry: &str, host: &str) -> bool {
    if entry == "*" || entry.eq_ignore_ascii_case(host) {
        return true;
    }
    if entry
        .strip_prefix('.')
        .is_some_and(|entry| entry.eq_ignore_ascii_case(host))
    {
        return true;
    }
    let Some(offset) = host.len().checked_sub(entry.len()) else {
        return false;
    };
    if !host.is_char_boundary(offset) || !host[offset..].eq_ignore_ascii_case(entry) {
        return false;
    }
    // A leading-dot entry already carries the label boundary; a plain entry matches only whole
    // labels, so `images.example` never excludes `notimages.example`.
    entry.starts_with('.') || (offset > 0 && host.as_bytes()[offset - 1] == b'.')
}

/// Builds the image HTTP client configuration shared by every download.
///
/// The same builder feeds the long-lived client and each pinned direct client so the timeout, the
/// disabled redirects and the loopback-test escape hatch can never drift apart.
fn image_http_builder(
    proxy_url: Option<&str>,
    timeout: Duration,
    direct_connection_only: bool,
) -> Result<ClientBuilder, ImageWriteError> {
    let builder = client_builder_from_env_or(proxy_url)
        .map_err(|error| ImageWriteError::ClientBuild(error.to_string()))?
        .timeout(timeout)
        // A redirect would bypass the URL checks done before the request.
        .redirect(reqwest::redirect::Policy::none());
    Ok(if direct_connection_only {
        // Disables every explicit, environment and system proxy so the pin always takes effect.
        builder.no_proxy()
    } else {
        builder
    })
}

const DOUBAN_IMAGE_REFERER: &str = "https://movie.douban.com/";
const DOUBAN_IMAGE_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub(crate) fn apply_remote_image_headers(
    request: reqwest::RequestBuilder,
    url: &Url,
) -> reqwest::RequestBuilder {
    let is_douban_cdn = url.host_str().is_some_and(|host| {
        let lowered = host.to_ascii_lowercase();
        lowered == "doubanio.com" || lowered.ends_with(".doubanio.com")
    });
    if is_douban_cdn {
        request
            .header(reqwest::header::REFERER, DOUBAN_IMAGE_REFERER)
            .header(reqwest::header::USER_AGENT, DOUBAN_IMAGE_USER_AGENT)
    } else {
        request
    }
}

mod read_and_candidates;
mod write_service;
pub use read_and_candidates::*;
#[allow(unused_imports)]
use read_and_candidates::*;
pub use write_service::*;
#[allow(unused_imports)]
use write_service::*;
#[cfg(test)]
mod images_tests;

#[cfg(test)]
mod ip_literal_proxy_bypass_tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn ip_literal_route_bypasses_configured_proxy_when_excluded_by_no_proxy() {
        // Bind a local stub HTTP server on loopback.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback image stub");
        let addr = listener.local_addr().expect("stub addr");
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0_u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });

        // Bind a dead port to act as an unreachable explicit proxy: if the request tries to go
        // through the proxy instead of bypassing it, the HTTP GET will fail.
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind dead proxy port");
        let dead_proxy_addr = dead_listener.local_addr().expect("dead proxy addr");
        drop(dead_listener);

        let proxy_url = format!("http://{dead_proxy_addr}");
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .proxy(reqwest::Proxy::all(&proxy_url).expect("proxy"))
            .build()
            .expect("shared proxy client");
        let http = ImageHttpClient {
            client,
            proxy_url: Some(proxy_url),
            timeout: Duration::from_secs(5),
            direct_connection_only: false,
            routing: ImageProxyRouting {
                explicit: ImageExplicitProxy::Proxy(ImageProxyDns::Remote),
                environment: ImageEnvironmentProxy::default(),
                exclusions: ImageProxyExclusions {
                    raw: Some("127.0.0.1".to_owned()),
                },
            },
            pinned_clients: Arc::new(StdMutex::new(PinnedClientCache::new(
                PINNED_CLIENT_CACHE_LIMIT,
            ))),
        };

        let url = Url::parse(&format!("http://{addr}/poster.jpg")).expect("loopback url");
        assert_eq!(http.route(&url), ImageProxyRoute::DirectWithoutProxy);
        let request_client = http
            .checked_request_client(&url, true)
            .await
            .expect("checked direct client");
        let response = request_client
            .get(url)
            .send()
            .await
            .expect("IP literal excluded by NO_PROXY must bypass explicit proxy");
        assert_eq!(response.status().as_u16(), 200);
        let _ = server.await;
    }
}
