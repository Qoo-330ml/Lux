//! Native Axum 302 Redirect Engine & Streaming Proxy (replaces Go Caddy + `redir302` plugin):
//! - Authenticated 302 redirects & streaming proxy for `/d/pickcode/{pick_code}/{*name}`,
//!   `/d/{storage}/{*path}`, `/strm/api/302`, `/api/v1/resolve`, and `/api/v1/hls/{pick_code}`
//! - Full Emby `PlaybackRouteContext` V2 4-tier routing via `Pool115::resolve_download_with_context`
//! - Stage 2E `PlaybackStateService` 8s lease + 3x reopen / repeated-Range forced direct-link refresh
//! - `StreamModeProxy` with full `res.headers` passthrough, `Content-Disposition`, `Vary: User-Agent`,
//!   Range forwarding, and cross-origin credential stripping
//! - `CdnOutboundGuard` (3 QPS / max 3 concurrent per URL + 403 `pmt` / expired-signature self-heal retry)
//! - `DeviceReadSlotGuard` (per-account concurrent stream slot limiting with 45s idle TTL)

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    LOCATION, RANGE, USER_AGENT, VARY,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use dashmap::DashMap;
use hexgate_core::budget::RequestPriority;
use hexgate_core::trusted_proxy::{is_ip_trusted, parse_trusted_proxy_prefixes};
use hexgate_core::{StreamRequest, StreamResolution};
use hexgate_db::{ApiRequestLogEntry, PlaybackStatEvent};
use hexgate_p115::PlaybackRouteContext;
use parking_lot::Mutex;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::io::ReaderStream;
use tracing::warn;

use crate::auth::{
    PlaybackAuthIdentity, PlaybackAuthRejection, extract_client_ip_from_peer, verify_playback_auth,
};
use crate::state::{AppState, CachedNon115Url};

const CDN_OUTBOUND_QPS: f64 = 3.0;
const CDN_OUTBOUND_BURST: f64 = 3.0;
const CDN_PER_URL_CONCURRENCY: usize = 3;
const CDN_GUARD_MAX_SLOTS: usize = 4096;
const CDN_FAILURE_BODY_PEEK: usize = 4096;
const CDN_TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(300);
const DEFAULT_READ_SLOT_IDLE_TTL: Duration = Duration::from_secs(45);
const MAX_PROXY_REDIRECTS: usize = 10;
const NON115_URL_CACHE_DEFAULT_TTL: Duration = Duration::from_secs(300);
const NON115_URL_CACHE_MAX_ENTRIES: usize = 4096;

// =============================================================================
// CdnOutboundGuard & DeviceReadSlotGuard (Go `redir302_cdn_guard.go` parity)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdnFailureKind {
    None,
    TransientPmt,
    StaleLink,
}

/// Classify a CDN 403 response body matching 115 CDN failure semantics (`pmt` vs expired/invalid signature).
pub fn classify_cdn_403(body: &[u8]) -> CdnFailureKind {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    if text.contains("pmt") {
        CdnFailureKind::TransientPmt
    } else if text.contains("invalid signature") || text.contains("request expired") {
        CdnFailureKind::StaleLink
    } else {
        CdnFailureKind::None
    }
}

struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate: rate.max(0.1),
            burst: burst.max(1.0),
            tokens: burst.max(1.0),
            last: Instant::now(),
        }
    }

    fn take_or_wait_duration(&mut self) -> Duration {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Duration::ZERO
        } else {
            let missing = 1.0 - self.tokens;
            let wait = Duration::from_secs_f64(missing / self.rate);
            self.tokens = 0.0;
            self.last = now + wait;
            wait
        }
    }
}

/// Outbound CDN proxy shaper: global 3 QPS token bucket + max 3 concurrent requests per URL.
pub struct CdnOutboundGuard {
    bucket: tokio::sync::Mutex<TokenBucket>,
    per_url_limit: usize,
    url_slots: DashMap<String, Arc<Semaphore>>,
    transient_retry_delay: Duration,
}

impl Default for CdnOutboundGuard {
    fn default() -> Self {
        Self::new(
            CDN_OUTBOUND_QPS,
            CDN_OUTBOUND_BURST,
            CDN_PER_URL_CONCURRENCY,
        )
    }
}

impl CdnOutboundGuard {
    pub fn new(qps: f64, burst: f64, per_url_limit: usize) -> Self {
        Self {
            bucket: tokio::sync::Mutex::new(TokenBucket::new(qps, burst)),
            per_url_limit: per_url_limit.max(1),
            url_slots: DashMap::new(),
            transient_retry_delay: CDN_TRANSIENT_RETRY_DELAY,
        }
    }

    pub fn with_transient_delay(mut self, delay: Duration) -> Self {
        self.transient_retry_delay = delay;
        self
    }

    pub fn transient_retry_delay(&self) -> Duration {
        self.transient_retry_delay
    }

    fn semaphore_for(&self, key: &str) -> Arc<Semaphore> {
        if let Some(sem) = self.url_slots.get(key) {
            return sem.value().clone();
        }
        if self.url_slots.len() >= CDN_GUARD_MAX_SLOTS {
            let limit = self.per_url_limit;
            self.url_slots
                .retain(|_, sem| sem.available_permits() < limit);
        }
        self.url_slots
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(self.per_url_limit)))
            .value()
            .clone()
    }

    /// Wait for the global QPS limiter and acquire a per-URL concurrency permit.
    pub async fn acquire(&self, url_key: &str) -> Option<OwnedSemaphorePermit> {
        let wait = {
            let mut bucket = self.bucket.lock().await;
            bucket.take_or_wait_duration()
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        let sem = self.semaphore_for(url_key);
        sem.acquire_owned().await.ok()
    }
}

/// Per-account concurrent read-slot guard (`max_read_slots`, 45s idle TTL per stream key).
/// Concurrent Range requests from the same `(source, client_ip, user_agent)` share a single slot.
pub struct DeviceReadSlotGuard {
    max_slots: Mutex<usize>,
    idle_ttl: Duration,
    slots: Mutex<HashMap<String, HashMap<String, Instant>>>,
}

impl DeviceReadSlotGuard {
    pub fn new(max_slots: usize) -> Self {
        Self::with_idle_ttl(max_slots, DEFAULT_READ_SLOT_IDLE_TTL)
    }

    pub fn with_idle_ttl(max_slots: usize, idle_ttl: Duration) -> Self {
        Self {
            max_slots: Mutex::new(max_slots),
            idle_ttl: if idle_ttl.is_zero() {
                DEFAULT_READ_SLOT_IDLE_TTL
            } else {
                idle_ttl
            },
            slots: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_max_slots(&self, max_slots: usize) {
        *self.max_slots.lock() = max_slots;
    }

    pub fn acquire(&self, account: &str, stream_key: &str) -> bool {
        let limit = *self.max_slots.lock();
        if limit == 0 {
            return true;
        }
        let acct = {
            let a = account.trim();
            if a.is_empty() { "_default" } else { a }
        };
        let sk = stream_key.trim();
        if sk.is_empty() {
            return true;
        }
        let now = Instant::now();
        let mut all = self.slots.lock();
        let map = all.entry(acct.to_owned()).or_default();
        map.retain(|_, exp| now < *exp);
        if map.contains_key(sk) {
            map.insert(sk.to_owned(), now + self.idle_ttl);
            return true;
        }
        if map.len() >= limit {
            return false;
        }
        map.insert(sk.to_owned(), now + self.idle_ttl);
        true
    }
}

// =============================================================================
// Query / Response DTOs & Trusted-Proxy Compatibility Helpers
// =============================================================================

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResolveQuery {
    #[serde(default, alias = "pickcode")]
    pub pick_code: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub storage: Option<String>,
    #[serde(default)]
    pub force_refresh: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolveResponse {
    pub url: String,
    pub file_name: String,
    pub pick_code: String,
    pub account_name: String,
    pub driver_type: String,
    pub cache_hit: bool,
    pub trace: String,
}

impl From<StreamResolution> for ResolveResponse {
    fn from(r: StreamResolution) -> Self {
        Self {
            url: r.url,
            file_name: r.file_name,
            pick_code: r.pick_code,
            account_name: r.account_name,
            driver_type: r.driver_type,
            cache_hit: r.cache_hit,
            trace: r.trace,
        }
    }
}

/// Check whether `peer_ip` matches any configured trusted proxy entry via `hexgate_core::trusted_proxy`.
pub fn ip_matches_trusted_proxies(peer_ip: IpAddr, trusted_proxies: &[String]) -> bool {
    let (prefixes, _) = parse_trusted_proxy_prefixes(trusted_proxies);
    is_ip_trusted(peer_ip, &prefixes)
}

/// Extract the true client IP strictly via `hexgate_core::trusted_proxy::resolve_client_ip`.
pub fn extract_client_ip(
    peer_ip: Option<IpAddr>,
    headers: &HeaderMap,
    trusted_proxies: &[String],
) -> String {
    extract_client_ip_from_peer(trusted_proxies, headers, peer_ip)
}

pub fn extract_user_agent(headers: &HeaderMap) -> String {
    headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Mozilla/5.0")
        .to_owned()
}

/// Build an RFC 5987 safe `Content-Disposition` header preserving UTF-8 filenames.
pub fn build_content_disposition(file_name: &str) -> String {
    let clean = file_name.trim().replace(['\r', '\n', '"', '\\'], "_");
    let ascii_fallback: String = clean
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_control() {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = urlencoding::encode(&clean);
    format!("inline; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

/// Embedded fallback expired-account notice MP4 (matching Go `//go:embed expired_notice.mp4`).
pub const EMBEDDED_EXPIRED_NOTICE_MP4: &[u8] = include_bytes!("../assets/expired_notice.mp4");

/// Report whether serving the expired/banned notice video is enabled (P0 #5: defaults to `true`,
/// disabled ONLY when explicitly configured `expired_notice_enabled: false`).
pub fn is_expired_notice_enabled(state: &AppState) -> bool {
    let cfg = state.config.read();
    for map in [&cfg.emby.extra, &cfg.system.extra, &cfg.server.extra] {
        if let Some(val) = map.get("expired_notice_enabled") {
            if let Some(b) = val.as_bool() {
                return b;
            }
            if let Some(s) = val.as_str() {
                let low = s.trim().to_ascii_lowercase();
                if matches!(low.as_str(), "false" | "0" | "off" | "no") {
                    return false;
                }
                if matches!(low.as_str(), "true" | "1" | "on" | "yes") {
                    return true;
                }
            }
        }
    }
    true
}

/// Determine whether a resolved playback stream MUST be proxied through Hexgate instead of 302 redirected:
/// - Non-`User-Agent` upstream headers (`Authorization`, `Cookie`, `Referer`, etc.) OR an upstream
///   pinned `User-Agent` differing from the client's `User-Agent` (`requires_proxy_for_client_ua`)
/// - Or plugin instance explicitly configured with `stream_mode == "proxy"`
///
/// P0 #1: NEVER forces proxy mode merely because `res.headers` contains a matching `User-Agent`!
pub fn should_proxy_stream(
    state: &AppState,
    storage: &str,
    res: &StreamResolution,
    client_ua: &str,
) -> bool {
    if res.requires_proxy_for_client_ua(client_ua) {
        return true;
    }
    if state
        .storage_stream_mode(storage)
        .is_some_and(|m| m.eq_ignore_ascii_case("proxy"))
    {
        return true;
    }
    if !res.account_name.is_empty()
        && state
            .storage_stream_mode(&res.account_name)
            .is_some_and(|m| m.eq_ignore_ascii_case("proxy"))
    {
        return true;
    }
    false
}

fn is_hop_by_hop_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn is_credential_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "cookie"
            | "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "x-emby-token"
            | "x-emby-authorization"
    ) || lower.contains("token")
}

fn is_115_cdn_host(raw_url: &str) -> bool {
    let Ok(u) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(h.as_str(), "115.com" | "115cdn.com" | "115cdn.net")
        || h.ends_with(".115.com")
        || h.ends_with(".115cdn.com")
        || h.ends_with(".115cdn.net")
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .unwrap_or("")
            .eq_ignore_ascii_case(b.host_str().unwrap_or(""))
        && a.port_or_known_default() == b.port_or_known_default()
}

fn apply_outbound_stream_headers(
    out: &mut HeaderMap,
    client_headers: &HeaderMap,
    res_headers: &HashMap<String, String>,
    target_url: &str,
) {
    let mut has_auth = false;
    let mut has_ua = false;
    let mut has_referer = false;

    for (k, v) in res_headers {
        let trimmed_v = v.trim();
        if trimmed_v.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("authorization") {
            has_auth = true;
        }
        if k.eq_ignore_ascii_case("user-agent") {
            has_ua = true;
        }
        if k.eq_ignore_ascii_case("referer") {
            has_referer = true;
        }
        if let (Ok(hk), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(trimmed_v),
        ) {
            out.insert(hk, hv);
        }
    }

    if !has_auth && is_115_cdn_host(target_url) {
        if !has_ua {
            out.insert(
                USER_AGENT,
                HeaderValue::from_static("Mozilla/5.0 115disk/30.5.1"),
            );
        }
        if !has_referer {
            out.insert(
                HeaderName::from_static("referer"),
                HeaderValue::from_static("https://115.com/"),
            );
        }
    } else if !has_ua && let Some(ua) = client_headers.get(USER_AGENT) {
        out.insert(USER_AGENT, ua.clone());
    }

    // Forward Range & conditional headers from the media player
    for fwd in ["range", "if-range", "if-modified-since", "if-none-match"] {
        if let Some(val) = client_headers.get(fwd) {
            out.insert(HeaderName::from_static(fwd), val.clone());
        }
    }
}

/// Follow up to `MAX_PROXY_REDIRECTS` redirects while stripping credential headers on cross-origin hops.
async fn send_with_credential_safe_redirects(
    client: &reqwest::Client,
    method: &Method,
    initial_url: &str,
    initial_headers: HeaderMap,
) -> std::result::Result<reqwest::Response, reqwest::Error> {
    let mut current_url = Url::parse(initial_url)
        .unwrap_or_else(|_| Url::parse("http://invalid.local").expect("static fallback url"));
    let mut headers = initial_headers;
    let req_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);

    for hop in 0..=MAX_PROXY_REDIRECTS {
        let resp = client
            .request(req_method.clone(), current_url.clone())
            .headers(headers.clone())
            .send()
            .await?;

        let status = resp.status();
        if !status.is_redirection() || hop == MAX_PROXY_REDIRECTS {
            return Ok(resp);
        }
        let Some(loc) = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(resp);
        };
        let Ok(next_url) = current_url.join(loc) else {
            return Ok(resp);
        };
        if !same_origin(&current_url, &next_url) {
            let to_remove: Vec<HeaderName> = headers
                .keys()
                .filter(|k| is_credential_header(k.as_str()))
                .cloned()
                .collect();
            for k in to_remove {
                headers.remove(k);
            }
        }
        current_url = next_url;
    }

    client
        .request(req_method, current_url)
        .headers(headers)
        .send()
        .await
}

/// Stream an upstream URL through Axum with `CdnOutboundGuard` rate/concurrency shaping,
/// full `res.headers` forwarding, cross-origin credential stripping, `insecure_tls` support,
/// and single self-healing retry on 403 `pmt` / `invalid signature` / `request expired`.
pub async fn stream_proxy_response<F, Fut>(
    state: &AppState,
    storage: &str,
    method: &Method,
    client_headers: &HeaderMap,
    initial_res: &StreamResolution,
    mut refresh_fn: Option<F>,
) -> Response
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<StreamResolution>>,
{
    let mut current_url = initial_res.url.clone();
    let mut current_headers = initial_res.headers.clone();
    let mut file_name = initial_res.file_name.clone();
    let mut transient_retried = false;
    let mut refreshed = false;

    let use_insecure_tls = state.drivers.driver_insecure_tls(storage)
        || (!initial_res.account_name.is_empty()
            && state.drivers.driver_insecure_tls(&initial_res.account_name));
    let http_client = if use_insecure_tls {
        &state.cdn_http_insecure
    } else {
        &state.cdn_http
    };

    let mut _permit = match state.cdn_guard.acquire(&current_url).await {
        Some(p) => p,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "CDN proxy outbound guard busy" })),
            )
                .into_response();
        }
    };

    let mut final_resp: Option<reqwest::Response> = None;
    let mut peeked_403_body: Option<Vec<u8>> = None;

    for _attempt in 0..3 {
        let mut out_headers = HeaderMap::new();
        apply_outbound_stream_headers(
            &mut out_headers,
            client_headers,
            &current_headers,
            &current_url,
        );

        let resp = match send_with_credential_safe_redirects(
            http_client,
            method,
            &current_url,
            out_headers,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "upstream stream proxy request failed");
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("upstream proxy error: {e}") })),
                )
                    .into_response();
            }
        };

        if resp.status() != StatusCode::FORBIDDEN {
            final_resp = Some(resp);
            peeked_403_body = None;
            break;
        }

        // 403 Forbidden: peek up to 4 KiB to classify `pmt` vs `invalid signature` / `request expired`
        let mut resp = resp;
        let mut peek = Vec::with_capacity(512);
        while let Ok(Some(chunk)) = resp.chunk().await {
            let remain = CDN_FAILURE_BODY_PEEK.saturating_sub(peek.len());
            if remain == 0 {
                break;
            }
            let take = chunk.len().min(remain);
            peek.extend_from_slice(&chunk[..take]);
            if peek.len() >= CDN_FAILURE_BODY_PEEK {
                break;
            }
        }

        let failure_kind = classify_cdn_403(&peek);
        // Audit 5.10: On TransientPmt 403, first sleep 300ms and retry the ORIGINAL direct URL
        // without wiping `pool115`'s cache or refreshing the link. Only if that retry STILL fails
        // do we evict ONLY this specific pick_code and re-resolve once!
        if failure_kind == CdnFailureKind::TransientPmt && !transient_retried {
            transient_retried = true;
            let delay = state.cdn_guard.transient_retry_delay();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            warn!(
                ?failure_kind,
                delay_ms = delay.as_millis() as u64,
                "upstream CDN returned transient 403 pmt; retrying original direct URL without evicting cache"
            );
            continue;
        }

        if (failure_kind == CdnFailureKind::StaleLink
            || (failure_kind == CdnFailureKind::TransientPmt && transient_retried))
            && !refreshed
        {
            if initial_res.driver_type.eq_ignore_ascii_case("115") {
                if !initial_res.pick_code.trim().is_empty() {
                    state
                        .pool115
                        .evict_direct_cache_by_pickcode(&initial_res.pick_code);
                }
            } else {
                state.evict_non115_url_cache(Some(storage));
            }
            if let Some(ref mut refresh) = refresh_fn
                && let Some(fresh) = refresh().await
                && !fresh.url.is_empty()
            {
                current_url = fresh.url;
                current_headers = fresh.headers;
                if !fresh.file_name.is_empty() {
                    file_name = fresh.file_name;
                }
                refreshed = true;
                drop(_permit);
                match state.cdn_guard.acquire(&current_url).await {
                    Some(p) => _permit = p,
                    None => {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": "CDN proxy outbound guard busy" })),
                        )
                            .into_response();
                    }
                }
                warn!(
                    ?failure_kind,
                    pick_code = %initial_res.pick_code,
                    "upstream CDN 403 persisted; evicted targeted cache entry and executing refreshed retry"
                );
                continue;
            }
        }

        final_resp = Some(resp);
        peeked_403_body = Some(peek);
        break;
    }

    let Some(resp) = final_resp else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "no upstream response" })),
        )
            .into_response();
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    if let Some(hdrs) = builder.headers_mut() {
        for (k, v) in resp.headers() {
            if is_hop_by_hop_header(k.as_str()) {
                continue;
            }
            hdrs.append(k.clone(), v.clone());
        }
        hdrs.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        hdrs.insert(VARY, HeaderValue::from_static("User-Agent"));
        if !file_name.is_empty()
            && let Ok(cd) = HeaderValue::from_str(&build_content_disposition(&file_name))
        {
            hdrs.insert(CONTENT_DISPOSITION, cd);
        }
        hdrs.insert("x-hexgate-stream-mode", HeaderValue::from_static("proxy"));
        if refreshed || transient_retried {
            hdrs.insert("x-hexgate-self-healed", HeaderValue::from_static("1"));
        }
        if let Some(ref body_bytes) = peeked_403_body
            && *method != Method::HEAD
        {
            // Keep Content-Length aligned with the peeked/truncated 403 body slice
            hdrs.insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&body_bytes.len().to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("0")),
            );
        }
    }

    if *method == Method::HEAD {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else if let Some(body_bytes) = peeked_403_body {
        builder
            .body(Body::from(body_bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        // Hold `_permit` alive until the streamed response body finishes!
        let permit_holder = _permit;
        let stream = futures_util::stream::unfold(
            (resp.bytes_stream(), permit_holder),
            |(mut inner, permit)| async move {
                use futures_util::StreamExt as _;
                match inner.next().await {
                    Some(item) => Some((item, (inner, permit))),
                    None => {
                        drop(permit);
                        None
                    }
                }
            },
        );
        builder
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

// =============================================================================
// Core Stream Resolution with V2 Emby Context & PlaybackState Lease
// =============================================================================

pub(crate) fn compute_source_key(storage: &str, path: &str, pick_code: Option<&str>) -> String {
    if let Some(pc) = pick_code.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("pickcode:{pc}");
    }
    let norm = hexgate_core::normalize_cloud_path(path);
    if !storage.is_empty() && !storage.eq_ignore_ascii_case("115") {
        format!("storage:{}:{norm}", storage.trim())
    } else {
        norm
    }
}

/// Fetch ALL Emby group IDs for `emby_user_id` from `emby_user_group_members` (Audit 3.5),
/// serving hits from `state.emby_user_access_cache` when fresh to avoid duplicate SQLite reads.
pub(crate) async fn fetch_emby_user_group_ids(state: &AppState, emby_user_id: &str) -> Vec<String> {
    let uid = emby_user_id.trim();
    if uid.is_empty() {
        return Vec::new();
    }
    let cache_key = uid.to_ascii_lowercase();
    if let Some(entry) = state.emby_user_access_cache.get(&cache_key) {
        if entry.cached_at.elapsed() < crate::state::EMBY_USER_ACCESS_CACHE_TTL {
            return entry.group_ids.clone();
        }
        drop(entry);
        state.emby_user_access_cache.remove(&cache_key);
    }
    sqlx::query_scalar::<_, String>(
        "SELECT group_id FROM emby_user_group_members WHERE user_id = ? ORDER BY id ASC",
    )
    .bind(uid)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default()
}

struct Non115InflightGuard {
    map: Arc<DashMap<String, Arc<tokio::sync::Notify>>>,
    key: String,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for Non115InflightGuard {
    fn drop(&mut self) {
        self.map
            .remove_if(&self.key, |_, v| Arc::ptr_eq(v, &self.notify));
        self.notify.notify_waiters();
    }
}

/// Resolve the effective non-115 storage driver name using `HostPolicyRegistry::select_storage_for_user`
/// when multiple candidates apply (comma-separated list, load-balanced plugin group, or storage type).
fn select_non115_storage_name(
    state: &AppState,
    requested_storage: &str,
    emby_user_id: &str,
) -> String {
    let req = hexgate_services::normalize_storage_id(requested_storage).trim();
    if req.is_empty() {
        return "115".to_owned();
    }
    let policies = state.services.filemanager.host_policies();

    // 1. Explicit comma-separated candidate list (e.g. "alist1,alist2")
    if req.contains(',') {
        let candidates: Vec<String> = req
            .split(',')
            .map(|s| hexgate_services::normalize_storage_id(s).trim())
            .filter(|s| !s.is_empty() && state.drivers.get(s).is_some())
            .map(str::to_owned)
            .collect();
        if let Some(chosen) = policies.select_storage_for_user(&candidates, emby_user_id) {
            return chosen;
        }
        if let Some(first) = candidates.into_iter().next() {
            return first;
        }
    }

    // 2. Check configured plugin instances for load-balanced sibling candidates or plugin-type match
    let cfg = state.config.read();
    let direct_registered = state.drivers.get(req).is_some();

    let mut group_candidates: Vec<String> = Vec::new();
    if direct_registered {
        let matched_inst = cfg.plugins.instances.iter().find(|inst| {
            inst.enabled
                && (inst.id.trim().eq_ignore_ascii_case(req)
                    || inst.name.trim().eq_ignore_ascii_case(req))
        });
        if let Some(inst) = matched_inst {
            let ptype = inst.plugin_type.trim().to_ascii_lowercase();
            let is_lb = inst.host_policy.load_balance_enabled
                || !inst.host_policy.bound_emby_users.is_empty();
            if is_lb {
                group_candidates.push(req.to_owned());
                for sib in cfg.plugins.instances.iter().filter(|i| i.enabled) {
                    if !sib.plugin_type.trim().eq_ignore_ascii_case(&ptype) {
                        continue;
                    }
                    if !sib.host_policy.load_balance_enabled
                        && sib.host_policy.bound_emby_users.is_empty()
                    {
                        continue;
                    }
                    let sib_id = if !sib.name.trim().is_empty() {
                        sib.name.trim()
                    } else {
                        sib.id.trim()
                    };
                    if !sib_id.is_empty()
                        && !group_candidates
                            .iter()
                            .any(|c| c.eq_ignore_ascii_case(sib_id))
                        && state.drivers.get(sib_id).is_some()
                    {
                        group_candidates.push(sib_id.to_owned());
                    }
                }
            }
        }
    } else {
        // Storage selector is not an exact registered driver name: try matching plugin_type or "auto"
        let req_low = req.to_ascii_lowercase();
        for inst in cfg.plugins.instances.iter().filter(|i| i.enabled) {
            let ptype = inst.plugin_type.trim().to_ascii_lowercase();
            if ptype == "115" || ptype == "p115" {
                continue;
            }
            if req_low == "auto" || ptype == req_low {
                let cid = if !inst.name.trim().is_empty() {
                    inst.name.trim()
                } else {
                    inst.id.trim()
                };
                if !cid.is_empty()
                    && !group_candidates.iter().any(|c| c.eq_ignore_ascii_case(cid))
                    && state.drivers.get(cid).is_some()
                {
                    group_candidates.push(cid.to_owned());
                }
            }
        }
        if group_candidates.is_empty() {
            for drv in state.drivers.list() {
                if matches!(
                    drv.kind,
                    hexgate_core::VfsKind::P115 | hexgate_core::VfsKind::P115Open
                ) {
                    continue;
                }
                if req_low == "auto" || drv.kind.as_str().eq_ignore_ascii_case(&req_low) {
                    group_candidates.push(drv.name);
                }
            }
        }
    }
    drop(cfg);

    if group_candidates.len() > 1
        && let Some(chosen) = policies.select_storage_for_user(&group_candidates, emby_user_id)
    {
        return chosen;
    }
    if !direct_registered
        && !group_candidates.is_empty()
        && let Some(chosen) = policies.select_storage_for_user(&group_candidates, emby_user_id)
    {
        return chosen;
    }

    req.to_owned()
}

fn lookup_non115_cache(
    state: &AppState,
    cache_key: &str,
    storage: &str,
) -> Option<StreamResolution> {
    let now = Instant::now();
    if let Some(entry) = state.non115_url_cache.get(cache_key) {
        if now < entry.expires_at {
            let mut res = entry.resolution.clone();
            res.cache_hit = true;
            res.trace = format!("cache:non115:{storage}");
            return Some(res);
        }
        drop(entry);
        state.non115_url_cache.remove(cache_key);
    }
    None
}

fn insert_non115_cache(
    state: &AppState,
    cache_key: String,
    resolution: StreamResolution,
    ttl: Duration,
) {
    if ttl.is_zero() {
        return;
    }
    let now = Instant::now();
    if state.non115_url_cache.len() >= NON115_URL_CACHE_MAX_ENTRIES {
        state.non115_url_cache.retain(|_, v| now < v.expires_at);
        if state.non115_url_cache.len() >= NON115_URL_CACHE_MAX_ENTRIES {
            let mut entries: Vec<(String, Instant)> = state
                .non115_url_cache
                .iter()
                .map(|e| (e.key().clone(), e.value().created_at))
                .collect();
            entries.sort_by_key(|(_, created)| *created);
            let remove_n = (NON115_URL_CACHE_MAX_ENTRIES / 4).max(1);
            for (k, _) in entries.into_iter().take(remove_n) {
                state.non115_url_cache.remove(&k);
            }
        }
    }
    state.non115_url_cache.insert(
        cache_key,
        CachedNon115Url {
            resolution,
            created_at: now,
            expires_at: now + ttl,
        },
    );
}

/// Normalize a non-115 storage stream path preserving Go `id:<fileId>` prefixes without
/// prepending a leading `/` (handles both raw `id:123` and HMAC-normalized `/id:123`).
pub(crate) fn normalize_storage_stream_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let stripped = trimmed.trim_start_matches('/');
    if stripped
        .as_bytes()
        .get(..3)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"id:"))
    {
        return format!("id:{}", stripped[3..].trim());
    }
    hexgate_core::normalize_cloud_path(trimmed)
}

fn infer_media_content_type(file_name: &str) -> &'static str {
    let lower = file_name.trim().to_ascii_lowercase();
    if lower.ends_with(".mp4") || lower.ends_with(".m4v") {
        "video/mp4"
    } else if lower.ends_with(".mkv") {
        "video/x-matroska"
    } else if lower.ends_with(".webm") {
        "video/webm"
    } else if lower.ends_with(".ts") || lower.ends_with(".m2ts") {
        "video/mp2t"
    } else if lower.ends_with(".mov") {
        "video/quicktime"
    } else if lower.ends_with(".avi") {
        "video/x-msvideo"
    } else if lower.ends_with(".flv") {
        "video/x-flv"
    } else if lower.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".flac") {
        "audio/flac"
    } else if lower.ends_with(".m4a") {
        "audio/mp4"
    } else if lower.ends_with(".srt") {
        "application/x-subrip; charset=utf-8"
    } else if lower.ends_with(".ass") || lower.ends_with(".ssa") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

/// Stream a local `file://` path resolved by `LocalFsDriver` directly over HTTP with full
/// `Range` / `206 Partial Content` / `416` / `HEAD` support instead of emitting an unusable
/// `Location: file:///...` 302 redirect.
async fn serve_local_file_stream(
    file_url: &str,
    file_name: &str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let local_path = Url::parse(file_url)
        .ok()
        .and_then(|u| u.to_file_path().ok())
        .or_else(|| {
            file_url.strip_prefix("file://").map(|raw| {
                PathBuf::from(
                    urlencoding::decode(raw)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| raw.to_owned()),
                )
            })
        });
    let Some(path) = local_path else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid local file url" })),
        )
            .into_response();
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("local file not found: {}", path.display()) })),
            )
                .into_response();
        }
    };
    let total = match file.metadata().await {
        Ok(m) if m.is_file() => m.len(),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("local target is not a file: {}", path.display()) })),
            )
                .into_response();
        }
    };

    let effective_name = if !file_name.trim().is_empty() {
        file_name.trim().to_owned()
    } else {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "media".to_owned())
    };
    let content_type = infer_media_content_type(&effective_name);
    let content_disp = build_content_disposition(&effective_name);

    let range_res = headers
        .get(RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|raw| parse_single_byte_range(raw, total))
        .unwrap_or(ParsedByteRange::Ignore);

    match range_res {
        ParsedByteRange::Unsatisfiable => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_RANGE, format!("bytes */{total}"))
            .header(ACCEPT_RANGES, "bytes")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response()),
        ParsedByteRange::Range(start, end) => {
            let slice_len = end - start + 1;
            let resp = Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(CONTENT_TYPE, content_type)
                .header(ACCEPT_RANGES, "bytes")
                .header(CACHE_CONTROL, "no-store")
                .header(CONTENT_DISPOSITION, content_disp)
                .header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                .header(CONTENT_LENGTH, slice_len.to_string());
            if *method == Method::HEAD {
                resp.body(Body::empty())
            } else {
                if file.seek(SeekFrom::Start(start)).await.is_err() {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                let stream = ReaderStream::new(file.take(slice_len));
                resp.body(Body::from_stream(stream))
            }
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        ParsedByteRange::Ignore => {
            let resp = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, content_type)
                .header(ACCEPT_RANGES, "bytes")
                .header(CACHE_CONTROL, "no-store")
                .header(CONTENT_DISPOSITION, content_disp)
                .header(CONTENT_LENGTH, total.to_string());
            if *method == Method::HEAD {
                resp.body(Body::empty())
            } else {
                let stream = ReaderStream::new(file);
                resp.body(Body::from_stream(stream))
            }
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

pub(crate) async fn resolve_source_with_context(
    state: &AppState,
    storage: &str,
    path: &str,
    pick_code: Option<String>,
    route_ctx: &PlaybackRouteContext,
    force_refresh: bool,
) -> Result<StreamResolution, (StatusCode, String)> {
    resolve_source_with_context_and_priority(
        state,
        storage,
        path,
        pick_code,
        route_ctx,
        force_refresh,
        RequestPriority::Foreground,
    )
    .await
}

pub(crate) async fn resolve_source_with_context_and_priority(
    state: &AppState,
    storage: &str,
    path: &str,
    pick_code: Option<String>,
    route_ctx: &PlaybackRouteContext,
    force_refresh: bool,
    priority: RequestPriority,
) -> Result<StreamResolution, (StatusCode, String)> {
    let client_ip = route_ctx.client_ip.clone();
    let user_agent = if route_ctx.user_agent.trim().is_empty() {
        "Mozilla/5.0".to_owned()
    } else {
        route_ctx.user_agent.clone()
    };

    // Audit 3.5 + H-2: Skip re-querying `emby_user_group_members` when `route_ctx` already has
    // populated groups from the caller; otherwise load from cache / SQLite once.
    let existing_groups = route_ctx.group_ids();
    let effective_ctx = if !existing_groups.is_empty() || route_ctx.emby_user_id.trim().is_empty() {
        route_ctx.clone()
    } else {
        let db_group_ids = fetch_emby_user_group_ids(state, &route_ctx.emby_user_id).await;
        if db_group_ids.is_empty() {
            route_ctx.clone()
        } else {
            route_ctx.with_groups(&db_group_ids)
        }
    };
    let all_groups = effective_ctx.group_ids();

    let is_115 = storage.is_empty()
        || storage.eq_ignore_ascii_case("115")
        || storage.eq_ignore_ascii_case("115open")
        || storage.eq_ignore_ascii_case("dual115");

    // P0 #15 + H-2: Read cached atomic binding generation (updated on reconcile) instead of
    // querying SQLite on every 302 request.
    let binding_gen = if is_115 && !path.is_empty() {
        state.cached_binding_generation().await
    } else {
        1
    };

    // 1. Direct 115 pool resolution via Stage 1 `resolve_download_with_groups` (multi-group V2 routing).
    // D1-P1-6: Guard with `is_115` so non-115 storage requests carrying a `pick_code` parameter
    // are NEVER misrouted to `pool115`.
    let mut resolved_pc = if is_115 {
        pick_code.filter(|s| !s.trim().is_empty())
    } else {
        None
    };
    if resolved_pc.is_none() && is_115 && !path.is_empty() {
        let normalized = hexgate_core::normalize_cloud_path(path);
        if let Some(pc) = state
            .get_pickcode_by_path_cached(&normalized, binding_gen)
            .await
        {
            resolved_pc = Some(pc);
        }
    }

    if is_115 && let Some(pc) = resolved_pc {
        let req = StreamRequest {
            path: path.to_owned(),
            pick_code: Some(pc.clone()),
            user_agent: user_agent.clone(),
            client_ip: client_ip.clone(),
            force_refresh,
        };
        match state
            .pool115
            .resolve_download_with_groups_and_priority(
                &req,
                &effective_ctx,
                &all_groups,
                force_refresh,
                priority,
            )
            .await
        {
            Ok(res) => return Ok(res),
            Err(hexgate_core::HexError::NotFound(orig_msg)) => {
                // Phase 3 self-heal: if a stale pick_code returns 404 from 115, recover the
                // cloud path from `remote_file_cache` (or the request path), re-resolve by path,
                // and refresh `path_pickcodes` so subsequent plays succeed immediately.
                let fallback_path = if !path.trim().is_empty() {
                    Some(path.trim().to_owned())
                } else {
                    state
                        .store
                        .get_remote_file_by_pick_code(&pc)
                        .await
                        .ok()
                        .flatten()
                        .map(|row| row.path)
                        .filter(|p| !p.trim().is_empty())
                };
                if let Some(raw_fallback) = fallback_path
                    && state.pool115.has_any_driver()
                {
                    let normalized = hexgate_core::normalize_cloud_path(&raw_fallback);
                    let heal_req = StreamRequest {
                        path: normalized.clone(),
                        pick_code: None,
                        user_agent,
                        client_ip,
                        force_refresh: true,
                    };
                    if let Ok((res, maybe_file)) = state
                        .pool115
                        .resolve_path_stream_with_context_and_priority(
                            &heal_req,
                            &effective_ctx,
                            priority,
                        )
                        .await
                    {
                        let fresh_pc = maybe_file
                            .as_ref()
                            .map(|f| f.pick_code.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(res.pick_code.as_str());
                        if !fresh_pc.is_empty() {
                            state.put_path_pickcode_cache(
                                normalized.clone(),
                                fresh_pc.to_owned(),
                                binding_gen,
                            );
                            let _ = state
                                .store
                                .upsert_path_pickcodes_batch(
                                    &[(normalized.clone(), fresh_pc.to_owned())],
                                    binding_gen,
                                )
                                .await;
                            tracing::info!(
                                old_pick_code = %pc,
                                new_pick_code = %fresh_pc,
                                remote_path = %normalized,
                                "self-healed stale 115 pick_code via remote_file_cache path lookup"
                            );
                        }
                        return Ok(res);
                    }
                }
                return Err((StatusCode::NOT_FOUND, orig_msg));
            }
            Err(hexgate_core::HexError::RateLimited(msg)) => {
                return Err((StatusCode::TOO_MANY_REQUESTS, msg));
            }
            Err(e) => return Err((StatusCode::BAD_GATEWAY, e.to_string())),
        }
    }

    // 1b. Cold 115 path miss: use `Pool115::resolve_path_stream_with_context` with full multi-group ctx
    //     (supports both Cookie drivers and Open115-only configs via `has_any_driver()`).
    //     If `pool115` has no drivers, fall through to step 2 so custom/registered `"115"` VFS drivers still work.
    if is_115 && !path.is_empty() && state.pool115.has_any_driver() {
        let normalized = hexgate_core::normalize_cloud_path(path);
        let req = StreamRequest {
            path: normalized.clone(),
            pick_code: None,
            user_agent,
            client_ip,
            force_refresh,
        };
        return match state
            .pool115
            .resolve_path_stream_with_context_and_priority(&req, &effective_ctx, priority)
            .await
        {
            Ok((res, maybe_file)) => {
                let pc_to_cache = maybe_file
                    .as_ref()
                    .map(|f| f.pick_code.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(res.pick_code.as_str());
                if !pc_to_cache.is_empty() {
                    state.put_path_pickcode_cache(
                        normalized.clone(),
                        pc_to_cache.to_owned(),
                        binding_gen,
                    );
                    let _ = state
                        .store
                        .upsert_path_pickcodes_batch(
                            &[(normalized, pc_to_cache.to_owned())],
                            binding_gen,
                        )
                        .await;
                }
                Ok(res)
            }
            Err(hexgate_core::HexError::NotFound(msg)) => Err((StatusCode::NOT_FOUND, msg)),
            Err(hexgate_core::HexError::RateLimited(msg)) => {
                Err((StatusCode::TOO_MANY_REQUESTS, msg))
            }
            Err(e) => Err((StatusCode::BAD_GATEWAY, e.to_string())),
        };
    }

    // 2. Non-115 registered VFS driver (123pan, alipan, cloud189, guangyapan, openlist, webdav, local)
    //    with Audit 5.7 & 4.11: HostPolicyRegistry user routing + URL cache + singleflight + permit!
    let selected_storage = select_non115_storage_name(state, storage, &effective_ctx.emby_user_id);
    let driver_name = selected_storage.as_str();
    let normalized = normalize_storage_stream_path(path);
    let ua_key = user_agent.trim();
    let cache_key = format!("{driver_name}|{normalized}|{ua_key}");

    if !force_refresh && let Some(hit) = lookup_non115_cache(state, &cache_key, driver_name) {
        return Ok(hit);
    }

    let sf_key = if force_refresh {
        format!("{cache_key}|refresh")
    } else {
        cache_key.clone()
    };

    // Singleflight deduplication via `state.non115_inflight`
    let _inflight_guard = {
        let mut acquired_guard: Option<Non115InflightGuard> = None;
        for wait_round in 0..2 {
            if !force_refresh && let Some(hit) = lookup_non115_cache(state, &cache_key, driver_name)
            {
                return Ok(hit);
            }
            let existing_notify = match state.non115_inflight.entry(sf_key.clone()) {
                dashmap::mapref::entry::Entry::Occupied(occ) => Some(occ.get().clone()),
                dashmap::mapref::entry::Entry::Vacant(vac) => {
                    let notify = Arc::new(tokio::sync::Notify::new());
                    vac.insert(notify.clone());
                    acquired_guard = Some(Non115InflightGuard {
                        map: state.non115_inflight.clone(),
                        key: sf_key.clone(),
                        notify,
                    });
                    None
                }
            };
            if let Some(notify) = existing_notify {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                // Check cache once more after registering waiter in case leader finished concurrently
                if !force_refresh
                    && let Some(hit) = lookup_non115_cache(state, &cache_key, driver_name)
                {
                    return Ok(hit);
                }
                // D1-P2-1: Verify the leader is still the active entry in `non115_inflight` AFTER
                // `enable()`. If the leader already removed itself (e.g. finished/failed before
                // we registered), immediately retry instead of stalling for 30s on `notified`!
                let still_inflight = state
                    .non115_inflight
                    .get(&sf_key)
                    .is_some_and(|cur| Arc::ptr_eq(cur.value(), &notify));
                if !still_inflight {
                    if let Some(hit) = lookup_non115_cache(state, &cache_key, driver_name) {
                        return Ok(hit);
                    }
                    if wait_round == 1 {
                        break;
                    }
                    continue;
                }
                let _ = tokio::time::timeout(Duration::from_secs(30), notified).await;
                if let Some(hit) = lookup_non115_cache(state, &cache_key, driver_name) {
                    return Ok(hit);
                }
                if wait_round == 1 {
                    break;
                }
            } else {
                break;
            }
        }
        acquired_guard
    };

    let driver = state.drivers.get(driver_name).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            format!("storage driver not found: {driver_name}"),
        )
    })?;

    // Enforce HostPolicyRegistry per-storage QPS pacing & max_concurrency semaphore
    let _policy_permit = state
        .services
        .filemanager
        .host_policies()
        .acquire_permit(driver_name)
        .await
        .map_err(|e| match e {
            hexgate_core::HexError::RateLimited(msg) => (StatusCode::TOO_MANY_REQUESTS, msg),
            other => (StatusCode::BAD_GATEWAY, other.to_string()),
        })?;

    let (dl, resolved_file_name, resolved_pick_code) = if normalized.starts_with("id:") {
        // Go parity (`redir302_storage.go`): direct `id:<fileId>` reference bypasses path walking
        // and directory listing completely, calling `resolve_download` directly.
        let dl = driver
            .resolve_download(&normalized, &user_agent)
            .await
            .map_err(|e| match e {
                hexgate_core::HexError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
                hexgate_core::HexError::RateLimited(msg) => (StatusCode::TOO_MANY_REQUESTS, msg),
                other => (StatusCode::BAD_GATEWAY, other.to_string()),
            })?;
        let fname = dl.file_name.clone();
        let pc = if dl.pick_code.is_empty() {
            normalized.clone()
        } else {
            dl.pick_code.clone()
        };
        (dl, fname, pc)
    } else {
        // Fast path first: stat/walk direct path via `get_dir_by_path` (avoids wasteful full
        // `list_dir` pagination on OpenList, WebDAV, Local, and cached cloud paths). Only fall
        // back to parent search/listing if direct lookup fails or returns a directory.
        let direct_file = match driver.get_dir_by_path(&normalized).await {
            Ok(f) if !f.is_dir => Some(f),
            _ => None,
        };
        let file = match direct_file {
            Some(found) => found,
            None => {
                let trimmed = normalized.trim_end_matches('/');
                let resolved_via_parent = if let Some((parent_raw, file_name)) =
                    trimmed.rsplit_once('/')
                    && !file_name.is_empty()
                {
                    let parent_path = if parent_raw.is_empty() {
                        "/"
                    } else {
                        parent_raw
                    };
                    if let Ok(parent_dir) = driver.get_dir_by_path(parent_path).await {
                        if let Ok(Some(found)) =
                            driver.search_file_in_dir(&parent_dir.id, file_name).await
                            && !found.is_dir
                        {
                            Some(found)
                        } else if let Ok(entries) = driver.list_dir(&parent_dir.id).await {
                            let mut ci_match = None;
                            let mut exact = None;
                            for entry in entries {
                                if entry.is_dir {
                                    continue;
                                }
                                if entry.name == file_name {
                                    exact = Some(entry);
                                    break;
                                }
                                if ci_match.is_none() && entry.name.eq_ignore_ascii_case(file_name)
                                {
                                    ci_match = Some(entry);
                                }
                            }
                            exact.or(ci_match)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                match resolved_via_parent {
                    Some(found) => found,
                    None => {
                        return Err((
                            StatusCode::NOT_FOUND,
                            format!("storage file not found: {normalized}"),
                        ));
                    }
                }
            }
        };

        let target_key = if file.pick_code.is_empty() {
            file.id.as_str()
        } else {
            file.pick_code.as_str()
        };
        let dl = driver
            .resolve_download(target_key, &user_agent)
            .await
            .map_err(|e| match e {
                hexgate_core::HexError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
                hexgate_core::HexError::RateLimited(msg) => (StatusCode::TOO_MANY_REQUESTS, msg),
                other => (StatusCode::BAD_GATEWAY, other.to_string()),
            })?;
        let fname = if dl.file_name.is_empty() {
            file.name
        } else {
            dl.file_name.clone()
        };
        (dl, fname, file.pick_code)
    };

    let resolution = StreamResolution {
        url: dl.url,
        file_name: resolved_file_name,
        pick_code: resolved_pick_code,
        account_name: driver.account_name().to_owned(),
        driver_type: driver.kind().as_str().to_owned(),
        cache_hit: false,
        trace: format!("driver:{driver_name}"),
        headers: dl.headers,
    };

    // Populate non-115 URL cache BEFORE releasing singleflight guard so waiting followers hit cache!
    let cache_ttl = state
        .services
        .filemanager
        .host_policies()
        .cache_ttl_for(driver_name, NON115_URL_CACHE_DEFAULT_TTL);
    insert_non115_cache(state, cache_key, resolution.clone(), cache_ttl);

    Ok(resolution)
}

fn build_302_response(res: &StreamResolution) -> Response {
    let mut resp = StatusCode::FOUND.into_response();
    if let Ok(loc) = HeaderValue::from_str(&res.url) {
        resp.headers_mut().insert(LOCATION, loc);
    }
    resp.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache"),
    );
    resp.headers_mut()
        .insert(VARY, HeaderValue::from_static("User-Agent"));
    if !res.file_name.is_empty()
        && let Ok(cd) = HeaderValue::from_str(&build_content_disposition(&res.file_name))
    {
        resp.headers_mut().insert(CONTENT_DISPOSITION, cd);
    }
    if let Ok(trace) = HeaderValue::from_str(&res.trace) {
        resp.headers_mut().insert("x-hexgate-trace", trace);
    }
    resp.headers_mut().insert(
        "x-hexgate-cache",
        HeaderValue::from_static(if res.cache_hit { "HIT" } else { "MISS" }),
    );
    resp
}

fn log_redirect(
    state: &AppState,
    method: &str,
    url: &str,
    client_ip: &str,
    start: Instant,
    res: &Result<StreamResolution, (StatusCode, String)>,
) {
    let duration_ms = start.elapsed().as_millis() as i64;
    let (status_code, is_success, driver_type, account_name, error_msg) = match res {
        Ok(ok) => (
            302,
            true,
            ok.driver_type.clone(),
            ok.account_name.clone(),
            String::new(),
        ),
        Err((code, msg)) => (
            code.as_u16() as i64,
            false,
            "unknown".into(),
            String::new(),
            msg.clone(),
        ),
    };
    state.logs.log_api(ApiRequestLogEntry {
        event_type: "redirect_302".into(),
        category: "playback".into(),
        method: method.into(),
        url: url.into(),
        status_code,
        driver_type,
        account_name,
        duration_ms,
        is_success,
        error_msg,
        request_size: 0,
        response_size: 0,
        client_ip: client_ip.into(),
        extra: String::new(),
    });
}

fn rejection_to_response(rej: PlaybackAuthRejection) -> Response {
    match rej {
        PlaybackAuthRejection::Unauthorized(msg) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": msg, "code": "unauthorized" })),
        )
            .into_response(),
        PlaybackAuthRejection::Forbidden(msg) => (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": msg, "code": "forbidden" })),
        )
            .into_response(),
        PlaybackAuthRejection::Expired {
            user_id,
            user_name,
            reason,
        } => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "账号已到期，禁止播放",
                "code": "expired",
                "user_id": user_id,
                "user_name": user_name,
                "reason": reason,
            })),
        )
            .into_response(),
        PlaybackAuthRejection::Banned {
            user_id,
            user_name,
            reason,
        } => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "账号已被禁用，禁止播放",
                "code": "banned",
                "user_id": user_id,
                "user_name": user_name,
                "reason": reason,
            })),
        )
            .into_response(),
    }
}

/// Shared expired/banned stream responder: always serves the local Range-capable
/// `expired_notice.mp4` video directly (never redirects to cloud 115 storage).
pub(crate) async fn expired_notice_stream_response(
    state: AppState,
    method: Method,
    headers: HeaderMap,
    _client_ip: &str,
    _peer_ip: Option<IpAddr>,
) -> Response {
    serve_expired_notice(State(state), method, headers).await
}

/// Convert a playback auth rejection on streaming endpoints (`/strm/api/302`, `/d/*`) into either
/// the local Range-capable `expired_notice.mp4` video (for expired/banned users when enabled) or 401/403 JSON.
async fn stream_rejection_to_response(
    state: AppState,
    method: Method,
    headers: HeaderMap,
    peer_ip: Option<IpAddr>,
    rej: PlaybackAuthRejection,
) -> Response {
    match rej {
        PlaybackAuthRejection::Expired { .. } | PlaybackAuthRejection::Banned { .. }
            if is_expired_notice_enabled(&state) =>
        {
            expired_notice_stream_response(state, method, headers, "", peer_ip).await
        }
        other => rejection_to_response(other),
    }
}

/// Locate an optional custom `expired_notice.mp4` override file on disk.
/// When absent, `serve_expired_notice` transparently falls back to `EMBEDDED_EXPIRED_NOTICE_MP4`.
pub fn find_expired_notice_video(state: &AppState) -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("HEXGATE_EXPIRED_NOTICE_MP4") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [
        state.data_dir().join("expired_notice.mp4"),
        PathBuf::from("plugins/expired_notice.mp4"),
        PathBuf::from("../plugins/expired_notice.mp4"),
        PathBuf::from("../../plugins/expired_notice.mp4"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedByteRange {
    Range(u64, u64),
    Unsatisfiable,
    Ignore,
}

fn parse_single_byte_range(header_val: &str, total: u64) -> ParsedByteRange {
    let trimmed = header_val.trim();
    let Some(spec) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return ParsedByteRange::Ignore;
    };
    let first = spec.split(',').next().unwrap_or("").trim();
    let Some((start_s, end_s)) = first.split_once('-') else {
        return ParsedByteRange::Ignore;
    };
    if total == 0 {
        return ParsedByteRange::Unsatisfiable;
    }
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        // Suffix range: bytes=-N
        let Ok(suffix) = end_s.parse::<u64>() else {
            return ParsedByteRange::Ignore;
        };
        if suffix == 0 {
            return ParsedByteRange::Unsatisfiable;
        }
        let start = total.saturating_sub(suffix);
        return ParsedByteRange::Range(start, total - 1);
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return ParsedByteRange::Ignore;
    };
    if start >= total {
        return ParsedByteRange::Unsatisfiable;
    }
    if end_s.is_empty() {
        return ParsedByteRange::Range(start, total - 1);
    }
    let Ok(end) = end_s.parse::<u64>() else {
        return ParsedByteRange::Ignore;
    };
    if end < start {
        return ParsedByteRange::Unsatisfiable;
    }
    ParsedByteRange::Range(start, end.min(total - 1))
}

/// Serve `/hexgate/expired-notice.mp4` with full HTTP `Range`/`206 Partial Content`, `200 OK`,
/// and `HEAD` support (critical for Apple TV / iOS / Infuse). Falls back to the compiled-in
/// `EMBEDDED_EXPIRED_NOTICE_MP4` whenever no disk override file exists.
pub async fn serve_expired_notice(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let bytes: Bytes = if let Some(path) = find_expired_notice_video(&state) {
        match tokio::fs::read(&path).await {
            Ok(v) if !v.is_empty() => Bytes::from(v),
            _ => Bytes::from_static(EMBEDDED_EXPIRED_NOTICE_MP4),
        }
    } else {
        Bytes::from_static(EMBEDDED_EXPIRED_NOTICE_MP4)
    };

    let total = bytes.len() as u64;
    let range_res = headers
        .get(RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|raw| parse_single_byte_range(raw, total))
        .unwrap_or(ParsedByteRange::Ignore);

    match range_res {
        ParsedByteRange::Unsatisfiable => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_RANGE, format!("bytes */{total}"))
            .header(ACCEPT_RANGES, "bytes")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response()),
        ParsedByteRange::Range(start, end) => {
            let slice_len = end - start + 1;
            let resp = Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(CONTENT_TYPE, "video/mp4")
                .header(ACCEPT_RANGES, "bytes")
                .header(CACHE_CONTROL, "no-store")
                .header(
                    CONTENT_DISPOSITION,
                    build_content_disposition("账号过期提示.mp4"),
                )
                .header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                .header(CONTENT_LENGTH, slice_len.to_string());
            if method == Method::HEAD {
                resp.body(Body::empty())
            } else {
                resp.body(Body::from(bytes.slice(start as usize..=(end as usize))))
            }
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        ParsedByteRange::Ignore => {
            let resp = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "video/mp4")
                .header(ACCEPT_RANGES, "bytes")
                .header(CACHE_CONTROL, "no-store")
                .header(
                    CONTENT_DISPOSITION,
                    build_content_disposition("账号过期提示.mp4"),
                )
                .header(CONTENT_LENGTH, total.to_string());
            if method == Method::HEAD {
                resp.body(Body::empty())
            } else {
                resp.body(Body::from(bytes))
            }
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

/// Unified resolve + lease + read-slot + 302-or-StreamModeProxy responder shared by `redirect302` and `emby_proxy`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_resolved_playback(
    state: &AppState,
    storage: &str,
    path: &str,
    pick_code: Option<String>,
    method: &Method,
    headers: &HeaderMap,
    client_ip: &str,
    identity: &PlaybackAuthIdentity,
    explicit_force_refresh: bool,
    log_url: &str,
) -> Response {
    let start = Instant::now();
    let user_agent = extract_user_agent(headers);
    let source_key = compute_source_key(storage, path, pick_code.as_deref());
    let range_header = headers
        .get(RANGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let has_lease =
        state
            .services
            .playbackstate
            .has_lease_for_source(&source_key, client_ip, &user_agent);
    let auto_refresh = !has_lease
        && state.services.playbackstate.should_force_refresh_playback(
            client_ip,
            &source_key,
            &user_agent,
            method.as_str(),
            range_header,
        );
    let force_refresh = explicit_force_refresh || auto_refresh;

    let user_groups = fetch_emby_user_group_ids(state, &identity.emby_user_id).await;
    let route_ctx = PlaybackRouteContext {
        emby_user_id: identity.emby_user_id.clone(),
        emby_user_name: identity.emby_user_name.clone(),
        emby_group_id: identity.emby_group_id.clone(),
        client_ip: client_ip.to_owned(),
        user_agent: user_agent.clone(),
    }
    .with_groups(&user_groups);

    let result = resolve_source_with_context(
        state,
        storage,
        path,
        pick_code.clone(),
        &route_ctx,
        force_refresh,
    )
    .await;

    log_redirect(state, method.as_str(), log_url, client_ip, start, &result);

    let res = match result {
        Ok(res) => res,
        Err((status, msg)) => return (status, Json(json!({ "error": msg }))).into_response(),
    };

    let lease_account = if !res.account_name.trim().is_empty() {
        res.account_name.as_str()
    } else {
        res.driver_type.as_str()
    };

    let stream_slot_key = format!("{source_key}|{client_ip}|{user_agent}");
    if !state
        .read_slot_guard
        .acquire(lease_account, &stream_slot_key)
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({ "error": "concurrent playback read slots exhausted for storage account" }),
            ),
        )
            .into_response();
    }

    // Refresh 8-second active playback lease
    state.services.playbackstate.mark_default_lease(
        lease_account,
        &source_key,
        client_ip,
        &user_agent,
    );

    // P1 #5.1: Record 5-dimension deduplicated daily playback stats (skipping HEAD probes & direct Emby ffprobe).
    if *method != Method::HEAD && identity.method != "direct_emby_server" {
        let stat_store = state.store.clone();
        let stat_ev = PlaybackStatEvent {
            at: None,
            source: if identity.method == "emby_proxy" {
                "emby_proxy".into()
            } else {
                "redirect302".into()
            },
            session_id: String::new(),
            user_id: identity.emby_user_id.clone(),
            item_id: String::new(),
            media_key: source_key.clone(),
            client_ip: client_ip.to_owned(),
            ttl_seconds: None,
        };
        tokio::spawn(async move {
            let _ = stat_store.record_playback_stat(&stat_ev).await;
        });
    }

    state.emit_topic_event(
        "playback",
        json!({
            "pick_code": res.pick_code,
            "account": res.account_name,
            "driver": res.driver_type,
            "cache_hit": res.cache_hit,
            "emby_user_id": identity.emby_user_id,
        }),
    );

    if res.url.starts_with("file://") {
        return serve_local_file_stream(&res.url, &res.file_name, method, headers).await;
    }

    if should_proxy_stream(state, storage, &res, &user_agent) {
        let st_clone = state.clone();
        let storage_owned = storage.to_owned();
        let path_owned = path.to_owned();
        let pc_owned = pick_code;
        let ctx_owned = route_ctx;
        let refresh = move || {
            let st = st_clone.clone();
            let stor = storage_owned.clone();
            let p = path_owned.clone();
            let pc = pc_owned.clone();
            let ctx = ctx_owned.clone();
            async move {
                resolve_source_with_context(&st, &stor, &p, pc, &ctx, true)
                    .await
                    .ok()
            }
        };
        stream_proxy_response(state, storage, method, headers, &res, Some(refresh)).await
    } else {
        build_302_response(&res)
    }
}

/// Parsed in-process Hexgate playback target extracted from a Lux `.strm` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedPlaybackTarget {
    pub storage: String,
    pub path: String,
    pub pick_code: Option<String>,
    pub force_refresh: bool,
    pub log_url: String,
}

fn host_matches_embedded(host: &str, system_host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return true;
    }
    let trimmed_sys = system_host.trim();
    if trimmed_sys.is_empty() {
        return false;
    }
    if let Ok(parsed) = Url::parse(trimmed_sys)
        && let Some(sys_host) = parsed.host_str()
    {
        return sys_host.eq_ignore_ascii_case(&lower);
    }
    if let Ok(parsed) = Url::parse(&format!("http://{trimmed_sys}"))
        && let Some(sys_host) = parsed.host_str()
    {
        return sys_host.eq_ignore_ascii_case(&lower);
    }
    false
}

fn query_force_refresh(query: Option<&str>) -> bool {
    let Some(q) = query else {
        return false;
    };
    let Ok(dummy) = Url::parse(&format!("http://localhost/?{q}")) else {
        return false;
    };
    dummy.query_pairs().any(|(k, v)| {
        matches!(k.as_ref(), "force_refresh" | "refresh")
            && matches!(v.as_ref(), "1" | "true" | "TRUE" | "yes")
    })
}

fn parse_embedded_route_path(path: &str, query: Option<&str>) -> Option<EmbeddedPlaybackTarget> {
    if let Some(rest) = path.strip_prefix("/d/pickcode/") {
        let pick_code = rest.split('/').next().unwrap_or("").trim();
        if pick_code.is_empty() {
            return None;
        }
        let decoded = urlencoding::decode(pick_code)
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| pick_code.to_owned());
        return Some(EmbeddedPlaybackTarget {
            storage: "115".to_owned(),
            path: String::new(),
            pick_code: Some(decoded.clone()),
            force_refresh: query_force_refresh(query),
            log_url: format!("/d/pickcode/{decoded}"),
        });
    }
    if let Some(rest) = path.strip_prefix("/d/") {
        let (raw_storage, raw_path) = rest.split_once('/')?;
        let storage = urlencoding::decode(raw_storage)
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| raw_storage.to_owned());
        let decoded_path = urlencoding::decode(raw_path)
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| raw_path.to_owned());
        if storage.trim().is_empty() || decoded_path.trim().is_empty() {
            return None;
        }
        return Some(EmbeddedPlaybackTarget {
            storage: storage.clone(),
            path: decoded_path.clone(),
            pick_code: None,
            force_refresh: query_force_refresh(query),
            log_url: format!("/d/{storage}/{decoded_path}"),
        });
    }
    if path == "/strm/api/302" {
        let mut storage = "115".to_owned();
        let mut target_path = String::new();
        let mut pick_code: Option<String> = None;
        let mut force_refresh = false;
        if let Some(q) = query
            && let Ok(dummy) = Url::parse(&format!("http://localhost/?{q}"))
        {
            for (k, v) in dummy.query_pairs() {
                match k.as_ref() {
                    "storage" if !v.trim().is_empty() => storage = v.trim().to_owned(),
                    "path" => target_path = v.trim().to_owned(),
                    "pick_code" | "pickcode" if !v.trim().is_empty() => {
                        pick_code = Some(v.trim().to_owned())
                    }
                    "force_refresh" | "refresh" => {
                        force_refresh = matches!(v.as_ref(), "1" | "true" | "TRUE" | "yes");
                    }
                    _ => {}
                }
            }
        }
        if target_path.is_empty() && pick_code.is_none() {
            return None;
        }
        return Some(EmbeddedPlaybackTarget {
            storage,
            path: target_path.clone(),
            pick_code,
            force_refresh,
            log_url: format!("/strm/api/302?path={target_path}"),
        });
    }
    None
}

fn strip_embedded_scheme(value: &str) -> Option<&str> {
    for prefix in ["lux://", "hexgate://"] {
        if value
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return Some(&value[prefix.len()..]);
        }
    }
    None
}

/// Parses a Lux `.strm` target URL into an in-process Hexgate 302 playback target if it points to
/// the embedded Hexgate engine (`lux://...`, legacy `hexgate://...`, root-relative `/d/...` or
/// `/strm/api/302`, or a loopback / same-`system.host` HTTP(S) URL targeting `/d/...` or
/// `/strm/api/302`).
pub fn parse_embedded_playback_target(
    raw_url: &str,
    system_host: &str,
) -> Option<EmbeddedPlaybackTarget> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = strip_embedded_scheme(trimmed) {
        let (path_part, query_part) = rest
            .split_once('?')
            .map_or((rest, None), |(p, q)| (p, Some(q)));
        let normalized = if path_part.starts_with("pickcode/") {
            format!("/d/{path_part}")
        } else if path_part.starts_with("d/") || path_part.starts_with("strm/") {
            format!("/{path_part}")
        } else {
            return None;
        };
        return parse_embedded_route_path(&normalized, query_part);
    }

    if trimmed.starts_with('/') {
        let (path_part, query_part) = trimmed
            .split_once('?')
            .map_or((trimmed, None), |(p, q)| (p, Some(q)));
        return parse_embedded_route_path(path_part, query_part);
    }

    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if !host_matches_embedded(host, system_host) {
        return None;
    }
    parse_embedded_route_path(parsed.path(), parsed.query())
}

/// Context supplied by Lux when resolving an embedded `.strm` target in-process.
#[derive(Debug, Clone, Default)]
pub struct EmbeddedPlaybackContext {
    /// Client IP already resolved by Lux's trusted-proxy ACL resolver (never re-parsed from raw XFF).
    pub effective_ip: String,
    pub user_id: String,
    pub user_name: String,
    pub is_admin: bool,
    pub is_disabled: bool,
    pub emby_group_id: String,
}

/// Direct cloud download URL + required HTTP headers resolved in-process for Lux's pure-Rust
/// container probe (bypasses playback stats, device read slots, and external HTTP round-trips).
#[derive(Debug, Clone)]
pub struct ResolvedProbeTarget {
    pub url: String,
    pub headers: HashMap<String, String>,
    pub file_name: String,
    pub pick_code: String,
    pub driver_type: String,
}

/// Resolves an embedded Hexgate `.strm` target (`hexgate://...`, `/d/...`, `/strm/api/302`, or
/// matching host) directly into a cloud URL + headers for read-only container probing without
/// emitting playback redirect logs or consuming user device read slots.
pub async fn resolve_direct_url_for_probe(
    state: &AppState,
    raw_url: &str,
    user_agent: &str,
) -> Option<Result<ResolvedProbeTarget, String>> {
    let system_host = state.config.read().system.host.clone();
    let target = parse_embedded_playback_target(raw_url, &system_host)?;
    let route_ctx = PlaybackRouteContext {
        emby_user_id: String::new(),
        emby_user_name: "lux-probe".to_owned(),
        emby_group_id: String::new(),
        client_ip: "127.0.0.1".to_owned(),
        user_agent: if user_agent.trim().is_empty() {
            "Mozilla/5.0".to_owned()
        } else {
            user_agent.trim().to_owned()
        },
    };
    Some(
        resolve_source_with_context_and_priority(
            state,
            &target.storage,
            &target.path,
            target.pick_code,
            &route_ctx,
            target.force_refresh,
            RequestPriority::Background,
        )
        .await
        .map(|res| ResolvedProbeTarget {
            url: res.url,
            headers: res.headers,
            file_name: res.file_name,
            pick_code: res.pick_code,
            driver_type: res.driver_type,
        })
        .map_err(|(code, msg)| format!("hexgate resolve failed ({code}): {msg}")),
    )
}

/// Preheats a Hexgate-managed `.strm` target into the 115 / non-115 direct URL cache without
/// touching user playback counters or read slots. Returns `true` when resolution succeeded.
pub async fn preheat_strm_target(
    state: &AppState,
    raw_url: &str,
    user_id: &str,
    user_agent: &str,
    client_ip: &str,
) -> bool {
    let system_host = state.config.read().system.host.clone();
    let Some(target) = parse_embedded_playback_target(raw_url, &system_host) else {
        return false;
    };
    let route_ctx = PlaybackRouteContext {
        emby_user_id: user_id.trim().to_owned(),
        emby_user_name: String::new(),
        emby_group_id: String::new(),
        client_ip: if client_ip.trim().is_empty() {
            "127.0.0.1".to_owned()
        } else {
            client_ip.trim().to_owned()
        },
        user_agent: if user_agent.trim().is_empty() {
            "Mozilla/5.0".to_owned()
        } else {
            user_agent.trim().to_owned()
        },
    };
    resolve_source_with_context_and_priority(
        state,
        &target.storage,
        &target.path,
        target.pick_code,
        &route_ctx,
        false,
        RequestPriority::Background,
    )
    .await
    .is_ok()
}

/// Evicts any cached direct download URL for a Hexgate-managed `.strm` target (used when a
/// playback attempt aborts within seconds or when a `.strm` item is deleted).
pub fn evict_strm_target_direct_cache(state: &AppState, raw_url: &str) {
    let system_host = state.config.read().system.host.clone();
    let Some(target) = parse_embedded_playback_target(raw_url, &system_host) else {
        return;
    };
    let is_115 = target.storage.is_empty()
        || target.storage.eq_ignore_ascii_case("115")
        || target.storage.eq_ignore_ascii_case("115open")
        || target.storage.eq_ignore_ascii_case("dual115");
    if is_115 {
        if let Some(pc) = target.pick_code.as_deref().filter(|s| !s.trim().is_empty()) {
            state.pool115.evict_direct_cache_by_pickcode(pc);
        }
    } else if !target.storage.is_empty() {
        state.evict_non115_url_cache(Some(&target.storage));
    }
}

/// Resolves a Lux `.strm` target directly in-process via Hexgate's 302 / streaming-proxy engine
/// using Lux's already-validated client IP and user context.
pub async fn resolve_embedded_strm_response_with_context(
    state: &AppState,
    raw_url: &str,
    method: &Method,
    headers: &HeaderMap,
    ctx: &EmbeddedPlaybackContext,
) -> Option<Response> {
    let system_host = state.config.read().system.host.clone();
    let target = parse_embedded_playback_target(raw_url, &system_host)?;

    // Unified grace / disabled / group-routing enforcement for embedded Lux playback: serve
    // Range-capable `expired-notice.mp4` when enabled, or 403 JSON when disabled.
    let mut resolved_user_name = ctx.user_name.clone();
    let mut resolved_group_id = ctx.emby_group_id.clone();
    if !ctx.is_admin {
        let mut blocked_reason: Option<PlaybackAuthRejection> = if ctx.is_disabled {
            Some(PlaybackAuthRejection::Banned {
                user_id: ctx.user_id.clone(),
                user_name: ctx.user_name.clone(),
                reason: "account_disabled".to_owned(),
            })
        } else {
            None
        };

        if blocked_reason.is_none() && !ctx.user_id.trim().is_empty() {
            let (access_status, access_groups) =
                crate::auth::check_emby_user_playback_access_with_groups(state, &ctx.user_id).await;
            match access_status {
                crate::auth::EmbyUserAccessStatus::Allowed {
                    user_name,
                    group_id,
                    ..
                } => {
                    if !user_name.trim().is_empty() {
                        resolved_user_name = user_name;
                    }
                    if !access_groups.is_empty() {
                        resolved_group_id = access_groups.join(",");
                    } else if !group_id.trim().is_empty() {
                        resolved_group_id = group_id;
                    }
                }
                crate::auth::EmbyUserAccessStatus::Expired {
                    user_id,
                    user_name,
                    reason,
                } => {
                    blocked_reason = Some(PlaybackAuthRejection::Expired {
                        user_id,
                        user_name,
                        reason,
                    });
                }
                crate::auth::EmbyUserAccessStatus::Banned {
                    user_id,
                    user_name,
                    reason,
                } => {
                    blocked_reason = Some(PlaybackAuthRejection::Banned {
                        user_id,
                        user_name,
                        reason,
                    });
                }
            }
        }

        if let Some(rej) = blocked_reason {
            return Some(
                stream_rejection_to_response(
                    state.clone(),
                    method.clone(),
                    headers.clone(),
                    ctx.effective_ip.parse::<IpAddr>().ok(),
                    rej,
                )
                .await,
            );
        }
    }

    let effective_ip = if ctx.effective_ip.trim().is_empty() {
        "127.0.0.1".to_owned()
    } else {
        ctx.effective_ip.trim().to_owned()
    };
    let identity = PlaybackAuthIdentity {
        method: "lux-embedded".to_owned(),
        emby_user_id: ctx.user_id.clone(),
        emby_user_name: resolved_user_name,
        emby_group_id: resolved_group_id,
        normalized_path: None,
    };
    Some(
        serve_resolved_playback(
            state,
            &target.storage,
            &target.path,
            target.pick_code,
            method,
            headers,
            &effective_ip,
            &identity,
            target.force_refresh,
            &target.log_url,
        )
        .await,
    )
}

/// Resolves a Lux `.strm` target directly in-process via Hexgate's 302 / streaming-proxy engine
/// when `raw_url` targets the embedded Hexgate instance. Returns `None` for unrelated external
/// URLs so Lux falls back to its standard external STRM handling.
pub async fn resolve_embedded_strm_response(
    state: &AppState,
    raw_url: &str,
    method: &Method,
    headers: &HeaderMap,
    client_ip: &str,
    user_id: &str,
    user_name: &str,
) -> Option<Response> {
    let ctx = EmbeddedPlaybackContext {
        effective_ip: client_ip.trim().to_owned(),
        user_id: user_id.to_owned(),
        user_name: user_name.to_owned(),
        is_admin: false,
        is_disabled: false,
        emby_group_id: String::new(),
    };
    resolve_embedded_strm_response_with_context(state, raw_url, method, headers, &ctx).await
}

/// Infallible extractor for the TCP peer IP (populated when served via
/// `into_make_service_with_connect_info::<SocketAddr>()`, `None` in direct `oneshot` tests).
pub struct OptionalPeerIp(pub Option<IpAddr>);

impl<S: Send + Sync> FromRequestParts<S> for OptionalPeerIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip());
        Ok(Self(ip))
    }
}

// =============================================================================
// HTTP Route Handlers
// =============================================================================

/// `GET/HEAD /d/pickcode/{pick_code}` or `/d/pickcode/{pick_code}/{*name}`
pub async fn redirect_by_pickcode(
    State(state): State<AppState>,
    Path(pick_code): Path<String>,
    method: Method,
    uri: Uri,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    let peer_addr = peer_ip.map(|ip| SocketAddr::new(ip, 0));
    let identity = match verify_playback_auth(
        &state, &headers, &uri, peer_addr, "115", &pick_code, "",
    )
    .await
    {
        Ok(id) => id,
        Err(rej) => {
            return stream_rejection_to_response(state, method, headers, peer_ip, rej).await;
        }
    };
    let trusted = state.config.read().system.trusted_proxies.clone();
    let client_ip = extract_client_ip(peer_ip, &headers, &trusted);
    serve_resolved_playback(
        &state,
        "115",
        "",
        Some(pick_code.clone()),
        &method,
        &headers,
        &client_ip,
        &identity,
        false,
        &format!("/d/pickcode/{pick_code}"),
    )
    .await
}

pub async fn redirect_by_pickcode_with_name(
    State(state): State<AppState>,
    Path((pick_code, _name)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    peer: OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    redirect_by_pickcode(State(state), Path(pick_code), method, uri, peer, headers).await
}

/// `GET/HEAD /d/{storage}/{*path}`
pub async fn redirect_by_storage_path(
    State(state): State<AppState>,
    Path((storage, raw_path)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    let peer_addr = peer_ip.map(|ip| SocketAddr::new(ip, 0));
    let identity = match verify_playback_auth(
        &state, &headers, &uri, peer_addr, &storage, "", &raw_path,
    )
    .await
    {
        Ok(id) => id,
        Err(rej) => {
            return stream_rejection_to_response(state, method, headers, peer_ip, rej).await;
        }
    };
    let effective_path = identity.normalized_path.clone().unwrap_or(raw_path);
    let trusted = state.config.read().system.trusted_proxies.clone();
    let client_ip = extract_client_ip(peer_ip, &headers, &trusted);
    serve_resolved_playback(
        &state,
        &storage,
        &effective_path,
        None,
        &method,
        &headers,
        &client_ip,
        &identity,
        false,
        &format!("/d/{storage}/{effective_path}"),
    )
    .await
}

/// Legacy Go-compatible `GET/HEAD /strm/api/302?path=...&pick_code=...&storage=...` redirector.
pub async fn redirect_legacy_strm_302(
    State(state): State<AppState>,
    Query(q): Query<ResolveQuery>,
    method: Method,
    uri: Uri,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    let path = q.path.as_deref().unwrap_or("").trim();
    let pick_code = q
        .pick_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if path.is_empty() && pick_code.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing path or pick_code query parameter" })),
        )
            .into_response();
    }
    let storage = q.storage.as_deref().unwrap_or("115");
    let peer_addr = peer_ip.map(|ip| SocketAddr::new(ip, 0));
    let identity = match verify_playback_auth(
        &state,
        &headers,
        &uri,
        peer_addr,
        storage,
        pick_code.as_deref().unwrap_or(""),
        path,
    )
    .await
    {
        Ok(id) => id,
        Err(rej) => {
            return stream_rejection_to_response(state, method, headers, peer_ip, rej).await;
        }
    };

    let effective_path = identity
        .normalized_path
        .clone()
        .unwrap_or_else(|| path.to_owned());
    let trusted = state.config.read().system.trusted_proxies.clone();
    let client_ip = extract_client_ip(peer_ip, &headers, &trusted);
    serve_resolved_playback(
        &state,
        storage,
        &effective_path,
        pick_code,
        &method,
        &headers,
        &client_ip,
        &identity,
        q.force_refresh,
        &format!("/strm/api/302?path={effective_path}"),
    )
    .await
}

/// `GET /api/v1/resolve` and `POST /api/v1/resolve` — JSON direct-link resolution for Lux / Emby.
pub async fn resolve_json_get(
    State(state): State<AppState>,
    Query(q): Query<ResolveQuery>,
    uri: Uri,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    resolve_json_impl(state, q, uri, peer_ip, headers).await
}

pub async fn resolve_json_post(
    State(state): State<AppState>,
    uri: Uri,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
    Json(q): Json<ResolveQuery>,
) -> Response {
    resolve_json_impl(state, q, uri, peer_ip, headers).await
}

async fn resolve_json_impl(
    state: AppState,
    q: ResolveQuery,
    uri: Uri,
    peer_ip: Option<IpAddr>,
    headers: HeaderMap,
) -> Response {
    let storage = q.storage.as_deref().unwrap_or("115");
    let path = q.path.as_deref().unwrap_or("");
    let pick_code = q
        .pick_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let peer_addr = peer_ip.map(|ip| SocketAddr::new(ip, 0));

    let identity = match verify_playback_auth(
        &state,
        &headers,
        &uri,
        peer_addr,
        storage,
        pick_code.as_deref().unwrap_or(""),
        path,
    )
    .await
    {
        Ok(id) => id,
        Err(rej) => return rejection_to_response(rej),
    };

    let effective_path = identity
        .normalized_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(path);
    let trusted = state.config.read().system.trusted_proxies.clone();
    let client_ip = extract_client_ip(peer_ip, &headers, &trusted);
    let user_agent = extract_user_agent(&headers);
    let user_groups = fetch_emby_user_group_ids(&state, &identity.emby_user_id).await;
    let route_ctx = PlaybackRouteContext {
        emby_user_id: identity.emby_user_id,
        emby_user_name: identity.emby_user_name,
        emby_group_id: identity.emby_group_id,
        client_ip,
        user_agent,
    }
    .with_groups(&user_groups);

    match resolve_source_with_context(
        &state,
        storage,
        effective_path,
        pick_code,
        &route_ctx,
        q.force_refresh,
    )
    .await
    {
        Ok(res) => Json(ResolveResponse::from(res)).into_response(),
        Err((status, msg)) => (status, Json(json!({ "error": msg }))).into_response(),
    }
}

/// `GET /api/v1/hls/{pick_code}` — 115 Cloud Transcoding M3U8 variants (Zero local FFmpeg!).
pub async fn resolve_cloud_hls(
    State(state): State<AppState>,
    Path(pick_code): Path<String>,
    uri: Uri,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    headers: HeaderMap,
) -> Response {
    let peer_addr = peer_ip.map(|ip| SocketAddr::new(ip, 0));
    if let Err(rej) =
        verify_playback_auth(&state, &headers, &uri, peer_addr, "115", &pick_code, "").await
    {
        return rejection_to_response(rej);
    }

    let (cfg_snapshot, account) = {
        let cfg = state.config.read();
        let found = cfg
            .open_platform
            .accounts
            .iter()
            .find(|a| a.enabled && !a.access_token.trim().is_empty())
            .cloned();
        (cfg.clone(), found)
    };

    let Some(acc) = account else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "no enabled 115 open platform account with access_token configured" })),
        )
            .into_response();
    };

    // Reuse the shared live `Open115Client` so `DualDriver115`, `Pool115`, and HLS share one
    // `TokenState` and one `refresh_lock` (preventing concurrent single-use refresh_token races).
    let client = match state.get_or_build_open115_client(&acc, &cfg_snapshot) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    match client.video_play(&pick_code).await {
        Ok(variants) => {
            Json(json!({ "pick_code": pick_code, "variants": variants })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_spoofed_forwarded_headers_when_no_trusted_proxies_configured() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        headers.insert("x-real-ip", HeaderValue::from_static("5.6.7.8"));
        let peer: IpAddr = "203.0.113.9".parse().unwrap();

        assert_eq!(extract_client_ip(Some(peer), &headers, &[]), "203.0.113.9");
        assert_eq!(
            extract_client_ip(Some(peer), &headers, &["10.0.0.0/8".into()]),
            "203.0.113.9"
        );
    }

    #[test]
    fn honors_forwarded_headers_only_for_matching_cidr_or_ipv6_proxy() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.42, 10.0.0.2"),
        );
        let trusted = vec!["10.0.0.0/8".into(), "fc00::/7".into(), "127.0.0.1".into()];

        let v4_proxy: IpAddr = "10.24.1.5".parse().unwrap();
        assert_eq!(
            extract_client_ip(Some(v4_proxy), &headers, &trusted),
            "198.51.100.42"
        );

        let v6_proxy: IpAddr = "fd12::1".parse().unwrap();
        assert_eq!(
            extract_client_ip(Some(v6_proxy), &headers, &trusted),
            "198.51.100.42"
        );

        let exact_proxy: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(
            extract_client_ip(Some(exact_proxy), &headers, &trusted),
            "198.51.100.42"
        );
    }

    #[test]
    fn peels_xff_right_to_left_blocking_leftmost_spoof_and_supports_private_ranges() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 198.51.100.88, 172.16.0.5"),
        );
        let peer: IpAddr = "192.168.1.10".parse().unwrap();
        let trusted = vec!["private_ranges".into()];
        assert_eq!(
            extract_client_ip(Some(peer), &headers, &trusted),
            "198.51.100.88"
        );
    }

    #[test]
    fn device_read_slot_guard_shares_same_stream_and_caps_distinct_streams() {
        let guard = DeviceReadSlotGuard::new(2);
        assert!(guard.acquire("acct1", "pc1|1.1.1.1|Infuse"));
        // Same stream refreshes slot without consuming second slot
        assert!(guard.acquire("acct1", "pc1|1.1.1.1|Infuse"));
        assert!(guard.acquire("acct1", "pc2|2.2.2.2|VidHub"));
        // Third distinct stream exceeds max_slots=2
        assert!(!guard.acquire("acct1", "pc3|3.3.3.3|Safari"));
        // Different account has independent quota
        assert!(guard.acquire("acct2", "pc3|3.3.3.3|Safari"));
    }

    #[test]
    fn classifies_115_cdn_403_bodies() {
        assert_eq!(
            classify_cdn_403(br#"{"message":"115 pmt 4-2","status":403}"#),
            CdnFailureKind::TransientPmt
        );
        assert_eq!(
            classify_cdn_403(br#"{"message":"invalid signature","status":403}"#),
            CdnFailureKind::StaleLink
        );
        assert_eq!(
            classify_cdn_403(br#"{"message":"request expired","status":403}"#),
            CdnFailureKind::StaleLink
        );
        assert_eq!(
            classify_cdn_403(br#"{"message":"access denied"}"#),
            CdnFailureKind::None
        );
    }

    #[test]
    fn byte_range_parser_handles_standard_open_suffix_and_invalid_ranges() {
        assert_eq!(
            parse_single_byte_range("bytes=0-15", 100),
            ParsedByteRange::Range(0, 15)
        );
        assert_eq!(
            parse_single_byte_range("bytes=50-", 100),
            ParsedByteRange::Range(50, 99)
        );
        assert_eq!(
            parse_single_byte_range("bytes=-10", 100),
            ParsedByteRange::Range(90, 99)
        );
        assert_eq!(
            parse_single_byte_range("bytes=0-9999", 100),
            ParsedByteRange::Range(0, 99)
        );
        assert_eq!(
            parse_single_byte_range("bytes=100-120", 100),
            ParsedByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_single_byte_range("bytes=20-10", 100),
            ParsedByteRange::Unsatisfiable
        );
    }

    #[tokio::test]
    async fn wave13_non115_url_cache_singleflight_and_host_policy_routing() {
        use async_trait::async_trait;
        use hexgate_core::config::{BoundEmbyUser, PluginHostPolicy, PluginInstanceConfig};
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use hexgate_db::Database;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingSlowDriver {
            name: String,
            url: String,
            calls: Arc<AtomicUsize>,
            delay: Duration,
        }

        #[async_trait]
        impl StorageDriver for CountingSlowDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                &self.name
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f1".into(),
                    name: "movie.mkv".into(),
                    path: "/Movies/movie.mkv".into(),
                    size: 1024,
                    is_dir: false,
                    ..Default::default()
                }])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/Movies" {
                    return Ok(VfsFile {
                        id: "d1".into(),
                        name: "Movies".into(),
                        path: "/Movies".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                Ok(DownloadInfo {
                    url: self.url.clone(),
                    file_name: "movie.mkv".into(),
                    file_size: 1024,
                    pick_code: String::new(),
                    headers: HashMap::new(),
                })
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _prefix: &str,
                _max_depth: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(&self, _t: &str, _ids: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _ids: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _d: &str,
                _n: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _l: usize,
                _o: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let shared_calls = Arc::new(AtomicUsize::new(0));
        let vip_calls = Arc::new(AtomicUsize::new(0));
        state.drivers.register(
            "ol_shared",
            Arc::new(CountingSlowDriver {
                name: "ol_shared".into(),
                url: "https://cdn.shared.test/movie.mkv".into(),
                calls: shared_calls.clone(),
                delay: Duration::from_millis(80),
            }),
        );
        state.drivers.register(
            "ol_vip",
            Arc::new(CountingSlowDriver {
                name: "ol_vip".into(),
                url: "https://cdn.vip.test/movie.mkv".into(),
                calls: vip_calls.clone(),
                delay: Duration::from_millis(10),
            }),
        );

        // Configure HostPolicyRegistry with VIP user binding + custom cache TTL + concurrency limit
        state
            .services
            .filemanager
            .host_policies()
            .sync_from_plugins(&[
                PluginInstanceConfig {
                    id: "ol_shared".into(),
                    plugin_type: "openlist".into(),
                    name: "ol_shared".into(),
                    enabled: true,
                    host_policy: PluginHostPolicy {
                        max_concurrent: 2,
                        priority: 10,
                        load_balance_enabled: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ol_vip".into(),
                    plugin_type: "openlist".into(),
                    name: "ol_vip".into(),
                    enabled: true,
                    host_policy: PluginHostPolicy {
                        max_concurrent: 2,
                        priority: 50,
                        load_balance_enabled: true,
                        bound_emby_users: vec![BoundEmbyUser {
                            id: "u-vip".into(),
                            name: "vip".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ]);

        // 1. Concurrent cache misses coalesce via singleflight -> only 1 underlying resolve_download!
        let ctx_guest = PlaybackRouteContext {
            emby_user_id: "u-regular".into(),
            user_agent: "Infuse/8.0".into(),
            client_ip: "10.0.0.1".into(),
            ..Default::default()
        };
        let (r1, r2, r3) = tokio::join!(
            resolve_source_with_context(
                &state,
                "ol_shared",
                "/Movies/movie.mkv",
                None,
                &ctx_guest,
                false
            ),
            resolve_source_with_context(
                &state,
                "ol_shared",
                "/Movies/movie.mkv",
                None,
                &ctx_guest,
                false
            ),
            resolve_source_with_context(
                &state,
                "ol_shared",
                "/Movies/movie.mkv",
                None,
                &ctx_guest,
                false
            ),
        );
        let r1 = r1.unwrap();
        let r2 = r2.unwrap();
        let r3 = r3.unwrap();
        assert_eq!(r1.url, "https://cdn.shared.test/movie.mkv");
        assert_eq!(r2.url, "https://cdn.shared.test/movie.mkv");
        assert_eq!(r3.url, "https://cdn.shared.test/movie.mkv");
        assert_eq!(
            shared_calls.load(Ordering::SeqCst),
            1,
            "singleflight must deduplicate concurrent misses to 1 driver call"
        );

        // 2. Subsequent call hits non115_url_cache immediately (still 1 driver call)
        let r4 = resolve_source_with_context(
            &state,
            "ol_shared",
            "/Movies/movie.mkv",
            None,
            &ctx_guest,
            false,
        )
        .await
        .unwrap();
        assert!(r4.cache_hit);
        assert_eq!(shared_calls.load(Ordering::SeqCst), 1);

        // 3. Multi-candidate storage selection honors HostPolicyRegistry::select_storage_for_user
        let ctx_vip = PlaybackRouteContext {
            emby_user_id: "u-vip".into(),
            user_agent: "Infuse/8.0".into(),
            client_ip: "10.0.0.2".into(),
            ..Default::default()
        };
        let r_vip = resolve_source_with_context(
            &state,
            "ol_shared,ol_vip",
            "/Movies/movie.mkv",
            None,
            &ctx_vip,
            false,
        )
        .await
        .unwrap();
        assert_eq!(r_vip.url, "https://cdn.vip.test/movie.mkv");
        assert_eq!(vip_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wave13_transient_pmt_retries_original_url_first_without_wiping_cache() {
        use axum::routing::get;
        use hexgate_db::Database;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let orig_hits = Arc::new(AtomicUsize::new(0));
        let fresh_hits = Arc::new(AtomicUsize::new(0));
        let orig_clone = orig_hits.clone();
        let fresh_clone = fresh_hits.clone();

        let mock = axum::Router::new()
            .route(
                "/orig-ok-on-retry",
                get(move || {
                    let c = orig_clone.clone();
                    async move {
                        let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == 1 {
                            (
                                StatusCode::FORBIDDEN,
                                r#"{"message":"115 pmt 4-2","status":403}"#,
                            )
                                .into_response()
                        } else {
                            (StatusCode::OK, "recovered-on-original-url").into_response()
                        }
                    }
                }),
            )
            .route(
                "/orig-always-pmt",
                get(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        r#"{"message":"115 pmt 4-2","status":403}"#,
                    )
                        .into_response()
                }),
            )
            .route(
                "/fresh-url",
                get(move || {
                    let c = fresh_clone.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, "recovered-on-fresh-url").into_response()
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let mut state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        // Speed up test delay while preserving retry semantics
        state.cdn_guard =
            Arc::new(CdnOutboundGuard::default().with_transient_delay(Duration::from_millis(20)));

        // Case A: First 403 pmt -> retries original URL without invoking refresh_fn!
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let rc_a = refresh_calls.clone();
        let res_a = StreamResolution {
            url: format!("http://{addr}/orig-ok-on-retry"),
            file_name: "demo.mkv".into(),
            pick_code: "pc_target".into(),
            driver_type: "115".into(),
            ..Default::default()
        };
        let resp_a = stream_proxy_response(
            &state,
            "115",
            &Method::GET,
            &HeaderMap::new(),
            &res_a,
            Some(move || {
                let rc = rc_a.clone();
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    None
                }
            }),
        )
        .await;
        assert_eq!(resp_a.status(), StatusCode::OK);
        let body_a = axum::body::to_bytes(resp_a.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body_a.as_ref(), b"recovered-on-original-url");
        assert_eq!(orig_hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            0,
            "TransientPmt recovery on original URL must NOT call refresh_fn"
        );

        // Case B: Original URL fails twice with pmt -> refreshes once to fresh URL
        let rc_b = refresh_calls.clone();
        let fresh_url = format!("http://{addr}/fresh-url");
        let res_b = StreamResolution {
            url: format!("http://{addr}/orig-always-pmt"),
            file_name: "demo.mkv".into(),
            pick_code: "pc_target".into(),
            driver_type: "115".into(),
            ..Default::default()
        };
        let resp_b = stream_proxy_response(
            &state,
            "115",
            &Method::GET,
            &HeaderMap::new(),
            &res_b,
            Some(move || {
                let rc = rc_b.clone();
                let fu = fresh_url.clone();
                async move {
                    rc.fetch_add(1, Ordering::SeqCst);
                    Some(StreamResolution {
                        url: fu,
                        file_name: "demo.mkv".into(),
                        pick_code: "pc_target".into(),
                        driver_type: "115".into(),
                        ..Default::default()
                    })
                }
            }),
        )
        .await;
        assert_eq!(resp_b.status(), StatusCode::OK);
        let body_b = axum::body::to_bytes(resp_b.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body_b.as_ref(), b"recovered-on-fresh-url");
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fresh_hits.load(Ordering::SeqCst), 1);

        // Also verify multi-group DB fetch helper returns ALL user groups in order
        sqlx::query("INSERT INTO emby_user_group_members (group_id, user_id, created_at) VALUES ('g-alpha', 'u-multi', '2026-01-01'), ('g-beta', 'u-multi', '2026-01-01')")
            .execute(state.store.pool())
            .await
            .unwrap();
        let groups = fetch_emby_user_group_ids(&state, "u-multi").await;
        assert_eq!(groups, vec!["g-alpha".to_owned(), "g-beta".to_owned()]);
    }

    #[tokio::test]
    async fn p1_10_resolve_cloud_hls_uses_build_open115_client_without_stale_index_overwrite() {
        use axum::routing::get;
        use hexgate_core::config::OpenPlatformAccount;
        use hexgate_db::Database;
        use tokio::net::TcpListener;

        let mock_open = axum::Router::new().route(
            "/open/video/play",
            get(|| async {
                Json(json!({
                    "state": true,
                    "data": {
                        "video_url": [
                            { "definition": 3, "title": "1080P", "url": "https://cdn.example/v.m3u8" }
                        ]
                    }
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_open).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.api_key = "hls-emby-key".into();
            cfg.open_platform.extra.insert(
                "api_base".into(),
                serde_yaml_ng::Value::String(format!("http://{addr}")),
            );
            cfg.open_platform.accounts = vec![OpenPlatformAccount {
                name: "open-main".into(),
                enabled: true,
                access_token: "acc-tok-1".into(),
                refresh_token: "ref-tok-1".into(),
                ..Default::default()
            }];
        }

        // Calls mock Open115 via `api_base` override — proves `state.build_open115_client` is wired!
        let uri: Uri = "/api/v1/hls/pc_hls_1?api_key=hls-emby-key".parse().unwrap();
        let resp = resolve_cloud_hls(
            State(state.clone()),
            Path("pc_hls_1".into()),
            uri,
            OptionalPeerIp(None),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(doc["pick_code"], "pc_hls_1");
        let streams = doc["variants"]["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0]["url"], "https://cdn.example/v.m3u8");
    }

    #[tokio::test]
    async fn p2_stream_proxy_response_updates_content_length_for_truncated_403_body() {
        use axum::routing::get;
        use hexgate_db::Database;
        use tokio::net::TcpListener;

        // Return a 403 body larger than CDN_FAILURE_BODY_PEEK (4096 bytes) so peek truncates it.
        let large_body = "x".repeat(CDN_FAILURE_BODY_PEEK + 2048);
        let body_for_route = large_body.clone();
        let mock = axum::Router::new().route(
            "/big-403",
            get(move || {
                let b = body_for_route.clone();
                async move {
                    Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .header(CONTENT_LENGTH, b.len().to_string())
                        .header(CONTENT_TYPE, "text/plain")
                        .body(Body::from(b))
                        .unwrap()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let res = StreamResolution {
            url: format!("http://{addr}/big-403"),
            file_name: "demo.mkv".into(),
            driver_type: "webdav".into(),
            ..Default::default()
        };
        let resp = stream_proxy_response(
            &state,
            "webdav",
            &Method::GET,
            &HeaderMap::new(),
            &res,
            None::<fn() -> std::future::Ready<Option<StreamResolution>>>,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let cl = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok());
        let received = axum::body::to_bytes(resp.into_body(), 16384).await.unwrap();
        assert_eq!(received.len(), CDN_FAILURE_BODY_PEEK);
        assert_eq!(
            cl,
            Some(CDN_FAILURE_BODY_PEEK),
            "Content-Length MUST match the truncated peeked 403 body length"
        );
    }

    #[tokio::test]
    async fn d1_p2_1_non115_singleflight_guard_drop_and_early_leader_exit_no_stall() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use hexgate_db::Database;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Guard drop MUST NOT remove a newer leader that replaced the map entry!
        let map: Arc<DashMap<String, Arc<tokio::sync::Notify>>> = Arc::new(DashMap::new());
        let key = "sf-key-guard-test".to_owned();
        let notify_old = Arc::new(tokio::sync::Notify::new());
        let notify_new = Arc::new(tokio::sync::Notify::new());
        map.insert(key.clone(), notify_old.clone());
        let old_guard = Non115InflightGuard {
            map: map.clone(),
            key: key.clone(),
            notify: notify_old,
        };
        // Simulate newer leader taking over the key
        map.insert(key.clone(), notify_new.clone());
        drop(old_guard);
        let remaining = map
            .get(&key)
            .expect("dropping old guard must NOT remove newer leader's entry");
        assert!(
            Arc::ptr_eq(remaining.value(), &notify_new),
            "remaining entry must still be notify_new"
        );
        drop(remaining);

        // Dropping matching guard DOES remove its own entry
        let new_guard = Non115InflightGuard {
            map: map.clone(),
            key: key.clone(),
            notify: notify_new,
        };
        drop(new_guard);
        assert!(map.get(&key).is_none());

        // 2. Follower MUST NOT stall for 30s when leader exits early without populating cache
        struct FastMockDriver {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl StorageDriver for FastMockDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "sfdrv"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f1".into(),
                    name: "Movie.mkv".into(),
                    path: "/Movie.mkv".into(),
                    size: 1024,
                    is_dir: false,
                    ..Default::default()
                }])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/" {
                    return Ok(VfsFile {
                        id: "/".into(),
                        name: "/".into(),
                        path: "/".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(DownloadInfo {
                    url: "https://cdn.sf.test/Movie.mkv".into(),
                    file_name: "Movie.mkv".into(),
                    file_size: 1024,
                    pick_code: String::new(),
                    headers: HashMap::new(),
                })
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _p: &str,
                _m: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _f: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _f: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _l: usize,
                _o: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        state.drivers.register(
            "sfdrv",
            Arc::new(FastMockDriver {
                calls: calls.clone(),
            }),
        );

        let sf_key = "sfdrv|/Movie.mkv|TestUA".to_owned();
        let leader_notify = Arc::new(tokio::sync::Notify::new());
        state
            .non115_inflight
            .insert(sf_key.clone(), leader_notify.clone());

        // Simulate leader finishing early (e.g. error without caching) after 25ms
        let inflight_bg = state.non115_inflight.clone();
        let sf_key_bg = sf_key.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            inflight_bg.remove_if(&sf_key_bg, |_, v| Arc::ptr_eq(v, &leader_notify));
            leader_notify.notify_waiters();
        });

        let ctx = PlaybackRouteContext {
            user_agent: "TestUA".into(),
            ..Default::default()
        };
        let t0 = Instant::now();
        let res = resolve_source_with_context(&state, "sfdrv", "/Movie.mkv", None, &ctx, false)
            .await
            .expect("follower must recover promptly and resolve after leader exits");
        assert_eq!(res.url, "https://cdn.sf.test/Movie.mkv");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "follower must not stall for 30s when leader exits early, took {:?}",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn d1_p1_6_non115_storage_with_pick_code_routes_to_specified_driver_not_pool115() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use hexgate_db::Database;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct OpenListMockDriver {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl StorageDriver for OpenListMockDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "openlist"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "ol_f1".into(),
                    name: "Show.mkv".into(),
                    path: "/Show.mkv".into(),
                    size: 4096,
                    is_dir: false,
                    ..Default::default()
                }])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/" {
                    return Ok(VfsFile {
                        id: "/".into(),
                        name: "/".into(),
                        path: "/".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(DownloadInfo {
                    url: "https://cdn.openlist.test/Show.mkv".into(),
                    file_name: "Show.mkv".into(),
                    file_size: 4096,
                    pick_code: String::new(),
                    headers: HashMap::new(),
                })
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _p: &str,
                _m: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _f: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _f: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _l: usize,
                _o: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        state.drivers.register(
            "openlist",
            Arc::new(OpenListMockDriver {
                calls: calls.clone(),
            }),
        );

        let ctx = PlaybackRouteContext {
            user_agent: "TestUA".into(),
            ..Default::default()
        };
        let res = resolve_source_with_context(
            &state,
            "openlist",
            "/Show.mkv",
            Some("pc_should_not_hit_115".into()),
            &ctx,
            false,
        )
        .await
        .expect("non-115 storage with pick_code must route to openlist driver, not pool115");
        assert_eq!(res.url, "https://cdn.openlist.test/Show.mkv");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn d1_p2_2_api_v1_resolve_respects_normalized_path_for_double_encoded_hmac() {
        use async_trait::async_trait;
        use axum::http::Request;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use hexgate_db::Database;
        use tower::ServiceExt;

        struct ExactPathDriver;
        #[async_trait]
        impl StorageDriver for ExactPathDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "normdrv"
            }
            async fn list_dir(&self, dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                if dir_id == "dir_movies" {
                    return Ok(vec![VfsFile {
                        id: "fid_norm".into(),
                        name: "Test.mkv".into(),
                        path: "/Movies/Test.mkv".into(),
                        size: 2048,
                        is_dir: false,
                        ..Default::default()
                    }]);
                }
                Ok(vec![])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/Movies" {
                    return Ok(VfsFile {
                        id: "dir_movies".into(),
                        name: "Movies".into(),
                        path: "/Movies".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                Ok(DownloadInfo {
                    url: "https://cdn.norm.test/Movies/Test.mkv".into(),
                    file_name: "Test.mkv".into(),
                    file_size: 2048,
                    pick_code: String::new(),
                    headers: HashMap::new(),
                })
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _p: &str,
                _m: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _f: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _f: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _l: usize,
                _o: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.drivers.register("normdrv", Arc::new(ExactPathDriver));

        // Sign canonical `/Movies/Test.mkv`, then send double-encoded `%252FMovies%252FTest.mkv`
        // to `/api/v1/resolve` so Axum decodes one layer to `%2FMovies%2FTest.mkv` while
        // `verify_playback_hmac` recovers `identity.normalized_path = Some("/Movies/Test.mkv")`.
        let signed = crate::auth::sign_playback_url(
            &state.strm_sign_secret_bytes(),
            "http://127.0.0.1:2083/strm/api/302?storage=normdrv&path=%2FMovies%2FTest.mkv",
            "",
            300,
        );
        let parsed = Url::parse(&signed).unwrap();
        let exp = parsed
            .query_pairs()
            .find(|(k, _)| k == "exp")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        let sig = parsed
            .query_pairs()
            .find(|(k, _)| k == "sig")
            .map(|(_, v)| v.into_owned())
            .unwrap();

        let app = axum::Router::new()
            .route("/api/v1/resolve", axum::routing::get(resolve_json_get))
            .with_state(state);
        let uri = format!(
            "/api/v1/resolve?storage=normdrv&path=%252FMovies%252FTest.mkv&exp={exp}&sig={sig}"
        );
        let resp = app
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(doc["url"], "https://cdn.norm.test/Movies/Test.mkv");
    }

    #[tokio::test]
    async fn local_driver_streams_file_with_range_and_head_instead_of_file_302() {
        let dir = tempfile::tempdir().unwrap();
        let media_dir = dir.path().join("media");
        std::fs::create_dir_all(media_dir.join("Movies")).unwrap();
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
        std::fs::write(media_dir.join("Movies/Clip.mp4"), payload).unwrap();

        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.drivers.register(
            "local",
            Arc::new(hexgate_drivers::LocalFsDriver::new("local", &media_dir)),
        );

        let identity = PlaybackAuthIdentity {
            method: "test".into(),
            emby_user_id: String::new(),
            emby_user_name: String::new(),
            emby_group_id: String::new(),
            normalized_path: None,
        };

        // 1. Full GET -> 200 OK with exact bytes (NEVER 302 Location: file://...)
        let resp_full = serve_resolved_playback(
            &state,
            "local",
            "/Movies/Clip.mp4",
            None,
            &Method::GET,
            &HeaderMap::new(),
            "127.0.0.1",
            &identity,
            false,
            "/d/local/Movies/Clip.mp4",
        )
        .await;
        assert_eq!(resp_full.status(), StatusCode::OK);
        assert!(resp_full.headers().get(LOCATION).is_none());
        assert_eq!(
            resp_full
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("video/mp4")
        );
        let full_body = axum::body::to_bytes(resp_full.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&full_body[..], payload);

        // 2. Range GET -> 206 Partial Content
        let mut range_hdrs = HeaderMap::new();
        range_hdrs.insert(RANGE, HeaderValue::from_static("bytes=10-15"));
        let resp_range = serve_resolved_playback(
            &state,
            "local",
            "/Movies/Clip.mp4",
            None,
            &Method::GET,
            &range_hdrs,
            "127.0.0.1",
            &identity,
            false,
            "/d/local/Movies/Clip.mp4",
        )
        .await;
        assert_eq!(resp_range.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp_range
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
            Some("bytes 10-15/36")
        );
        let slice_body = axum::body::to_bytes(resp_range.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&slice_body[..], b"abcdef");

        // 3. HEAD -> 200 OK with empty body and Content-Length
        let resp_head = serve_resolved_playback(
            &state,
            "local",
            "/Movies/Clip.mp4",
            None,
            &Method::HEAD,
            &HeaderMap::new(),
            "127.0.0.1",
            &identity,
            false,
            "/d/local/Movies/Clip.mp4",
        )
        .await;
        assert_eq!(resp_head.status(), StatusCode::OK);
        assert_eq!(
            resp_head
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("36")
        );
        let head_body = axum::body::to_bytes(resp_head.into_body(), 1024)
            .await
            .unwrap();
        assert!(head_body.is_empty());
    }

    #[tokio::test]
    async fn non115_id_prefix_skips_listing_and_direct_path_avoids_parent_list_dir() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingDriver {
            get_dir_calls: Arc<AtomicUsize>,
            list_dir_calls: Arc<AtomicUsize>,
            last_download_key: Arc<parking_lot::Mutex<String>>,
        }

        #[async_trait]
        impl StorageDriver for CountingDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::Pan123
            }
            fn account_name(&self) -> &str {
                "pan123-fast"
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                self.get_dir_calls.fetch_add(1, Ordering::SeqCst);
                if path == "/Movies/Fast.mkv" {
                    Ok(VfsFile {
                        id: "fid-fast".into(),
                        name: "Fast.mkv".into(),
                        path: path.into(),
                        is_dir: false,
                        pick_code: "fid-fast".into(),
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(path.into()))
                }
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                self.list_dir_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![])
            }
            async fn resolve_download(
                &self,
                file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                *self.last_download_key.lock() = file_id.to_owned();
                Ok(DownloadInfo {
                    url: format!("https://cdn.pan123.test/{file_id}"),
                    file_name: "Fast.mkv".into(),
                    file_size: 4096,
                    pick_code: file_id.to_owned(),
                    headers: HashMap::new(),
                })
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _p: &str,
                _m: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _f: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _f: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _l: usize,
                _o: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        assert_eq!(normalize_storage_stream_path("id:98765"), "id:98765");
        assert_eq!(normalize_storage_stream_path("/id:98765"), "id:98765");
        assert_eq!(
            normalize_storage_stream_path("Movies/A.mkv"),
            "/Movies/A.mkv"
        );

        let dir = tempfile::tempdir().unwrap();
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let get_dir_calls = Arc::new(AtomicUsize::new(0));
        let list_dir_calls = Arc::new(AtomicUsize::new(0));
        let last_download_key = Arc::new(parking_lot::Mutex::new(String::new()));
        state.drivers.register(
            "pan123",
            Arc::new(CountingDriver {
                get_dir_calls: get_dir_calls.clone(),
                list_dir_calls: list_dir_calls.clone(),
                last_download_key: last_download_key.clone(),
            }),
        );

        let ctx = PlaybackRouteContext {
            client_ip: "127.0.0.1".into(),
            user_agent: "Infuse/7.7".into(),
            ..Default::default()
        };

        // 1. Direct `id:` (even with leading `/` from HMAC normalization) bypasses get_dir_by_path & list_dir
        let res_id = resolve_source_with_context(&state, "pan123", "/id:98765", None, &ctx, false)
            .await
            .expect("id: path must resolve directly");
        assert_eq!(res_id.url, "https://cdn.pan123.test/id:98765");
        assert_eq!(last_download_key.lock().as_str(), "id:98765");
        assert_eq!(get_dir_calls.load(Ordering::SeqCst), 0);
        assert_eq!(list_dir_calls.load(Ordering::SeqCst), 0);

        // 2. Normal file path uses direct get_dir_by_path fast path with zero list_dir calls
        let res_path =
            resolve_source_with_context(&state, "pan123", "/Movies/Fast.mkv", None, &ctx, false)
                .await
                .expect("normal path must resolve cleanly");
        assert_eq!(res_path.url, "https://cdn.pan123.test/fid-fast");
        assert_eq!(get_dir_calls.load(Ordering::SeqCst), 1);
        assert_eq!(list_dir_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn expired_notice_stream_response_always_serves_local_notice_video() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let cloud_hits = Arc::new(AtomicUsize::new(0));
        let cloud_hits_srv = cloud_hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = cloud_hits_srv.clone();
                tokio::spawn(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"state":true,"code":0,"data":[]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // Even when an active Open115 client is configured, notice playback must stay 100% local.
        let base = format!("http://{addr}");
        let open = Arc::new(
            hexgate_p115::Open115Client::new("tok", "ref")
                .unwrap()
                .with_account_name("OpenNotice")
                .with_base_urls(&base, &base, &base),
        );
        state.pool115.set_open_clients(vec![open]);

        let resp =
            expired_notice_stream_response(state, Method::GET, HeaderMap::new(), "127.0.0.1", None)
                .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("video/mp4")
        );
        assert_eq!(
            resp.headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some(EMBEDDED_EXPIRED_NOTICE_MP4.len().to_string()).as_deref()
        );
        assert_eq!(
            cloud_hits.load(Ordering::SeqCst),
            0,
            "local notice stream must never query cloud 115"
        );

        srv.abort();
    }

    #[test]
    fn parse_embedded_playback_target_handles_internal_and_external_urls() {
        let lux_strm = parse_embedded_playback_target(
            "lux://strm/api/302?storage=115&path=/Movies/Dune.mkv&pickcode=pc_lux_1",
            "",
        )
        .unwrap();
        assert_eq!(lux_strm.storage, "115");
        assert_eq!(lux_strm.path, "/Movies/Dune.mkv");
        assert_eq!(lux_strm.pick_code.as_deref(), Some("pc_lux_1"));

        let lux_upper =
            parse_embedded_playback_target("LUX://d/mock302/Movies/Clip.mp4?force_refresh=1", "")
                .unwrap();
        assert_eq!(lux_upper.storage, "mock302");
        assert_eq!(lux_upper.path, "Movies/Clip.mp4");
        assert!(lux_upper.force_refresh);

        let pickcode =
            parse_embedded_playback_target("hexgate://pickcode/abc123/Movie.mkv", "").unwrap();
        assert_eq!(pickcode.storage, "115");
        assert_eq!(pickcode.pick_code.as_deref(), Some("abc123"));
        assert!(!pickcode.force_refresh);

        let driver = parse_embedded_playback_target(
            "hexgate://d/mock302/Movies/Clip.mp4?force_refresh=1",
            "",
        )
        .unwrap();
        assert_eq!(driver.storage, "mock302");
        assert_eq!(driver.path, "Movies/Clip.mp4");
        assert!(driver.pick_code.is_none());
        assert!(driver.force_refresh);

        let strm_query = parse_embedded_playback_target(
            "hexgate://strm/api/302?storage=pan123&path=/Shows/Ep1.mkv&pick_code=pc99",
            "",
        )
        .unwrap();
        assert_eq!(strm_query.storage, "pan123");
        assert_eq!(strm_query.path, "/Shows/Ep1.mkv");
        assert_eq!(strm_query.pick_code.as_deref(), Some("pc99"));

        let strm_alias = parse_embedded_playback_target(
            "hexgate://strm/api/302?storage=115&path=/Movies/Dune.mkv&pickcode=pc_alias_1",
            "",
        )
        .unwrap();
        assert_eq!(strm_alias.storage, "115");
        assert_eq!(strm_alias.path, "/Movies/Dune.mkv");
        assert_eq!(strm_alias.pick_code.as_deref(), Some("pc_alias_1"));

        let loopback =
            parse_embedded_playback_target("http://127.0.0.1:8097/d/mock302/Movies/Local.mp4", "")
                .unwrap();
        assert_eq!(loopback.storage, "mock302");
        assert_eq!(loopback.path, "Movies/Local.mp4");

        let same_host = parse_embedded_playback_target(
            "https://media.example.org/d/115/Movies/SameHost.mkv",
            "https://media.example.org:8097",
        )
        .unwrap();
        assert_eq!(same_host.storage, "115");
        assert_eq!(same_host.path, "Movies/SameHost.mkv");

        assert!(
            parse_embedded_playback_target(
                "https://cdn.unrelated.example/d/115/Movies/External.mkv",
                "https://media.example.org",
            )
            .is_none(),
            "unrelated external URLs must stay on Lux's standard STRM redirect path"
        );
    }

    #[tokio::test]
    async fn preheat_strm_target_uses_background_priority_and_warms_sticky_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let downurl_hits = Arc::new(AtomicUsize::new(0));
        let downurl_hits_srv = downurl_hits.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = downurl_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = sock.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"state":true,"code":0,"data":{"f1":{"file_name":"Ep22.mp4","file_size":4096,"pick_code":"pc_preheat_302","url":{"url":"https://cdn.test/Ep22.mp4"}}}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let base = format!("http://{addr}");
        let open_a = Arc::new(
            hexgate_p115::Open115Client::new("tok-a", "ref-a")
                .unwrap()
                .with_account_name("MainA")
                .with_user_id("444001")
                .with_base_urls(&base, &base, &base),
        );
        let open_b = Arc::new(
            hexgate_p115::Open115Client::new("tok-b", "ref-b")
                .unwrap()
                .with_account_name("MainB")
                .with_user_id("444002")
                .with_base_urls(&base, &base, &base),
        );
        state
            .pool115
            .sync_cookies_config(
                &hexgate_core::CookiesConfig {
                    main_cookies: vec![
                        hexgate_core::CookieAccount {
                            name: "MainA".into(),
                            enabled: true,
                            cookie: "UID=444001_A1_1; CID=ca; SEID=sa".into(),
                            ..Default::default()
                        },
                        hexgate_core::CookieAccount {
                            name: "MainB".into(),
                            enabled: true,
                            cookie: "UID=444002_A1_1; CID=cb; SEID=sb".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        state.pool115.set_open_clients(vec![open_a, open_b]);

        let ok = preheat_strm_target(
            &state,
            "lux://strm/api/302?storage=115&path=/Shows/Ep22.mp4&pickcode=pc_preheat_302",
            "user-1",
            "SenPlayer/6.4.3",
            "203.0.113.10",
        )
        .await;
        assert!(ok, "preheat_strm_target should succeed");
        assert_eq!(downurl_hits.load(Ordering::SeqCst), 1);

        let snap = state.pool115.debug_snapshot();
        for acct in snap["accounts"].as_array().unwrap() {
            assert_eq!(
                acct["actively_playing"].as_bool(),
                Some(false),
                "preheat_strm_target must not mark accounts actively_playing"
            );
        }

        let route_ctx = PlaybackRouteContext {
            emby_user_id: "user-1".into(),
            client_ip: "203.0.113.10".into(),
            user_agent: "SenPlayer/6.4.3".into(),
            ..Default::default()
        };
        let fg1 = resolve_source_with_context(
            &state,
            "115",
            "/Shows/Ep22.mp4",
            Some("pc_preheat_302".into()),
            &route_ctx,
            false,
        )
        .await
        .unwrap();
        let fg2 = resolve_source_with_context(
            &state,
            "115",
            "/Shows/Ep22.mp4",
            Some("pc_preheat_302".into()),
            &route_ctx,
            false,
        )
        .await
        .unwrap();
        assert!(
            fg1.cache_hit,
            "first foreground play should hit preheated cache"
        );
        assert!(
            fg2.cache_hit,
            "second rapid foreground play should stay on cached account"
        );
        assert_eq!(fg1.account_name, fg2.account_name);
        assert_eq!(
            downurl_hits.load(Ordering::SeqCst),
            1,
            "preheat + two foreground plays must only fetch 115 direct URL once"
        );

        srv.abort();
    }

    #[test]
    fn f31_normalize_storage_stream_path_is_utf8_safe_on_non_ascii() {
        assert_eq!(
            normalize_storage_stream_path("/A动漫/ep1.mkv"),
            "/A动漫/ep1.mkv"
        );
        assert_eq!(normalize_storage_stream_path("/1集.mkv"), "/1集.mkv");
        assert_eq!(
            normalize_storage_stream_path("/动漫/第1集.mkv"),
            "/动漫/第1集.mkv"
        );
        assert_eq!(normalize_storage_stream_path("id:abc123"), "id:abc123");
        assert_eq!(normalize_storage_stream_path("/ID: 9988 "), "id:9988");
    }
}
