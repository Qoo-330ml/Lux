//! Native Axum Emby/Jellyfin HTTP + WebSocket Reverse Proxy (P0-09, replaces Caddy + Go `redir302`).
//!
//! Capabilities:
//! - Blocks `/Users/ForgotPassword*` & `/emby/Users/ForgotPassword*` with `403 Forbidden`
//! - Bidirectional WebSocket proxy (`/embywebsocket`, `/socket`) with graceful shutdown wakeup
//! - `/Items/{id}/PlaybackInfo` interception: source extraction, direct-link rewrite, async preheat
//! - `/Videos/{id}/stream*`, `/Videos/{id}/original*`, `/Audio/{id}/stream*`, `/Items/{id}/Download*`
//!   interception: user expiry/ban enforcement, 302 engine resolution with real Emby user/group
//!   `PlaybackRouteContext`, transparent fallback to upstream Emby for local non-cloud media
//! - `/MediaSegments/{id}` & `/Items/{id}/MediaSegments` + Item Detail/List `Chapters` real-time
//!   skip-intro/outro injection via Stage 2E `MediaSegmentsService`
//! - Transparent HTTP streaming reverse proxy with single trusted `X-Forwarded-For` and upstream
//!   302/307 STRM `Location` signing/rewriting.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::ws::{
    CloseFrame as AxumCloseFrame, Message as AxumWsMsg, WebSocket, WebSocketUpgrade,
};
use axum::extract::{Extension, Request, State};
use axum::http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONNECTION, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE,
    ETAG, HOST, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, LOCATION, RANGE, UPGRADE, VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use hexgate_core::budget::RequestPriority;
use hexgate_core::config::EmbyAdditionalServerConfig;
use hexgate_core::{HexgateConfig, StreamRequest};
use hexgate_db::{ApiRequestLogEntry, PlaybackStatEvent};
use hexgate_p115::PlaybackRouteContext;
use hexgate_services::{
    EmbyItemDetail, MediaSegmentBackfillWorker, SegmentItemMeta, inject_emby_chapters,
    normalize_imdb_id,
};
use reqwest::Url;
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as TungCloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode as TungCloseCode;
use tracing::{debug, warn};

use crate::auth::{
    DEFAULT_PLAYBACK_SIGNATURE_TTL_SECS, EmbyUserAccessStatus, PlaybackAuthIdentity,
    check_emby_user_playback_access, check_emby_user_playback_access_with_groups,
    extract_client_ip, extract_emby_device_id, extract_emby_token, extract_emby_user_id,
    sign_playback_url, verify_emby_token_for_upstream,
};
use crate::redirect302::{
    OptionalPeerIp, build_content_disposition, compute_source_key, expired_notice_stream_response,
    extract_user_agent, ip_matches_trusted_proxies, is_expired_notice_enabled,
    resolve_source_with_context, resolve_source_with_context_and_priority, serve_resolved_playback,
    should_proxy_stream,
};
use crate::state::{AppState, effective_emby_detail_preheat_debounce_ms};

const MAX_INTERCEPT_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROGRESS_BODY_BYTES: usize = 1 << 20;
const MAX_ASYNC_PROGRESS_WORKERS: usize = 64;
const SOURCE_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_SOURCE_CACHE_ENTRIES: usize = 4096;
const ITEM_USER_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
const ITEM_USER_CACHE_PRUNE_THRESHOLD: usize = 4096;
const MAX_ITEM_USER_CACHE_ENTRIES: usize = 8192;
const INLINE_SEGMENT_FETCH_BUDGET: Duration = Duration::from_millis(2500);
const SERIES_META_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_SERIES_META_CACHE_ENTRIES: usize = 4096;
const WS_UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Dynamic binding slot updated in-place by `AdditionalEmbyListenerManager` on config hot-reload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdditionalServerBinding {
    pub listen_port: u16,
    pub server_id: String,
    pub active: bool,
}

/// Target Emby upstream selector for `emby_proxy_router*` (P1-02).
#[derive(Clone, Debug)]
pub enum EmbyProxyTarget {
    /// Primary Emby server (`cfg.emby.url` / `cfg.emby.api_key`).
    Primary,
    /// Additional Emby server bound by stable `(listen_port, server_id)`.
    Additional { listen_port: u16, server_id: String },
    /// Dynamically updated additional server slot owned by `AdditionalEmbyListenerManager`.
    AdditionalSlot(Arc<parking_lot::RwLock<AdditionalServerBinding>>),
    /// Legacy index selector (still enforces `srv.enabled` and NEVER falls back to primary).
    AdditionalByIndex(usize),
}

/// Outer request extension override allowing additional-server playback routers to set an
/// `EmbyProxyTarget` without modifying `routes::build_playback_router`.
#[derive(Clone, Debug)]
pub struct EmbyProxyTargetOverride(pub EmbyProxyTarget);

/// Optional per-listener shutdown watch channel injected by `AdditionalEmbyListenerManager`
/// so live WebSocket bridges terminate promptly when an additional Emby listener is hot-reloaded.
#[derive(Clone, Debug)]
pub struct EmbyListenerShutdown(pub tokio::sync::watch::Receiver<bool>);

/// Compute a stable identifier for an `EmbyAdditionalServerConfig` independent of slice position.
pub fn additional_server_stable_id(srv: &EmbyAdditionalServerConfig) -> String {
    if let Some(id) = srv
        .extra
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return id.to_owned();
    }
    let name = srv.name.trim();
    if !name.is_empty() {
        return format!("name:{name}");
    }
    if srv.port > 0 {
        return format!("port:{}", srv.port);
    }
    let url = srv.url.trim().trim_end_matches('/');
    if !url.is_empty() {
        return format!("url:{url}");
    }
    String::new()
}

/// Build the native Axum Emby/Jellyfin reverse-proxy router for an explicit `EmbyProxyTarget`.
pub fn emby_proxy_router_for_target(target: EmbyProxyTarget) -> Router<AppState> {
    Router::new()
        .fallback(handle_emby_proxy)
        .layer(Extension(target))
}

/// Build the native Axum Emby/Jellyfin reverse-proxy router for either the primary Emby server
/// (`None`) or an entry in `emby.additional_servers` (`Some(index)`).
pub fn emby_proxy_router(target_server_index: Option<usize>) -> Router<AppState> {
    let target = match target_server_index {
        None => EmbyProxyTarget::Primary,
        Some(idx) => EmbyProxyTarget::AdditionalByIndex(idx),
    };
    emby_proxy_router_for_target(target)
}

#[derive(Debug, Clone, Default)]
struct UpstreamTarget {
    base_url: String,
    api_key: String,
}

fn default_reserved_base_ports(cfg: &HexgateConfig) -> HashSet<u16> {
    let mut reserved = HashSet::new();
    reserved.insert(cfg.effective_playback_port_with_env());
    let mgmt_port = std::env::var("SERVER_PORT")
        .ok()
        .and_then(|v| parse_port_from_addr(&v))
        .or_else(|| parse_port_from_addr(&cfg.server.listen_addr))
        .unwrap_or(2084);
    reserved.insert(mgmt_port);
    reserved
}

fn resolve_additional_server_by_port_or_id<'a>(
    cfg: &'a HexgateConfig,
    listen_port: u16,
    server_id: &str,
) -> Option<&'a EmbyAdditionalServerConfig> {
    let target_id = server_id.trim();

    // 1. Explicit configured port match (highest priority, immune to slice index shifts & renames)
    if listen_port > 0 {
        if !target_id.is_empty()
            && let Some(srv) = cfg
                .emby
                .additional_servers
                .iter()
                .find(|s| s.port == listen_port && additional_server_stable_id(s) == target_id)
        {
            return (srv.enabled && !srv.url.trim().is_empty()).then_some(srv);
        }
        let mut explicit_matches = cfg
            .emby
            .additional_servers
            .iter()
            .filter(|s| s.port == listen_port);
        if let Some(first) = explicit_matches.next() {
            if first.enabled && !first.url.trim().is_empty() {
                return Some(first);
            }
            if let Some(enabled) = explicit_matches.find(|s| s.enabled && !s.url.trim().is_empty())
            {
                return Some(enabled);
            }
            // Explicit port entry exists but is disabled or has empty URL -> fail closed!
            return None;
        }
    }

    // 2. Stable server_id match for auto-port (`port == 0`) servers
    if !target_id.is_empty()
        && let Some(srv) = cfg
            .emby
            .additional_servers
            .iter()
            .find(|s| s.port == 0 && additional_server_stable_id(s) == target_id)
    {
        return (srv.enabled && !srv.url.trim().is_empty()).then_some(srv);
    }

    // 3. Effective auto-assigned port fallback (2077..=2082)
    if listen_port > 0 {
        let reserved = default_reserved_base_ports(cfg);
        if let Some((idx, _)) =
            crate::resolve_additional_emby_ports(&cfg.emby.additional_servers, &reserved)
                .into_iter()
                .find(|(_, p)| *p == listen_port)
        {
            return cfg
                .emby
                .additional_servers
                .get(idx)
                .filter(|s| s.enabled && !s.url.trim().is_empty());
        }
    }

    None
}

fn resolve_additional_server<'a>(
    cfg: &'a HexgateConfig,
    target: &EmbyProxyTarget,
) -> Option<&'a EmbyAdditionalServerConfig> {
    match target {
        EmbyProxyTarget::Primary => None,
        EmbyProxyTarget::AdditionalByIndex(i) => cfg
            .emby
            .additional_servers
            .get(*i)
            .filter(|s| s.enabled && !s.url.trim().is_empty()),
        EmbyProxyTarget::Additional {
            listen_port,
            server_id,
        } => resolve_additional_server_by_port_or_id(cfg, *listen_port, server_id),
        EmbyProxyTarget::AdditionalSlot(slot) => {
            let binding = slot.read().clone();
            if !binding.active {
                return None;
            }
            resolve_additional_server_by_port_or_id(cfg, binding.listen_port, &binding.server_id)
        }
    }
}

fn resolve_target_listen_port(
    cfg: &HexgateConfig,
    target: &EmbyProxyTarget,
    playback_port: u16,
) -> u16 {
    match target {
        EmbyProxyTarget::Primary => playback_port,
        EmbyProxyTarget::Additional { listen_port, .. } if *listen_port > 0 => *listen_port,
        EmbyProxyTarget::AdditionalSlot(slot) => {
            let p = slot.read().listen_port;
            if p > 0 { p } else { playback_port }
        }
        EmbyProxyTarget::AdditionalByIndex(idx) => cfg
            .emby
            .additional_servers
            .get(*idx)
            .map(|s| s.port)
            .filter(|&p| p > 0)
            .or_else(|| {
                let reserved = default_reserved_base_ports(cfg);
                crate::resolve_additional_emby_ports(&cfg.emby.additional_servers, &reserved)
                    .into_iter()
                    .find(|(i, _)| *i == *idx)
                    .map(|(_, p)| p)
            })
            .unwrap_or(playback_port),
        EmbyProxyTarget::Additional { .. } => resolve_additional_server(cfg, target)
            .map(|s| s.port)
            .filter(|&p| p > 0)
            .unwrap_or(playback_port),
    }
}

fn resolve_upstream_target(state: &AppState, target: &EmbyProxyTarget) -> Option<UpstreamTarget> {
    let cfg = state.config.read();
    match target {
        EmbyProxyTarget::Primary => {
            let url = cfg.emby.url.trim().trim_end_matches('/').to_owned();
            if url.is_empty() {
                return None;
            }
            Some(UpstreamTarget {
                base_url: url,
                api_key: cfg.emby.api_key.trim().to_owned(),
            })
        }
        _ => {
            // P1-02: Additional Emby target MUST verify `srv.enabled` and NEVER silently
            // fall back to the primary Emby server when disabled or removed!
            let srv = resolve_additional_server(&cfg, target)?;
            Some(UpstreamTarget {
                base_url: srv.url.trim().trim_end_matches('/').to_owned(),
                api_key: srv.api_key.trim().to_owned(),
            })
        }
    }
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Canonicalize an incoming Emby reverse-proxy request path:
/// - Rejects backslashes, NUL/ASCII control chars, invalid `%` escapes, and percent-encoded
///   path separators (`%2f`/`%5c`) before matching security or media-intercept routes.
/// - Percent-decodes remaining valid bytes, collapses consecutive `/`, and resolves `.` / `..`
///   segments while rejecting any traversal escaping `/`.
fn canonicalize_emby_proxy_path(raw_path: &str) -> std::result::Result<String, ()> {
    let bytes = raw_path.as_bytes();
    let mut decoded_bytes = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' || b == b'\0' || b < 0x20 || b == 0x7F {
            return Err(());
        }
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = decode_hex_nibble(bytes[i + 1]).ok_or(())?;
            let lo = decode_hex_nibble(bytes[i + 2]).ok_or(())?;
            let decoded = (hi << 4) | lo;
            if decoded == b'\0'
                || decoded < 0x20
                || decoded == 0x7F
                || decoded == b'/'
                || decoded == b'\\'
            {
                return Err(());
            }
            decoded_bytes.push(decoded);
            i += 3;
        } else {
            decoded_bytes.push(b);
            i += 1;
        }
    }

    let decoded = String::from_utf8(decoded_bytes).map_err(|_| ())?;
    let mut stack: Vec<&str> = Vec::new();
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if stack.pop().is_none() {
                return Err(());
            }
            continue;
        }
        stack.push(seg);
    }
    if stack.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(format!("/{}", stack.join("/")))
    }
}

fn strip_emby_prefix(path: &str) -> String {
    let Ok(canon) = canonicalize_emby_proxy_path(path) else {
        return String::new();
    };
    if canon.len() >= 6 && canon.as_bytes()[..6].eq_ignore_ascii_case(b"/emby/") {
        canon[6..].to_owned()
    } else {
        canon.trim_start_matches('/').to_owned()
    }
}

fn is_forgot_password_path(path: &str) -> bool {
    let sub = strip_emby_prefix(path);
    let low = sub.trim_end_matches('/').to_ascii_lowercase();
    low == "users/forgotpassword" || low.starts_with("users/forgotpassword/")
}

fn header_contains_token(headers: &HeaderMap, name: HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|raw| {
            raw.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
}

fn is_websocket_upgrade(headers: &HeaderMap, path: &str) -> bool {
    let has_upgrade = header_contains_token(headers, UPGRADE, "websocket");
    let has_conn = header_contains_token(headers, CONNECTION, "upgrade");
    if has_upgrade && has_conn {
        return true;
    }
    let sub = strip_emby_prefix(path);
    let sub = sub.trim_end_matches('/').to_ascii_lowercase();
    (sub == "embywebsocket" || sub == "socket") && has_upgrade
}

fn match_playback_info(path: &str) -> Option<String> {
    let sub = strip_emby_prefix(path);
    let segs: Vec<&str> = sub.trim_end_matches('/').split('/').collect();
    if segs.len() == 3
        && segs[0].eq_ignore_ascii_case("items")
        && segs[2].eq_ignore_ascii_case("playbackinfo")
        && !segs[1].is_empty()
    {
        return Some(segs[1].to_owned());
    }
    None
}

fn match_media_stream_or_download(path: &str) -> Option<String> {
    let sub = strip_emby_prefix(path);
    let segs: Vec<&str> = sub.trim_end_matches('/').split('/').collect();
    // /Videos/{id}/stream* or /Videos/{id}/original* or /Audio/{id}/stream*
    if segs.len() >= 3
        && (segs[0].eq_ignore_ascii_case("videos") || segs[0].eq_ignore_ascii_case("audio"))
    {
        let action = segs[2].to_ascii_lowercase();
        if action == "stream"
            || action.starts_with("stream.")
            || action == "original"
            || action.starts_with("original.")
        {
            let raw_id = segs[1];
            let id = raw_id
                .strip_prefix("mediasource_")
                .or_else(|| raw_id.strip_prefix("MediaSource_"))
                .unwrap_or(raw_id);
            if !id.is_empty() {
                return Some(id.to_owned());
            }
        }
    }
    // /Items/{id}/Download*
    if segs.len() >= 3
        && segs[0].eq_ignore_ascii_case("items")
        && segs[2].to_ascii_lowercase().starts_with("download")
        && !segs[1].is_empty()
    {
        return Some(segs[1].to_owned());
    }
    None
}

fn match_media_segments(path: &str) -> Option<String> {
    let sub = strip_emby_prefix(path);
    let segs: Vec<&str> = sub.trim_end_matches('/').split('/').collect();
    // /MediaSegments/{id}
    if segs.len() == 2 && segs[0].eq_ignore_ascii_case("mediasegments") && !segs[1].is_empty() {
        return Some(segs[1].to_owned());
    }
    // /Items/{id}/MediaSegments
    if segs.len() == 3
        && segs[0].eq_ignore_ascii_case("items")
        && segs[2].eq_ignore_ascii_case("mediasegments")
        && !segs[1].is_empty()
    {
        return Some(segs[1].to_owned());
    }
    None
}

fn is_reserved_emby_item_subroute(seg: &str) -> bool {
    const RESERVED: &[&str] = &[
        "latest",
        "resume",
        "counts",
        "filters",
        "filters2",
        "prefixes",
        "root",
        "suggestions",
        "intros",
        "specialfeatures",
        "similar",
        "thememedia",
        "themesongs",
        "themevideos",
        "remoteimages",
        "ancestors",
        "instantmix",
        "playbackinfo",
        "download",
        "stream",
        "subtitles",
        "images",
        "externalidinfos",
        "criticreviews",
        "localtrailers",
        "refresh",
        "delete",
        "metadataeditor",
        "remotesearch",
        "additionalparts",
    ];
    RESERVED.iter().any(|r| seg.eq_ignore_ascii_case(r))
}

fn is_valid_emby_item_id(id: &str) -> bool {
    if id.is_empty() || is_reserved_emby_item_subroute(id) {
        return false;
    }
    let bytes = id.as_bytes();
    // 1. Pure ASCII digits (Emby default numeric item ID, e.g. "12345")
    if bytes.iter().all(u8::is_ascii_digit) {
        return true;
    }
    // 2. 32-char ASCII hex (Jellyfin GUID without hyphens)
    if bytes.len() == 32 && bytes.iter().all(u8::is_ascii_hexdigit) {
        return true;
    }
    // 3. 36-char UUID (8-4-4-4-12 hex + hyphens)
    if bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
    {
        return true;
    }
    // 4. Hyphen/underscore-delimited composite IDs (e.g. "mediasource_123", "jf-item-1"),
    //    which never collide with Emby/Jellyfin PascalCase collection/action subroutes.
    if (bytes.contains(&b'-') || bytes.contains(&b'_'))
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
    {
        return true;
    }
    false
}

fn match_item_detail(path: &str) -> Option<(String, Option<String>)> {
    let sub = strip_emby_prefix(path);
    let segs: Vec<&str> = sub.trim_end_matches('/').split('/').collect();
    // /Users/{uid}/Items/{id}
    if segs.len() == 4
        && segs[0].eq_ignore_ascii_case("users")
        && !segs[1].is_empty()
        && segs[2].eq_ignore_ascii_case("items")
        && is_valid_emby_item_id(segs[3])
    {
        return Some((segs[3].to_owned(), Some(segs[1].to_owned())));
    }
    // /Items/{id}
    if segs.len() == 2 && segs[0].eq_ignore_ascii_case("items") && is_valid_emby_item_id(segs[1]) {
        return Some((segs[1].to_owned(), None));
    }
    None
}

fn match_episode_list(path: &str, query: Option<&str>) -> bool {
    let sub = strip_emby_prefix(path);
    let segs: Vec<&str> = sub.trim_end_matches('/').split('/').collect();
    if segs.len() == 3
        && segs[0].eq_ignore_ascii_case("shows")
        && segs[2].eq_ignore_ascii_case("episodes")
    {
        return true;
    }
    if segs.len() == 2
        && segs[0].eq_ignore_ascii_case("shows")
        && segs[1].eq_ignore_ascii_case("nextup")
    {
        return true;
    }
    if segs.len() == 4
        && segs[0].eq_ignore_ascii_case("users")
        && segs[2].eq_ignore_ascii_case("items")
        && segs[3].eq_ignore_ascii_case("resume")
    {
        return true;
    }
    let is_items_list = (segs.len() == 1 && segs[0].eq_ignore_ascii_case("items"))
        || (segs.len() == 3
            && segs[0].eq_ignore_ascii_case("users")
            && segs[2].eq_ignore_ascii_case("items"));
    if is_items_list && let Some(q) = query {
        let low = q.to_ascii_lowercase();
        if low.contains("ids=") || low.contains("episode") || low.contains("chapters") {
            return true;
        }
    }
    false
}

fn query_param_ci(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k.eq_ignore_ascii_case(key) && !v.is_empty() {
            return Some(
                urlencoding::decode(v)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| v.to_owned()),
            );
        }
    }
    None
}

fn is_hop_by_hop(name: &str) -> bool {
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

fn build_upstream_url(base_url: &str, uri: &Uri) -> Option<String> {
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    let base = base_url.trim_end_matches('/');
    // Avoid doubling `/emby/emby/...` when configured base_url already ends with `/emby`
    if base.len() >= 5
        && base.as_bytes()[base.len() - 5..].eq_ignore_ascii_case(b"/emby")
        && path_and_query.len() >= 6
        && path_and_query.as_bytes()[..6].eq_ignore_ascii_case(b"/emby/")
    {
        Some(format!("{base}{}", &path_and_query[5..]))
    } else {
        Some(format!("{base}{path_and_query}"))
    }
}

fn is_public_https_upstream(u: &Url) -> bool {
    if !u.scheme().eq_ignore_ascii_case("https") {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h.parse::<IpAddr>().is_ok() || h == "localhost" || !h.contains('.') {
        return false;
    }
    for suffix in [".localhost", ".local", ".lan", ".internal", ".home.arpa"] {
        if h.ends_with(suffix) {
            return false;
        }
    }
    true
}

/// Match Go `resolveEmbyProxyHost` (P0 #2):
/// - WebSocket upgrades and non-public-HTTPS upstreams (HTTP, IP, localhost, container name, LAN suffixes)
///   preserve the client's original `Host` header so downstream Origin/Host checks & redirects work cleanly.
/// - Public HTTPS domain upstreams use `upstream_url.host` so Cloudflare / Nginx virtual hosts route cleanly.
fn resolve_emby_proxy_host(
    client_headers: &HeaderMap,
    upstream_url: &Url,
    is_ws: bool,
) -> Option<String> {
    let client_host = client_headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if (is_ws || !is_public_https_upstream(upstream_url)) && client_host.is_some() {
        return client_host;
    }
    upstream_url
        .host_str()
        .map(|host| match upstream_url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_owned(),
        })
}

/// Only trust incoming `X-Forwarded-Proto` when the TCP peer IP matches configured `trusted_proxies`
/// (P0 #2); otherwise derive scheme strictly from the listener (`"http"`).
fn resolve_request_scheme(
    state: &AppState,
    client_headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> &'static str {
    if let Some(ip) = peer_ip {
        let trusted = state.config.read().system.trusted_proxies.clone();
        if ip_matches_trusted_proxies(ip, &trusted)
            && let Some(raw) = client_headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
        {
            let first = raw.split(',').next().unwrap_or("").trim();
            if first.eq_ignore_ascii_case("https") {
                return "https";
            }
            if first.eq_ignore_ascii_case("http") {
                return "http";
            }
        }
    }
    "http"
}

fn copy_request_headers_for_upstream(
    src: &HeaderMap,
    client_ip: &str,
    upstream_url: &str,
    strip_accept_encoding: bool,
    strip_conditional_cache: bool,
    preserve_local_host: bool,
) -> HeaderMap {
    let mut dst = HeaderMap::new();
    for (k, v) in src {
        if is_hop_by_hop(k.as_str())
            || k == HOST
            || k == CONTENT_LENGTH
            || k.as_str().eq_ignore_ascii_case("x-forwarded-for")
            || k.as_str().eq_ignore_ascii_case("x-real-ip")
        {
            continue;
        }
        if strip_accept_encoding && k == ACCEPT_ENCODING {
            continue;
        }
        if strip_conditional_cache && (k == IF_NONE_MATCH || k == IF_MODIFIED_SINCE) {
            continue;
        }
        dst.append(k.clone(), v.clone());
    }
    if !client_ip.is_empty()
        && let Ok(hv) = HeaderValue::from_str(client_ip)
    {
        dst.insert(HeaderName::from_static("x-forwarded-for"), hv.clone());
        dst.insert(HeaderName::from_static("x-real-ip"), hv);
    }
    if let Ok(parsed) = Url::parse(upstream_url) {
        let host_opt = if preserve_local_host {
            resolve_emby_proxy_host(src, &parsed, false)
        } else {
            parsed.host_str().map(|host| match parsed.port() {
                Some(p) => format!("{host}:{p}"),
                None => host.to_owned(),
            })
        };
        if let Some(host_val) = host_opt
            && let Ok(hv) = HeaderValue::from_str(&host_val)
        {
            dst.insert(HOST, hv);
        }
    }
    dst
}

// =============================================================================
// Cloud Source Extraction from Emby Paths / STRM Files
// =============================================================================

#[derive(Debug, Clone)]
enum ParsedCloudSource {
    PickCode { storage: String, pick_code: String },
    StoragePath { storage: String, path: String },
}

impl ParsedCloudSource {
    fn to_cache_string(&self) -> String {
        match self {
            Self::PickCode { storage, pick_code } => format!("pc:{storage}:{pick_code}"),
            Self::StoragePath { storage, path } => format!("path:{storage}:{path}"),
        }
    }

    fn from_cache_string(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix("pc:")
            && let Some((storage, pick_code)) = rest.split_once(':')
            && !pick_code.is_empty()
        {
            return Some(Self::PickCode {
                storage: storage.to_owned(),
                pick_code: pick_code.to_owned(),
            });
        }
        if let Some(rest) = trimmed.strip_prefix("pickcode:")
            && !rest.trim().is_empty()
        {
            return Some(Self::PickCode {
                storage: "115".to_owned(),
                pick_code: rest.trim().to_owned(),
            });
        }
        if let Some(rest) = trimmed.strip_prefix("storage:")
            && let Some((storage, path)) = rest.split_once(':')
            && !storage.trim().is_empty()
            && !path.trim().is_empty()
        {
            return Some(Self::StoragePath {
                storage: storage.trim().to_owned(),
                path: path.trim().to_owned(),
            });
        }
        if let Some(rest) = trimmed.strip_prefix("path:")
            && let Some((storage, path)) = rest.split_once(':')
            && !path.is_empty()
        {
            return Some(Self::StoragePath {
                storage: storage.to_owned(),
                path: path.to_owned(),
            });
        }
        if trimmed.starts_with('/') {
            return Some(Self::StoragePath {
                storage: "115".to_owned(),
                path: trimmed.to_owned(),
            });
        }
        None
    }
}

fn parse_port_from_addr(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(port) = trimmed.parse::<u16>() {
        return (port > 0).then_some(port);
    }
    trimmed
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .filter(|&p| p > 0)
}

fn push_normalized_strm_host(raw: &str, default_port: u16, push: &mut impl FnMut(String)) {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.contains("请填写") {
        return;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        if let Ok(u) = Url::parse(trimmed)
            && let Some(host) = u.host_str()
        {
            if let Some(port) = u.port() {
                push(format!("{host}:{port}"));
            } else if u.scheme().eq_ignore_ascii_case("https") {
                push(format!("{host}:443"));
            } else {
                push(format!("{host}:80"));
                if default_port != 80 {
                    push(format!("{host}:{default_port}"));
                }
            }
        }
        return;
    }
    // Check if host already includes explicit port (`host:port` or `[ipv6]:port`)
    if let Ok(u) = Url::parse(&format!("http://{trimmed}"))
        && let Some(host) = u.host_str()
        && let Some(port) = u.port()
    {
        push(format!("{host}:{port}"));
        return;
    }
    let std_host = hexgate_core::config::standard_strm_host_for_port(trimmed, default_port);
    if !std_host.is_empty() {
        push(std_host);
    }
}

/// Resolve Hexgate's own configured STRM host(s) matching Go `standardSTRMHost(cfg.System.Host)`
/// plus explicit `strm.redirect_host` / `system.public_host` / additional server port rules.
/// Only falls back to loopback on Hexgate's own playback port when NO host is configured at all.
fn resolve_standard_strm_hosts(state: &AppState, target: &EmbyProxyTarget) -> Vec<String> {
    let cfg = state.config.read();
    let playback_port = cfg.effective_playback_port_with_env();

    let target_port = resolve_target_listen_port(&cfg, target, playback_port);

    let mut hosts: Vec<String> = Vec::new();
    let push_unique = |hosts: &mut Vec<String>, h: String| {
        let t = h.trim().to_owned();
        if !t.is_empty() && !hosts.iter().any(|e| e.eq_ignore_ascii_case(&t)) {
            hosts.push(t);
        }
    };

    if let Some(srv) = resolve_additional_server(&cfg, target)
        && let Some(raw) = srv.extra.get("standard_strm_host").and_then(|v| v.as_str())
    {
        push_normalized_strm_host(raw, target_port, &mut |h| push_unique(&mut hosts, h));
    }
    if let Some(raw) = cfg
        .emby
        .extra
        .get("standard_strm_host")
        .and_then(|v| v.as_str())
    {
        push_normalized_strm_host(raw, target_port, &mut |h| push_unique(&mut hosts, h));
    }

    if !cfg.system.host.trim().is_empty() {
        let h = hexgate_core::config::standard_strm_host_for_port(&cfg.system.host, target_port);
        push_unique(&mut hosts, h);
        if target_port != playback_port {
            let h2 =
                hexgate_core::config::standard_strm_host_for_port(&cfg.system.host, playback_port);
            push_unique(&mut hosts, h2);
        }
    }
    if !cfg.system.public_host.trim().is_empty() {
        push_normalized_strm_host(&cfg.system.public_host, target_port, &mut |h| {
            push_unique(&mut hosts, h)
        });
    }
    if !cfg.strm.redirect_host.trim().is_empty() {
        push_normalized_strm_host(&cfg.strm.redirect_host, target_port, &mut |h| {
            push_unique(&mut hosts, h)
        });
        let norm = hexgate_core::config::normalize_strm_redirect_host(
            &cfg.strm.redirect_host,
            &cfg.system.host,
            target_port,
        );
        push_normalized_strm_host(&norm, target_port, &mut |h| push_unique(&mut hosts, h));
    }
    for task in &cfg.strm.tasks {
        let task_port = cfg.effective_strm_task_redirect_port(task);
        let eff = cfg.effective_strm_redirect_host(task);
        push_normalized_strm_host(&eff, task_port, &mut |h| push_unique(&mut hosts, h));
    }

    if hosts.is_empty() {
        push_unique(&mut hosts, format!("127.0.0.1:{target_port}"));
        push_unique(&mut hosts, format!("localhost:{target_port}"));
        push_unique(&mut hosts, format!("[::1]:{target_port}"));
        if target_port != 2083 {
            push_unique(&mut hosts, "127.0.0.1:2083".to_owned());
            push_unique(&mut hosts, "localhost:2083".to_owned());
            push_unique(&mut hosts, "[::1]:2083".to_owned());
        }
    }

    hosts
}

fn url_host_matches_allowed(parsed: &Url, allowed_hosts: &[String]) -> bool {
    if allowed_hosts.is_empty() {
        return false;
    }
    let Some(req_host) = parsed.host_str() else {
        return false;
    };
    let req_port = parsed.port_or_known_default();
    for raw_allowed in allowed_hosts {
        let trimmed = raw_allowed.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let candidate_str = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_owned()
        } else {
            format!("http://{trimmed}")
        };
        let Ok(cand) = Url::parse(&candidate_str) else {
            continue;
        };
        let Some(cand_host) = cand.host_str() else {
            continue;
        };
        if !req_host.eq_ignore_ascii_case(cand_host) {
            continue;
        }
        if cand.port().is_some() {
            if req_port == cand.port() {
                return true;
            }
        } else if trimmed.starts_with("https://") {
            if req_port == Some(443) {
                return true;
            }
        } else if trimmed.starts_with("http://") {
            if req_port == Some(80) {
                return true;
            }
        } else if matches!(req_port, Some(80) | Some(443)) {
            return true;
        }
    }
    false
}

/// Parse a Hexgate STRM / 302 URL strictly validated against configured `allowed_hosts`
/// (Go `extract115SourceFromString` parity). External third-party AList/OpenList `/d/*`
/// or foreign `/strm/api/302` URLs are NEVER captured.
fn parse_cloud_source_url(raw: &str, allowed_hosts: &[String]) -> Option<ParsedCloudSource> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || allowed_hosts.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !url_host_matches_allowed(&parsed, allowed_hosts) {
        return None;
    }
    let url_path = parsed.path();

    if url_path.eq_ignore_ascii_case("/strm/api/302") {
        let mut storage = "115".to_owned();
        let mut pick_code = String::new();
        let mut file_path = String::new();
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("storage") && !v.trim().is_empty() {
                storage = v.trim().to_owned();
            } else if (k.eq_ignore_ascii_case("pickcode") || k.eq_ignore_ascii_case("pick_code"))
                && !v.trim().is_empty()
            {
                pick_code = v.trim().to_owned();
            } else if k.eq_ignore_ascii_case("path") && !v.trim().is_empty() {
                file_path = v.trim().to_owned();
            }
        }
        if !pick_code.is_empty() {
            return Some(ParsedCloudSource::PickCode { storage, pick_code });
        }
        if !file_path.is_empty() {
            return Some(ParsedCloudSource::StoragePath {
                storage,
                path: file_path,
            });
        }
        return None;
    }

    if let Some(rest) = url_path.strip_prefix("/d/pickcode/") {
        let pc = rest.split('/').next().unwrap_or("");
        let decoded = urlencoding::decode(pc)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| pc.to_owned());
        if !decoded.is_empty() {
            return Some(ParsedCloudSource::PickCode {
                storage: "115".to_owned(),
                pick_code: decoded,
            });
        }
    }

    if let Some(rest) = url_path.strip_prefix("/d/")
        && let Some((st, fp)) = rest.split_once('/')
    {
        let storage = urlencoding::decode(st)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| st.to_owned());
        let path = urlencoding::decode(fp)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| fp.to_owned());
        if !storage.is_empty() && !path.is_empty() {
            return Some(ParsedCloudSource::StoragePath { storage, path });
        }
    }

    None
}

async fn resolve_strm_file_source(
    state: &AppState,
    allowed_hosts: &[String],
    emby_path: &str,
) -> Option<ParsedCloudSource> {
    let trimmed = emby_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 1. Direct URL stored in Emby Path / DirectStreamUrl
    if let Some(src) = parse_cloud_source_url(trimmed, allowed_hosts) {
        return Some(src);
    }
    // 2. Local `.strm` file path (translating `emby_strm_path` prefix -> `hexgate_strm_path`)
    if !trimmed.to_ascii_lowercase().ends_with(".strm") {
        return None;
    }
    let (emby_prefix, local_prefix) = {
        let cfg = state.config.read();
        (
            cfg.emby
                .emby_strm_path
                .trim()
                .trim_end_matches('/')
                .to_owned(),
            cfg.emby
                .hexgate_strm_path
                .trim()
                .trim_end_matches('/')
                .to_owned(),
        )
    };
    let candidate = if !emby_prefix.is_empty()
        && !local_prefix.is_empty()
        && let Some(suffix) = trimmed.strip_prefix(&emby_prefix)
    {
        format!("{local_prefix}{suffix}")
    } else {
        trimmed.to_owned()
    };
    if !tokio::fs::metadata(&candidate)
        .await
        .is_ok_and(|m| m.is_file())
    {
        return None;
    }
    let content = tokio::fs::read_to_string(&candidate).await.ok()?;
    let first_line = content.lines().find(|l| !l.trim().is_empty())?.trim();
    parse_cloud_source_url(first_line, allowed_hosts)
}

/// Normalize an upstream Emby server base URL into a deterministic cache namespace prefix
/// (D1-P1-2: prevents cross-server cache poisoning across primary + additional Emby servers).
fn emby_server_cache_scope(upstream_base_url: &str) -> String {
    upstream_base_url
        .trim()
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

pub(crate) fn scoped_emby_item_key(upstream_base_url: &str, item_id: &str) -> String {
    let scope = emby_server_cache_scope(upstream_base_url);
    if scope.is_empty() {
        item_id.to_owned()
    } else {
        format!("{scope}::{item_id}")
    }
}

/// Returns true if an `emby_source_cache` / `emby_path_cache` key (either legacy bare
/// `item_id` / `item_id|ms_id` or D1-P1-2 scoped `{scope}::item_id` / `{scope}::item_id|ms_id`)
/// refers to `item_id`.
pub(crate) fn key_matches_emby_item_id(key: &str, item_id: &str) -> bool {
    let id = item_id.trim();
    if id.is_empty() {
        return false;
    }
    let bare = key.rsplit_once("::").map(|(_, r)| r).unwrap_or(key);
    bare == id || bare.strip_prefix(id).is_some_and(|s| s.starts_with('|'))
}

fn scoped_emby_ms_key(upstream_base_url: &str, item_id: &str, ms_id: &str) -> String {
    let scope = emby_server_cache_scope(upstream_base_url);
    if scope.is_empty() {
        format!("{item_id}|{ms_id}")
    } else {
        format!("{scope}::{item_id}|{ms_id}")
    }
}

fn scoped_emby_item_user_key(upstream_base_url: &str, client_ip: &str, item_id: &str) -> String {
    let scope = emby_server_cache_scope(upstream_base_url);
    if scope.is_empty() {
        format!("{client_ip}|{item_id}")
    } else {
        format!("{scope}::{client_ip}|{item_id}")
    }
}

/// Insert an `emby_item_user_cache` entry with lazy TTL pruning and hard capacity cap (D6-P2-3).
fn cache_emby_item_user(state: &AppState, key: String, user_id: String) {
    cache_emby_item_user_with_limits(
        &state.emby_item_user_cache,
        key,
        user_id,
        Instant::now(),
        ITEM_USER_CACHE_TTL,
        ITEM_USER_CACHE_PRUNE_THRESHOLD,
        MAX_ITEM_USER_CACHE_ENTRIES,
    );
}

fn cache_emby_item_user_with_limits(
    cache: &DashMap<String, (String, Instant)>,
    key: String,
    user_id: String,
    now: Instant,
    ttl: Duration,
    prune_threshold: usize,
    max_entries: usize,
) {
    if cache.len() >= prune_threshold {
        cache.retain(|_, (_, expires_at)| *expires_at > now);
    }
    if max_entries > 0 {
        let target_len = if cache.contains_key(&key) {
            max_entries
        } else {
            max_entries.saturating_sub(1)
        };
        if cache.len() > target_len {
            let mut entries: Vec<(String, Instant)> = cache
                .iter()
                .filter(|e| e.key() != &key)
                .map(|e| (e.key().clone(), e.value().1))
                .collect();
            entries.sort_by_key(|(_, expires_at)| *expires_at);
            let to_evict = cache.len().saturating_sub(target_len);
            for (old_key, _) in entries.into_iter().take(to_evict) {
                cache.remove(&old_key);
            }
        }
    }
    cache.insert(key, (user_id, now + ttl));
}

fn insert_emby_source_cache_entry_with_limits(
    cache: &DashMap<String, (String, Instant)>,
    key: String,
    value: String,
    now: Instant,
    ttl: Duration,
    max_entries: usize,
) {
    if cache.len() >= max_entries {
        cache.retain(|_, (_, exp)| now < *exp);
    }
    if max_entries > 0 {
        let target_len = if cache.contains_key(&key) {
            max_entries
        } else {
            max_entries.saturating_sub(1)
        };
        if cache.len() > target_len {
            let mut entries: Vec<(String, Instant)> = cache
                .iter()
                .filter(|e| e.key() != &key)
                .map(|e| (e.key().clone(), e.value().1))
                .collect();
            entries.sort_by_key(|(_, expires_at)| *expires_at);
            let to_evict = cache.len().saturating_sub(target_len);
            for (old_key, _) in entries.into_iter().take(to_evict) {
                cache.remove(&old_key);
            }
        }
    }
    cache.insert(key, (value, now + ttl));
}

#[allow(clippy::too_many_arguments)]
fn cache_emby_source_memory_opts_with_limits(
    cache: &DashMap<String, (String, Instant)>,
    upstream_base_url: &str,
    item_id: &str,
    ms_id: Option<&str>,
    src: &ParsedCloudSource,
    also_cache_bare_item: bool,
    now: Instant,
    ttl: Duration,
    max_entries: usize,
) {
    let encoded = src.to_cache_string();
    if let Some(ms) = ms_id.map(str::trim).filter(|s| !s.is_empty()) {
        insert_emby_source_cache_entry_with_limits(
            cache,
            scoped_emby_ms_key(upstream_base_url, item_id, ms),
            encoded.clone(),
            now,
            ttl,
            max_entries,
        );
    }
    if also_cache_bare_item {
        insert_emby_source_cache_entry_with_limits(
            cache,
            scoped_emby_item_key(upstream_base_url, item_id),
            encoded,
            now,
            ttl,
            max_entries,
        );
    }
}

fn cache_emby_source_memory_opts(
    state: &AppState,
    upstream_base_url: &str,
    item_id: &str,
    ms_id: Option<&str>,
    src: &ParsedCloudSource,
    also_cache_bare_item: bool,
) {
    cache_emby_source_memory_opts_with_limits(
        &state.emby_source_cache,
        upstream_base_url,
        item_id,
        ms_id,
        src,
        also_cache_bare_item,
        Instant::now(),
        SOURCE_CACHE_TTL,
        MAX_SOURCE_CACHE_ENTRIES,
    );
}

/// Cache resolved `item_id -> cloud_source` in memory AND asynchronously persist to SQLite
/// `emby_path_cache` (Audit 2.5, scoped by `upstream_base_url` per D1-P1-2) so restarts avoid
/// cold upstream Emby `/Items` roundtrips without cross-server collisions.
/// When `also_cache_bare_item == false` (multi-version items), ONLY caches `scope::item_id|ms_id`.
fn cache_emby_source_opts(
    state: &AppState,
    upstream_base_url: &str,
    item_id: &str,
    ms_id: Option<&str>,
    src: &ParsedCloudSource,
    also_cache_bare_item: bool,
) {
    cache_emby_source_memory_opts(
        state,
        upstream_base_url,
        item_id,
        ms_id,
        src,
        also_cache_bare_item,
    );
    let cache_str = src.to_cache_string();
    let iid = scoped_emby_item_key(upstream_base_url, item_id);
    let ms_key = ms_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|ms| scoped_emby_ms_key(upstream_base_url, item_id, ms));
    let store = state.store.clone();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if also_cache_bare_item {
                let _ = store.upsert_emby_path_cache(&iid, &cache_str).await;
            }
            if let Some(mk) = ms_key {
                let _ = store.upsert_emby_path_cache(&mk, &cache_str).await;
            }
        });
    }
}

fn cache_emby_source(
    state: &AppState,
    upstream_base_url: &str,
    item_id: &str,
    ms_id: Option<&str>,
    src: &ParsedCloudSource,
) {
    cache_emby_source_opts(state, upstream_base_url, item_id, ms_id, src, true);
}

fn lookup_cached_emby_source(
    state: &AppState,
    upstream_base_url: &str,
    item_id: &str,
    ms_id: Option<&str>,
) -> Option<ParsedCloudSource> {
    let now = Instant::now();
    if let Some(ms) = ms_id.map(str::trim).filter(|s| !s.is_empty()) {
        let key = scoped_emby_ms_key(upstream_base_url, item_id, ms);
        if let Some(e) = state.emby_source_cache.get(&key)
            && now < e.1
        {
            return ParsedCloudSource::from_cache_string(&e.0);
        }
        // D1-P1-3: NEVER fall back to bare `item_id` when a specific MediaSourceId was requested!
        return None;
    }
    let bare_key = scoped_emby_item_key(upstream_base_url, item_id);
    if let Some(e) = state.emby_source_cache.get(&bare_key)
        && now < e.1
    {
        return ParsedCloudSource::from_cache_string(&e.0);
    }
    None
}

/// Look up `item_id -> cloud_source` from in-memory L1 cache first, falling back to persistent
/// SQLite `emby_path_cache` on memory miss before calling upstream Emby `/Items` (Audit 2.5).
async fn lookup_cached_emby_source_persistent(
    state: &AppState,
    upstream_base_url: &str,
    item_id: &str,
    ms_id: Option<&str>,
) -> Option<ParsedCloudSource> {
    if let Some(mem) = lookup_cached_emby_source(state, upstream_base_url, item_id, ms_id) {
        return Some(mem);
    }
    if let Some(ms) = ms_id.map(str::trim).filter(|s| !s.is_empty()) {
        let key = scoped_emby_ms_key(upstream_base_url, item_id, ms);
        if let Ok(Some(raw)) = state.store.get_emby_path_cache(&key).await
            && let Some(parsed) = ParsedCloudSource::from_cache_string(&raw)
        {
            // D1-P1-3: NEVER poison bare `item_id` on SQLite recovery of `item_id|ms`!
            cache_emby_source_memory_opts(
                state,
                upstream_base_url,
                item_id,
                Some(ms),
                &parsed,
                false,
            );
            return Some(parsed);
        }
        // D1-P1-3: NEVER fall back to bare `item_id` when a specific MediaSourceId was requested!
        return None;
    }
    let bare_key = scoped_emby_item_key(upstream_base_url, item_id);
    if let Ok(Some(raw)) = state.store.get_emby_path_cache(&bare_key).await
        && let Some(parsed) = ParsedCloudSource::from_cache_string(&raw)
    {
        cache_emby_source_memory_opts(state, upstream_base_url, item_id, None, &parsed, true);
        return Some(parsed);
    }
    None
}

/// Perform an Emby/Jellyfin `/Items` GET using `X-Emby-Token` header ONLY (never `?api_key=`),
/// automatically falling back from `/emby/Items?...` to `/Items?...` on 404 (Jellyfin compat).
async fn fetch_emby_items_json(
    state: &AppState,
    upstream: &UpstreamTarget,
    ids: &str,
    fields: &str,
    timeout: Duration,
) -> Option<Value> {
    if upstream.api_key.is_empty() {
        return None;
    }
    let base = upstream.base_url.trim_end_matches('/');
    let enc_ids = urlencoding::encode(ids);
    let primary_url = if base.ends_with("/emby") {
        format!("{base}/Items?Ids={enc_ids}&Fields={fields}")
    } else {
        format!("{base}/emby/Items?Ids={enc_ids}&Fields={fields}")
    };

    let resp = state
        .proxy_http
        .get(&primary_url)
        .header("X-Emby-Token", &upstream.api_key)
        .timeout(timeout)
        .send()
        .await
        .ok()?;

    let resp = if resp.status() == reqwest::StatusCode::NOT_FOUND && !base.ends_with("/emby") {
        let fallback_url = format!("{base}/Items?Ids={enc_ids}&Fields={fields}");
        state
            .proxy_http
            .get(&fallback_url)
            .header("X-Emby-Token", &upstream.api_key)
            .timeout(timeout)
            .send()
            .await
            .ok()?
    } else {
        resp
    };

    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

async fn fetch_emby_item_cloud_source(
    state: &AppState,
    upstream: &UpstreamTarget,
    allowed_hosts: &[String],
    item_id: &str,
    ms_id: Option<&str>,
) -> Option<ParsedCloudSource> {
    let doc = fetch_emby_items_json(
        state,
        upstream,
        item_id,
        "Path,MediaSources",
        Duration::from_secs(5),
    )
    .await?;
    let item = doc.get("Items")?.as_array()?.first()?;
    let target_ms = ms_id.map(str::trim).filter(|s| !s.is_empty());

    // P1-03: Strict MediaSource matching (Go `redir302_playbackinfo.go:1007-1035` parity):
    // - If caller explicitly passed `mediaSourceId`, inspect ONLY that MediaSource and return
    //   `None` if missing or not a Hexgate STRM (NEVER fall back to another version!).
    // - If `ms_id.is_none()` and `sources.len() > 1`, return `None` to avoid multi-version mismatch.
    if let Some(sources) = item.get("MediaSources").and_then(Value::as_array)
        && !sources.is_empty()
    {
        if let Some(wanted_ms) = target_ms {
            let ms = sources.iter().find(|s| {
                s.get("Id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|id| id.eq_ignore_ascii_case(wanted_ms))
            })?;
            for field in ["Path", "DirectStreamUrl"] {
                if let Some(p) = ms.get(field).and_then(Value::as_str)
                    && let Some(parsed) = resolve_strm_file_source(state, allowed_hosts, p).await
                {
                    cache_emby_source_opts(
                        state,
                        &upstream.base_url,
                        item_id,
                        Some(wanted_ms),
                        &parsed,
                        sources.len() <= 1,
                    );
                    return Some(parsed);
                }
            }
            return None;
        }

        if sources.len() > 1 {
            return None;
        }

        let sole = &sources[0];
        let mut saw_any_path = false;
        for field in ["Path", "DirectStreamUrl"] {
            if let Some(p) = sole
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                saw_any_path = true;
                if let Some(parsed) = resolve_strm_file_source(state, allowed_hosts, p).await {
                    let sole_id = sole.get("Id").and_then(Value::as_str);
                    cache_emby_source(state, &upstream.base_url, item_id, sole_id, &parsed);
                    return Some(parsed);
                }
            }
        }
        if saw_any_path {
            return None;
        }
    } else if target_ms.is_some() {
        return None;
    }

    if let Some(p) = item.get("Path").and_then(Value::as_str)
        && let Some(parsed) = resolve_strm_file_source(state, allowed_hosts, p).await
    {
        cache_emby_source(state, &upstream.base_url, item_id, None, &parsed);
        return Some(parsed);
    }
    None
}

// =============================================================================
// P2-01 Proxy Policy Helpers (no_redirect_policy, Danmu Stub, Async Progress)
// =============================================================================

fn parse_yaml_bool_flag(val: &serde_yaml_ng::Value) -> Option<bool> {
    if let Some(b) = val.as_bool() {
        return Some(b);
    }
    if let Some(s) = val.as_str() {
        let low = s.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "true" | "1" | "on" | "yes") {
            return Some(true);
        }
        if matches!(low.as_str(), "false" | "0" | "off" | "no") {
            return Some(false);
        }
    }
    None
}

fn no_redirect_policy_env_override() -> Option<bool> {
    static ENV_OVERRIDE: OnceLock<Option<bool>> = OnceLock::new();
    *ENV_OVERRIDE.get_or_init(|| {
        let env_val = std::env::var("HEXGATE_NO_REDIRECT_POLICY").ok()?;
        let low = env_val.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "true" | "1" | "on" | "yes") {
            Some(true)
        } else if matches!(low.as_str(), "false" | "0" | "off" | "no") {
            Some(false)
        } else {
            None
        }
    })
}

fn emby_proxy_target_cache_key(target: &EmbyProxyTarget) -> String {
    match target {
        EmbyProxyTarget::Primary => "primary".to_owned(),
        EmbyProxyTarget::Additional {
            listen_port,
            server_id,
        } => format!("add:{server_id}:{listen_port}"),
        EmbyProxyTarget::AdditionalByIndex(i) => format!("idx:{i}"),
        EmbyProxyTarget::AdditionalSlot(slot) => {
            let guard = slot.read();
            format!("slot:{}:{}", guard.server_id, guard.listen_port)
        }
    }
}

fn compute_proxy_policy_digest(
    cfg: &HexgateConfig,
    target: &EmbyProxyTarget,
    no_redirect_policy: bool,
) -> u64 {
    let mut h = DefaultHasher::new();
    no_redirect_policy.hash(&mut h);
    cfg.server.listen_addr.hash(&mut h);
    cfg.server.playback_listen_addr.hash(&mut h);
    cfg.system.host.hash(&mut h);
    cfg.system.public_host.hash(&mut h);
    cfg.strm.redirect_host.hash(&mut h);
    cfg.emby.url.hash(&mut h);
    cfg.emby
        .extra
        .get("standard_strm_host")
        .and_then(|v| v.as_str())
        .hash(&mut h);
    if let Some(srv) = resolve_additional_server(cfg, target) {
        srv.port.hash(&mut h);
        srv.url.hash(&mut h);
        srv.extra
            .get("standard_strm_host")
            .and_then(|v| v.as_str())
            .hash(&mut h);
    }
    cfg.strm.tasks.len().hash(&mut h);
    for task in &cfg.strm.tasks {
        task.redirect_port.hash(&mut h);
        cfg.effective_strm_redirect_host(task).hash(&mut h);
    }
    h.finish()
}

fn is_no_redirect_policy_enabled_with_cfg(cfg: &HexgateConfig, target: &EmbyProxyTarget) -> bool {
    if let Some(env_flag) = no_redirect_policy_env_override() {
        return env_flag;
    }
    if let Some(srv) = resolve_additional_server(cfg, target)
        && let Some(val) = srv.extra.get("no_redirect_policy")
        && let Some(b) = parse_yaml_bool_flag(val)
    {
        return b;
    }
    for map in [
        &cfg.emby.extra,
        &cfg.system.extra,
        &cfg.server.extra,
        &cfg.strm.extra,
    ] {
        if let Some(val) = map.get("no_redirect_policy")
            && let Some(b) = parse_yaml_bool_flag(val)
        {
            return b;
        }
    }
    false
}

/// Resolve cached `(allowed_hosts, no_redirect_policy)` for `target` without reallocating or
/// parsing env vars on every request, automatically refreshing when config changes.
fn resolve_emby_proxy_policy(state: &AppState, target: &EmbyProxyTarget) -> (Arc<[String]>, bool) {
    let target_key = emby_proxy_target_cache_key(target);
    let (digest, no_redirect_policy) = {
        let cfg = state.config.read();
        let no_redir = is_no_redirect_policy_enabled_with_cfg(&cfg, target);
        (
            compute_proxy_policy_digest(&cfg, target, no_redir),
            no_redir,
        )
    };
    if let Some(entry) = state.emby_proxy_policy_cache.get(&target_key)
        && entry.config_digest == digest
    {
        return (Arc::clone(&entry.allowed_hosts), entry.no_redirect_policy);
    }
    let allowed_hosts: Arc<[String]> = resolve_standard_strm_hosts(state, target).into();
    state.emby_proxy_policy_cache.insert(
        target_key,
        crate::state::CachedEmbyProxyPolicy {
            config_digest: digest,
            allowed_hosts: Arc::clone(&allowed_hosts),
            no_redirect_policy,
        },
    );
    (allowed_hosts, no_redirect_policy)
}

#[allow(dead_code)]
fn is_no_redirect_policy_enabled(state: &AppState, target: &EmbyProxyTarget) -> bool {
    let cfg = state.config.read();
    is_no_redirect_policy_enabled_with_cfg(&cfg, target)
}

fn is_emby_danmu_request(path: &str) -> bool {
    path.to_ascii_lowercase().starts_with("/emby/api/danmu/")
}

fn respond_empty_danmu(path: &str) -> Response {
    if path.to_ascii_lowercase().ends_with("/raw") {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(CACHE_CONTROL, "public, max-age=300")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::OK.into_response());
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .header(CACHE_CONTROL, "public, max-age=300")
        .body(Body::from("[]"))
        .unwrap_or_else(|_| StatusCode::OK.into_response())
}

fn is_async_playback_progress_request(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && path
            .to_ascii_lowercase()
            .ends_with("/sessions/playing/progress")
}

fn async_progress_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_ASYNC_PROGRESS_WORKERS)))
}

async fn handle_async_playback_progress(
    state: &AppState,
    upstream: &UpstreamTarget,
    client_ip: &str,
    req: Request,
) -> Response {
    let Ok(permit) = async_progress_semaphore().clone().try_acquire_owned() else {
        return StatusCode::NO_CONTENT.into_response();
    };

    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let Some(upstream_url) = build_upstream_url(&upstream.base_url, &uri) else {
        drop(permit);
        return StatusCode::NO_CONTENT.into_response();
    };
    let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_PROGRESS_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            drop(permit);
            return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large\n").into_response();
        }
    };

    let out_headers =
        copy_request_headers_for_upstream(&headers, client_ip, &upstream_url, true, false, false);
    let http = state.proxy_http.clone();
    tokio::spawn(async move {
        let _permit = permit;
        match http
            .post(&upstream_url)
            .headers(out_headers)
            .body(body_bytes)
            .timeout(Duration::from_secs(5))
            .send()
            .await
        {
            Ok(resp) => {
                let _ = resp.bytes().await;
            }
            Err(e) => {
                warn!(error = %e, uri = %uri, "async Emby playback progress forward failed");
            }
        }
    });

    StatusCode::NO_CONTENT.into_response()
}

// =============================================================================
// Main Dispatcher
// =============================================================================

async fn handle_emby_proxy(
    State(state): State<AppState>,
    target_override: Option<Extension<EmbyProxyTargetOverride>>,
    target_ext: Option<Extension<EmbyProxyTarget>>,
    local_shutdown_ext: Option<Extension<EmbyListenerShutdown>>,
    OptionalPeerIp(peer_ip): OptionalPeerIp,
    req: Request,
) -> Response {
    let target = target_override
        .map(|Extension(o)| o.0)
        .or_else(|| target_ext.map(|Extension(t)| t))
        .unwrap_or(EmbyProxyTarget::Primary);
    let local_shutdown_rx = local_shutdown_ext.map(|Extension(s)| s.0);
    let path = match canonicalize_emby_proxy_path(req.uri().path()) {
        Ok(p) => p,
        Err(()) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "malformed request path" })),
            )
                .into_response();
        }
    };

    // 1. P0 Security: ALWAYS block Emby ForgotPassword endpoints with 403 Forbidden
    if is_forgot_password_path(&path) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "password reset is disabled" })),
        )
            .into_response();
    }

    let Some(upstream) = resolve_upstream_target(&state, &target) else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "emby upstream url is not configured" })),
        )
            .into_response();
    };

    let peer_addr = peer_ip.map(|ip| SocketAddr::new(ip, 0));
    let client_ip = {
        let cfg = state.config.read();
        extract_client_ip(&cfg, req.headers(), peer_addr)
    };

    // 2. WebSocket Upgrade (`/embywebsocket`, `/socket`)
    if is_websocket_upgrade(req.headers(), &path) {
        return handle_websocket_proxy(state, upstream, client_ip, local_shutdown_rx, req).await;
    }

    let (allowed_hosts, no_redirect_policy) = resolve_emby_proxy_policy(&state, &target);

    // 2b. P2-01: Respect `no_redirect_policy` switch — bypass all 302/proxy intercepts cleanly
    if no_redirect_policy {
        return proxy_http_transparent(
            &state,
            &upstream,
            &allowed_hosts,
            &client_ip,
            peer_ip,
            req,
            true,
        )
        .await;
    }

    // 2c. P2-01: Static empty `/emby/api/danmu/*` response intercept (matches Go `respondEmptyDanmu`)
    if is_emby_danmu_request(&path) {
        return respond_empty_danmu(&path);
    }

    let method = req.method().clone();
    let uri = req.uri().clone();

    // 2d. P2-01: Immediate HTTP 204 + async upstream forward for `POST */Sessions/Playing/Progress`
    if is_async_playback_progress_request(&method, &path)
        && !upstream.base_url.is_empty()
        && extract_emby_token(req.headers(), uri.query()).is_some()
    {
        return handle_async_playback_progress(&state, &upstream, &client_ip, req).await;
    }

    // 3. `/MediaSegments/{id}` or `/Items/{id}/MediaSegments` real-time segment injection
    if method == Method::GET
        && let Some(item_id) = match_media_segments(&path)
    {
        let seg_enabled = state.config.read().emby.media_segments.enabled;
        if seg_enabled {
            return handle_media_segments_intercept(
                &state,
                &upstream,
                &item_id,
                &uri,
                req.headers(),
                &client_ip,
            )
            .await;
        }
    }

    // 4. `/Items/{id}/PlaybackInfo` interception (preheat & direct-link rewrite)
    if let Some(item_id) = match_playback_info(&path) {
        return handle_playback_info_intercept(
            state,
            upstream,
            allowed_hosts,
            item_id,
            client_ip,
            peer_ip,
            req,
        )
        .await;
    }

    // 5. `/Videos/{id}/stream*`, `/Audio/{id}/stream*`, `/Items/{id}/Download*` interception
    if (method == Method::GET || method == Method::HEAD)
        && let Some(item_id) = match_media_stream_or_download(&path)
    {
        return handle_media_stream_intercept(
            state,
            upstream,
            allowed_hosts,
            item_id,
            client_ip,
            peer_ip,
            req,
        )
        .await;
    }

    // 6. Item detail & episode list `Chapters` injection + auth-first debounced detail preheat
    if method == Method::GET {
        let (seg_enabled, merge_chapters, detail_preheat, playback_preheat, debounce_ms) = {
            let cfg = state.config.read();
            (
                cfg.emby.media_segments.enabled,
                cfg.emby.media_segments.merge_chapters,
                cfg.emby.detail_preheat_enabled,
                cfg.emby.playback_preheat_enabled,
                effective_emby_detail_preheat_debounce_ms(&cfg),
            )
        };
        if let Some((item_id, path_uid)) = match_item_detail(&path) {
            // Audit 5.8: Verify a valid Emby token BEFORE caching item->user mapping or scheduling
            // detail preheat (never preheat on unauthenticated or forged-token requests!).
            let hint_uid = path_uid.or_else(|| extract_emby_user_id(req.headers(), uri.query()));
            if let Some(tok) = extract_emby_token(req.headers(), uri.query())
                && let Some(verified_uid) = verify_emby_token_for_upstream(
                    &state,
                    &upstream.base_url,
                    &upstream.api_key,
                    &tok,
                    hint_uid.as_deref(),
                    extract_emby_device_id(req.headers(), uri.query()).as_deref(),
                )
                .await
            {
                if !verified_uid.is_empty() {
                    cache_emby_item_user(
                        &state,
                        scoped_emby_item_user_key(&upstream.base_url, &client_ip, &item_id),
                        verified_uid.clone(),
                    );
                }
                if playback_preheat && detail_preheat {
                    schedule_detail_preheat(
                        &state,
                        &upstream,
                        &allowed_hosts,
                        &item_id,
                        &verified_uid,
                        &client_ip,
                        &extract_user_agent(req.headers()),
                        Duration::from_millis(debounce_ms),
                    );
                }
            }
            if seg_enabled {
                if merge_chapters {
                    return handle_item_chapters_intercept(
                        &state,
                        &upstream,
                        Some(&item_id),
                        &uri,
                        req.headers(),
                        &client_ip,
                    )
                    .await;
                } else {
                    spawn_segment_backfill_check(
                        state.clone(),
                        upstream.clone(),
                        item_id,
                        "detail_view",
                        60,
                    );
                }
            }
        } else if seg_enabled && merge_chapters && match_episode_list(&path, uri.query()) {
            return handle_item_chapters_intercept(
                &state,
                &upstream,
                None,
                &uri,
                req.headers(),
                &client_ip,
            )
            .await;
        }
    }

    // 7. General transparent HTTP reverse proxy (+ upstream 302/307 STRM Location single-hop rewrite)
    proxy_http_transparent(
        &state,
        &upstream,
        &allowed_hosts,
        &client_ip,
        peer_ip,
        req,
        false,
    )
    .await
}

// =============================================================================
// Bidirectional WebSocket Proxy (`axum::extract::ws` <-> `tokio-tungstenite`)
// =============================================================================

fn is_valid_wire_close_code(code: u16) -> bool {
    // RFC 6455: 1005 (No Status), 1006 (Abnormal), 1015 (TLS Handshake) MUST NOT be sent on the wire
    !matches!(code, 1005 | 1006 | 1015) && code >= 1000
}

fn axum_close_to_tung(frame: Option<AxumCloseFrame>) -> Option<TungCloseFrame> {
    let cf = frame?;
    if !is_valid_wire_close_code(cf.code) {
        return None;
    }
    Some(TungCloseFrame {
        code: TungCloseCode::from(cf.code),
        reason: cf.reason.to_string().into(),
    })
}

fn tung_close_to_axum(frame: Option<TungCloseFrame>) -> Option<AxumCloseFrame> {
    let cf = frame?;
    let code: u16 = cf.code.into();
    if !is_valid_wire_close_code(code) {
        return None;
    }
    Some(AxumCloseFrame {
        code,
        reason: cf.reason.to_string().into(),
    })
}

/// Build an upstream WebSocket client handshake request matching Go `resolveEmbyProxyHost` (P0-1):
/// - Skips `"host"` in the forwarded client header loop so `into_client_request()`'s `Host` is NEVER duplicated
///   (duplicate `Host` causes Emby/Jellyfin Kestrel to return 400 -> 502).
/// - Replaces the single `Host` header with `resolve_emby_proxy_host(headers, &parsed_http, true)`.
fn build_upstream_ws_request(
    http_url: &str,
    headers: &HeaderMap,
    client_ip: &str,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, ()> {
    let ws_url = if let Some(rest) = http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_url.to_owned()
    };

    let mut ws_req = ws_url.as_str().into_client_request().map_err(|_| ())?;
    for (k, v) in headers {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host"
                | "connection"
                | "upgrade"
                | "sec-websocket-key"
                | "sec-websocket-version"
                | "sec-websocket-extensions"
                | "sec-websocket-accept"
                | "x-forwarded-for"
                | "x-real-ip"
                | "content-length"
        ) {
            continue;
        }
        if let (Ok(hk), Ok(hv)) = (
            tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(k.as_str().as_bytes()),
            tokio_tungstenite::tungstenite::http::HeaderValue::from_bytes(v.as_bytes()),
        ) {
            ws_req.headers_mut().append(hk, hv);
        }
    }
    if let Ok(parsed_http) = Url::parse(http_url)
        && let Some(resolved_host) = resolve_emby_proxy_host(headers, &parsed_http, true)
        && let Ok(hv) = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&resolved_host)
    {
        ws_req.headers_mut().insert("host", hv);
    }
    if !client_ip.is_empty()
        && let Ok(hv) = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(client_ip)
    {
        ws_req.headers_mut().insert("x-forwarded-for", hv.clone());
        ws_req.headers_mut().insert("x-real-ip", hv);
    }
    Ok(ws_req)
}

async fn handle_websocket_proxy(
    state: AppState,
    upstream: UpstreamTarget,
    client_ip: String,
    local_shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
    req: Request,
) -> Response {
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let Some(http_url) = build_upstream_url(&upstream.base_url, &uri) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };

    use axum::extract::FromRequestParts as _;
    let (mut parts, _body) = req.into_parts();
    let mut ws_upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };

    // Audit 5.13 + P0-1: Connect to upstream WS BEFORE upgrading client with strictly one Host header
    let Ok(ws_req) = build_upstream_ws_request(&http_url, &headers, &client_ip) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };

    let (upstream_ws, upstream_resp) = match tokio::time::timeout(
        WS_UPSTREAM_CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async(ws_req),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            warn!(error = %e, "failed to connect to upstream emby websocket");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("upstream websocket connect failed: {e}") })),
            )
                .into_response();
        }
        Err(_) => {
            warn!("upstream emby websocket connect timed out after 10s");
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({ "error": "upstream websocket connect timed out" })),
            )
                .into_response();
        }
    };

    if let Some(selected_proto) = upstream_resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ws_upgrade = ws_upgrade.protocols([selected_proto.to_owned()]);
    }

    ws_upgrade.on_upgrade(move |client_ws| async move {
        if let Err(e) =
            bridge_websocket_streams(state, local_shutdown_rx, client_ws, upstream_ws).await
        {
            debug!(error = %e, "emby websocket bridge closed");
        }
    })
}

async fn wait_for_optional_shutdown(rx: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    match rx {
        Some(watch_rx) => {
            if *watch_rx.borrow() {
                return;
            }
            loop {
                if watch_rx.changed().await.is_err() || *watch_rx.borrow() {
                    return;
                }
            }
        }
        None => std::future::pending().await,
    }
}

async fn bridge_websocket_streams(
    state: AppState,
    mut local_shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
    client_ws: WebSocket,
    upstream_ws: WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
) -> anyhow::Result<()> {
    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut up_tx, mut up_rx) = upstream_ws.split();
    let mut shutdown_rx = state.shutdown_rx();

    if *shutdown_rx.borrow() || local_shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
        let _ = client_tx.send(AxumWsMsg::Close(None)).await;
        let _ = up_tx.send(TungMsg::Close(None)).await;
        return Ok(());
    }

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = client_tx.send(AxumWsMsg::Close(None)).await;
                    let _ = up_tx.send(TungMsg::Close(None)).await;
                    break;
                }
            }
            _ = wait_for_optional_shutdown(&mut local_shutdown_rx) => {
                let _ = client_tx.send(AxumWsMsg::Close(None)).await;
                let _ = up_tx.send(TungMsg::Close(None)).await;
                break;
            }
            from_client = client_rx.next() => {
                match from_client {
                    Some(Ok(AxumWsMsg::Text(t))) => {
                        if up_tx.send(TungMsg::Text(t.to_string().into())).await.is_err() { break; }
                    }
                    Some(Ok(AxumWsMsg::Binary(b))) => {
                        if up_tx.send(TungMsg::Binary(b)).await.is_err() { break; }
                    }
                    Some(Ok(AxumWsMsg::Ping(p))) => {
                        if up_tx.send(TungMsg::Ping(p)).await.is_err() { break; }
                    }
                    Some(Ok(AxumWsMsg::Pong(p))) => {
                        if up_tx.send(TungMsg::Pong(p)).await.is_err() { break; }
                    }
                    Some(Ok(AxumWsMsg::Close(frame))) => {
                        let _ = up_tx.send(TungMsg::Close(axum_close_to_tung(frame))).await;
                        break;
                    }
                    None => {
                        let _ = up_tx.send(TungMsg::Close(None)).await;
                        break;
                    }
                    Some(Err(_)) => break,
                }
            }
            from_upstream = up_rx.next() => {
                match from_upstream {
                    Some(Ok(TungMsg::Text(t))) => {
                        if client_tx.send(AxumWsMsg::Text(t.to_string().into())).await.is_err() { break; }
                    }
                    Some(Ok(TungMsg::Binary(b))) => {
                        if client_tx.send(AxumWsMsg::Binary(b)).await.is_err() { break; }
                    }
                    Some(Ok(TungMsg::Ping(p))) => {
                        if client_tx.send(AxumWsMsg::Ping(p)).await.is_err() { break; }
                    }
                    Some(Ok(TungMsg::Pong(p))) => {
                        if client_tx.send(AxumWsMsg::Pong(p)).await.is_err() { break; }
                    }
                    Some(Ok(TungMsg::Close(frame))) => {
                        let _ = client_tx.send(AxumWsMsg::Close(tung_close_to_axum(frame))).await;
                        break;
                    }
                    None => {
                        let _ = client_tx.send(AxumWsMsg::Close(None)).await;
                        break;
                    }
                    Some(Ok(TungMsg::Frame(_))) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
    Ok(())
}

// =============================================================================
// PlaybackInfo Interception (Source Discovery, Preheat & Direct-Link Rewrite)
// =============================================================================

fn is_emby_playback_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let parse_str = if trimmed.starts_with('/') {
        format!("http://hexgate.local{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let Ok(u) = Url::parse(&parse_str) else {
        return false;
    };
    let p = u.path().to_ascii_lowercase();
    p.starts_with("/emby/videos/")
        || p.starts_with("/videos/")
        || p.starts_with("/emby/audio/")
        || p.starts_with("/audio/")
}

fn is_non_standard_strm_playback_path(raw: &str, allowed_hosts: &[String]) -> bool {
    let trimmed = raw.trim();
    let Ok(u) = Url::parse(trimmed) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return false;
    }
    if parse_cloud_source_url(trimmed, allowed_hosts).is_some() {
        return false;
    }
    !is_emby_playback_url(trimmed)
}

fn rewrite_non_standard_strm_to_emby(doc: &mut Value, allowed_hosts: &[String]) -> bool {
    let Some(sources) = doc.get_mut("MediaSources").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for ms in sources.iter_mut() {
        let Some(obj) = ms.as_object_mut() else {
            continue;
        };
        let is_non_std = obj
            .get("Path")
            .and_then(Value::as_str)
            .is_some_and(|p| is_non_standard_strm_playback_path(p, allowed_hosts));
        if !is_non_std {
            continue;
        }
        let fallback = ["DirectStreamUrl", "TranscodingUrl"].iter().find_map(|k| {
            obj.get(*k)
                .and_then(Value::as_str)
                .filter(|v| is_emby_playback_url(v))
                .map(str::to_owned)
        });
        if let Some(fb) = fallback {
            obj.insert("Path".into(), Value::String(fb));
            changed = true;
        }
    }
    changed
}

fn rewrite_remaining_strm_urls_and_sign(
    state: &AppState,
    doc: &mut Value,
    allowed_hosts: &[String],
    client_headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    emby_uid: &str,
    sign_urls: bool,
) -> bool {
    let Some(sources) = doc.get_mut("MediaSources").and_then(Value::as_array_mut) else {
        return false;
    };
    let req_host = client_headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let scheme = resolve_request_scheme(state, client_headers, peer_ip);
    let secret = sign_urls.then(|| state.strm_sign_secret_bytes());
    let mut changed = false;

    for ms in sources.iter_mut() {
        let Some(obj) = ms.as_object_mut() else {
            continue;
        };
        for key in ["Path", "DirectStreamUrl", "TranscodingUrl"] {
            let Some(raw) = obj.get(key).and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            if parse_cloud_source_url(&raw, allowed_hosts).is_none() {
                continue;
            }
            let Ok(mut parsed) = Url::parse(&raw) else {
                continue;
            };
            let mut next_url = if let Some(host_str) = req_host {
                let rebuilt = format!(
                    "{scheme}://{host_str}{}{}",
                    parsed.path(),
                    parsed.query().map(|q| format!("?{q}")).unwrap_or_default()
                );
                if let Ok(u) = Url::parse(&rebuilt) {
                    parsed = u;
                }
                parsed.to_string()
            } else {
                raw.clone()
            };
            if let Some(ref sec) = secret {
                next_url = sign_playback_url(
                    sec,
                    &next_url,
                    emby_uid,
                    DEFAULT_PLAYBACK_SIGNATURE_TTL_SECS,
                );
            }
            if next_url != raw {
                obj.insert(key.into(), Value::String(next_url));
                changed = true;
            }
        }
    }
    changed
}

const EXPIRED_NOTICE_LOCAL_PATH: &str = "/hexgate/expired-notice.mp4";
const EXPIRED_NOTICE_FILE_NAME: &str = "账号过期提示.mp4";

fn build_expired_notice_url_for_request(
    state: &AppState,
    client_headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> String {
    if let Some(host) = client_headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let scheme = resolve_request_scheme(state, client_headers, peer_ip);
        format!("{scheme}://{host}{EXPIRED_NOTICE_LOCAL_PATH}")
    } else {
        EXPIRED_NOTICE_LOCAL_PATH.to_owned()
    }
}

/// Always serve the local embedded/disk `/hexgate/expired-notice.mp4` notice video without
/// querying cloud 115 storage (zero latency, zero 115 API quota, deterministic playback).
pub(crate) async fn resolve_expired_notice_url_for_request(
    state: &AppState,
    client_headers: &HeaderMap,
    _client_ip: &str,
    peer_ip: Option<IpAddr>,
) -> (String, String) {
    (
        build_expired_notice_url_for_request(state, client_headers, peer_ip),
        EXPIRED_NOTICE_FILE_NAME.to_owned(),
    )
}

async fn handle_playback_info_intercept(
    state: AppState,
    upstream: UpstreamTarget,
    allowed_hosts: Arc<[String]>,
    item_id: String,
    client_ip: String,
    peer_ip: Option<IpAddr>,
    req: Request,
) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_INTERCEPT_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };

    let Some(upstream_url) = build_upstream_url(&upstream.base_url, &uri) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let req_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::POST);
    let out_headers =
        copy_request_headers_for_upstream(&headers, &client_ip, &upstream_url, true, false, false);

    let resp = match state
        .proxy_http
        .request(req_method, &upstream_url)
        .headers(out_headers)
        .body(body_bytes)
        .timeout(Duration::from_secs(20))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, item_id, "upstream PlaybackInfo proxy failed");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("emby PlaybackInfo proxy error: {e}") })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut resp_headers = resp.headers().clone();
    let resp_bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };

    let is_json = resp_headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("json"));

    if status != StatusCode::OK || !is_json {
        return rebuild_buffered_response(status, &resp_headers, resp_bytes);
    }

    let Ok(mut doc) = serde_json::from_slice::<Value>(&resp_bytes) else {
        return rebuild_buffered_response(status, &resp_headers, resp_bytes);
    };

    if state.config.read().emby.media_segments.enabled {
        spawn_segment_backfill_check(
            state.clone(),
            upstream.clone(),
            item_id.clone(),
            "playback",
            100,
        );
    }

    let is_playback =
        query_param_ci(uri.query(), "isplayback").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let requested_ms = query_param_ci(uri.query(), "mediasourceid");
    let user_agent = extract_user_agent(&headers);

    let item_user_key = scoped_emby_item_user_key(&upstream.base_url, &client_ip, &item_id);
    let claimed_uid = extract_emby_user_id(&headers, uri.query()).unwrap_or_default();
    let cached_uid = state
        .emby_item_user_cache
        .get(&item_user_key)
        .and_then(|e| (Instant::now() < e.1).then(|| e.0.clone()))
        .unwrap_or_default();
    let hint_uid = if !claimed_uid.is_empty() {
        claimed_uid.as_str()
    } else {
        cached_uid.as_str()
    };

    // P0 #7: Verify Emby token and NEVER accept an unverified spoofed `claimed_uid`.
    let emby_uid = if let Some(tok) = extract_emby_token(&headers, uri.query()) {
        verify_emby_token_for_upstream(
            &state,
            &upstream.base_url,
            &upstream.api_key,
            &tok,
            (!hint_uid.is_empty()).then_some(hint_uid),
            extract_emby_device_id(&headers, uri.query()).as_deref(),
        )
        .await
        .unwrap_or_default()
    } else {
        String::new()
    };

    if !emby_uid.is_empty() {
        cache_emby_item_user(&state, item_user_key, emby_uid.clone());
    }

    let preheat_enabled = state.config.read().emby.playback_preheat_enabled;
    let mut found_source: Option<ParsedCloudSource> = None;

    // D1-P1-3: Cache ALL cloud MediaSources' `scope::item_id|ms_id` entries without early `break`,
    // while selecting `found_source` matching `requested_ms` (or the first cloud source if unset).
    if let Some(sources) = doc.get("MediaSources").and_then(Value::as_array) {
        let single_source = sources.len() <= 1;
        for ms in sources {
            let ms_id = ms.get("Id").and_then(Value::as_str);
            let mut parsed_for_ms: Option<ParsedCloudSource> = None;
            for field in ["Path", "DirectStreamUrl", "TranscodingUrl"] {
                if let Some(raw_p) = ms.get(field).and_then(Value::as_str)
                    && let Some(parsed) =
                        resolve_strm_file_source(&state, &allowed_hosts, raw_p).await
                {
                    parsed_for_ms = Some(parsed);
                    break;
                }
            }
            if let Some(parsed) = parsed_for_ms {
                cache_emby_source_opts(
                    &state,
                    &upstream.base_url,
                    &item_id,
                    ms_id,
                    &parsed,
                    single_source,
                );
                let matches_requested = requested_ms
                    .as_deref()
                    .is_none_or(|wanted| ms_id.is_some_and(|id| id.eq_ignore_ascii_case(wanted)));
                if found_source.is_none() && matches_requested {
                    found_source = Some(parsed);
                }
            }
        }
    }

    // D1-P1-5: Enforce expired/banned user blocking for ALL `IsPlayback=true` requests with
    // `MediaSources` (even when `found_source` is `None`, e.g. local-only or mixed local+cloud
    // with `MediaSourceId=local-ms`) BEFORE returning or signing any remaining cloud URLs!
    let mut cached_access: Option<(EmbyUserAccessStatus, Vec<String>)> = None;
    if is_playback && doc.get("MediaSources").is_some() {
        let (access, user_groups) =
            check_emby_user_playback_access_with_groups(&state, &emby_uid).await;
        match access {
            EmbyUserAccessStatus::Banned { reason, .. }
            | EmbyUserAccessStatus::Expired { reason, .. } => {
                if is_expired_notice_enabled(&state) {
                    let (notice_url, notice_file_name) = resolve_expired_notice_url_for_request(
                        &state, &headers, &client_ip, peer_ip,
                    )
                    .await;
                    // P1-06 + D1-P1-2 + D1-P2-4: Rewrite ALL MediaSources so clients cannot
                    // switch versions to bypass expiry notice. `Path` gets the resolved notice
                    // URL (cloud 115 URL when available, else local notice URL), while
                    // `DirectStreamUrl` and non-empty `TranscodingUrl` MUST stay server-relative
                    // `/hexgate/expired-notice.mp4` so Emby clients never prepend `serverBaseUrl`
                    // onto an absolute `http://` URL!
                    if let Some(sources) = doc.get_mut("MediaSources").and_then(Value::as_array_mut)
                    {
                        for ms in sources.iter_mut() {
                            if let Some(obj) = ms.as_object_mut() {
                                obj.insert(
                                    "DirectStreamUrl".into(),
                                    Value::String(EXPIRED_NOTICE_LOCAL_PATH.to_owned()),
                                );
                                obj.insert("Path".into(), Value::String(notice_url.clone()));
                                if obj
                                    .get("TranscodingUrl")
                                    .and_then(Value::as_str)
                                    .is_some_and(|u| !u.trim().is_empty())
                                {
                                    obj.insert(
                                        "TranscodingUrl".into(),
                                        Value::String(EXPIRED_NOTICE_LOCAL_PATH.to_owned()),
                                    );
                                }
                                obj.insert("SupportsDirectStream".into(), Value::Bool(true));
                                obj.insert("SupportsDirectPlay".into(), Value::Bool(true));
                            }
                        }
                    }
                    if let Ok(cd) =
                        HeaderValue::from_str(&build_content_disposition(&notice_file_name))
                    {
                        resp_headers.insert(CONTENT_DISPOSITION, cd);
                    }
                    let out = serde_json::to_vec(&doc)
                        .map(Bytes::from)
                        .unwrap_or(resp_bytes);
                    return rebuild_buffered_response(status, &resp_headers, out);
                }
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "账号已到期或已禁用，禁止播放", "reason": reason })),
                )
                    .into_response();
            }
            other => {
                cached_access = Some((other, user_groups));
            }
        }
    }

    if let Some(cloud_src) = found_source {
        let (access, user_groups) = match cached_access {
            Some(a) => a,
            None => check_emby_user_playback_access_with_groups(&state, &emby_uid).await,
        };
        if let EmbyUserAccessStatus::Allowed {
            user_id,
            user_name,
            group_id,
        } = access
        {
            let route_ctx = PlaybackRouteContext {
                emby_user_id: user_id,
                emby_user_name: user_name,
                emby_group_id: group_id,
                client_ip: client_ip.clone(),
                user_agent: user_agent.clone(),
            }
            .with_groups(&user_groups);
            // P0 #1 / #5.5 + P1-05 + P2: ALWAYS rewrite PlaybackInfo when `IsPlayback=true` even if
            // `playback_preheat_enabled == false`, using the isolated 5s/3x `should_refresh_playback_info_cdn`
            // counter (never sharing stream reopen-count) and `mark_default_lease`.
            if is_playback {
                let (stor, path_s, pc_opt) = match &cloud_src {
                    ParsedCloudSource::PickCode { storage, pick_code } => {
                        (storage.as_str(), "", Some(pick_code.clone()))
                    }
                    ParsedCloudSource::StoragePath { storage, path } => {
                        (storage.as_str(), path.as_str(), None)
                    }
                };
                let source_key = compute_source_key(stor, path_s, pc_opt.as_deref());
                let pi_refresh_key = format!("{source_key}|{user_agent}");
                let force_refresh = state
                    .services
                    .playbackstate
                    .should_refresh_playback_info_cdn(&pi_refresh_key);
                if let Ok(resolved) = resolve_source_with_context(
                    &state,
                    stor,
                    path_s,
                    pc_opt,
                    &route_ctx,
                    force_refresh,
                )
                .await
                    && !should_proxy_stream(&state, stor, &resolved, &user_agent)
                    && !resolved.url.is_empty()
                    && !resolved.url.starts_with("file://")
                {
                    let lease_account = if !resolved.account_name.trim().is_empty() {
                        resolved.account_name.as_str()
                    } else {
                        resolved.driver_type.as_str()
                    };
                    if !lease_account.is_empty() {
                        state.services.playbackstate.mark_default_lease(
                            lease_account,
                            &source_key,
                            &client_ip,
                            &user_agent,
                        );
                    }
                    // D1-P0-1: Only rewrite fields (`Path`, `DirectStreamUrl`, `TranscodingUrl`)
                    // whose original value matched a Hexgate STRM URL (never overwrite Emby's
                    // server-relative `DirectStreamUrl` with an absolute CDN URL!).
                    let target_key = cloud_src.to_cache_string();
                    let mut rewritten_any = false;
                    let resolved_is_http =
                        resolved.url.starts_with("http://") || resolved.url.starts_with("https://");
                    if let Some(sources) = doc.get_mut("MediaSources").and_then(Value::as_array_mut)
                    {
                        for ms in sources.iter_mut() {
                            let Some(obj) = ms.as_object_mut() else {
                                continue;
                            };
                            for field in ["Path", "DirectStreamUrl", "TranscodingUrl"] {
                                let raw_owned =
                                    obj.get(field).and_then(Value::as_str).map(str::to_owned);
                                if let Some(raw_p) = raw_owned
                                    && let Some(parsed) =
                                        resolve_strm_file_source(&state, &allowed_hosts, &raw_p)
                                            .await
                                    && parsed.to_cache_string() == target_key
                                {
                                    obj.insert(field.into(), Value::String(resolved.url.clone()));
                                    if field == "Path"
                                        && resolved_is_http
                                        && obj
                                            .get("Protocol")
                                            .and_then(Value::as_str)
                                            .is_some_and(|p| p.eq_ignore_ascii_case("File"))
                                    {
                                        obj.insert("Protocol".into(), Value::String("Http".into()));
                                    }
                                    rewritten_any = true;
                                }
                            }
                        }
                    }
                    if rewritten_any
                        && !resolved.file_name.is_empty()
                        && let Ok(cd) =
                            HeaderValue::from_str(&build_content_disposition(&resolved.file_name))
                    {
                        resp_headers.insert(CONTENT_DISPOSITION, cd);
                    }
                } else if preheat_enabled {
                    spawn_background_preheat(
                        state.clone(),
                        scoped_emby_item_key(&upstream.base_url, &item_id),
                        cloud_src,
                        route_ctx,
                    );
                }
            } else if preheat_enabled {
                spawn_background_preheat(
                    state.clone(),
                    scoped_emby_item_key(&upstream.base_url, &item_id),
                    cloud_src,
                    route_ctx,
                );
            }
        }
    } else {
        // Rewrite non-standard external `.strm` URLs back to Emby proxy playback URLs
        let _ = rewrite_non_standard_strm_to_emby(&mut doc, &allowed_hosts);
    }

    // Rewrite any remaining Hexgate STRM URLs to match incoming scheme+Host, and HMAC-sign on playback
    let _ = rewrite_remaining_strm_urls_and_sign(
        &state,
        &mut doc,
        &allowed_hosts,
        &headers,
        peer_ip,
        &emby_uid,
        is_playback,
    );

    let out = serde_json::to_vec(&doc)
        .map(Bytes::from)
        .unwrap_or(resp_bytes);
    rebuild_buffered_response(status, &resp_headers, out)
}

fn spawn_background_preheat(
    state: AppState,
    scoped_item_id: String,
    src: ParsedCloudSource,
    route_ctx: PlaybackRouteContext,
) {
    let user_key = route_ctx.emby_user_key().unwrap_or_default();
    let Some(sf_key) = state.services.playbackstate.try_begin_detail_preheat(
        &scoped_item_id,
        &route_ctx.user_agent,
        &user_key,
    ) else {
        return;
    };
    tokio::spawn(async move {
        let (stor, path_s, pc_opt) = match src {
            ParsedCloudSource::PickCode { storage, pick_code } => {
                (storage, String::new(), Some(pick_code))
            }
            ParsedCloudSource::StoragePath { storage, path } => (storage, path, None),
        };
        let _ = resolve_source_with_context_and_priority(
            &state,
            &stor,
            &path_s,
            pc_opt,
            &route_ctx,
            false,
            RequestPriority::Background,
        )
        .await;
        state.services.playbackstate.finish_detail_preheat(&sf_key);
    });
}

#[allow(clippy::too_many_arguments)]
fn schedule_detail_preheat(
    state: &AppState,
    upstream: &UpstreamTarget,
    allowed_hosts: &[String],
    item_id: &str,
    emby_uid: &str,
    client_ip: &str,
    user_agent: &str,
    debounce: Duration,
) {
    let st = state.clone();
    let up = upstream.clone();
    let hosts = allowed_hosts.to_vec();
    let iid = item_id.to_owned();
    let scoped_iid = scoped_emby_item_key(&upstream.base_url, item_id);
    let scoped_iid_bg = scoped_iid.clone();
    let uid = emby_uid.to_owned();
    let ip = client_ip.to_owned();
    let ua = user_agent.to_owned();
    state.services.playbackstate.schedule_detail_preheat(
        client_ip,
        &scoped_iid,
        Some(debounce),
        move || async move {
            let src = match lookup_cached_emby_source_persistent(&st, &up.base_url, &iid, None)
                .await
            {
                Some(s) => s,
                None => match fetch_emby_item_cloud_source(&st, &up, &hosts, &iid, None).await {
                    Some(s) => s,
                    None => {
                        st.services
                            .playbackstate
                            .record_detail_preheat_miss(&scoped_iid_bg);
                        return;
                    }
                },
            };
            let (access, user_groups) =
                check_emby_user_playback_access_with_groups(&st, &uid).await;
            let route_ctx = match access {
                EmbyUserAccessStatus::Allowed {
                    user_id,
                    user_name,
                    group_id,
                } => PlaybackRouteContext {
                    emby_user_id: user_id,
                    emby_user_name: user_name,
                    emby_group_id: group_id,
                    client_ip: ip,
                    user_agent: ua,
                }
                .with_groups(&user_groups),
                _ => return,
            };
            if let ParsedCloudSource::PickCode { storage, pick_code } = &src
                && (storage.is_empty() || storage.eq_ignore_ascii_case("115"))
            {
                let req = StreamRequest {
                    path: String::new(),
                    pick_code: Some(pick_code.clone()),
                    user_agent: route_ctx.user_agent.clone(),
                    client_ip: route_ctx.client_ip.clone(),
                    force_refresh: false,
                };
                let groups = route_ctx.group_ids();
                let _ = st
                    .pool115
                    .resolve_download_with_groups_and_priority(
                        &req,
                        &route_ctx,
                        &groups,
                        false,
                        RequestPriority::Background,
                    )
                    .await;
            } else {
                spawn_background_preheat(st, scoped_iid_bg, src, route_ctx);
            }
        },
    );
}

// =============================================================================
// Video / Audio Stream & Download Interception
// =============================================================================

async fn handle_media_stream_intercept(
    state: AppState,
    upstream: UpstreamTarget,
    allowed_hosts: Arc<[String]>,
    item_id: String,
    client_ip: String,
    peer_ip: Option<IpAddr>,
    req: Request,
) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();

    let claimed_uid = extract_emby_user_id(&headers, uri.query()).or_else(|| {
        state
            .emby_item_user_cache
            .get(&scoped_emby_item_user_key(
                &upstream.base_url,
                &client_ip,
                &item_id,
            ))
            .and_then(|e| (Instant::now() < e.1).then(|| e.0.clone()))
    });

    // Verify Emby token if provided (unauthenticated or Lux `luxpb_` ticket requests fall through to upstream Emby/Lux)
    let emby_token = extract_emby_token(&headers, uri.query());
    let verified_uid = if let Some(ref tok) = emby_token {
        match verify_emby_token_for_upstream(
            &state,
            &upstream.base_url,
            &upstream.api_key,
            tok,
            claimed_uid.as_deref(),
            extract_emby_device_id(&headers, uri.query()).as_deref(),
        )
        .await
        {
            // P0 #7: NEVER fall back to unverified `claimed_uid` when upstream returned empty uid!
            Some(uid) => uid,
            None => {
                // Invalid token or Lux temporary ticket -> proxy to upstream (with upstream 302 single-hop rewrite)
                return proxy_http_transparent(
                    &state,
                    &upstream,
                    &allowed_hosts,
                    &client_ip,
                    peer_ip,
                    req,
                    false,
                )
                .await;
            }
        }
    } else {
        // No token on request -> fall through to upstream Emby
        return proxy_http_transparent(
            &state,
            &upstream,
            &allowed_hosts,
            &client_ip,
            peer_ip,
            req,
            false,
        )
        .await;
    };

    // Enforce local Emby user expiry / ban state
    let identity = match check_emby_user_playback_access(&state, &verified_uid).await {
        EmbyUserAccessStatus::Allowed {
            user_id,
            user_name,
            group_id,
        } => PlaybackAuthIdentity {
            method: "emby_proxy".into(),
            emby_user_id: user_id,
            emby_user_name: user_name,
            emby_group_id: group_id,
            normalized_path: None,
        },
        EmbyUserAccessStatus::Banned { reason, .. } => {
            if is_expired_notice_enabled(&state) {
                return expired_notice_stream_response(state, method, headers, &client_ip, peer_ip)
                    .await;
            }
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": reason, "code": "banned" })),
            )
                .into_response();
        }
        EmbyUserAccessStatus::Expired { reason, .. } => {
            if is_expired_notice_enabled(&state) {
                return expired_notice_stream_response(state, method, headers, &client_ip, peer_ip)
                    .await;
            }
            return (
                StatusCode::FORBIDDEN,
                Json(
                    json!({ "error": "账号已到期，禁止播放", "code": "expired", "reason": reason }),
                ),
            )
                .into_response();
        }
    };

    let ms_id = query_param_ci(uri.query(), "mediasourceid");
    let cloud_src = match lookup_cached_emby_source_persistent(
        &state,
        &upstream.base_url,
        &item_id,
        ms_id.as_deref(),
    )
    .await
    {
        Some(s) => Some(s),
        None => {
            fetch_emby_item_cloud_source(
                &state,
                &upstream,
                &allowed_hosts,
                &item_id,
                ms_id.as_deref(),
            )
            .await
        }
    };

    let Some(cloud_src) = cloud_src else {
        // Local / non-cloud Emby media -> transparent pass-through to Emby!
        return proxy_http_transparent(
            &state,
            &upstream,
            &allowed_hosts,
            &client_ip,
            peer_ip,
            req,
            false,
        )
        .await;
    };

    let (storage, path_s, pick_code) = match cloud_src {
        ParsedCloudSource::PickCode { storage, pick_code } => {
            (storage, String::new(), Some(pick_code))
        }
        ParsedCloudSource::StoragePath { storage, path } => (storage, path, None),
    };

    let resp = serve_resolved_playback(
        &state,
        &storage,
        &path_s,
        pick_code,
        &method,
        &headers,
        &client_ip,
        &identity,
        false,
        uri.path(),
    )
    .await;

    // On transient 502/404 from cloud lookup, transparently fall back to native Emby stream.
    // D1-P1-4: Preserve 503 Service Unavailable (read-slot / CDN-guard backpressure) and 429!
    if matches!(
        resp.status(),
        StatusCode::BAD_GATEWAY | StatusCode::NOT_FOUND
    ) {
        return proxy_http_transparent(
            &state,
            &upstream,
            &allowed_hosts,
            &client_ip,
            peer_ip,
            req,
            false,
        )
        .await;
    }
    resp
}

// =============================================================================
// MediaSegments & Chapters Real-Time Injection (Stage 2E `MediaSegmentsService`)
// =============================================================================

#[derive(Debug, Clone)]
struct SeriesProviderCacheEntry {
    series_name: String,
    imdb_id: String,
    tmdb_id: i64,
    tvdb_id: i64,
    expires_at: Instant,
}

fn series_provider_cache() -> &'static DashMap<String, SeriesProviderCacheEntry> {
    static CACHE: OnceLock<DashMap<String, SeriesProviderCacheEntry>> = OnceLock::new();
    CACHE.get_or_init(DashMap::new)
}

fn segment_inline_inflight() -> &'static DashMap<String, Arc<Notify>> {
    static MAP: OnceLock<DashMap<String, Arc<Notify>>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

struct SegmentInflightGuard {
    key: String,
    notify: Arc<Notify>,
}

impl Drop for SegmentInflightGuard {
    fn drop(&mut self) {
        segment_inline_inflight().remove_if(&self.key, |_, v| Arc::ptr_eq(v, &self.notify));
        self.notify.notify_waiters();
    }
}

/// P1-05: Always look up and prefer parent `Series` `ProviderIds` for TV episodes (30m cached per series)
/// so episode-level IMDb/TMDB IDs NEVER override the series-level IDs required by IntroDB/TheIntroDB!
async fn apply_cached_series_provider_ids(
    state: &AppState,
    upstream: &UpstreamTarget,
    meta: &mut SegmentItemMeta,
) {
    let series_id = meta.series_id.trim();
    if series_id.is_empty() || upstream.api_key.is_empty() {
        return;
    }
    let cache_key = format!("{}|{}", upstream.base_url, series_id);
    let now = Instant::now();
    let entry_opt = if let Some(cached) = series_provider_cache().get(&cache_key)
        && now < cached.expires_at
    {
        Some(cached.clone())
    } else {
        if let Some(sdoc) = fetch_emby_items_json(
            state,
            upstream,
            series_id,
            "ProviderIds",
            Duration::from_secs(4),
        )
        .await
            && let Some(ser) = sdoc
                .get("Items")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
        {
            let mut extracted = SeriesProviderCacheEntry {
                series_name: ser
                    .get("Name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned(),
                imdb_id: String::new(),
                tmdb_id: 0,
                tvdb_id: 0,
                expires_at: now + SERIES_META_CACHE_TTL,
            };
            if let Some(pids) = ser.get("ProviderIds").and_then(Value::as_object) {
                extracted.imdb_id = normalize_imdb_id(&lookup_provider_ci(pids, "Imdb"));
                if let Ok(tmdb) = lookup_provider_ci(pids, "Tmdb").parse::<i64>()
                    && tmdb > 0
                {
                    extracted.tmdb_id = tmdb;
                }
                if let Ok(tvdb) = lookup_provider_ci(pids, "Tvdb").parse::<i64>()
                    && tvdb > 0
                {
                    extracted.tvdb_id = tvdb;
                }
            }
            if !extracted.imdb_id.is_empty()
                || extracted.tmdb_id > 0
                || extracted.tvdb_id > 0
                || !extracted.series_name.is_empty()
            {
                let cache = series_provider_cache();
                if cache.len() >= MAX_SERIES_META_CACHE_ENTRIES {
                    cache.retain(|_, v| now < v.expires_at);
                }
                cache.insert(cache_key, extracted.clone());
                Some(extracted)
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some(entry) = entry_opt {
        if meta.series_name.is_empty() && !entry.series_name.is_empty() {
            meta.series_name = entry.series_name;
        }
        if !entry.imdb_id.is_empty() {
            meta.imdb_id = entry.imdb_id;
        }
        if entry.tmdb_id > 0 {
            meta.tmdb_id = entry.tmdb_id;
        }
        if entry.tvdb_id > 0 {
            meta.tvdb_id = entry.tvdb_id;
        }
    }
}

/// P1-05: On cold cache miss, wait synchronously up to `budget` (default 2.5s, matching Go
/// `inlineSegmentFetchBudget`) for IntroDB/TheIntroDB lookup and persist immediately so the
/// first request gets skip markers. On timeout or transient failure, enqueue async backfill.
async fn fetch_segments_sync_for_cold_cache_with_budget_and_recheck(
    state: &AppState,
    upstream: &UpstreamTarget,
    meta: &SegmentItemMeta,
    reason: &'static str,
    priority: i64,
    budget: Duration,
    recheck_done: bool,
) -> bool {
    if !meta.can_fetch_external() || meta.item_id.trim().is_empty() {
        return false;
    }
    let seg_cfg = state.services.segments.config();
    if !seg_cfg.enabled || (!seg_cfg.introdb_enabled && !seg_cfg.is_todb_enabled()) {
        enqueue_segment_backfill_nonblocking_with_recheck(
            state,
            upstream,
            meta.clone(),
            reason,
            priority,
            recheck_done,
        );
        return false;
    }

    let sf_key = meta.item_id.trim().to_owned();
    let (existing_notify, leader_guard) = match segment_inline_inflight().entry(sf_key.clone()) {
        dashmap::mapref::entry::Entry::Occupied(occ) => (Some(occ.get().clone()), None),
        dashmap::mapref::entry::Entry::Vacant(vac) => {
            let notify = Arc::new(Notify::new());
            vac.insert(notify.clone());
            (
                None,
                Some(SegmentInflightGuard {
                    key: sf_key.clone(),
                    notify,
                }),
            )
        }
    };

    if let Some(notify) = existing_notify {
        // P1-07: Pin & enable `notified()` BEFORE re-checking the inflight map so a concurrent
        // leader Drop (`remove_if` + `notify_waiters`) can NEVER be missed!
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let still_inflight = segment_inline_inflight()
            .get(&sf_key)
            .is_some_and(|entry| Arc::ptr_eq(entry.value(), &notify));
        if !still_inflight {
            return true;
        }
        let _ = tokio::time::timeout(budget, notified).await;
        return true;
    }

    let _guard = leader_guard;

    let seg_service = state.services.segments.clone();
    let meta_clone = meta.clone();
    match tokio::time::timeout(budget, async move {
        let fetch_res = seg_service.fetch_episode_segments(&meta_clone).await;
        let persisted = seg_service
            .persist_fetch_result(&meta_clone, &fetch_res)
            .await
            .unwrap_or((false, false));
        (persisted, fetch_res.transient_error.is_some())
    })
    .await
    {
        Ok(((true, _), _)) => true,
        Ok(((false, true), _)) => false,
        Ok(((false, false), _)) | Err(_) => {
            enqueue_segment_backfill_nonblocking_with_recheck(
                state,
                upstream,
                meta.clone(),
                reason,
                priority,
                recheck_done,
            );
            false
        }
    }
}

#[cfg(test)]
async fn fetch_segments_sync_for_cold_cache_with_budget(
    state: &AppState,
    upstream: &UpstreamTarget,
    meta: &SegmentItemMeta,
    reason: &'static str,
    priority: i64,
    budget: Duration,
) -> bool {
    fetch_segments_sync_for_cold_cache_with_budget_and_recheck(
        state, upstream, meta, reason, priority, budget, false,
    )
    .await
}

async fn fetch_segments_sync_for_cold_cache(
    state: &AppState,
    upstream: &UpstreamTarget,
    meta: &SegmentItemMeta,
    reason: &'static str,
    priority: i64,
    recheck_done: bool,
) -> bool {
    fetch_segments_sync_for_cold_cache_with_budget_and_recheck(
        state,
        upstream,
        meta,
        reason,
        priority,
        INLINE_SEGMENT_FETCH_BUDGET,
        recheck_done,
    )
    .await
}

async fn resolve_segment_item_meta(
    state: &AppState,
    upstream: &UpstreamTarget,
    item_id: &str,
    query: Option<&str>,
) -> SegmentItemMeta {
    let mut meta = SegmentItemMeta {
        item_id: item_id.to_owned(),
        series_id: query_param_ci(query, "series_id").unwrap_or_default(),
        series_name: query_param_ci(query, "series_name").unwrap_or_default(),
        imdb_id: normalize_imdb_id(&query_param_ci(query, "imdb_id").unwrap_or_default()),
        tmdb_id: query_param_ci(query, "tmdb_id")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        season_number: query_param_ci(query, "season_number")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        episode_number: query_param_ci(query, "episode_number")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        ..Default::default()
    };

    if !upstream.api_key.is_empty()
        && let Some(doc) = fetch_emby_items_json(
            state,
            upstream,
            item_id,
            "ProviderIds,SeriesId,SeriesName,ParentIndexNumber,IndexNumber,RunTimeTicks",
            Duration::from_secs(4),
        )
        .await
        && let Some(it) = doc
            .get("Items")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
    {
        populate_segment_meta_from_item(&mut meta, it);
        // P1-05: Episodes in Emby often carry episode-level IMDb/TMDB IDs — ALWAYS look up
        // and prefer the parent Series ProviderIds instead of stopping on episode-level IDs!
        if meta.item_type.eq_ignore_ascii_case("Episode") && !meta.series_id.is_empty() {
            apply_cached_series_provider_ids(state, upstream, &mut meta).await;
        }
    }

    meta.series_key.clear();
    meta.series_key = meta.canonical_series_key();
    meta
}

fn lookup_provider_ci(obj: &serde_json::Map<String, Value>, key: &str) -> String {
    for (k, v) in obj {
        if k.eq_ignore_ascii_case(key)
            && let Some(s) = v.as_str()
        {
            return s.trim().to_owned();
        }
    }
    String::new()
}

fn populate_segment_meta_from_item(meta: &mut SegmentItemMeta, item: &Value) {
    if let Some(id) = item
        .get("Id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        meta.item_id = id.to_owned();
    }
    if let Some(t) = item.get("Type").and_then(Value::as_str) {
        meta.item_type = t.trim().to_owned();
    }
    if let Some(n) = item.get("Name").and_then(Value::as_str) {
        meta.episode_name = n.trim().to_owned();
    }
    if let Some(sid) = item.get("SeriesId").and_then(Value::as_str) {
        meta.series_id = sid.trim().to_owned();
    }
    if let Some(sname) = item.get("SeriesName").and_then(Value::as_str) {
        meta.series_name = sname.trim().to_owned();
    }
    if let Some(sn) = item.get("ParentIndexNumber").and_then(Value::as_i64)
        && sn > 0
    {
        meta.season_number = sn;
    }
    if let Some(en) = item.get("IndexNumber").and_then(Value::as_i64)
        && en > 0
    {
        meta.episode_number = en;
    }
    if let Some(ticks) = item.get("RunTimeTicks").and_then(Value::as_i64)
        && ticks > 0
    {
        meta.run_time_ms = ticks / hexgate_services::TICKS_PER_MILLISECOND;
    }
    if let Some(pids) = item.get("ProviderIds").and_then(Value::as_object) {
        let imdb = normalize_imdb_id(&lookup_provider_ci(pids, "Imdb"));
        if !imdb.is_empty() {
            meta.imdb_id = imdb;
        }
        if let Ok(tmdb) = lookup_provider_ci(pids, "Tmdb").parse::<i64>()
            && tmdb > 0
        {
            meta.tmdb_id = tmdb;
        }
        if let Ok(tvdb) = lookup_provider_ci(pids, "Tvdb").parse::<i64>()
            && tvdb > 0
        {
            meta.tvdb_id = tvdb;
        }
    }
}

fn can_enqueue_segment_backfill(meta: &SegmentItemMeta) -> bool {
    if meta.item_id.trim().is_empty() {
        return false;
    }
    if meta.can_fetch_external() {
        return true;
    }
    // Audit 5.9: Allow episodes lacking direct Imdb/Tmdb ProviderIds to enter backfill queue
    // with `series_id` populated so `resolve_episode_external_ids` can look up parent Series IDs.
    meta.item_type.eq_ignore_ascii_case("Episode")
        && !meta.series_id.trim().is_empty()
        && meta.season_number > 0
        && meta.episode_number > 0
}

#[cfg(test)]
fn enqueue_segment_backfill_nonblocking(
    state: &AppState,
    upstream: &UpstreamTarget,
    meta: SegmentItemMeta,
    reason: &'static str,
    priority: i64,
) {
    enqueue_segment_backfill_nonblocking_with_recheck(
        state, upstream, meta, reason, priority, false,
    );
}

fn enqueue_segment_backfill_nonblocking_with_recheck(
    state: &AppState,
    upstream: &UpstreamTarget,
    mut meta: SegmentItemMeta,
    reason: &'static str,
    priority: i64,
    recheck_done: bool,
) {
    if !can_enqueue_segment_backfill(&meta) {
        return;
    }
    let state_bg = state.clone();
    let upstream_bg = upstream.clone();
    let seg_service = state.services.segments.clone();
    tokio::spawn(async move {
        if !meta.can_fetch_external() && !meta.series_id.trim().is_empty() {
            // D1-P2-3: Resolve parent Series external IDs against the upstream Emby server that
            // actually served this request (using upstream's URL & API key), rather than blindly
            // querying the primary Emby server configured in `cfg.emby.url`.
            if !upstream_bg.base_url.trim().is_empty() && !upstream_bg.api_key.trim().is_empty() {
                apply_cached_series_provider_ids(&state_bg, &upstream_bg, &mut meta).await;
                if meta.can_fetch_external() {
                    meta.series_key.clear();
                    meta.series_key = meta.canonical_series_key();
                }
            }
            let primary_url = state_bg
                .config
                .read()
                .emby
                .url
                .trim()
                .trim_end_matches('/')
                .to_owned();
            let is_additional_server = !upstream_bg.base_url.trim().is_empty()
                && !primary_url.is_empty()
                && !upstream_bg
                    .base_url
                    .trim()
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(&primary_url);
            if !meta.can_fetch_external() && !is_additional_server {
                let detail = EmbyItemDetail {
                    id: meta.item_id.clone(),
                    name: meta.episode_name.clone(),
                    item_type: meta.item_type.clone(),
                    series_id: meta.series_id.clone(),
                    series_name: meta.series_name.clone(),
                    parent_index_number: meta.season_number,
                    index_number: meta.episode_number,
                    ..Default::default()
                };
                if let Ok(resolved_ids) = seg_service.resolve_episode_external_ids(&detail).await {
                    if !resolved_ids.imdb_id.is_empty() {
                        meta.imdb_id = resolved_ids.imdb_id;
                    }
                    if resolved_ids.tmdb_id > 0 {
                        meta.tmdb_id = resolved_ids.tmdb_id;
                    }
                    if resolved_ids.tvdb_id > 0 {
                        meta.tvdb_id = resolved_ids.tvdb_id;
                    }
                    meta.series_key.clear();
                    meta.series_key = meta.canonical_series_key();
                }
            }
        }
        let worker = MediaSegmentBackfillWorker::new(seg_service);
        if let Err(e) = worker.enqueue(&meta, reason, priority, false).await {
            debug!(item_id = %meta.item_id, error = %e, "enqueue segment backfill failed");
        }
        if recheck_done {
            let prio = priority.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            if let Err(e) = state_bg
                .store
                .enqueue_segment_backfill_recheck_done(&meta.item_id, prio)
                .await
            {
                debug!(
                    item_id = %meta.item_id,
                    error = %e,
                    "enqueue segment backfill recheck_done failed"
                );
            }
        }
    });
}

fn spawn_segment_backfill_check(
    state: AppState,
    upstream: UpstreamTarget,
    item_id: String,
    reason: &'static str,
    priority: i64,
) {
    if item_id.trim().is_empty() {
        return;
    }
    tokio::spawn(async move {
        let meta = resolve_segment_item_meta(&state, &upstream, &item_id, None).await;
        if !can_enqueue_segment_backfill(&meta) {
            return;
        }
        if let Ok(resolved) = state.services.segments.resolve_for_item(&meta, &[]).await {
            let needs = resolved.needs_backfill
                || (!meta.can_fetch_external()
                    && resolved.segments.is_empty()
                    && !meta.series_id.trim().is_empty());
            if needs {
                if reason == "playback" && meta.can_fetch_external() {
                    let _ = fetch_segments_sync_for_cold_cache(
                        &state,
                        &upstream,
                        &meta,
                        reason,
                        priority,
                        resolved.has_expired_missing,
                    )
                    .await;
                } else {
                    enqueue_segment_backfill_nonblocking_with_recheck(
                        &state,
                        &upstream,
                        meta,
                        reason,
                        priority,
                        resolved.has_expired_missing,
                    );
                }
            }
        }
    });
}

async fn handle_media_segments_intercept(
    state: &AppState,
    upstream: &UpstreamTarget,
    item_id: &str,
    uri: &Uri,
    headers: &HeaderMap,
    client_ip: &str,
) -> Response {
    let upstream_json = if let Some(upstream_url) = build_upstream_url(&upstream.base_url, uri) {
        // P0 #21 / #5.9: Strip If-None-Match / If-Modified-Since so Emby doesn't 304 and bypass injection.
        let out_headers =
            copy_request_headers_for_upstream(headers, client_ip, &upstream_url, true, true, false);
        match state
            .proxy_http
            .get(&upstream_url)
            .headers(out_headers)
            .timeout(Duration::from_secs(4))
            .send()
            .await
        {
            Ok(resp) => {
                let st =
                    StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
                // NEVER swallow upstream 401/403 auth rejections!
                if st == StatusCode::UNAUTHORIZED || st == StatusCode::FORBIDDEN {
                    let rh = resp.headers().clone();
                    let body = resp.bytes().await.unwrap_or_default();
                    return rebuild_buffered_response(st, &rh, body);
                }
                if st.is_success() {
                    resp.json::<Value>()
                        .await
                        .unwrap_or_else(|_| json!({ "Items": [] }))
                } else {
                    json!({ "Items": [] })
                }
            }
            Err(_) => json!({ "Items": [] }),
        }
    } else {
        json!({ "Items": [] })
    };

    let meta = resolve_segment_item_meta(state, upstream, item_id, uri.query()).await;
    match state
        .services
        .segments
        .inject_emby_media_segments(&meta, &upstream_json)
        .await
    {
        Ok((mut payload, mut resolved)) => {
            if resolved.needs_backfill {
                if fetch_segments_sync_for_cold_cache(
                    state,
                    upstream,
                    &meta,
                    "playback",
                    100,
                    resolved.has_expired_missing,
                )
                .await
                    && let Ok((fresh_payload, fresh_resolved)) = state
                        .services
                        .segments
                        .inject_emby_media_segments(&meta, &upstream_json)
                        .await
                {
                    payload = fresh_payload;
                    resolved = fresh_resolved;
                }
            } else if can_enqueue_segment_backfill(&meta)
                && !meta.can_fetch_external()
                && resolved.segments.is_empty()
            {
                enqueue_segment_backfill_nonblocking_with_recheck(
                    state,
                    upstream,
                    meta,
                    "playback",
                    100,
                    resolved.has_expired_missing,
                );
            }
            let mut resp = Json(payload).into_response();
            if let Ok(tag) = HeaderValue::from_str(&resolved.source_tag) {
                resp.headers_mut().insert("x-hexgate-segments", tag);
            }
            resp
        }
        Err(e) => {
            warn!(item_id, error = %e, "media segments injection failed; returning upstream payload");
            Json(upstream_json).into_response()
        }
    }
}

async fn handle_item_chapters_intercept(
    state: &AppState,
    upstream: &UpstreamTarget,
    single_item_id: Option<&str>,
    uri: &Uri,
    headers: &HeaderMap,
    client_ip: &str,
) -> Response {
    let Some(upstream_url) = build_upstream_url(&upstream.base_url, uri) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    // P0 #21 / #5.9: Strip If-None-Match / If-Modified-Since so Emby doesn't return 304 Not Modified.
    let out_headers =
        copy_request_headers_for_upstream(headers, client_ip, &upstream_url, true, true, false);
    let resp = match state
        .proxy_http
        .get(&upstream_url)
        .headers(out_headers)
        .timeout(Duration::from_secs(15))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("emby item proxy error: {e}") })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut resp_headers = resp.headers().clone();
    let resp_bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };

    let is_json = resp_headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("json"));
    if status != StatusCode::OK || !is_json {
        return rebuild_buffered_response(status, &resp_headers, resp_bytes);
    }

    let Ok(mut doc) = serde_json::from_slice::<Value>(&resp_bytes) else {
        return rebuild_buffered_response(status, &resp_headers, resp_bytes);
    };

    let mut injected = false;
    if let Some(item_id) = single_item_id {
        if !doc.is_object() {
            return rebuild_buffered_response(status, &resp_headers, resp_bytes);
        }
        let mut meta = SegmentItemMeta {
            item_id: item_id.to_owned(),
            ..Default::default()
        };
        populate_segment_meta_from_item(&mut meta, &doc);
        // P1-05: For TV episodes, ALWAYS look up and prefer parent Series ProviderIds
        // (even when the episode carries its own episode-level IMDb/TMDB ID!).
        let is_episode_or_unknown =
            meta.item_type.is_empty() || meta.item_type.eq_ignore_ascii_case("Episode");
        if is_episode_or_unknown {
            if !meta.series_id.is_empty() && meta.season_number > 0 && meta.episode_number > 0 {
                apply_cached_series_provider_ids(state, upstream, &mut meta).await;
                meta.series_key.clear();
                meta.series_key = meta.canonical_series_key();
            } else {
                meta = resolve_segment_item_meta(state, upstream, item_id, uri.query()).await;
            }
        } else {
            meta.series_key.clear();
            meta.series_key = meta.canonical_series_key();
        }
        if (meta.item_type.is_empty() || meta.item_type.eq_ignore_ascii_case("Episode"))
            && let Ok(mut resolved) = state.services.segments.resolve_for_item(&meta, &[]).await
        {
            if resolved.needs_backfill {
                if fetch_segments_sync_for_cold_cache(
                    state,
                    upstream,
                    &meta,
                    "detail_view",
                    80,
                    resolved.has_expired_missing,
                )
                .await
                    && let Ok(fresh) = state.services.segments.resolve_for_item(&meta, &[]).await
                {
                    resolved = fresh;
                }
            } else if can_enqueue_segment_backfill(&meta)
                && !meta.can_fetch_external()
                && resolved.segments.is_empty()
            {
                enqueue_segment_backfill_nonblocking_with_recheck(
                    state,
                    upstream,
                    meta,
                    "detail_view",
                    80,
                    resolved.has_expired_missing,
                );
            }
            if inject_emby_chapters(&mut doc, &resolved.segments) {
                injected = true;
            }
        }
    } else if let Some(items) = doc.get_mut("Items").and_then(Value::as_array_mut) {
        // Audit 5.9: Collect all item IDs and warm MediaSegments L1 cache in a SINGLE batched
        // SQL query (`get_segments_batch`), completely eliminating N+1 SQL queries on item lists.
        let item_ids: Vec<String> = items
            .iter()
            .filter_map(|it| it.get("Id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let batch_segments = if !item_ids.is_empty() {
            state
                .services
                .segments
                .get_segments_batch(&item_ids)
                .await
                .unwrap_or_default()
        } else {
            std::collections::HashMap::new()
        };

        let mut list_backfills_enqueued = 0usize;
        const MAX_LIST_BACKFILLS_PER_REQ: usize = 40;

        for item in items.iter_mut() {
            let mut meta = SegmentItemMeta::default();
            populate_segment_meta_from_item(&mut meta, item);
            if meta.item_id.is_empty() {
                continue;
            }
            if !meta.item_type.is_empty() && !meta.item_type.eq_ignore_ascii_case("Episode") {
                continue;
            }
            if !meta.series_id.is_empty() {
                apply_cached_series_provider_ids(state, upstream, &mut meta).await;
            }
            meta.series_key.clear();
            meta.series_key = meta.canonical_series_key();
            if let Ok(resolved) = state.services.segments.resolve_for_item(&meta, &[]).await {
                let has_batch_row = batch_segments.contains_key(&meta.item_id);
                let needs_backfill = resolved.needs_backfill
                    || ((!has_batch_row || resolved.has_expired_missing)
                        && resolved.segments.is_empty()
                        && can_enqueue_segment_backfill(&meta)
                        && !meta.can_fetch_external());
                if needs_backfill && list_backfills_enqueued < MAX_LIST_BACKFILLS_PER_REQ {
                    list_backfills_enqueued += 1;
                    enqueue_segment_backfill_nonblocking_with_recheck(
                        state,
                        upstream,
                        meta,
                        "episode_list",
                        40,
                        resolved.has_expired_missing,
                    );
                }
                if inject_emby_chapters(item, &resolved.segments) {
                    injected = true;
                }
            }
        }
    }

    let out = if injected {
        resp_headers.remove(ETAG);
        resp_headers.remove(LAST_MODIFIED);
        serde_json::to_vec(&doc)
            .map(Bytes::from)
            .unwrap_or(resp_bytes)
    } else {
        resp_bytes
    };
    let mut response = rebuild_buffered_response(status, &resp_headers, out);
    if injected {
        response
            .headers_mut()
            .insert("x-hexgate-chapters-injected", HeaderValue::from_static("1"));
    }
    response
}

// =============================================================================
// Transparent HTTP Proxy + Upstream 302/307 STRM Single-Hop CDN Rewrite (P1-04)
// =============================================================================

fn rebuild_buffered_response(
    status: StatusCode,
    upstream_headers: &HeaderMap,
    body: impl Into<Bytes>,
) -> Response {
    let body: Bytes = body.into();
    let mut builder = Response::builder().status(status);
    if let Some(hdrs) = builder.headers_mut() {
        for (k, v) in upstream_headers {
            if is_hop_by_hop(k.as_str())
                || k == CONTENT_LENGTH
                || k.as_str().eq_ignore_ascii_case("content-encoding")
            {
                continue;
            }
            hdrs.append(k.clone(), v.clone());
        }
        hdrs.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&body.len().to_string())
                .unwrap_or_else(|_| HeaderValue::from_static("0")),
        );
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

enum UpstreamRedirectOutcome {
    Unchanged,
    RewriteRedirect {
        location: String,
        file_name: Option<String>,
    },
    ReplaceResponse(Response),
}

async fn proxy_http_transparent(
    state: &AppState,
    upstream: &UpstreamTarget,
    allowed_hosts: &[String],
    client_ip: &str,
    peer_ip: Option<IpAddr>,
    req: Request,
    skip_strm_redirect_rewrite: bool,
) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let client_headers = req.headers().clone();

    let Some(upstream_url) = build_upstream_url(&upstream.base_url, &uri) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let req_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    // P0 #2: Preserve client Host for local/HTTP/LAN upstreams, forward Accept-Encoding untouched
    // (paired with `.no_gzip()` on `state.proxy_http`).
    let out_headers = copy_request_headers_for_upstream(
        &client_headers,
        client_ip,
        &upstream_url,
        false,
        false,
        true,
    );

    let mut req_builder = state
        .proxy_http
        .request(req_method, &upstream_url)
        .headers(out_headers);

    if method != Method::GET && method != Method::HEAD {
        let stream = req.into_body().into_data_stream();
        req_builder = req_builder.body(reqwest::Body::wrap_stream(stream));
    }

    let resp = match req_builder.send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, path = %uri.path(), "emby transparent reverse proxy failed");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("emby upstream error: {e}") })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let redirect_outcome = if !skip_strm_redirect_rewrite
        && status.is_redirection()
        && let Some(raw_loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
    {
        rewrite_upstream_strm_redirect(
            state,
            upstream,
            allowed_hosts,
            raw_loc,
            &method,
            &client_headers,
            client_ip,
            peer_ip,
            &uri,
        )
        .await
    } else {
        UpstreamRedirectOutcome::Unchanged
    };

    if let UpstreamRedirectOutcome::ReplaceResponse(replaced) = redirect_outcome {
        return replaced;
    }

    let mut builder = Response::builder().status(status);
    let mut rewrote_redirect = false;
    if let Some(hdrs) = builder.headers_mut() {
        for (k, v) in resp.headers() {
            if is_hop_by_hop(k.as_str()) {
                continue;
            }
            hdrs.append(k.clone(), v.clone());
        }

        if let UpstreamRedirectOutcome::RewriteRedirect {
            location,
            file_name,
        } = redirect_outcome
            && let Ok(hv) = HeaderValue::from_str(&location)
        {
            rewrote_redirect = true;
            hdrs.insert(LOCATION, hv);
            hdrs.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            hdrs.insert(VARY, HeaderValue::from_static("User-Agent"));
            if let Some(fname) = file_name
                && !fname.trim().is_empty()
                && let Ok(cd) = HeaderValue::from_str(&build_content_disposition(&fname))
            {
                hdrs.insert(CONTENT_DISPOSITION, cd);
            }
            hdrs.remove(CONTENT_LENGTH);
        }
    }

    if method == Method::HEAD || rewrote_redirect {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        builder
            .body(Body::from_stream(resp.bytes_stream()))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

/// P1-04: Match Go `rewriteUpstreamSTRMRedirect` (`plugins/redir302_emby.go:443-619`):
/// When upstream Emby/Lux (e.g. after validating a `luxpb_` temporary ticket) redirects to a
/// Hexgate STRM URL:
/// 1. Extract real `emby_uid` (including `luxPlaybackUserId`) and enforce expiry/ban checks.
/// 2. Resolve directly to the final CDN URL in a SINGLE hop (eliminating extra redirects & double-encoding).
/// 3. On `proxy` stream mode or transient failure, fall back to rewriting to public `Host` + HMAC sig with `uid`.
#[allow(clippy::too_many_arguments)]
async fn rewrite_upstream_strm_redirect(
    state: &AppState,
    upstream: &UpstreamTarget,
    allowed_hosts: &[String],
    raw_loc: &str,
    method: &Method,
    client_headers: &HeaderMap,
    client_ip: &str,
    peer_ip: Option<IpAddr>,
    orig_uri: &Uri,
) -> UpstreamRedirectOutcome {
    let trimmed = raw_loc.trim();
    if trimmed.is_empty() {
        return UpstreamRedirectOutcome::Unchanged;
    }
    let proto = resolve_request_scheme(state, client_headers, peer_ip);
    let req_host = client_headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let resolved_raw = if trimmed.starts_with('/') {
        let Some(host_str) = req_host else {
            return UpstreamRedirectOutcome::Unchanged;
        };
        format!("{proto}://{host_str}{trimmed}")
    } else {
        trimmed.to_owned()
    };

    let Some(cloud_src) = parse_cloud_source_url(&resolved_raw, allowed_hosts) else {
        return UpstreamRedirectOutcome::Unchanged;
    };
    let Ok(mut loc_url) = Url::parse(&resolved_raw) else {
        return UpstreamRedirectOutcome::Unchanged;
    };

    // D1-P0-1: NEVER trust unverified client-supplied `uid` / `UserId` / `X-Lux-Playback-User-Id`
    // hints for V2 routing or HMAC signing. Resolve `emby_uid` by verifying the request's Emby
    // token against the upstream Emby server. Only when upstream Lux ALREADY validated a `luxpb_`
    // temporary playback ticket (returning this 302 STRM redirect, while rejecting `/Users/Me`
    // for `luxpb_` tickets) do we honor the Lux-bound `luxPlaybackUserId` parameter.
    let claimed_uid = extract_emby_user_id(client_headers, orig_uri.query());
    let emby_uid = if let Some(tok) = extract_emby_token(client_headers, orig_uri.query()) {
        if let Some(verified) = verify_emby_token_for_upstream(
            state,
            &upstream.base_url,
            &upstream.api_key,
            &tok,
            claimed_uid.as_deref(),
            extract_emby_device_id(client_headers, orig_uri.query()).as_deref(),
        )
        .await
        {
            verified
        } else if tok.starts_with("luxpb_") {
            orig_uri
                .query()
                .and_then(|q| {
                    url::form_urlencoded::parse(q.as_bytes()).find_map(|(k, v)| {
                        let t = v.trim();
                        if k.eq_ignore_ascii_case("luxplaybackuserid") && !t.is_empty() {
                            Some(t.to_owned())
                        } else {
                            None
                        }
                    })
                })
                .or_else(|| {
                    client_headers
                        .get("x-lux-playback-user-id")
                        .and_then(|v| v.to_str().ok())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    // 1. Enforce Emby user expiry & ban checks
    let (access_status, user_groups) =
        check_emby_user_playback_access_with_groups(state, &emby_uid).await;
    match access_status {
        EmbyUserAccessStatus::Expired { .. } | EmbyUserAccessStatus::Banned { .. } => {
            if is_expired_notice_enabled(state) {
                let (notice_url, notice_file_name) = resolve_expired_notice_url_for_request(
                    state,
                    client_headers,
                    client_ip,
                    peer_ip,
                )
                .await;
                return UpstreamRedirectOutcome::RewriteRedirect {
                    location: notice_url,
                    file_name: Some(notice_file_name),
                };
            }
            return UpstreamRedirectOutcome::ReplaceResponse(
                Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                    .body(Body::from("账号已到期，禁止播放\n"))
                    .unwrap_or_else(|_| StatusCode::FORBIDDEN.into_response()),
            );
        }
        EmbyUserAccessStatus::Allowed {
            user_id,
            user_name,
            group_id,
        } => {
            // 2. Single-hop direct CDN resolution (matching Go `rewriteUpstreamSTRMRedirect`)
            let user_agent = extract_user_agent(client_headers);
            let range_header = client_headers
                .get(RANGE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let (storage, path_s, pick_code) = match &cloud_src {
                ParsedCloudSource::PickCode { storage, pick_code } => {
                    (storage.as_str(), "", Some(pick_code.clone()))
                }
                ParsedCloudSource::StoragePath { storage, path } => {
                    (storage.as_str(), path.as_str(), None)
                }
            };
            let source_key = compute_source_key(storage, path_s, pick_code.as_deref());
            let has_lease = state.services.playbackstate.has_lease_for_source(
                &source_key,
                client_ip,
                &user_agent,
            );
            let force_refresh = !has_lease
                && state.services.playbackstate.should_force_refresh_playback(
                    client_ip,
                    &source_key,
                    &user_agent,
                    method.as_str(),
                    range_header,
                );
            let route_ctx = PlaybackRouteContext {
                emby_user_id: user_id,
                emby_user_name: user_name,
                emby_group_id: group_id,
                client_ip: client_ip.to_owned(),
                user_agent: user_agent.clone(),
            }
            .with_groups(&user_groups);

            let start = Instant::now();
            if let Ok(resolved) = resolve_source_with_context(
                state,
                storage,
                path_s,
                pick_code,
                &route_ctx,
                force_refresh,
            )
            .await
                && !resolved.url.is_empty()
                && !should_proxy_stream(state, storage, &resolved, &user_agent)
            {
                let lease_account = if !resolved.account_name.trim().is_empty() {
                    resolved.account_name.as_str()
                } else {
                    resolved.driver_type.as_str()
                };
                if !lease_account.is_empty() {
                    let stream_slot_key = format!("{source_key}|{client_ip}|{user_agent}");
                    if !state
                        .read_slot_guard
                        .acquire(lease_account, &stream_slot_key)
                    {
                        return UpstreamRedirectOutcome::ReplaceResponse(
                            Response::builder()
                                .status(StatusCode::SERVICE_UNAVAILABLE)
                                .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                                .body(Body::from("网盘账号并发播放路数已达上限，请稍后再试\n"))
                                .unwrap_or_else(|_| {
                                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                                }),
                        );
                    }
                    state.services.playbackstate.mark_default_lease(
                        lease_account,
                        &source_key,
                        client_ip,
                        &user_agent,
                    );
                }

                // P2: Record playback stat & API log on single-hop CDN 302 rewrite (Go parity)
                state.logs.log_api(ApiRequestLogEntry {
                    event_type: "redirect_302".into(),
                    category: "playback".into(),
                    method: method.as_str().into(),
                    url: orig_uri.path().into(),
                    status_code: 302,
                    driver_type: resolved.driver_type.clone(),
                    account_name: resolved.account_name.clone(),
                    duration_ms: start.elapsed().as_millis() as i64,
                    is_success: true,
                    error_msg: String::new(),
                    request_size: 0,
                    response_size: 0,
                    client_ip: client_ip.to_owned(),
                    extra: String::new(),
                });
                if *method != Method::HEAD {
                    let stat_store = state.store.clone();
                    let stat_ev = PlaybackStatEvent {
                        at: None,
                        source: "emby_proxy".into(),
                        session_id: String::new(),
                        user_id: route_ctx.emby_user_id.clone(),
                        item_id: match_media_stream_or_download(orig_uri.path())
                            .unwrap_or_default(),
                        media_key: source_key.clone(),
                        client_ip: client_ip.to_owned(),
                        ttl_seconds: None,
                    };
                    tokio::spawn(async move {
                        let _ = stat_store.record_playback_stat(&stat_ev).await;
                    });
                }

                return UpstreamRedirectOutcome::RewriteRedirect {
                    location: resolved.url,
                    file_name: (!resolved.file_name.is_empty()).then_some(resolved.file_name),
                };
            }
        }
    }

    // 3. Fallback (proxy-mode storage or transient resolve miss): rewrite to public Host + HMAC sign
    if let Some(host_str) = req_host {
        let rebuilt = format!(
            "{proto}://{host_str}{}{}",
            loc_url.path(),
            loc_url.query().map(|q| format!("?{q}")).unwrap_or_default()
        );
        if let Ok(u) = Url::parse(&rebuilt) {
            loc_url = u;
        }
    }

    if emby_uid.is_empty()
        && loc_url
            .query_pairs()
            .any(|(k, _)| k.eq_ignore_ascii_case("uid"))
    {
        let kept: Vec<(String, String)> = loc_url
            .query_pairs()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("uid"))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let mut qp = loc_url.query_pairs_mut();
        qp.clear();
        for (k, v) in kept {
            qp.append_pair(&k, &v);
        }
    }

    let signed = sign_playback_url(
        &state.strm_sign_secret_bytes(),
        loc_url.as_str(),
        &emby_uid,
        DEFAULT_PLAYBACK_SIGNATURE_TTL_SECS,
    );
    UpstreamRedirectOutcome::RewriteRedirect {
        location: signed,
        file_name: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use hexgate_db::{Database, MediaSegmentRow};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    #[tokio::test]
    async fn wave13_emby_path_cache_persistent_jellyfin_fallback_and_auth_first_preheat() {
        let items_hits = Arc::new(AtomicUsize::new(0));
        let seen_api_key_in_query = Arc::new(AtomicUsize::new(0));
        let hits_clone = items_hits.clone();
        let query_leak_clone = seen_api_key_in_query.clone();

        // Jellyfin-style upstream: /emby/Items returns 404, /Items succeeds when X-Emby-Token matches
        let mock_jellyfin = axum::Router::new()
            .route("/emby/Items", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/Items",
                get(move |req: Request| {
                    let hc = hits_clone.clone();
                    let ql = query_leak_clone.clone();
                    async move {
                        hc.fetch_add(1, Ordering::SeqCst);
                        if req
                            .uri()
                            .query()
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .contains("api_key=")
                        {
                            ql.fetch_add(1, Ordering::SeqCst);
                        }
                        let token = req
                            .headers()
                            .get("x-emby-token")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if token != "jf-secret" {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        Json(json!({
                            "Items": [{
                                "Id": "jf-item-1",
                                "Path": "http://127.0.0.1:2083/d/pickcode/pc_jf_999/Movie.mkv"
                            }]
                        }))
                        .into_response()
                    }
                }),
            )
            .route(
                "/Users/u1/Items/jf-item-1",
                get(|| async {
                    Json(json!({ "Id": "jf-item-1", "Type": "Movie", "Name": "Demo" }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_jellyfin).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "jf-secret".into();
            cfg.emby.extra.insert(
                "detail_preheat_debounce_ms".into(),
                serde_yaml_ng::Value::Number(120.into()),
            );
        }

        let upstream = UpstreamTarget {
            base_url: format!("http://{addr}"),
            api_key: "jf-secret".into(),
        };

        // 1. Auth-first detail preheat: unauthenticated request MUST NOT trigger preheat!
        let app = emby_proxy_router(None).with_state(state.clone());
        let resp_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Users/u1/Items/jf-item-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_unauth.status(), StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            items_hits.load(Ordering::SeqCst),
            0,
            "unauthenticated detail request must NOT trigger preheat!"
        );

        // 2. Jellyfin /emby/Items 404 -> falls back to /Items using X-Emby-Token (zero ?api_key= leak)
        let allowed_hosts = resolve_standard_strm_hosts(&state, &EmbyProxyTarget::Primary);
        let fetched =
            fetch_emby_item_cloud_source(&state, &upstream, &allowed_hosts, "jf-item-1", None)
                .await
                .expect("Jellyfin /Items fallback should succeed");
        assert_eq!(fetched.to_cache_string(), "pc:115:pc_jf_999");
        assert_eq!(items_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            seen_api_key_in_query.load(Ordering::SeqCst),
            0,
            "must send X-Emby-Token header and NEVER leak ?api_key= in query string"
        );

        // Allow async upsert_emby_path_cache task to commit to SQLite
        tokio::time::sleep(Duration::from_millis(80)).await;
        let scoped_jf_key = scoped_emby_item_key(&upstream.base_url, "jf-item-1");
        assert_eq!(
            state
                .store
                .get_emby_path_cache(&scoped_jf_key)
                .await
                .unwrap()
                .as_deref(),
            Some("pc:115:pc_jf_999")
        );

        // 3. Clear memory cache -> lookup_cached_emby_source_persistent recovers from SQLite without upstream call!
        state.emby_source_cache.clear();
        let recovered =
            lookup_cached_emby_source_persistent(&state, &upstream.base_url, "jf-item-1", None)
                .await
                .expect("should recover from persistent emby_path_cache");
        assert_eq!(recovered.to_cache_string(), "pc:115:pc_jf_999");
        assert_eq!(items_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wave13_batched_media_segments_preserves_401_and_enqueues_series_id_backfill() {
        let mock_emby = axum::Router::new()
            .route(
                "/emby/Shows/ser-99/Episodes",
                get(|req: Request| async move {
                    if req.headers().get("x-emby-token").is_none() {
                        return (StatusCode::UNAUTHORIZED, "missing token").into_response();
                    }
                    Json(json!({
                        "Items": [
                            {
                                "Id": "ep-1",
                                "Type": "Episode",
                                "Name": "Pilot",
                                "SeriesId": "ser-99",
                                "SeriesName": "TestShow",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 1,
                                "Chapters": []
                            },
                            {
                                "Id": "ep-2",
                                "Type": "Episode",
                                "Name": "Episode Two",
                                "SeriesId": "ser-99",
                                "SeriesName": "TestShow",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 2,
                                "Chapters": []
                            }
                        ]
                    }))
                    .into_response()
                }),
            )
            .route(
                "/emby/MediaSegments/ep-1",
                get(|| async { (StatusCode::UNAUTHORIZED, "unauthorized").into_response() }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.merge_chapters = true;
        }
        state.sync_runtime_from_config().unwrap();

        // Seed cached intro segment for ep-1 ONLY; leave ep-2 uncached & without direct Imdb/Tmdb IDs
        let now = chrono::Utc::now().to_rfc3339();
        state
            .store
            .upsert_media_segment(&MediaSegmentRow {
                id: 0,
                item_id: "ep-1".into(),
                segment_type: "intro".into(),
                series_id: "ser-99".into(),
                series_key: "emby:ser-99".into(),
                series_name: "TestShow".into(),
                episode_name: "Pilot".into(),
                imdb_id: String::new(),
                tmdb_id: 0,
                season_number: 1,
                episode_number: 1,
                start_ms: 10_000,
                end_ms: 95_000,
                source: "introdb".into(),
                confidence: 0.95,
                status: "ok".into(),
                anomaly_reason: String::new(),
                checked_at: now.clone(),
                created_at: now.clone(),
                updated_at: now,
            })
            .await
            .unwrap();

        let app = emby_proxy_router(None).with_state(state.clone());

        // 1. Upstream 401 on /MediaSegments/{id} & /Shows/.../Episodes MUST NOT be swallowed!
        let r_401_seg = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/MediaSegments/ep-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_401_seg.status(), StatusCode::UNAUTHORIZED);

        let r_401_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Shows/ser-99/Episodes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_401_list.status(), StatusCode::UNAUTHORIZED);

        // 2. Authenticated episode list injects ep-1 Chapters via batched lookup AND enqueues ep-2 with series_id!
        let r_list = app
            .oneshot(
                Request::builder()
                    .uri("/emby/Shows/ser-99/Episodes")
                    .header("X-Emby-Token", "valid-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_list.status(), StatusCode::OK);
        assert_eq!(
            r_list.headers().get("x-hexgate-chapters-injected").unwrap(),
            "1"
        );
        let bytes = axum::body::to_bytes(r_list.into_body(), 65536)
            .await
            .unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let ep1_chapters = doc["Items"][0]["Chapters"].as_array().unwrap();
        assert!(
            ep1_chapters
                .iter()
                .any(|c| c.get("MarkerType").and_then(Value::as_str) == Some("IntroStart")),
            "ep-1 should have IntroStart injected"
        );

        // Wait briefly for non-blocking backfill enqueue of ep-2 (which had NO direct Imdb/Tmdb ProviderIds)
        tokio::time::sleep(Duration::from_millis(80)).await;
        let queued: Option<(String, String)> = sqlx::query_as(
            "SELECT item_id, series_id FROM segment_backfill_queue WHERE item_id = 'ep-2' LIMIT 1",
        )
        .fetch_optional(state.store.pool())
        .await
        .unwrap();
        assert_eq!(
            queued,
            Some(("ep-2".to_owned(), "ser-99".to_owned())),
            "episode without direct ProviderIds must enqueue backfill WITH series_id!"
        );
    }

    #[tokio::test]
    async fn wave13_websocket_forwards_subprotocol_and_close_frame() {
        use tokio_tungstenite::tungstenite::handshake::server::{
            Request as WsReq, Response as WsResp,
        };

        // Upstream WS server negotiating subprotocol "emby-v1" and closing with custom code 4001 + reason
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = up_listener.accept().await {
                let ws =
                    tokio_tungstenite::accept_hdr_async(stream, |req: &WsReq, mut resp: WsResp| {
                        if req.headers().contains_key("sec-websocket-protocol") {
                            resp.headers_mut()
                                .insert("sec-websocket-protocol", "emby-v1".parse().unwrap());
                        }
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                let (mut tx, mut rx) = ws.split();
                if let Some(Ok(TungMsg::Text(msg))) = rx.next().await {
                    let _ = tx.send(TungMsg::Text(format!("echo:{msg}").into())).await;
                }
                let _ = tx
                    .send(TungMsg::Close(Some(TungCloseFrame {
                        code: TungCloseCode::from(4001u16),
                        reason: "session_revoked".into(),
                    })))
                    .await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.config.write().emby.url = format!("http://{up_addr}");

        let proxy_app = emby_proxy_router(None).with_state(state);
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(proxy_listener, proxy_app).await;
        });

        let mut req = format!("ws://{proxy_addr}/embywebsocket")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            "sec-websocket-protocol",
            "other-proto, emby-v1".parse().unwrap(),
        );

        let (mut client_ws, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
        assert_eq!(
            resp.headers()
                .get("sec-websocket-protocol")
                .and_then(|v| v.to_str().ok()),
            Some("emby-v1"),
            "proxy must negotiate upstream Sec-WebSocket-Protocol"
        );

        client_ws.send(TungMsg::Text("ping".into())).await.unwrap();
        match client_ws.next().await.unwrap().unwrap() {
            TungMsg::Text(t) => assert_eq!(t.as_str(), "echo:ping"),
            other => panic!("expected echo text, got {other:?}"),
        }
        match client_ws.next().await.unwrap().unwrap() {
            TungMsg::Close(Some(cf)) => {
                assert_eq!(u16::from(cf.code), 4001);
                assert_eq!(cf.reason.as_str(), "session_revoked");
            }
            other => panic!("expected CloseFrame(4001, session_revoked), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn p0_1_websocket_upstream_request_has_strictly_one_host_header() {
        use tokio_tungstenite::tungstenite::handshake::server::{
            ErrorResponse, Request as WsReq, Response as WsResp,
        };

        // 1. Unit check: build_upstream_ws_request produces strictly ONE Host header matching resolve_emby_proxy_host
        let mut client_headers = HeaderMap::new();
        client_headers.insert(
            HOST,
            HeaderValue::from_static("emby.public.example.com:2083"),
        );
        client_headers.insert(
            "origin",
            HeaderValue::from_static("https://emby.public.example.com"),
        );

        let http_local = "http://127.0.0.1:8096/embywebsocket?api_key=k1";
        let ws_req_local = build_upstream_ws_request(http_local, &client_headers, "203.0.113.7")
            .expect("local WS request should build");
        let host_vals: Vec<&str> = ws_req_local
            .headers()
            .get_all("host")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let expected_local =
            resolve_emby_proxy_host(&client_headers, &Url::parse(http_local).unwrap(), true)
                .unwrap();
        assert_eq!(
            host_vals,
            vec![expected_local.as_str()],
            "upstream WS request must have strictly one Host header"
        );
        assert_eq!(expected_local, "emby.public.example.com:2083");

        // Public HTTPS upstream with WS upgrade still preserves single client Host (avoids Origin mismatch)
        let https_pub = "https://upstream.emby.example.org/embywebsocket";
        let ws_req_pub = build_upstream_ws_request(https_pub, &client_headers, "203.0.113.7")
            .expect("public HTTPS WS request should build");
        let pub_hosts: Vec<&str> = ws_req_pub
            .headers()
            .get_all("host")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(pub_hosts, vec!["emby.public.example.com:2083"]);

        // Missing client Host falls back to single upstream Host
        let empty_headers = HeaderMap::new();
        let ws_req_no_client_host =
            build_upstream_ws_request(http_local, &empty_headers, "").unwrap();
        let fallback_hosts: Vec<&str> = ws_req_no_client_host
            .headers()
            .get_all("host")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(fallback_hosts, vec!["127.0.0.1:8096"]);

        // 2. Live handshake check: Kestrel-style upstream rejects >1 Host header with 400!
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        let seen_hosts = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_hosts.clone();
        tokio::spawn(async move {
            if let Ok((stream, _)) = up_listener.accept().await {
                let ws = tokio_tungstenite::accept_hdr_async(
                    stream,
                    |req: &WsReq, resp: WsResp| -> Result<WsResp, ErrorResponse> {
                        let hs: Vec<String> = req
                            .headers()
                            .get_all("host")
                            .iter()
                            .filter_map(|v| v.to_str().ok().map(str::to_owned))
                            .collect();
                        *seen_clone.lock() = hs.clone();
                        if hs.len() != 1 {
                            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                                .status(400)
                                .body(Some("duplicate Host header".into()))
                                .unwrap());
                        }
                        Ok(resp)
                    },
                )
                .await
                .unwrap();
                let (mut tx, mut rx) = ws.split();
                if let Some(Ok(TungMsg::Text(t))) = rx.next().await {
                    let _ = tx.send(TungMsg::Text(format!("ok:{t}").into())).await;
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.config.write().emby.url = format!("http://{up_addr}");

        let proxy_app = emby_proxy_router(None).with_state(state);
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(proxy_listener, proxy_app).await;
        });

        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{proxy_addr}/embywebsocket"))
                .await
                .expect("WS proxy handshake must succeed without duplicate Host 400");
        ws.send(TungMsg::Text("hello".into())).await.unwrap();
        match ws.next().await.unwrap().unwrap() {
            TungMsg::Text(t) => assert_eq!(t.as_str(), "ok:hello"),
            other => panic!("unexpected ws message: {other:?}"),
        }
        assert_eq!(*seen_hosts.lock(), vec![proxy_addr.to_string()]);
    }

    #[tokio::test]
    async fn p1_02_parse_cloud_source_url_rejects_external_alist_and_parses_configured_strm_host() {
        let configured = vec!["192.168.10.50:2083".to_owned()];

        // External third-party AList / OpenList `/d/*` STRMs MUST NOT be captured!
        for external in [
            "https://alist.example.com/d/movie.mkv",
            "https://alist.example.com/d/115/Movies/Dune.mkv",
            "http://192.168.10.50:5244/d/115/Movies/Dune.mkv",
            "http://openlist.lan:5244/d/onedrive/Show/S01E01.mkv",
            "https://foreign.hexgate.org:2083/strm/api/302?pickcode=pc1",
            "/d/movies/local_nas_file.mkv",
        ] {
            assert!(
                parse_cloud_source_url(external, &configured).is_none(),
                "external/local path {external} must NOT be captured as Hexgate cloud source"
            );
        }

        // Hexgate's configured STRM host IS parsed cleanly
        let pc = parse_cloud_source_url(
            "http://192.168.10.50:2083/strm/api/302?pickcode=abc123&path=Movies%2FDune.mkv",
            &configured,
        )
        .expect("configured standard_strm_host /strm/api/302 should parse");
        assert_eq!(pc.to_cache_string(), "pc:115:abc123");

        let d_src = parse_cloud_source_url(
            "http://192.168.10.50:2083/d/alist1/Movies/Dune.mkv",
            &configured,
        )
        .expect("configured standard_strm_host /d/{storage}/{path} should parse");
        assert_eq!(d_src.to_cache_string(), "path:alist1:Movies/Dune.mkv");

        // PlaybackInfo with external AList `/d/*` STRM MUST NOT be rewritten to Hexgate Host + HMAC sig
        let mock_emby = axum::Router::new().route(
            "/emby/Items/ext-1/PlaybackInfo",
            axum::routing::post(|| async {
                Json(json!({
                    "MediaSources": [{
                        "Id": "ms-ext",
                        "Path": "https://alist.thirdparty.example/d/115/Movies/Dune.mkv",
                        "DirectStreamUrl": "/emby/Videos/ext-1/stream.mkv?Static=true"
                    }]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k1".into();
            cfg.system.host = "192.168.10.50".into();
        }

        let app = emby_proxy_router(None).with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/ext-1/PlaybackInfo?IsPlayback=true&api_key=k1")
                    .header(HOST, "public.hexgate.example:2083")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let ms0 = &doc["MediaSources"][0];
        let p = ms0["Path"].as_str().unwrap_or("");
        assert!(
            !p.contains("public.hexgate.example") && !p.contains("sig="),
            "external AList URL must NOT be rewritten to Hexgate Host + HMAC sig, got {p}"
        );
        // Non-standard external STRM falls back to Emby's DirectStreamUrl just like Go
        assert_eq!(p, "/emby/Videos/ext-1/stream.mkv?Static=true");
    }

    #[tokio::test]
    async fn p1_04_upstream_302_strm_single_hop_cdn_and_lux_playback_user_id() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;

        struct SingleHopDriver;

        #[async_trait]
        impl StorageDriver for SingleHopDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "luxstore"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f1".into(),
                    name: "Show.mkv".into(),
                    path: "/TV/Show.mkv".into(),
                    size: 1024,
                    is_dir: false,
                    ..Default::default()
                }])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/TV" {
                    return Ok(VfsFile {
                        id: "d-tv".into(),
                        name: "TV".into(),
                        path: "/TV".into(),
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
                    url: "https://cdn.singlehop.test/TV/Show.mkv?token=direct".into(),
                    file_name: "Show.mkv".into(),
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
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(
                &self,
                _target_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _local_path: &std::path::Path,
                _remote_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        // Mock Lux upstream: rejects luxpb_ ticket on standard Emby endpoints, returns 302 to internal STRM on /Videos/...
        let mock_lux = axum::Router::new()
            .route(
                "/Videos/217311/stream.mkv",
                get(|req: Request| async move {
                    let q = req.uri().query().unwrap_or("");
                    if !q.contains("api_key=luxpb_valid") {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let target = if q.contains("mode=uncached") {
                        "http://192.168.10.50:2083/strm/api/302?storage=missingdrv&path=%2FTV%2FShow.mkv"
                    } else {
                        "http://192.168.10.50:2083/strm/api/302?storage=luxstore&path=%2FTV%2FShow.mkv"
                    };
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(LOCATION, target)
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .fallback(|| async { StatusCode::UNAUTHORIZED });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_lux).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.system.host = "192.168.10.50".into();
            cfg.emby.extra.insert(
                "expired_notice_enabled".into(),
                serde_yaml_ng::Value::Bool(false),
            );
        }
        state
            .drivers
            .register("luxstore", Arc::new(SingleHopDriver));
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name) VALUES ('lux-live', 'LiveLux'), ('lux-expired', 'ExpiredLux')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        state
            .services
            .monitor
            .set_user_expiry("lux-expired", Some("2020-01-01T00:00:00Z"), false)
            .await
            .unwrap();

        let app = emby_proxy_router(None).with_state(state);

        // 1. Active user with luxPlaybackUserId -> single-hop direct CDN redirect!
        let r_direct = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/217311/stream.mkv?api_key=luxpb_valid&luxPlaybackUserId=lux-live")
                    .header(HOST, "lux.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_direct.status(), StatusCode::FOUND);
        assert_eq!(
            r_direct.headers().get(LOCATION).unwrap(),
            "https://cdn.singlehop.test/TV/Show.mkv?token=direct"
        );
        assert_eq!(r_direct.headers().get(CACHE_CONTROL).unwrap(), "no-store");

        // 2. Expired user identified ONLY via luxPlaybackUserId -> blocked with 403!
        let r_exp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/217311/stream.mkv?api_key=luxpb_valid&luxPlaybackUserId=lux-expired")
                    .header(HOST, "lux.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_exp.status(), StatusCode::FORBIDDEN);

        // 3. Fallback (unresolvable storage) rewrites to public Host + HMAC signature WITH real uid!
        let r_fb = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/217311/stream.mkv?mode=uncached&api_key=luxpb_valid&luxPlaybackUserId=lux-live")
                    .header(HOST, "lux.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_fb.status(), StatusCode::FOUND);
        let fb_loc = r_fb.headers().get(LOCATION).unwrap().to_str().unwrap();
        let fb_url = Url::parse(fb_loc).unwrap();
        let qp: HashMap<String, String> = fb_url.query_pairs().into_owned().collect();
        assert_eq!(fb_url.host_str(), Some("lux.example.com"));
        assert_eq!(qp.get("uid").map(String::as_str), Some("lux-live"));
        assert!(qp.contains_key("sig") && qp.contains_key("exp"));
    }

    #[tokio::test]
    async fn p1_05_playback_info_fast_path_marks_lease_and_triggers_force_refresh() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;

        struct CountingDriver {
            resolve_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl StorageDriver for CountingDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "countdrv"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f-pi".into(),
                    name: "Fast.mkv".into(),
                    path: "/Movies/Fast.mkv".into(),
                    size: 2048,
                    is_dir: false,
                    ..Default::default()
                }])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/Movies" {
                    return Ok(VfsFile {
                        id: "d-m".into(),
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
                let n = self.resolve_calls.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(DownloadInfo {
                    url: format!("https://cdn.fast.test/Fast.mkv?ver={n}"),
                    file_name: "Fast.mkv".into(),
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
                _dir_id: &str,
                _prefix: &str,
                _max_depth: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(
                &self,
                _target_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _local_path: &std::path::Path,
                _remote_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        let mock_emby = axum::Router::new().route(
            "/emby/Items/pi-1/PlaybackInfo",
            axum::routing::post(|| async {
                Json(json!({
                    "MediaSources": [{
                        "Id": "ms-1",
                        "Path": "http://127.0.0.1:2083/strm/api/302?storage=countdrv&path=%2FMovies%2FFast.mkv"
                    }]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k1".into();
        }
        let calls = Arc::new(AtomicUsize::new(0));
        state.drivers.register(
            "countdrv",
            Arc::new(CountingDriver {
                resolve_calls: calls.clone(),
            }),
        );

        let app = emby_proxy_router(None).with_state(state.clone());
        let call_pi = || {
            let app = app.clone();
            async move {
                let mut req = Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/pi-1/PlaybackInfo?IsPlayback=true&api_key=k1")
                    .header("user-agent", "Infuse/8.0")
                    .body(Body::empty())
                    .unwrap();
                req.extensions_mut()
                    .insert(axum::extract::ConnectInfo(SocketAddr::new(
                        "10.0.0.5".parse().unwrap(),
                        50000,
                    )));
                let resp = app.oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
                let doc: Value = serde_json::from_slice(&bytes).unwrap();
                doc["MediaSources"][0]["Path"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned()
            }
        };

        // Call 1: resolves ver=1 AND marks 8s active playback lease!
        assert_eq!(call_pi().await, "https://cdn.fast.test/Fast.mkv?ver=1");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let source_key = compute_source_key("countdrv", "/Movies/Fast.mkv", None);
        assert!(
            state.services.playbackstate.has_lease(
                "countdrv",
                &source_key,
                "10.0.0.5",
                "Infuse/8.0"
            ),
            "PlaybackInfo fast-path MUST mark active playback lease"
        );

        // Call 2: hits non-115 URL cache -> still ver=1 (no extra driver resolve)
        assert_eq!(call_pi().await, "https://cdn.fast.test/Fast.mkv?ver=1");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Call 3: 3rd reopen triggers `should_force_refresh_playback` -> bypasses cache and resolves ver=2!
        assert_eq!(call_pi().await, "https://cdn.fast.test/Fast.mkv?ver=2");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn p1_05_media_segments_cold_cache_wait_and_parent_series_provider_ids() {
        use std::collections::HashMap;

        let seen_introdb_imdb = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_introdb_imdb.clone();

        // Mock IntroDB: returns intro immediately for fast series tt1111111, stalls 4s for slow tt2222222
        let mock_introdb = axum::Router::new().route(
            "/segments",
            get(
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let sc = seen_clone.clone();
                    async move {
                        let imdb = q.get("imdb_id").cloned().unwrap_or_default();
                        sc.lock().push(imdb.clone());
                        if imdb == "tt2222222" {
                            tokio::time::sleep(Duration::from_secs(4)).await;
                        }
                        if imdb == "tt1111111" {
                            return Json(json!({
                                "intro": { "start_ms": 12000, "end_ms": 88000, "confidence": 0.98 }
                            }))
                            .into_response();
                        }
                        StatusCode::NOT_FOUND.into_response()
                    }
                },
            ),
        );
        let introdb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let introdb_addr = introdb_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(introdb_listener, mock_introdb).await;
        });

        // Mock Emby: Episode carries its OWN episode-level IMDb tt9999999, while parent Series carries tt1111111!
        let mock_emby = axum::Router::new()
            .route(
                "/emby/MediaSegments/{id}",
                get(|| async { Json(json!({ "Items": [], "TotalRecordCount": 0 })) }),
            )
            .route(
                "/emby/Items",
                get(|axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                    match q.get("Ids").map(String::as_str).unwrap_or("") {
                        "ep-fast" => Json(json!({
                            "Items": [{
                                "Id": "ep-fast",
                                "Type": "Episode",
                                "Name": "Episode One",
                                "SeriesId": "ser-fast",
                                "SeriesName": "FastShow",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 1,
                                "ProviderIds": { "Imdb": "tt9999999", "Tmdb": "888888" }
                            }]
                        })),
                        "ser-fast" => Json(json!({
                            "Items": [{
                                "Id": "ser-fast",
                                "Type": "Series",
                                "Name": "FastShow",
                                "ProviderIds": { "Imdb": "tt1111111", "Tmdb": "11111" }
                            }]
                        })),
                        "ep-slow" => Json(json!({
                            "Items": [{
                                "Id": "ep-slow",
                                "Type": "Episode",
                                "Name": "Slow Episode",
                                "SeriesId": "ser-slow",
                                "SeriesName": "SlowShow",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 2,
                                "ProviderIds": { "Imdb": "tt8888888" }
                            }]
                        })),
                        "ser-slow" => Json(json!({
                            "Items": [{
                                "Id": "ser-slow",
                                "Type": "Series",
                                "Name": "SlowShow",
                                "ProviderIds": { "Imdb": "tt2222222" }
                            }]
                        })),
                        _ => Json(json!({ "Items": [] })),
                    }
                }),
            )
            .route(
                "/emby/Users/u1/Items/ep-fast-detail",
                get(|| async {
                    Json(json!({
                        "Id": "ep-fast-detail",
                        "Type": "Episode",
                        "Name": "Episode One Detail",
                        "SeriesId": "ser-fast",
                        "SeriesName": "FastShow",
                        "ParentIndexNumber": 1,
                        "IndexNumber": 1,
                        "ProviderIds": { "Imdb": "tt9999999", "Tmdb": "888888" },
                        "Chapters": []
                    }))
                }),
            );
        let emby_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let emby_addr = emby_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(emby_listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{emby_addr}");
            cfg.emby.api_key = "k1".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.merge_chapters = true;
            cfg.emby.media_segments.introdb_enabled = true;
            cfg.emby.media_segments.introdb_base_url = format!("http://{introdb_addr}");
            cfg.emby.media_segments.todb_enabled = false;
        }
        state.sync_runtime_from_config().unwrap();

        let app = emby_proxy_router(None).with_state(state.clone());

        // 1. Cold-cache /MediaSegments/ep-fast waits synchronously, overrides episode IMDb tt9999999
        //    with parent Series IMDb tt1111111, and returns the Intro segment on the VERY FIRST call!
        let r_seg = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/MediaSegments/ep-fast")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_seg.status(), StatusCode::OK);
        let seg_bytes = axum::body::to_bytes(r_seg.into_body(), 65536)
            .await
            .unwrap();
        let seg_doc: Value = serde_json::from_slice(&seg_bytes).unwrap();
        let items = seg_doc["Items"].as_array().unwrap();
        assert_eq!(
            items.len(),
            1,
            "cold-cache sync wait must return fetched Intro immediately"
        );
        assert_eq!(items[0]["Type"], "Intro");
        assert_eq!(items[0]["StartTicks"], 12_000 * 10_000);
        assert_eq!(items[0]["EndTicks"], 88_000 * 10_000);
        assert!(
            seen_introdb_imdb.lock().iter().all(|id| id != "tt9999999"),
            "must NEVER query episode-level IMDb tt9999999; must override with parent Series tt1111111"
        );
        assert!(seen_introdb_imdb.lock().iter().any(|id| id == "tt1111111"));

        // 2. Single-item detail with episode-level IMDb tt9999999 ALSO overrides to parent Series tt1111111
        //    and injects Chapters on cold cache!
        let r_det = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Users/u1/Items/ep-fast-detail")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_det.status(), StatusCode::OK);
        let det_bytes = axum::body::to_bytes(r_det.into_body(), 65536)
            .await
            .unwrap();
        let det_doc: Value = serde_json::from_slice(&det_bytes).unwrap();
        let chapters = det_doc["Chapters"].as_array().unwrap();
        assert!(
            chapters
                .iter()
                .any(|c| c.get("MarkerType").and_then(Value::as_str) == Some("IntroStart")),
            "detail endpoint must override episode-level ProviderIds with parent Series and inject IntroStart"
        );
        assert!(
            seen_introdb_imdb.lock().iter().all(|id| id != "tt9999999"),
            "detail endpoint must NEVER query episode-level IMDb tt9999999"
        );

        // 3. Cold-cache timeout: slow provider (>2.5s) falls back cleanly around 2.5s and enqueues backfill!
        let t0 = Instant::now();
        let r_slow = app
            .oneshot(
                Request::builder()
                    .uri("/emby/MediaSegments/ep-slow")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(r_slow.status(), StatusCode::OK);
        assert!(
            elapsed >= Duration::from_millis(2300) && elapsed < Duration::from_millis(3600),
            "expected ~2.5s cold-cache wait timeout, got {elapsed:?}"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        let queued: Option<(String, String)> = sqlx::query_as(
            "SELECT item_id, imdb_id FROM segment_backfill_queue WHERE item_id = 'ep-slow' LIMIT 1",
        )
        .fetch_optional(state.store.pool())
        .await
        .unwrap();
        assert_eq!(
            queued,
            Some(("ep-slow".to_owned(), "tt2222222".to_owned())),
            "timed-out cold-cache lookup must enqueue backfill with parent Series IMDb tt2222222"
        );
    }

    #[tokio::test]
    async fn p2_01_emby_proxy_danmu_stub_async_progress_and_no_redirect_policy() {
        let danmu_upstream_hits = Arc::new(AtomicUsize::new(0));
        let progress_received = Arc::new(AtomicUsize::new(0));
        let video_upstream_hits = Arc::new(AtomicUsize::new(0));
        let d_hits = danmu_upstream_hits.clone();
        let p_hits = progress_received.clone();
        let v_hits = video_upstream_hits.clone();

        let mock_emby = axum::Router::new()
            .route(
                "/emby/api/danmu/comments",
                get(move || {
                    let h = d_hits.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        Json(json!([{ "from": "upstream" }]))
                    }
                }),
            )
            .route(
                "/emby/Sessions/Playing/Progress",
                axum::routing::post(move || {
                    let h = p_hits.clone();
                    async move {
                        // Slow upstream progress endpoint (400ms) to prove immediate 204 async forward!
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        h.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/emby/Videos/v-99/stream.mkv",
                get(move || {
                    let h = v_hits.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        "direct-from-emby"
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k1".into();
        }
        // Seed cached cloud source for v-99 so normal mode would intercept, whereas no_redirect_policy bypasses it
        cache_emby_source_memory_opts(
            &state,
            &format!("http://{addr}"),
            "v-99",
            None,
            &ParsedCloudSource::PickCode {
                storage: "115".into(),
                pick_code: "pc-blocked-by-policy".into(),
            },
            true,
        );

        let app = emby_proxy_router(None).with_state(state.clone());

        // 1. `/emby/api/danmu/*` returns static `[]` (and empty text for `/raw`) without hitting upstream!
        let r_danmu = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/api/danmu/comments?itemId=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_danmu.status(), StatusCode::OK);
        assert_eq!(
            r_danmu.headers().get(CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            axum::body::to_bytes(r_danmu.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            b"[]"
        );
        assert_eq!(danmu_upstream_hits.load(Ordering::SeqCst), 0);

        let r_danmu_raw = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/api/danmu/comments/raw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_danmu_raw.status(), StatusCode::OK);
        assert_eq!(
            r_danmu_raw.headers().get(CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        assert!(
            axum::body::to_bytes(r_danmu_raw.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );

        // 2. `POST */Sessions/Playing/Progress` returns immediate 204 (<150ms) and forwards async!
        let t0 = Instant::now();
        let r_prog = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Sessions/Playing/Progress?api_key=k1")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"PositionTicks":12345}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_prog.status(), StatusCode::NO_CONTENT);
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "progress report must return 204 immediately without waiting for slow upstream"
        );
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert_eq!(
            progress_received.load(Ordering::SeqCst),
            1,
            "progress report must be forwarded upstream asynchronously"
        );

        // 3. `no_redirect_policy: true` bypasses danmu stub AND 302 video intercept straight to upstream Emby!
        state.config.write().emby.extra.insert(
            "no_redirect_policy".into(),
            serde_yaml_ng::Value::Bool(true),
        );
        let r_danmu_pass = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/api/danmu/comments")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_danmu_pass.status(), StatusCode::OK);
        assert_eq!(danmu_upstream_hits.load(Ordering::SeqCst), 1);

        let r_vid_pass = app
            .oneshot(
                Request::builder()
                    .uri("/emby/Videos/v-99/stream.mkv?api_key=k1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_vid_pass.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(r_vid_pass.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            b"direct-from-emby"
        );
        assert_eq!(video_upstream_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn p1_02_additional_emby_target_checks_enabled_and_never_falls_back_to_primary() {
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let secondary_hits = Arc::new(AtomicUsize::new(0));
        let ph = primary_hits.clone();
        let sh = secondary_hits.clone();

        let mock_primary = axum::Router::new().route(
            "/emby/System/Ping",
            get(move || {
                let h = ph.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "primary"
                }
            }),
        );
        let mock_secondary = axum::Router::new().route(
            "/emby/System/Ping",
            get(move || {
                let h = sh.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "secondary-b"
                }
            }),
        );

        let p_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p_addr = p_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(p_listener, mock_primary).await;
        });
        let s_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s_addr = s_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(s_listener, mock_secondary).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{p_addr}");
            cfg.emby.additional_servers = vec![
                EmbyAdditionalServerConfig {
                    name: "server-a".into(),
                    enabled: false,
                    url: format!("http://{s_addr}"),
                    api_key: "ka".into(),
                    port: 2077,
                    ..Default::default()
                },
                EmbyAdditionalServerConfig {
                    name: "server-b".into(),
                    enabled: true,
                    url: format!("http://{s_addr}"),
                    api_key: "kb".into(),
                    port: 2078,
                    ..Default::default()
                },
            ];
        }

        // 1. Disabled additional server MUST return 502 (NEVER silently fall back to primary!)
        let disabled_target = EmbyProxyTarget::Additional {
            listen_port: 2077,
            server_id: "name:server-a".into(),
        };
        assert!(resolve_upstream_target(&state, &disabled_target).is_none());
        let app_disabled = emby_proxy_router_for_target(disabled_target).with_state(state.clone());
        let r_dis = app_disabled
            .oneshot(
                Request::builder()
                    .uri("/emby/System/Ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dis.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 0);

        // 2. Legacy index target on disabled or out-of-bounds index MUST also never fall back to primary
        assert!(resolve_upstream_target(&state, &EmbyProxyTarget::AdditionalByIndex(0)).is_none());
        assert!(resolve_upstream_target(&state, &EmbyProxyTarget::AdditionalByIndex(99)).is_none());

        // 3. Enabled server-b routed by stable (listen_port=2078, server_id="name:server-b")
        //    survives deleting server-a (index shift 1 -> 0)!
        let target_b = EmbyProxyTarget::Additional {
            listen_port: 2078,
            server_id: "name:server-b".into(),
        };
        let app_b = emby_proxy_router_for_target(target_b).with_state(state.clone());
        // Remove server-a at index 0 -> server-b shifts to index 0
        state.config.write().emby.additional_servers.remove(0);

        let r_b = app_b
            .oneshot(
                Request::builder()
                    .uri("/emby/System/Ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_b.status(), StatusCode::OK);
        let body_b = axum::body::to_bytes(r_b.into_body(), 1024).await.unwrap();
        assert_eq!(body_b.as_ref(), b"secondary-b");
        assert_eq!(secondary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn p1_03_fetch_emby_item_cloud_source_strict_media_source_and_multi_version_guard() {
        use std::collections::HashMap;

        let mock_emby = axum::Router::new().route(
            "/emby/Items",
            get(|axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                match q.get("Ids").map(String::as_str).unwrap_or("") {
                    "multi-item" => Json(json!({
                        "Items": [{
                            "Id": "multi-item",
                            "Path": "/local/Movie.1080p.mkv",
                            "MediaSources": [
                                {
                                    "Id": "ms-local",
                                    "Path": "/local/Movie.1080p.mkv"
                                },
                                {
                                    "Id": "ms-cloud",
                                    "Path": "http://127.0.0.1:2083/d/pickcode/pc_4k_cloud/Movie.4K.mkv"
                                }
                            ]
                        }]
                    })),
                    _ => Json(json!({ "Items": [] })),
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let upstream = UpstreamTarget {
            base_url: format!("http://{addr}"),
            api_key: "k1".into(),
        };
        let allowed_hosts = resolve_standard_strm_hosts(&state, &EmbyProxyTarget::Primary);

        // 1. Explicitly requesting non-STRM local MediaSource MUST return None (NO fallback to ms-cloud!)
        let local_res = fetch_emby_item_cloud_source(
            &state,
            &upstream,
            &allowed_hosts,
            "multi-item",
            Some("ms-local"),
        )
        .await;
        assert!(
            local_res.is_none(),
            "explicit local mediaSourceId must NOT fall back to another cloud MediaSource"
        );

        // 2. Requesting with ms_id=None on a multi-version item (sources.len() > 1) MUST return None
        let ambig_res =
            fetch_emby_item_cloud_source(&state, &upstream, &allowed_hosts, "multi-item", None)
                .await;
        assert!(
            ambig_res.is_none(),
            "ms_id=None with multiple MediaSources must return None to avoid version mismatch"
        );

        // 3. Explicitly requesting unknown mediaSourceId MUST return None
        let missing_res = fetch_emby_item_cloud_source(
            &state,
            &upstream,
            &allowed_hosts,
            "multi-item",
            Some("ms-does-not-exist"),
        )
        .await;
        assert!(missing_res.is_none());

        // 4. Explicitly requesting cloud MediaSource succeeds AND does NOT pollute bare `multi-item` key!
        let cloud_res = fetch_emby_item_cloud_source(
            &state,
            &upstream,
            &allowed_hosts,
            "multi-item",
            Some("ms-cloud"),
        )
        .await
        .expect("explicit cloud mediaSourceId should resolve");
        assert_eq!(cloud_res.to_cache_string(), "pc:115:pc_4k_cloud");
        assert!(
            state
                .emby_source_cache
                .get(&scoped_emby_item_key(&upstream.base_url, "multi-item"))
                .is_none(),
            "multi-version item must NOT pollute bare item_id cache key"
        );
        assert!(
            state
                .emby_source_cache
                .get(&scoped_emby_ms_key(
                    &upstream.base_url,
                    "multi-item",
                    "ms-cloud"
                ))
                .is_some()
        );
    }

    #[tokio::test]
    async fn p1_06_expired_user_playback_info_rewrites_all_media_sources() {
        let mock_emby = axum::Router::new().route(
            "/emby/Items/multi-exp/PlaybackInfo",
            axum::routing::post(|| async {
                Json(json!({
                    "MediaSources": [
                        {
                            "Id": "ms-1080p",
                            "Path": "http://127.0.0.1:2083/d/pickcode/pc1080/Movie.1080p.mkv",
                            "DirectStreamUrl": "http://127.0.0.1:2083/d/pickcode/pc1080/Movie.1080p.mkv",
                            "TranscodingUrl": "/emby/videos/multi-exp/master.m3u8?MediaSourceId=ms-1080p"
                        },
                        {
                            "Id": "ms-4k",
                            "Path": "http://127.0.0.1:2083/d/pickcode/pc4k/Movie.4K.mkv",
                            "DirectStreamUrl": "http://127.0.0.1:2083/d/pickcode/pc4k/Movie.4K.mkv"
                        },
                        {
                            "Id": "ms-local-backup",
                            "Path": "/mnt/local/Movie.mkv",
                            "DirectStreamUrl": "/emby/Videos/multi-exp/stream.mkv?MediaSourceId=ms-local-backup"
                        }
                    ]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k-exp".into();
        }
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name) VALUES ('u-exp-all', 'ExpiredAll')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        state
            .services
            .monitor
            .set_user_expiry("u-exp-all", Some("2020-01-01T00:00:00Z"), false)
            .await
            .unwrap();

        let app = emby_proxy_router(None).with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/multi-exp/PlaybackInfo?IsPlayback=true&api_key=k-exp&UserId=u-exp-all")
                    .header(HOST, "media.example.com:2083")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let sources = doc["MediaSources"].as_array().unwrap();
        assert_eq!(sources.len(), 3);
        let expected_notice = "http://media.example.com:2083/hexgate/expired-notice.mp4";
        for (i, ms) in sources.iter().enumerate() {
            assert_eq!(
                ms["Path"].as_str(),
                Some(expected_notice),
                "MediaSources[{i}].Path must be rewritten to expired notice"
            );
            assert_eq!(
                ms["DirectStreamUrl"].as_str(),
                Some(EXPIRED_NOTICE_LOCAL_PATH),
                "MediaSources[{i}].DirectStreamUrl must be server-relative expired notice path"
            );
            if let Some(tc) = ms.get("TranscodingUrl").and_then(Value::as_str) {
                assert_eq!(
                    tc, EXPIRED_NOTICE_LOCAL_PATH,
                    "MediaSources[{i}].TranscodingUrl must be server-relative expired notice path"
                );
            }
        }
    }

    #[tokio::test]
    async fn p1_07_cold_cache_notify_enable_avoids_lost_wakeup() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.introdb_enabled = true;
            cfg.emby.media_segments.todb_enabled = false;
        }
        state.sync_runtime_from_config().unwrap();

        let item_key = "ep-p1-07-race-test";
        let notify = Arc::new(Notify::new());
        segment_inline_inflight().insert(item_key.to_owned(), notify.clone());

        let meta = SegmentItemMeta {
            item_id: item_key.to_owned(),
            imdb_id: "tt1234567".into(),
            season_number: 1,
            episode_number: 1,
            ..Default::default()
        };

        // Release the inflight leader quickly (30ms) while follower has a long 2s budget
        let notify_bg = notify.clone();
        let key_bg = item_key.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            segment_inline_inflight().remove_if(&key_bg, |_, v| Arc::ptr_eq(v, &notify_bg));
            notify_bg.notify_waiters();
        });

        let t0 = Instant::now();
        let ok = fetch_segments_sync_for_cold_cache_with_budget(
            &state,
            &UpstreamTarget::default(),
            &meta,
            "playback",
            100,
            Duration::from_secs(2),
        )
        .await;
        assert!(ok);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "follower must wake promptly upon leader completion instead of sleeping full 2s budget, took {:?}",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn p2_ws_multi_header_detection_and_playback_info_cdn_refresh_isolation_and_single_hop_stats()
     {
        // 1. Multi-header Connection + Upgrade detection (`headers.get_all`)
        let mut ws_hdrs = HeaderMap::new();
        ws_hdrs.append(CONNECTION, HeaderValue::from_static("keep-alive"));
        ws_hdrs.append(CONNECTION, HeaderValue::from_static("Upgrade"));
        ws_hdrs.append(UPGRADE, HeaderValue::from_static("h2c"));
        ws_hdrs.append(UPGRADE, HeaderValue::from_static("WebSocket"));
        assert!(
            is_websocket_upgrade(&ws_hdrs, "/any-path"),
            "must detect WebSocket upgrade across multiple Connection and Upgrade header lines"
        );

        let mut non_ws_hdrs = HeaderMap::new();
        non_ws_hdrs.append(CONNECTION, HeaderValue::from_static("keep-alive"));
        non_ws_hdrs.append(UPGRADE, HeaderValue::from_static("h2c"));
        assert!(!is_websocket_upgrade(&non_ws_hdrs, "/embywebsocket"));

        // 2. PlaybackInfo fastpath uses isolated `should_refresh_playback_info_cdn`
        //    and NEVER pollutes `should_force_refresh_playback` reopen counters!
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let src_key = compute_source_key("115", "", Some("pc_iso_1"));
        let pi_key = format!("{src_key}|Infuse/8.0");
        assert!(
            !state
                .services
                .playbackstate
                .should_refresh_playback_info_cdn(&pi_key)
        );
        assert!(
            !state
                .services
                .playbackstate
                .should_refresh_playback_info_cdn(&pi_key)
        );
        assert!(
            state
                .services
                .playbackstate
                .should_refresh_playback_info_cdn(&pi_key)
        );
        // Stream reopen counter must still start clean at 1 (false), unaffected by the 3 PlaybackInfo hits!
        assert!(!state.services.playbackstate.should_force_refresh_playback(
            "10.0.0.8",
            &src_key,
            "Infuse/8.0",
            "GET",
            ""
        ));

        // 3. Single-hop `rewrite_upstream_strm_redirect` records playback stat + API log!
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;

        struct StatCheckDriver;
        #[async_trait]
        impl StorageDriver for StatCheckDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "statdrv"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f1".into(),
                    name: "Clip.mkv".into(),
                    path: "/Clip.mkv".into(),
                    size: 512,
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
                Ok(DownloadInfo {
                    url: "https://cdn.stat.test/Clip.mkv".into(),
                    file_name: "Clip.mkv".into(),
                    file_size: 512,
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

        state.config.write().system.host = "192.168.10.50".into();
        state.drivers.register("statdrv", Arc::new(StatCheckDriver));
        let allowed = resolve_standard_strm_hosts(&state, &EmbyProxyTarget::Primary);
        let orig_uri: Uri = "/Videos/88811/stream.mkv?luxPlaybackUserId=u-stat"
            .parse()
            .unwrap();
        let outcome = rewrite_upstream_strm_redirect(
            &state,
            &UpstreamTarget::default(),
            &allowed,
            "http://192.168.10.50:2083/strm/api/302?storage=statdrv&path=%2FClip.mkv",
            &Method::GET,
            &HeaderMap::new(),
            "10.0.0.22",
            None,
            &orig_uri,
        )
        .await;
        assert!(matches!(
            outcome,
            UpstreamRedirectOutcome::RewriteRedirect { ref location, .. }
                if location == "https://cdn.stat.test/Clip.mkv"
        ));

        tokio::time::sleep(Duration::from_millis(80)).await;
        state.logs.flush().await;
        let api_log_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM api_request_logs WHERE event_type = 'redirect_302' AND url = '/Videos/88811/stream.mkv'",
        )
        .fetch_one(state.store.pool())
        .await
        .unwrap();
        assert_eq!(
            api_log_cnt, 1,
            "single-hop 302 must record api_request_logs"
        );

        let daily_cnt: i64 =
            sqlx::query_scalar("SELECT COALESCE(SUM(count), 0) FROM playback_daily_stats")
                .fetch_one(state.store.pool())
                .await
                .unwrap();
        assert!(
            daily_cnt >= 1,
            "single-hop 302 must record playback_daily_stats, got {daily_cnt}"
        );
    }

    #[tokio::test]
    async fn d1_p0_1_playback_info_fastpath_preserves_emby_relative_direct_stream_url() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;

        struct DirectCdnDriver;
        #[async_trait]
        impl StorageDriver for DirectCdnDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "d1p01drv"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f1".into(),
                    name: "Film.mkv".into(),
                    path: "/Movies/Film.mkv".into(),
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
                Ok(DownloadInfo {
                    url: "https://cdn115.example.net/direct/Film.mkv?sign=xyz".into(),
                    file_name: "Film.mkv".into(),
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

        let mock_emby = axum::Router::new().route(
            "/emby/Items/100/PlaybackInfo",
            axum::routing::post(|| async {
                Json(json!({
                    "MediaSources": [{
                        "Id": "ms-100",
                        "Path": "http://127.0.0.1:2083/strm/api/302?storage=d1p01drv&path=%2FMovies%2FFilm.mkv",
                        "DirectStreamUrl": "/videos/100/stream.mkv?MediaSourceId=ms-100&Static=true",
                        "SupportsDirectStream": false,
                        "SupportsDirectPlay": true
                    }]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k-p0-1".into();
        }
        state
            .drivers
            .register("d1p01drv", Arc::new(DirectCdnDriver));

        let app = emby_proxy_router(None).with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/100/PlaybackInfo?IsPlayback=true&api_key=k-p0-1")
                    .header("user-agent", "EmbyWeb/4.8")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let ms0 = &doc["MediaSources"][0];
        assert_eq!(
            ms0["Path"].as_str(),
            Some("https://cdn115.example.net/direct/Film.mkv?sign=xyz"),
            "Path matching Hexgate STRM should be rewritten to direct CDN URL"
        );
        assert_eq!(
            ms0["DirectStreamUrl"].as_str(),
            Some("/videos/100/stream.mkv?MediaSourceId=ms-100&Static=true"),
            "Emby server-relative DirectStreamUrl MUST NOT be overwritten with an absolute CDN URL"
        );
        assert_eq!(ms0["SupportsDirectStream"].as_bool(), Some(false));
    }

    #[tokio::test]
    async fn d1_p1_2_multi_emby_caches_are_scoped_per_upstream_server() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let emby_a = "http://emby-a:8096";
        let emby_b = "http://emby-b:8096";

        let src_a = ParsedCloudSource::PickCode {
            storage: "115".into(),
            pick_code: "pc_server_a".into(),
        };
        let src_b = ParsedCloudSource::PickCode {
            storage: "115".into(),
            pick_code: "pc_server_b".into(),
        };

        cache_emby_source(&state, emby_a, "105", Some("ms-1"), &src_a);
        cache_emby_source(&state, emby_b, "105", Some("ms-1"), &src_b);
        tokio::time::sleep(Duration::from_millis(80)).await;

        // 1. In-memory L1 lookups are isolated per upstream server
        assert_eq!(
            lookup_cached_emby_source(&state, emby_a, "105", None)
                .unwrap()
                .to_cache_string(),
            "pc:115:pc_server_a"
        );
        assert_eq!(
            lookup_cached_emby_source(&state, emby_b, "105", None)
                .unwrap()
                .to_cache_string(),
            "pc:115:pc_server_b"
        );
        assert_eq!(
            lookup_cached_emby_source(&state, emby_a, "105", Some("ms-1"))
                .unwrap()
                .to_cache_string(),
            "pc:115:pc_server_a"
        );
        assert_eq!(
            lookup_cached_emby_source(&state, emby_b, "105", Some("ms-1"))
                .unwrap()
                .to_cache_string(),
            "pc:115:pc_server_b"
        );

        // 2. Persistent SQLite `emby_path_cache` recovery is also isolated per upstream server
        state.emby_source_cache.clear();
        assert_eq!(
            lookup_cached_emby_source_persistent(&state, emby_a, "105", None)
                .await
                .unwrap()
                .to_cache_string(),
            "pc:115:pc_server_a"
        );
        assert_eq!(
            lookup_cached_emby_source_persistent(&state, emby_b, "105", None)
                .await
                .unwrap()
                .to_cache_string(),
            "pc:115:pc_server_b"
        );

        // 3. `emby_item_user_cache` and `detail_miss_cache` keys are isolated per upstream server
        let uk_a = scoped_emby_item_user_key(emby_a, "10.0.0.9", "105");
        let uk_b = scoped_emby_item_user_key(emby_b, "10.0.0.9", "105");
        assert_ne!(uk_a, uk_b);

        let miss_a = scoped_emby_item_key(emby_a, "105");
        let miss_b = scoped_emby_item_key(emby_b, "105");
        state
            .services
            .playbackstate
            .record_detail_preheat_miss(&miss_a);
        assert!(
            state
                .services
                .playbackstate
                .is_detail_preheat_missed(&miss_a)
        );
        assert!(
            !state
                .services
                .playbackstate
                .is_detail_preheat_missed(&miss_b),
            "detail_miss_cache for emby-a item 105 must NOT poison emby-b item 105"
        );
    }

    #[tokio::test]
    async fn d1_p1_3_multi_version_ms_lookup_never_falls_back_or_poisons_bare_item_and_playback_info_caches_all()
     {
        let mock_emby = axum::Router::new().route(
            "/emby/Items/mv-200/PlaybackInfo",
            axum::routing::post(|| async {
                Json(json!({
                    "MediaSources": [
                        {
                            "Id": "ms-A",
                            "Path": "http://127.0.0.1:2083/d/pickcode/pc_ver_a/Movie.A.mkv"
                        },
                        {
                            "Id": "ms-B",
                            "Path": "http://127.0.0.1:2083/d/pickcode/pc_ver_b/Movie.B.mkv"
                        }
                    ]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let base_url = format!("http://{addr}");
        {
            let mut cfg = state.config.write();
            cfg.emby.url = base_url.clone();
            cfg.emby.api_key = "k-mv".into();
        }

        // 1. Bare item cached for `item-solo` MUST NEVER be returned when caller asks for `ms-B`
        let src_a = ParsedCloudSource::PickCode {
            storage: "115".into(),
            pick_code: "pc_bare_a".into(),
        };
        cache_emby_source(&state, &base_url, "item-solo", None, &src_a);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            lookup_cached_emby_source(&state, &base_url, "item-solo", Some("ms-B")).is_none(),
            "memory lookup with explicit ms_id must NOT fall back to bare item_id"
        );
        assert!(
            lookup_cached_emby_source_persistent(&state, &base_url, "item-solo", Some("ms-B"))
                .await
                .is_none(),
            "persistent lookup with explicit ms_id must NOT fall back to bare item_id"
        );

        // 2. SQLite recovery of `item|ms` MUST NOT poison bare `item` in memory cache
        let src_b = ParsedCloudSource::PickCode {
            storage: "115".into(),
            pick_code: "pc_only_b".into(),
        };
        cache_emby_source_opts(&state, &base_url, "item-rec", Some("ms-B"), &src_b, false);
        tokio::time::sleep(Duration::from_millis(60)).await;
        state.emby_source_cache.clear();

        let rec = lookup_cached_emby_source_persistent(&state, &base_url, "item-rec", Some("ms-B"))
            .await
            .expect("SQLite recovery for item-rec|ms-B should succeed");
        assert_eq!(rec.to_cache_string(), "pc:115:pc_only_b");
        assert!(
            state
                .emby_source_cache
                .get(&scoped_emby_item_key(&base_url, "item-rec"))
                .is_none(),
            "SQLite recovery of item|ms must NOT poison bare item_id key"
        );

        // 3. PlaybackInfo on a multi-version item caches ALL cloud MediaSources (both ms-A and ms-B)
        let app = emby_proxy_router(None).with_state(state.clone());
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/mv-200/PlaybackInfo?IsPlayback=false&api_key=k-mv")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        assert_eq!(
            lookup_cached_emby_source(&state, &base_url, "mv-200", Some("ms-A"))
                .expect("ms-A must be cached")
                .to_cache_string(),
            "pc:115:pc_ver_a"
        );
        assert_eq!(
            lookup_cached_emby_source(&state, &base_url, "mv-200", Some("ms-B"))
                .expect("ms-B must also be cached without early break")
                .to_cache_string(),
            "pc:115:pc_ver_b"
        );
        assert!(
            state
                .emby_source_cache
                .get(&scoped_emby_item_key(&base_url, "mv-200"))
                .is_none(),
            "multi-version PlaybackInfo must NOT cache bare item_id"
        );
    }

    #[tokio::test]
    async fn d1_p1_4_media_stream_intercept_preserves_503_without_emby_fallback() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;

        struct SlotDrv;
        #[async_trait]
        impl StorageDriver for SlotDrv {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "slotdrv"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f1".into(),
                    name: "Busy.mkv".into(),
                    path: "/Busy.mkv".into(),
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
                Ok(DownloadInfo {
                    url: "https://cdn.slot.test/Busy.mkv".into(),
                    file_name: "Busy.mkv".into(),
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

        let fallback_hits = Arc::new(AtomicUsize::new(0));
        let fh = fallback_hits.clone();
        let mock_emby = axum::Router::new().route(
            "/emby/Videos/503-item/stream.mkv",
            get(move || {
                let fh = fh.clone();
                async move {
                    fh.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, "emby-fallback-body")
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let base_url = format!("http://{addr}");
        {
            let mut cfg = state.config.write();
            cfg.emby.url = base_url.clone();
            cfg.emby.api_key = "k-503".into();
        }
        state.drivers.register("slotdrv", Arc::new(SlotDrv));
        // Pre-cache item source and saturate the read_slot_guard for `slotdrv` (max 1 slot)
        cache_emby_source(
            &state,
            &base_url,
            "503-item",
            None,
            &ParsedCloudSource::StoragePath {
                storage: "slotdrv".into(),
                path: "/Busy.mkv".into(),
            },
        );
        state.read_slot_guard.set_max_slots(1);
        assert!(
            state
                .read_slot_guard
                .acquire("slotdrv", "other-active-stream")
        );

        let app = emby_proxy_router(None).with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/emby/Videos/503-item/stream.mkv?api_key=k-503")
                    .header("user-agent", "Infuse/8.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "503 Service Unavailable backpressure must propagate directly to client"
        );
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            0,
            "503 must NOT fall back to upstream Emby"
        );
    }

    #[tokio::test]
    async fn d1_p1_5_expired_and_banned_user_blocked_when_playback_info_found_source_is_none() {
        let mock_emby = axum::Router::new().route(
            "/emby/Items/mix-1/PlaybackInfo",
            axum::routing::post(|| async {
                Json(json!({
                    "MediaSources": [
                        {
                            "Id": "local-ms",
                            "Path": "/mnt/local/Movie.mkv",
                            "DirectStreamUrl": "/emby/Videos/mix-1/stream.mkv?MediaSourceId=local-ms",
                            "TranscodingUrl": "/emby/Videos/mix-1/master.m3u8?MediaSourceId=local-ms"
                        },
                        {
                            "Id": "cloud-ms",
                            "Path": "http://127.0.0.1:2083/d/pickcode/pc_secret/Movie.mkv",
                            "DirectStreamUrl": "http://127.0.0.1:2083/d/pickcode/pc_secret/Movie.mkv"
                        }
                    ]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k-mix".into();
        }
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name) VALUES ('u-exp-local', 'ExpiredLocal')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        state
            .services
            .monitor
            .set_user_expiry("u-exp-local", Some("2020-01-01T00:00:00Z"), false)
            .await
            .unwrap();

        let app = emby_proxy_router(None).with_state(state.clone());

        // 1. With expired notice enabled: requesting `MediaSourceId=local-ms` (so `found_source` is None)
        //    MUST still rewrite ALL MediaSources to expired notice and NEVER leak signed cloud URLs or local TranscodingUrl!
        let resp_notice = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/mix-1/PlaybackInfo?IsPlayback=true&MediaSourceId=local-ms&api_key=k-mix&UserId=u-exp-local")
                    .header(HOST, "media.example.com:2083")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_notice.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp_notice.into_body(), 65536)
            .await
            .unwrap();
        let raw_json = String::from_utf8_lossy(&bytes);
        assert!(
            !raw_json.contains("sig="),
            "expired user must NOT receive HMAC-signed cloud URLs: {raw_json}"
        );
        assert!(
            !raw_json.contains("master.m3u8"),
            "expired user must NOT receive local TranscodingUrl: {raw_json}"
        );
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let expected_notice = "http://media.example.com:2083/hexgate/expired-notice.mp4";
        for ms in doc["MediaSources"].as_array().unwrap() {
            assert_eq!(ms["Path"].as_str(), Some(expected_notice));
            assert_eq!(
                ms["DirectStreamUrl"].as_str(),
                Some(EXPIRED_NOTICE_LOCAL_PATH)
            );
            if let Some(tc) = ms.get("TranscodingUrl").and_then(Value::as_str) {
                assert_eq!(tc, EXPIRED_NOTICE_LOCAL_PATH);
            }
        }

        // 2. With expired notice disabled: MUST return 403 Forbidden even when `found_source` is None!
        state.config.write().emby.extra.insert(
            "expired_notice_enabled".into(),
            serde_yaml_ng::Value::Bool(false),
        );
        let resp_403 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/mix-1/PlaybackInfo?IsPlayback=true&MediaSourceId=local-ms&api_key=k-mix&UserId=u-exp-local")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_403.status(), StatusCode::FORBIDDEN);

        // 3. Banned user requesting `MediaSourceId=local-ms` is also blocked with 403 Forbidden
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name) VALUES ('u-ban-local', 'BannedLocal')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, updated_at) VALUES ('u-ban-local', 'BannedLocal', 'abuse', 1, 'banned for abuse', '2026-01-01T00:00:00Z')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        let resp_ban = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/mix-1/PlaybackInfo?IsPlayback=true&MediaSourceId=local-ms&api_key=k-mix&UserId=u-ban-local")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_ban.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn d6_p0_3_strip_emby_prefix_and_build_upstream_url_non_ascii_safe() {
        // Multi-byte UTF-8 paths crossing byte indices 5/6 MUST NOT panic
        assert_eq!(strip_emby_prefix("/影音/视频"), "影音/视频");
        assert_eq!(strip_emby_prefix("/EmBy/Items/1"), "Items/1");
        let uri: Uri = "/%E5%BD%B1%E9%9F%B3/test".parse().unwrap();
        assert_eq!(
            build_upstream_url("http://localhost/影音", &uri).as_deref(),
            Some("http://localhost/影音/%E5%BD%B1%E9%9F%B3/test")
        );
        let emby_uri: Uri = "/EMBY/Items/1?a=1".parse().unwrap();
        assert_eq!(
            build_upstream_url("http://localhost/EMBY", &emby_uri).as_deref(),
            Some("http://localhost/EMBY/Items/1?a=1")
        );
    }

    #[tokio::test]
    async fn d1_p0_1_rewrite_upstream_strm_redirect_rejects_unverified_spoofed_uid() {
        // Mock upstream Emby server that only verifies token `tok-real-user` -> `real-user-1`
        let mock_emby = axum::Router::new().route(
            "/emby/Users/Me",
            get(|headers: HeaderMap| async move {
                let tok = headers
                    .get("x-emby-token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if tok == "tok-real-user" {
                    (
                        StatusCode::OK,
                        Json(json!({ "Id": "real-user-1", "Name": "RealUser" })),
                    )
                        .into_response()
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.config.write().system.host = "192.168.10.50".into();

        // Mark `vip-admin` as banned so if a spoofed `uid=vip-admin` were trusted it would also
        // alter access control, and ensure fallback signing uses an unresolvable storage so we
        // exercise step 3 (`sign_playback_url`).
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name) VALUES ('vip-admin', 'VipAdmin')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, updated_at) VALUES ('vip-admin', 'VipAdmin', 'abuse', 1, 'banned', '2026-01-01T00:00:00Z')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();

        let upstream = UpstreamTarget {
            base_url: format!("http://{addr}"),
            api_key: "secret-admin-key".into(),
        };
        let allowed = resolve_standard_strm_hosts(&state, &EmbyProxyTarget::Primary);

        // 1. Spoofed `?uid=vip-admin&UserId=vip-admin` + `X-Lux-Playback-User-Id: vip-admin` +
        //    `X-Emby-Authorization` WITHOUT a valid upstream Emby token MUST NOT bind `vip-admin`
        //    or mint an HMAC URL with `uid=vip-admin`!
        let mut spoof_headers = HeaderMap::new();
        spoof_headers.insert(HOST, HeaderValue::from_static("media.example.com:2083"));
        spoof_headers.insert(
            HeaderName::from_static("x-lux-playback-user-id"),
            HeaderValue::from_static("vip-admin"),
        );
        spoof_headers.insert(
            HeaderName::from_static("x-emby-authorization"),
            HeaderValue::from_static(
                r#"MediaBrowser Client="Spoof", UserId="vip-admin", Token="invalid-tok""#,
            ),
        );
        let spoof_uri: Uri = "/Videos/901/stream.mkv?uid=vip-admin&UserId=vip-admin"
            .parse()
            .unwrap();
        let outcome = rewrite_upstream_strm_redirect(
            &state,
            &upstream,
            &allowed,
            "http://192.168.10.50:2083/strm/api/302?storage=missing_drv&path=%2FMovie.mkv&uid=vip-admin",
            &Method::GET,
            &spoof_headers,
            "10.0.0.5",
            None,
            &spoof_uri,
        )
        .await;
        match outcome {
            UpstreamRedirectOutcome::RewriteRedirect { location, .. } => {
                assert!(
                    !location.contains("vip-admin"),
                    "unverified spoofed uid must NEVER appear in signed redirect: {location}"
                );
                assert!(
                    location.contains("sig="),
                    "fallback redirect must still be HMAC signed: {location}"
                );
            }
            other => panic!(
                "expected RewriteRedirect fallback, got {:?}",
                std::mem::discriminant(&other)
            ),
        }

        // 2. With a valid upstream-verified Emby token, `rewrite_upstream_strm_redirect` binds the
        //    verified user ID (`real-user-1`), ignoring the spoofed `vip-admin` hints!
        let mut valid_headers = HeaderMap::new();
        valid_headers.insert(HOST, HeaderValue::from_static("media.example.com:2083"));
        valid_headers.insert(
            HeaderName::from_static("x-emby-token"),
            HeaderValue::from_static("tok-real-user"),
        );
        valid_headers.insert(
            HeaderName::from_static("x-lux-playback-user-id"),
            HeaderValue::from_static("vip-admin"),
        );
        let outcome_valid = rewrite_upstream_strm_redirect(
            &state,
            &upstream,
            &allowed,
            "http://192.168.10.50:2083/strm/api/302?storage=missing_drv&path=%2FMovie.mkv",
            &Method::GET,
            &valid_headers,
            "10.0.0.5",
            None,
            &spoof_uri,
        )
        .await;
        match outcome_valid {
            UpstreamRedirectOutcome::RewriteRedirect { location, .. } => {
                assert!(
                    location.contains("uid=real-user-1"),
                    "verified upstream Emby token must bind real-user-1: {location}"
                );
                assert!(
                    !location.contains("vip-admin"),
                    "spoofed vip-admin must not override verified user: {location}"
                );
            }
            other => panic!(
                "expected RewriteRedirect fallback, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    #[tokio::test]
    async fn d1_p1_2_and_d1_p2_4_expired_notice_uses_local_video_with_relative_direct_stream_url() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;

        struct Notice115Driver {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl StorageDriver for Notice115Driver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(DownloadInfo {
                    url: "https://cdn115.example.test/Hexgate/expired-notice-cloud.mp4".into(),
                    file_name: "账号过期提示.mp4".into(),
                    file_size: 2048,
                    pick_code: "pc_notice_1".into(),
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

        let mock_emby = axum::Router::new().route(
            "/emby/Items/cloud-exp-1/PlaybackInfo",
            axum::routing::post(|| async {
                Json(json!({
                    "MediaSources": [{
                        "Id": "ms-1",
                        "Path": "http://127.0.0.1:2083/d/pickcode/pc_secret/Movie.mkv",
                        "DirectStreamUrl": "/emby/Videos/cloud-exp-1/stream.mkv?MediaSourceId=ms-1",
                        "TranscodingUrl": "/emby/Videos/cloud-exp-1/master.m3u8?MediaSourceId=ms-1"
                    }]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k-exp-cloud".into();
        }
        let cloud_calls = Arc::new(AtomicUsize::new(0));
        state.drivers.register(
            "115",
            Arc::new(Notice115Driver {
                calls: cloud_calls.clone(),
            }),
        );
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name) VALUES ('u-exp-cloud', 'ExpiredCloud')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        state
            .services
            .monitor
            .set_user_expiry("u-exp-cloud", Some("2020-01-01T00:00:00Z"), false)
            .await
            .unwrap();

        let app = emby_proxy_router(None).with_state(state.clone());
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/cloud-exp-1/PlaybackInfo?IsPlayback=true&api_key=k-exp-cloud&UserId=u-exp-cloud")
                    .header(HOST, "media.example.com:2083")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let ms = &doc["MediaSources"][0];
        assert_eq!(
            ms["Path"].as_str(),
            Some("http://media.example.com:2083/hexgate/expired-notice.mp4"),
            "Path must always use local expired-notice video URL instead of cloud 115"
        );
        assert_eq!(
            ms["DirectStreamUrl"].as_str(),
            Some(EXPIRED_NOTICE_LOCAL_PATH),
            "DirectStreamUrl must stay server-relative so Emby clients never concatenate double http://"
        );
        assert_eq!(
            ms["TranscodingUrl"].as_str(),
            Some(EXPIRED_NOTICE_LOCAL_PATH),
            "non-empty TranscodingUrl must stay server-relative"
        );
        assert_eq!(
            cloud_calls.load(Ordering::SeqCst),
            0,
            "notice video resolution must never call cloud 115 driver"
        );

        let mut hdrs = HeaderMap::new();
        hdrs.insert(HOST, HeaderValue::from_static("media.example.com:2083"));
        let (local_url, local_name) =
            resolve_expired_notice_url_for_request(&state, &hdrs, "127.0.0.1", None).await;
        assert_eq!(
            local_url,
            "http://media.example.com:2083/hexgate/expired-notice.mp4"
        );
        assert_eq!(local_name, "账号过期提示.mp4");
        assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn d1_p2_3_additional_emby_server_segment_backfill_queries_request_upstream() {
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let additional_hits = Arc::new(AtomicUsize::new(0));
        let p_hits = primary_hits.clone();
        let a_hits = additional_hits.clone();

        let primary_emby = axum::Router::new().route(
            "/emby/Items",
            get(move || {
                let h = p_hits.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "Items": [] }))
                }
            }),
        );
        let additional_emby = axum::Router::new().route(
            "/emby/Items",
            get(move |headers: HeaderMap| {
                let h = a_hits.clone();
                async move {
                    let tok = headers
                        .get("x-emby-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(tok, "add-server-key");
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "Items": [{
                            "Id": "series-add-42",
                            "Name": "Additional Server Show",
                            "ProviderIds": {
                                "Imdb": "tt9988776",
                                "Tmdb": "554433"
                            }
                        }]
                    }))
                }
            }),
        );

        let p_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p_addr = p_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(p_listener, primary_emby).await;
        });

        let a_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_addr = a_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(a_listener, additional_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{p_addr}");
            cfg.emby.api_key = "primary-key".into();
        }
        state.sync_runtime_from_config().unwrap();

        let additional_upstream = UpstreamTarget {
            base_url: format!("http://{a_addr}"),
            api_key: "add-server-key".into(),
        };
        let meta = SegmentItemMeta {
            item_id: "ep-add-101".into(),
            item_type: "Episode".into(),
            series_id: "series-add-42".into(),
            season_number: 1,
            episode_number: 2,
            ..Default::default()
        };

        enqueue_segment_backfill_nonblocking(&state, &additional_upstream, meta, "detail_view", 60);

        let mut claimed = None;
        for _ in 0..40 {
            if let Ok(Some(row)) = state.store.claim_next_segment_backfill().await {
                claimed = Some(row);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let row = claimed.expect("backfill row must be enqueued");
        assert_eq!(row.item_id, "ep-add-101");
        assert_eq!(row.imdb_id, "tt9988776");
        assert_eq!(row.tmdb_id, 554433);
        assert_eq!(
            additional_hits.load(Ordering::SeqCst),
            1,
            "segment backfill must query the additional upstream Emby server"
        );
        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            0,
            "segment backfill for additional Emby server must NOT query the primary Emby server"
        );
    }

    #[test]
    fn d6_p2_3_emby_item_user_cache_prunes_expired_and_caps_capacity() {
        let cache: DashMap<String, (String, Instant)> = DashMap::new();
        let now = Instant::now();

        // 1. Seed 3 expired entries and 2 fresh entries (total 5 >= prune_threshold 4).
        for i in 0..3 {
            cache.insert(
                format!("expired-{i}"),
                (format!("u-exp-{i}"), now - Duration::from_secs(10)),
            );
        }
        cache.insert(
            "fresh-soon".into(),
            ("u-soon".into(), now + Duration::from_secs(60)),
        );
        cache.insert(
            "fresh-later".into(),
            ("u-later".into(), now + Duration::from_secs(600)),
        );

        // Inserting triggers prune_threshold (4): expired entries must be removed, fresh kept.
        cache_emby_item_user_with_limits(
            &cache,
            "fresh-new".into(),
            "u-new".into(),
            now,
            Duration::from_secs(300),
            4,
            4,
        );
        assert_eq!(cache.len(), 3);
        for i in 0..3 {
            assert!(!cache.contains_key(&format!("expired-{i}")));
        }
        assert!(cache.contains_key("fresh-soon"));
        assert!(cache.contains_key("fresh-later"));
        assert!(cache.contains_key("fresh-new"));

        // 2. Exceeding max_entries (4) trims soonest-expiring entries while keeping newer ones.
        cache_emby_item_user_with_limits(
            &cache,
            "fresh-4".into(),
            "u-4".into(),
            now,
            Duration::from_secs(400),
            4,
            4,
        );
        assert_eq!(cache.len(), 4);

        cache_emby_item_user_with_limits(
            &cache,
            "fresh-5".into(),
            "u-5".into(),
            now,
            Duration::from_secs(500),
            4,
            4,
        );
        assert_eq!(cache.len(), 4);
        assert!(
            !cache.contains_key("fresh-soon"),
            "soonest-expiring entry must be evicted when cap is exceeded"
        );
        assert!(cache.contains_key("fresh-later"));
        assert!(cache.contains_key("fresh-new"));
        assert!(cache.contains_key("fresh-4"));
        assert!(cache.contains_key("fresh-5"));
    }

    #[tokio::test]
    async fn wave21_b1_d1_p1_2_expired_missing_rechecks_done_backfill_queue() {
        let mock_emby = axum::Router::new()
            .route(
                "/emby/Users/u1/Items/ep-exp-done",
                get(|| async {
                    Json(json!({
                        "Id": "ep-exp-done",
                        "Type": "Episode",
                        "Name": "Expired Missing Ep",
                        "SeriesId": "ser-exp-1",
                        "SeriesName": "ExpiredShow",
                        "ParentIndexNumber": 1,
                        "IndexNumber": 1,
                        "ProviderIds": { "Imdb": "tt1234567" },
                        "Chapters": []
                    }))
                }),
            )
            .route(
                "/emby/Shows/ser-exp-1/Episodes",
                get(|| async {
                    Json(json!({
                        "Items": [
                            {
                                "Id": "ep-exp-list",
                                "Type": "Episode",
                                "Name": "Expired List Ep",
                                "SeriesId": "ser-exp-1",
                                "SeriesName": "ExpiredShow",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 2,
                                "ProviderIds": { "Imdb": "tt1234567" }
                            },
                            {
                                "Id": "ep-exp-proc",
                                "Type": "Episode",
                                "Name": "Expired Processing Ep",
                                "SeriesId": "ser-exp-1",
                                "SeriesName": "ExpiredShow",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 3,
                                "ProviderIds": { "Imdb": "tt1234567" }
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/emby/Items",
                get(|| async { Json(json!({ "Items": [] })) }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k-exp".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.merge_chapters = true;
            // Disable external providers so sync fetch falls back directly to backfill enqueue
            cfg.emby.media_segments.introdb_enabled = false;
            cfg.emby.media_segments.todb_enabled = false;
        }
        state.sync_runtime_from_config().unwrap();

        let expired_ts = (chrono::Utc::now() - chrono::Duration::days(10)).to_rfc3339();
        let now_ts = chrono::Utc::now().to_rfc3339();

        for (item_id, ep_num, queue_status) in [
            ("ep-exp-done", 1_i64, "done"),
            ("ep-exp-list", 2_i64, "done"),
            ("ep-exp-proc", 3_i64, "processing"),
        ] {
            state
                .store
                .replace_item_media_segments(
                    item_id,
                    &[MediaSegmentRow {
                        id: 0,
                        item_id: item_id.into(),
                        segment_type: "Intro".into(),
                        series_id: "ser-exp-1".into(),
                        series_key: "imdb:tt1234567".into(),
                        series_name: "ExpiredShow".into(),
                        episode_name: item_id.into(),
                        imdb_id: "tt1234567".into(),
                        tmdb_id: 0,
                        season_number: 1,
                        episode_number: ep_num,
                        start_ms: 0,
                        end_ms: 0,
                        source: "introdb".into(),
                        confidence: 0.0,
                        status: "missing".into(),
                        anomaly_reason: String::new(),
                        checked_at: expired_ts.clone(),
                        created_at: expired_ts.clone(),
                        updated_at: expired_ts.clone(),
                    }],
                )
                .await
                .unwrap();

            state
                .store
                .enqueue_segment_backfill(
                    &hexgate_db::SegmentBackfillQueueRow {
                        item_id: item_id.into(),
                        series_id: "ser-exp-1".into(),
                        series_key: "imdb:tt1234567".into(),
                        series_name: "ExpiredShow".into(),
                        episode_name: item_id.into(),
                        imdb_id: "tt1234567".into(),
                        tmdb_id: 0,
                        season_number: 1,
                        episode_number: ep_num,
                        reason: "initial".into(),
                        priority: 10,
                        status: queue_status.into(),
                        attempts: 1,
                        next_retry_at: now_ts.clone(),
                        last_error: String::new(),
                        created_at: now_ts.clone(),
                        updated_at: now_ts.clone(),
                    },
                    false,
                )
                .await
                .unwrap();
        }

        let app = emby_proxy_router(None).with_state(state.clone());

        // 1. Single-item detail route with expired missing resets 'done' -> 'pending'
        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Users/u1/Items/ep-exp-done")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);

        // 2. Episode list route resets 'done' -> 'pending' for ep-exp-list, preserves 'processing' for ep-exp-proc
        let r2 = app
            .oneshot(
                Request::builder()
                    .uri("/emby/Shows/ser-exp-1/Episodes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);

        let mut rows_ok = false;
        for _ in 0..40 {
            let rows = state.store.list_segment_backfill_queue(20).await.unwrap();
            let done_row = rows.iter().find(|r| r.item_id == "ep-exp-done");
            let list_row = rows.iter().find(|r| r.item_id == "ep-exp-list");
            let proc_row = rows.iter().find(|r| r.item_id == "ep-exp-proc");
            if done_row
                .is_some_and(|r| r.status == "pending" && r.reason == "expired_missing_recheck")
                && list_row
                    .is_some_and(|r| r.status == "pending" && r.reason == "expired_missing_recheck")
                && proc_row.is_some_and(|r| r.status == "processing")
            {
                rows_ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            rows_ok,
            "expired missing items must reset 'done' -> 'pending' via enqueue_segment_backfill_recheck_done without overwriting 'processing'"
        );
    }

    #[tokio::test]
    async fn wave21_b1_d1_p2_1_match_item_detail_rejects_collection_subroutes_and_non_object_json()
    {
        // 1. Collection / action subroutes must NEVER match item detail
        for rejected in [
            "/emby/Users/u1/Items/Latest",
            "/Users/u1/Items/latest",
            "/emby/Users/u1/Items/Resume",
            "/emby/Items/Counts",
            "/Items/counts",
            "/emby/Items/Filters",
            "/emby/Items/Filters2",
            "/emby/Items/Prefixes",
            "/emby/Users/u1/Items/Root",
            "/emby/Users/u1/Items/Suggestions",
            "/emby/Items/SpecialFeatures",
            "/emby/Items/ThemeMedia",
            "/emby/Items/PlaybackInfo",
            "/emby/Items/UnknownCollection",
            "/emby/Items/Future2",
        ] {
            assert_eq!(
                match_item_detail(rejected),
                None,
                "collection/action route must NOT match item detail: {rejected}"
            );
        }

        // 2. Valid Emby/Jellyfin item IDs must match
        assert_eq!(
            match_item_detail("/emby/Items/12345"),
            Some(("12345".into(), None))
        );
        assert_eq!(
            match_item_detail("/Users/u1/Items/987654"),
            Some(("987654".into(), Some("u1".into())))
        );
        assert_eq!(
            match_item_detail("/emby/Users/u1/Items/a1b2c3d4e5f60718293a4b5c6d7e8f90"),
            Some(("a1b2c3d4e5f60718293a4b5c6d7e8f90".into(), Some("u1".into())))
        );
        assert_eq!(
            match_item_detail("/emby/Items/550e8400-e29b-41d4-a716-446655440000"),
            Some(("550e8400-e29b-41d4-a716-446655440000".into(), None))
        );
        assert_eq!(
            match_item_detail("/Users/u1/Items/jf-item-1"),
            Some(("jf-item-1".into(), Some("u1".into())))
        );
        assert_eq!(
            match_item_detail("/emby/Users/u1/Items/ep-fast-detail"),
            Some(("ep-fast-detail".into(), Some("u1".into())))
        );

        // 3. Non-object JSON defense in `handle_item_chapters_intercept` + passthrough on `/Items/Latest`
        let meta_hits = Arc::new(AtomicUsize::new(0));
        let meta_hits_cl = meta_hits.clone();
        let mock_emby = axum::Router::new()
            .route(
                "/emby/Users/u1/Items/Latest",
                get(|| async { Json(json!([{ "Id": "101", "Name": "LatestOne" }])) }),
            )
            .route(
                "/emby/Users/u1/Items/12345",
                get(|| async { Json(json!([{ "Id": "12345", "Name": "UnexpectedArray" }])) }),
            )
            .route(
                "/emby/Items",
                get(move || {
                    let hits = meta_hits_cl.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "Items": [] }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "k-p2".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.merge_chapters = true;
        }
        state.sync_runtime_from_config().unwrap();

        let app = emby_proxy_router(None).with_state(state.clone());

        // `/Items/Latest` passes through transparently (not matched as item detail)
        let r_latest = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Users/u1/Items/Latest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_latest.status(), StatusCode::OK);
        let latest_bytes = axum::body::to_bytes(r_latest.into_body(), 65536)
            .await
            .unwrap();
        let latest_json: Value = serde_json::from_slice(&latest_bytes).unwrap();
        assert!(latest_json.is_array());

        // Direct single-item intercept receiving a non-object JSON array early-returns with 0 metadata lookups
        let r_arr = app
            .oneshot(
                Request::builder()
                    .uri("/emby/Users/u1/Items/12345")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_arr.status(), StatusCode::OK);
        assert!(r_arr.headers().get("x-hexgate-chapters-injected").is_none());
        let arr_bytes = axum::body::to_bytes(r_arr.into_body(), 65536)
            .await
            .unwrap();
        let arr_json: Value = serde_json::from_slice(&arr_bytes).unwrap();
        assert_eq!(
            arr_json,
            json!([{ "Id": "12345", "Name": "UnexpectedArray" }])
        );
        assert_eq!(
            meta_hits.load(Ordering::SeqCst),
            0,
            "non-object JSON response must early-return without triggering metadata lookups"
        );
    }

    #[test]
    fn wave21_b1_d6_p2_1_source_cache_prunes_expired_and_enforces_hard_cap() {
        let cache: DashMap<String, (String, Instant)> = DashMap::new();
        let base = "http://emby.local:8096";
        let now = Instant::now();
        let src = ParsedCloudSource::from_cache_string("pc:115:pc_test").unwrap();

        // 1. Seed 2 expired + 2 unexpired entries (total 4 == max_entries 4)
        cache.insert(
            scoped_emby_item_key(base, "exp-1"),
            ("pc:115:e1".into(), now - Duration::from_secs(5)),
        );
        cache.insert(
            scoped_emby_item_key(base, "exp-2"),
            ("pc:115:e2".into(), now - Duration::from_secs(1)),
        );
        cache.insert(
            scoped_emby_item_key(base, "live-earliest"),
            ("pc:115:l1".into(), now + Duration::from_secs(30)),
        );
        cache.insert(
            scoped_emby_item_key(base, "live-mid"),
            ("pc:115:l2".into(), now + Duration::from_secs(60)),
        );

        // Inserting at cap=4 prunes expired first and retains both unexpired entries
        cache_emby_source_memory_opts_with_limits(
            &cache,
            base,
            "live-3",
            None,
            &src,
            true,
            now,
            Duration::from_secs(120),
            4,
        );
        assert_eq!(cache.len(), 3);
        assert!(!cache.contains_key(&scoped_emby_item_key(base, "exp-1")));
        assert!(!cache.contains_key(&scoped_emby_item_key(base, "exp-2")));
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-earliest")));
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-mid")));
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-3")));

        // 2. Burst of unexpired dual-key inserts (ms_id + bare item) must NEVER exceed max_entries=4
        //    and must evict the earliest expires_at entries first
        cache_emby_source_memory_opts_with_limits(
            &cache,
            base,
            "live-4",
            Some("ms-4"),
            &src,
            true,
            now,
            Duration::from_secs(300),
            4,
        );
        assert_eq!(cache.len(), 4);
        assert!(
            !cache.contains_key(&scoped_emby_item_key(base, "live-earliest")),
            "earliest expires_at entry must be evicted when unexpired burst exceeds hard cap"
        );
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-mid")));
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-3")));
        assert!(cache.contains_key(&scoped_emby_ms_key(base, "live-4", "ms-4")));
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-4")));

        // 3. Updating an existing key at full capacity must not evict any other entry
        cache_emby_source_memory_opts_with_limits(
            &cache,
            base,
            "live-3",
            None,
            &src,
            true,
            now,
            Duration::from_secs(500),
            4,
        );
        assert_eq!(cache.len(), 4);
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-mid")));
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-3")));
        assert!(cache.contains_key(&scoped_emby_ms_key(base, "live-4", "ms-4")));
        assert!(cache.contains_key(&scoped_emby_item_key(base, "live-4")));
    }

    #[tokio::test]
    async fn playback_info_local_strm_async_read_updates_protocol_to_http() {
        use async_trait::async_trait;
        use axum::routing::post;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;
        use tokio::net::TcpListener;
        use tower::ServiceExt;

        struct MockCloudDriver;
        #[async_trait]
        impl StorageDriver for MockCloudDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "openlist-strm"
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                Ok(VfsFile {
                    id: path.into(),
                    name: "Movie.mkv".into(),
                    path: path.into(),
                    is_dir: false,
                    pick_code: path.into(),
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                Ok(DownloadInfo {
                    url: "https://cdn.strm-proto.test/Movie.mkv".into(),
                    file_name: "Movie.mkv".into(),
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
        let strm_file = dir.path().join("Movie.strm");
        std::fs::write(
            &strm_file,
            "http://127.0.0.1:2083/d/olist/Movies/Movie.mkv\n",
        )
        .unwrap();
        let strm_path_str = strm_file.to_string_lossy().into_owned();

        let emby_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let emby_addr = emby_listener.local_addr().unwrap();
        let strm_for_mock = strm_path_str.clone();
        let emby_srv = tokio::spawn(async move {
            let app = Router::new().route(
                "/emby/Items/{id}/PlaybackInfo",
                post(move || {
                    let p = strm_for_mock.clone();
                    async move {
                        Json(json!({
                            "MediaSources": [{
                                "Id": "ms-1",
                                "Protocol": "File",
                                "Path": p,
                                "DirectStreamUrl": "/emby/Videos/101/stream.mkv?Static=true"
                            }]
                        }))
                    }
                }),
            );
            let _ = axum::serve(emby_listener, app).await;
        });

        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{emby_addr}");
            cfg.system.host = "http://127.0.0.1:2083".into();
        }
        state.drivers.register("olist", Arc::new(MockCloudDriver));

        let app = emby_proxy_router(None).with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/emby/Items/101/PlaybackInfo?IsPlayback=true&UserId=u1")
                    .header("User-Agent", "Infuse/7.7")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let doc: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            doc["MediaSources"][0]["Path"],
            "https://cdn.strm-proto.test/Movie.mkv"
        );
        assert_eq!(doc["MediaSources"][0]["Protocol"], "Http");

        emby_srv.abort();
    }

    #[test]
    fn canonicalize_emby_proxy_path_blocks_normalization_bypasses() {
        // Double slashes, dot segments, and percent-encoded ASCII letters canonicalize cleanly
        assert_eq!(
            canonicalize_emby_proxy_path("/emby//Users/ForgotPassword"),
            Ok("/emby/Users/ForgotPassword".to_owned())
        );
        assert_eq!(
            canonicalize_emby_proxy_path("//emby/Users/ForgotPassword"),
            Ok("/emby/Users/ForgotPassword".to_owned())
        );
        assert_eq!(
            canonicalize_emby_proxy_path("/emby/./Users/ForgotPassword"),
            Ok("/emby/Users/ForgotPassword".to_owned())
        );
        assert_eq!(
            canonicalize_emby_proxy_path("/Users/%46orgotPassword"),
            Ok("/Users/ForgotPassword".to_owned())
        );

        assert!(is_forgot_password_path("/emby//Users/ForgotPassword"));
        assert!(is_forgot_password_path("//emby/Users/ForgotPassword"));
        assert!(is_forgot_password_path("/emby/./Users/ForgotPassword"));
        assert!(is_forgot_password_path("/Users/%46orgotPassword"));
        assert!(is_forgot_password_path("/emby/foo/../Users/ForgotPassword"));

        assert_eq!(
            match_media_stream_or_download("/emby//Videos/123/stream").as_deref(),
            Some("123")
        );
        assert_eq!(
            match_media_stream_or_download("//emby/Items/123/Download").as_deref(),
            Some("123")
        );
        assert_eq!(
            match_playback_info("//emby/./Items/123/PlaybackInfo").as_deref(),
            Some("123")
        );

        // Malformed paths (traversal escaping root, %2f/%5c, backslash, NUL, invalid %) fail closed
        assert!(canonicalize_emby_proxy_path("/../etc/passwd").is_err());
        assert!(canonicalize_emby_proxy_path("/emby/../../etc/passwd").is_err());
        assert!(canonicalize_emby_proxy_path("/emby/Users%2fForgotPassword").is_err());
        assert!(canonicalize_emby_proxy_path("/emby/Users%5cForgotPassword").is_err());
        assert!(canonicalize_emby_proxy_path("/emby\\Users\\ForgotPassword").is_err());
        assert!(canonicalize_emby_proxy_path("/emby/Users/%ZZ").is_err());
        assert!(canonicalize_emby_proxy_path("/emby/Users/%00").is_err());
    }

    #[tokio::test]
    async fn handle_emby_proxy_enforces_canonical_path_for_forgot_password_and_malformed_paths() {
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = emby_proxy_router(None).with_state(state);

        for forgot_uri in [
            "/emby//Users/ForgotPassword",
            "http://localhost//emby/Users/ForgotPassword",
            "/emby/./Users/ForgotPassword",
            "/Users/%46orgotPassword",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(forgot_uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "expected 403 for {forgot_uri}"
            );
        }

        for bad_uri in [
            "/emby/../../etc/passwd",
            "/emby/Users%2fForgotPassword",
            "/emby/Users%5cForgotPassword",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(bad_uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for {bad_uri}"
            );
        }
    }
}
