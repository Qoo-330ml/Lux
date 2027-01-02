use super::*;

pub(super) const MAX_CONCURRENT_CATALOG_REQUESTS: usize = 16;
pub(super) const MAX_IN_FLIGHT_CATALOG_REQUESTS: usize = 64;

pub(super) fn is_catalog_aggregation_path(path: &str) -> bool {
    let route = path
        .strip_prefix("/emby/")
        .or_else(|| path.strip_prefix('/'))
        .unwrap_or(path);
    let mut segments = [""; 5];
    let mut len = 0;
    for segment in route.split('/') {
        if len == segments.len() {
            return false;
        }
        segments[len] = segment;
        len += 1;
    }

    matches!(
        &segments[..len],
        [
            "api",
            "v1",
            "favorites" | "search" | "home" | "continue-watching"
        ] | ["api", "v1", "home", "carousel"]
            | ["api", "v1", "tags"]
            | ["api", "v1", "libraries", _, "items"]
            | ["api", "v1", "libraries", _, "latest"]
            | ["api", "v1", "items", _, "children"]
            | ["api", "v1", "items", _, "similar"]
            | ["api", "v1", "collections", _]
            | ["Users", _, "Items"]
            | ["Users", _, "Suggestions"]
            | ["Users", _, "Items", "Root" | "Resume" | "Latest" | "NextUp"]
            | ["Movies", "Recommendations"]
            | ["Shows", "NextUp" | "Upcoming"]
            | ["Shows", _, "Seasons" | "Episodes"]
            | ["Items"]
            | ["Items", "Counts" | "Latest"]
            | ["Items", "Root"]
            | ["Items", "Filters" | "Filters2" | "Prefixes"]
            | ["Search", "Hints"]
            | ["Items", _, "Children"]
            | ["Playlists", _, "Items"]
    )
}

fn is_lux_binary_media_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v1/") else {
        return false;
    };
    let mut segments = rest.split('/');
    let first = segments.next();
    let second = segments.next();
    let third = segments.next();
    let fourth = segments.next();
    let has_more = segments.next().is_some();

    matches!(
        (first, second, third, fourth, has_more),
        (
            Some("playback"),
            Some("sessions"),
            Some(_),
            Some("direct" | "range"),
            false
        ) | (Some("playback"), Some("sessions"), Some(_), Some("hls"), _)
            | (
                Some("items"),
                Some(_),
                Some("stream" | "download"),
                None,
                false
            )
            | (Some("items"), Some(_), Some("images"), Some(_), _)
            | (Some("items"), Some(_), Some("subtitles"), _, _)
            | (Some("items"), Some(_), Some("danmaku"), Some("raw"), false)
            | (Some("libraries"), Some(_), Some("cover"), None, false)
            | (Some("people"), Some(_), Some("image"), None, false)
            | (Some("people"), Some(_), Some(_), Some("image"), false)
    )
}

pub(super) async fn normalize_empty_api_service_unavailable(
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if !path.starts_with("/api/v1/")
        || path == "/api/v1/resolve"
        || path.starts_with("/api/v1/hls/")
        || request.method() == Method::HEAD
        || is_lux_binary_media_path(path)
    {
        return next.run(request).await;
    }
    let request_id = request.headers().get("x-request-id").cloned();
    let response = next.run(request).await;
    if response
        .extensions()
        .get::<admin::PluginUiProxyResponse>()
        .is_some()
    {
        return response;
    }
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error()) {
        return response;
    }

    let (parts, body) = response.into_parts();
    match to_bytes(body, 64 * 1024).await {
        Ok(body) if !body.is_empty() => {
            return Response::from_parts(parts, Body::from(body));
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, %status, "failed to inspect error response body");
        }
    }

    let (code, message) = match status {
        StatusCode::BAD_REQUEST => (lux::ApiErrorCode::InvalidRequest, "请求参数无效"),
        StatusCode::UNAUTHORIZED => (
            lux::ApiErrorCode::AuthenticationRequired,
            "未登录或会话已失效",
        ),
        StatusCode::FORBIDDEN => (lux::ApiErrorCode::PermissionDenied, "没有权限执行该操作"),
        StatusCode::NOT_FOUND => (lux::ApiErrorCode::NotFound, "资源不存在"),
        StatusCode::CONFLICT => (lux::ApiErrorCode::VersionConflict, "资源状态冲突"),
        StatusCode::TOO_MANY_REQUESTS => {
            (lux::ApiErrorCode::RateLimited, "请求过于频繁，请稍后重试")
        }
        StatusCode::SERVICE_UNAVAILABLE => {
            (lux::ApiErrorCode::DatabaseUnavailable, "数据库暂时不可用")
        }
        _ => (lux::ApiErrorCode::Internal, "服务内部错误"),
    };

    let mut error_headers = HeaderMap::new();
    if let Some(id) = parts.headers.get("x-request-id").cloned().or(request_id) {
        error_headers.insert("x-request-id", id);
    }
    let mut normalized = api_error(&error_headers, status, code, message).into_response();
    for (name, value) in parts.headers {
        let Some(name) = name else {
            continue;
        };
        if name == axum::http::header::CONTENT_TYPE || name == axum::http::header::CONTENT_LENGTH {
            continue;
        }
        normalized.headers_mut().append(name, value);
    }
    normalized
}

/// Typed connection peer IP attached to request extensions by [`attach_peer_address`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) struct PeerIp(pub(in super::super) std::net::IpAddr);

tokio::task_local! {
    /// Task-local peer IP for the currently executing HTTP request, set by [`attach_peer_address`]
    /// alongside the [`PeerIp`] request extension so handlers that only extract `HeaderMap` avoid
    /// an `IpAddr -> String -> HeaderValue -> &str -> IpAddr` round-trip.
    static CURRENT_REQUEST_PEER_IP: std::net::IpAddr;
}

pub(super) async fn attach_peer_address(mut request: Request<Body>, next: Next) -> Response {
    request.headers_mut().remove("x-lux-peer-ip");
    if let Some(ConnectInfo(address)) = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
    {
        let peer_ip = crate::network::normalize_mapped_ipv4(address.ip());
        request.extensions_mut().insert(PeerIp(peer_ip));
        return CURRENT_REQUEST_PEER_IP
            .scope(peer_ip, next.run(request))
            .await;
    }
    next.run(request).await
}

/// Returns the peer IP for the current request: reads the typed task-local attached by
/// [`attach_peer_address`] first, falling back to the `x-lux-peer-ip` header only when absent
/// (for header-only unit tests).
pub(in super::super) fn current_request_peer_ip(
    headers: &HeaderMap,
) -> Result<Option<std::net::IpAddr>, AccessIpResolutionError> {
    if let Ok(ip) = CURRENT_REQUEST_PEER_IP.try_with(|ip| *ip) {
        return Ok(Some(ip));
    }
    let Some(peer_value) = header_str(headers, "x-lux-peer-ip") else {
        return Ok(None);
    };
    peer_value
        .parse::<std::net::IpAddr>()
        .map(crate::network::normalize_mapped_ipv4)
        .map(Some)
        .map_err(|_| AccessIpResolutionError::InvalidPeerAddress)
}

/// Lossy variant of [`current_request_peer_ip`] for non-ACL callers (rate-limit keys, setup/LAN
/// peer checks).
pub(in super::super) fn current_request_peer_ip_lossy(
    headers: &HeaderMap,
) -> Option<std::net::IpAddr> {
    current_request_peer_ip(headers).ok().flatten()
}

pub(super) fn safe_trace_path(uri: &axum::http::Uri) -> &str {
    uri.path()
}

fn matched_emby_playback_callback_path(path: &str) -> Option<&'static str> {
    match path {
        "/Sessions/Playing" => Some("/Sessions/Playing"),
        "/Sessions/Playing/Progress" => Some("/Sessions/Playing/Progress"),
        "/Sessions/Playing/Stopped" => Some("/Sessions/Playing/Stopped"),
        "/emby/Sessions/Playing" => Some("/emby/Sessions/Playing"),
        "/emby/Sessions/Playing/Progress" => Some("/emby/Sessions/Playing/Progress"),
        "/emby/Sessions/Playing/Stopped" => Some("/emby/Sessions/Playing/Stopped"),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn is_emby_playback_callback_path(path: &str) -> bool {
    matched_emby_playback_callback_path(path).is_some()
}

pub(super) fn emby_playback_info_item_id(path: &str) -> Option<&str> {
    let path = path.strip_suffix("/PlaybackInfo")?;
    let item_id = path
        .strip_prefix("/Items/")
        .or_else(|| path.strip_prefix("/emby/Items/"))?;
    (!item_id.is_empty() && !item_id.contains('/')).then_some(item_id)
}

pub(super) fn emby_media_stream_item_id(path: &str) -> Option<&str> {
    let path = path
        .strip_prefix("/Videos/")
        .or_else(|| path.strip_prefix("/emby/Videos/"))
        .or_else(|| path.strip_prefix("/videos/"))
        .or_else(|| path.strip_prefix("/emby/videos/"))?;
    let mut segments = path.split('/');
    let item_id = segments.next()?;
    let second_segment = segments.next()?;
    let third_segment = segments.next();
    if segments.next().is_some() || item_id.is_empty() {
        return None;
    }
    match third_segment {
        None if is_emby_media_stream_segment(second_segment) => Some(item_id),
        Some(stream) if !second_segment.is_empty() && is_emby_media_stream_segment(stream) => {
            Some(item_id)
        }
        _ => None,
    }
}

pub(super) fn is_emby_media_stream_segment(segment: &str) -> bool {
    segment == "stream"
        || segment
            .strip_prefix("stream.")
            .is_some_and(|container| !container.is_empty())
}

enum EmbyPlaybackTraceKind {
    Callback(&'static str),
    PlaybackInfo(String),
    MediaStream(String),
}

fn classify_emby_playback_trace(path: &str) -> Option<EmbyPlaybackTraceKind> {
    // Fast bypass for Lux API, SPA assets, and non-playback Emby paths.
    if path.starts_with("/api/") {
        return None;
    }
    if !(path.starts_with("/Sessions/")
        || path.starts_with("/Items/")
        || path.starts_with("/Videos/")
        || path.starts_with("/videos/")
        || path.starts_with("/emby/"))
    {
        return None;
    }
    if let Some(callback_path) = matched_emby_playback_callback_path(path) {
        return Some(EmbyPlaybackTraceKind::Callback(callback_path));
    }
    if let Some(item_id) = emby_playback_info_item_id(path) {
        return Some(EmbyPlaybackTraceKind::PlaybackInfo(item_id.to_owned()));
    }
    if let Some(item_id) = emby_media_stream_item_id(path) {
        return Some(EmbyPlaybackTraceKind::MediaStream(item_id.to_owned()));
    }
    None
}

/// Consolidated tracing middleware for Emby playback callbacks, `PlaybackInfo`, and media stream
/// failures, with an early bypass for Lux API and non-playback paths.
pub(super) async fn trace_emby_playback_routes(request: Request<Body>, next: Next) -> Response {
    let Some(kind) = classify_emby_playback_trace(request.uri().path()) else {
        return next.run(request).await;
    };
    let method = request.method().clone();
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_owned();
    let started = Instant::now();
    let response = next.run(request).await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match kind {
        EmbyPlaybackTraceKind::Callback(path) => {
            tracing::info!(
                event = "emby_playback_callback",
                method = %method,
                path = %path,
                request_id = %request_id,
                status_code = response.status().as_u16(),
                duration_ms,
                "processed emby playback callback"
            );
        }
        EmbyPlaybackTraceKind::PlaybackInfo(item_id) => {
            tracing::info!(
                event = "emby_playback_info",
                method = %method,
                item_id_prefix = %playback_identifier_prefix(&item_id),
                request_id = %request_id,
                status_code = response.status().as_u16(),
                duration_ms,
                "processed emby PlaybackInfo request"
            );
        }
        EmbyPlaybackTraceKind::MediaStream(item_id) => {
            if response.status().is_client_error() || response.status().is_server_error() {
                tracing::warn!(
                    event = "emby_media_stream_failure",
                    method = %method,
                    item_id_prefix = %playback_identifier_prefix(&item_id),
                    request_id = %request_id,
                    status_code = response.status().as_u16(),
                    duration_ms,
                    "emby media stream request failed"
                );
            }
        }
    }
    response
}

pub(super) fn is_emby_video_path(path: &str) -> bool {
    path.starts_with("/Videos/")
        || path.starts_with("/videos/")
        || path.starts_with("/emby/Videos/")
        || path.starts_with("/emby/videos/")
}

pub(super) fn emby_path_without_prefix(path: &str) -> &str {
    path.strip_prefix("/emby")
        .unwrap_or(path)
        .strip_prefix('/')
        .unwrap_or(path)
}

pub(super) fn is_emby_subtitle_path(path: &str) -> bool {
    let path = emby_path_without_prefix(path);
    let mut segments = path.split('/');
    matches!(segments.next(), Some("Videos"))
        && segments.next().is_some_and(|segment| !segment.is_empty())
        && segments.next().is_some_and(|segment| !segment.is_empty())
        && segments.next() == Some("Subtitles")
        && segments.next().is_some_and(|segment| !segment.is_empty())
        && segments.next().is_some_and(is_emby_subtitle_stream_segment)
        && segments.next().is_none()
}

/// `Stream` or `Stream.<format>`, the delivery shape Emby clients request for subtitle files.
pub(super) fn is_emby_subtitle_stream_segment(segment: &str) -> bool {
    segment == "Stream"
        || segment.strip_prefix("Stream.").is_some_and(|extension| {
            (1..=8).contains(&extension.len())
                && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

pub(super) fn is_emby_legacy_strm_path(path: &str) -> bool {
    let path = emby_path_without_prefix(path);
    let mut segments = path.split('/');
    matches!(segments.next(), Some("Videos" | "videos"))
        && segments.next().is_some_and(|segment| !segment.is_empty())
        && segments.next() == Some("original.strm")
        && segments.next().is_none()
}

pub(super) fn is_emby_transcoding_path(path: &str) -> bool {
    let path = emby_path_without_prefix(path);
    let mut segments = path.split('/');
    if !matches!(segments.next(), Some("Videos" | "videos"))
        || segments.next().is_none_or(str::is_empty)
    {
        return false;
    }
    match (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) {
        (Some("master.m3u8"), None, None, None) => true,
        (Some("transcoding"), Some(session_id), Some(asset), None) => {
            !session_id.is_empty() && !asset.is_empty()
        }
        _ => false,
    }
}

pub(super) fn is_emby_active_encodings_path(path: &str) -> bool {
    let path = emby_path_without_prefix(path);
    let mut segments = path.split('/');
    if !matches!(segments.next(), Some("Videos" | "videos")) {
        return false;
    }
    matches!(
        (segments.next(), segments.next(), segments.next()),
        (Some("ActiveEncodings"), None, None) | (Some("ActiveEncodings"), Some("Delete"), None)
    )
}

pub(super) fn is_emby_additional_parts_path(path: &str) -> bool {
    let path = emby_path_without_prefix(path);
    let mut segments = path.split('/');
    matches!(segments.next(), Some("Videos" | "videos"))
        && segments.next().is_some_and(|segment| !segment.is_empty())
        && segments.next() == Some("AdditionalParts")
        && segments.next().is_none()
}

pub(super) fn is_emby_video_subtitles_upload_path(path: &str) -> bool {
    let path = emby_path_without_prefix(path);
    let mut segments = path.split('/');
    matches!(segments.next(), Some("Videos" | "videos"))
        && segments.next().is_some_and(|segment| !segment.is_empty())
        && segments.next() == Some("Subtitles")
        && segments.next().is_none()
}

pub(super) fn is_emby_merge_versions_path(path: &str) -> bool {
    let path = emby_path_without_prefix(path);
    let mut segments = path.split('/');
    matches!(segments.next(), Some("Videos" | "videos"))
        && segments
            .next()
            .is_some_and(|segment| segment.eq_ignore_ascii_case("MergeVersions"))
        && segments.next().is_none()
}

pub(super) fn is_emby_alternate_sources_path(path: &str) -> bool {
    let path = emby_path_without_prefix(path);
    let mut segments = path.split('/');
    if !matches!(segments.next(), Some("Videos" | "videos"))
        || segments.next().is_none_or(str::is_empty)
    {
        return false;
    }
    match (segments.next(), segments.next(), segments.next()) {
        (Some(leaf), None, None) => leaf.eq_ignore_ascii_case("AlternateSources"),
        (Some(leaf), Some(action), None) => {
            leaf.eq_ignore_ascii_case("AlternateSources") && action.eq_ignore_ascii_case("Delete")
        }
        _ => false,
    }
}

pub(super) fn is_registered_emby_video_path(path: &str) -> bool {
    emby_media_stream_item_id(path).is_some()
        || is_emby_subtitle_path(path)
        || is_emby_legacy_strm_path(path)
        || is_emby_transcoding_path(path)
        || is_emby_active_encodings_path(path)
        || is_emby_additional_parts_path(path)
        || is_emby_video_subtitles_upload_path(path)
        || is_emby_merge_versions_path(path)
        || is_emby_alternate_sources_path(path)
}

fn emby_authorization_token_str(value: &str) -> Option<&str> {
    let parameters = value
        .split_once(' ')
        .map_or(value, |(_, parameters)| parameters);
    parameters.split(',').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("Token") {
            return None;
        }
        let token = value.trim().trim_matches('"');
        (!token.is_empty()).then_some(token)
    })
}

fn emby_token_header_str(value: &str) -> Option<&str> {
    let value = value.trim();
    if let Some(token) = value.strip_prefix("Bearer ") {
        return (!token.is_empty()).then_some(token);
    }
    emby_authorization_token_str(value).or_else(|| (!value.is_empty()).then_some(value))
}

fn emby_token_from_headers_str(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers.get(emby::NORMALIZED_CREDENTIAL_HEADER) {
        return value.to_str().ok();
    }
    headers
        .get("X-Lux-Api-Key")
        .and_then(|value| value.to_str().ok())
        .and_then(emby_token_header_str)
        .or_else(|| {
            headers
                .get("X-Emby-Token")
                .or_else(|| headers.get("X-MediaBrowser-Token"))
                .and_then(|value| value.to_str().ok())
                .and_then(emby_token_header_str)
        })
        .or_else(|| {
            headers
                .get("X-Emby-Authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(emby_authorization_token_str)
        })
        .or_else(|| {
            headers
                .get("X-Emby-Authentication")
                .and_then(|value| value.to_str().ok())
                .and_then(emby_authorization_token_str)
        })
        .or_else(|| {
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(emby_token_header_str)
        })
}

#[cfg(test)]
pub(super) fn emby_credential_from_request(
    request: &Request<Body>,
) -> Option<std::borrow::Cow<'_, str>> {
    if let Some(token) = emby_token_from_headers_str(request.headers()) {
        return Some(std::borrow::Cow::Borrowed(token));
    }
    let uri = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map_or(request.uri(), |original| &original.0);
    let query = uri.query()?;
    url::form_urlencoded::parse(query.as_bytes()).find_map(|(name, value)| {
        let is_credential = name.eq_ignore_ascii_case("api_key")
            || name.eq_ignore_ascii_case("apikey")
            || name.eq_ignore_ascii_case("x-emby-token")
            || name.eq_ignore_ascii_case("x-mediabrowser-token");
        (is_credential && !value.is_empty()).then_some(value)
    })
}

/// Playback token extracted from headers or query string for the allow-list guard.
///
/// Fast-paths away from `form_urlencoded::parse` whenever the raw query string cannot contain a
/// `luxpb_` playback token (the overwhelming majority of requests).
fn emby_playback_token_from_request(request: &Request<Body>) -> Option<std::borrow::Cow<'_, str>> {
    if let Some(token) = emby_token_from_headers_str(request.headers()) {
        return crate::auth::emby::is_playback_token(token)
            .then_some(std::borrow::Cow::Borrowed(token));
    }
    // Nested routers may have rewritten the URI by the time a later layer sees it.
    let uri = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map_or(request.uri(), |original| &original.0);
    let query = uri.query()?;
    // Fast-path: skip query parsing unless the raw query contains `luxpb_` (or percent-encoding
    // that could spell it).
    if !query.contains("luxpb_") && !query.contains('%') {
        return None;
    }
    url::form_urlencoded::parse(query.as_bytes()).find_map(|(name, value)| {
        let is_credential = name.eq_ignore_ascii_case("api_key")
            || name.eq_ignore_ascii_case("apikey")
            || name.eq_ignore_ascii_case("x-emby-token")
            || name.eq_ignore_ascii_case("x-mediabrowser-token");
        (is_credential && crate::auth::emby::is_playback_token(&value)).then_some(value)
    })
}

/// A playback-only token is a credential that travels inside a media URL, so it is accepted on
/// the playback allow-list and nowhere else.
///
/// The Emby router's own middleware only sees paths that reach a registered route, and Lux API
/// requests never call the Emby resolver at all. Rejecting here, before routing, keeps both cases
/// identical: an unregistered Emby path must answer 401 rather than 404/405, and nothing outside
/// `/emby` may accept the token.
pub(super) async fn reject_playback_token_outside_allow_list(
    request: Request<Body>,
    next: Next,
) -> Response {
    // This layer runs before `normalize_credentials`, so the credential is read from wherever
    // the client put it rather than from the normalized header.
    let is_disallowed = match emby_playback_token_from_request(&request) {
        Some(token) => {
            let path = request
                .extensions()
                .get::<axum::extract::OriginalUri>()
                .map_or_else(|| request.uri().path(), |original| original.0.path());
            !emby::path_accepts_playback_token(&token, path)
        }
        None => false,
    };
    if is_disallowed {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

pub(super) async fn reject_unmatched_emby_video_path(
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if is_emby_video_path(path) && !is_registered_emby_video_path(path) {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(request).await
}

pub(super) fn is_api_or_emby_namespace_path(path: &str) -> bool {
    if path == "/api" || path.starts_with("/api/") || path == "/emby" || path.starts_with("/emby/")
    {
        return true;
    }
    matches!(
        path.strip_prefix('/')
            .and_then(|path| path.split('/').next()),
        Some(
            "DisplayPreferences"
                | "Items"
                | "Library"
                | "Persons"
                | "Playlists"
                | "Search"
                | "Sessions"
                | "Shows"
                | "System"
                | "Users"
                | "Videos"
                | "videos"
        )
    )
}

pub(super) async fn reject_unmatched_api_path(request: Request<Body>, next: Next) -> Response {
    if !is_api_or_emby_namespace_path(request.uri().path()) {
        return next.run(request).await;
    }
    let is_lux_api = request.uri().path().starts_with("/api/");
    let request_id = if is_lux_api {
        request.headers().get("x-request-id").cloned()
    } else {
        None
    };
    let response = next.run(request).await;
    let is_embedded_hexgate = response
        .extensions()
        .get::<hexgate_mount::EmbeddedHexgateResponse>()
        .is_some();
    let is_plugin_ui_proxy = response
        .extensions()
        .get::<admin::PluginUiProxyResponse>()
        .is_some();
    let is_html_fallback = !is_embedded_hexgate
        && !is_plugin_ui_proxy
        && response.status().is_success()
        && response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/html"));
    let is_non_json_not_found = !is_plugin_ui_proxy
        && response.status() == StatusCode::NOT_FOUND
        && !response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"));
    if is_html_fallback || is_non_json_not_found {
        // Emby clients expect a bare status, so only the Lux API uses the error envelope.
        if !is_lux_api {
            return StatusCode::NOT_FOUND.into_response();
        }
        let mut error_headers = HeaderMap::new();
        if let Some(id) = request_id {
            error_headers.insert("x-request-id", id);
        }
        return api_error(
            &error_headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "请求的资源不存在",
        )
        .into_response();
    }
    response
}

pub(super) fn web_root() -> PathBuf {
    if let Some(directory) = std::env::var_os("LUX_WEB_DIR") {
        return PathBuf::from(directory);
    }

    FsPath::new("web/dist").to_path_buf()
}

const WEB_LOGO_SVG: &str = include_str!("../../logo.svg");

const fn fnv1a_64_etag(bytes: &[u8]) -> [u8; 18] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    let mut out = [0_u8; 18];
    out[0] = b'"';
    let mut nibble = 0;
    while nibble < 16 {
        let shift = (15 - nibble) * 4;
        out[1 + nibble] = HEX[((hash >> shift) & 0x0f) as usize];
        nibble += 1;
    }
    out[17] = b'"';
    out
}

const WEB_LOGO_ETAG_BYTES: [u8; 18] = fnv1a_64_etag(WEB_LOGO_SVG.as_bytes());

pub(super) async fn web_logo(headers: HeaderMap) -> Response {
    let etag = std::str::from_utf8(&WEB_LOGO_ETAG_BYTES).unwrap_or("\"logo\"");
    if if_none_match_matches(&headers, etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(axum::http::header::ETAG, etag)
            .header("Cache-Control", "no-cache")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "image/svg+xml")
        .header(axum::http::header::ETAG, etag)
        .header("Cache-Control", "no-cache")
        .body(Body::from(WEB_LOGO_SVG))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(super) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Client address for audit records and rate-limit keys.
///
/// Raw `X-Forwarded-For` values are attacker-controlled; only the trusted-proxy resolver may
/// decide which address a request actually came from.
pub(in super::super) async fn request_client_ip(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Option<String> {
    match request_access_ip(headers, state).await {
        Ok(address) => address.map(|address| address.to_string()),
        Err(_) => None,
    }
}

/// Whether the request came in from outside the local network.
///
/// This is the only sanctioned way for an authorization decision to answer that question. The
/// answer comes from [`request_access_ip`], which starts at the connection peer the server
/// middleware attached and walks the `X-Forwarded-For` chain from right to left only while the
/// current hop is an explicitly trusted proxy (or the single container default gateway). A raw
/// forwarded value on its own never decides remote access.
///
/// A resolver failure is returned to the caller instead of being folded into "local": a malformed
/// peer, a malformed forwarded chain, or an unreadable trusted-proxy setting must fail closed at
/// the call site.
pub(in super::super) async fn request_is_remote(
    headers: &HeaderMap,
    state: &CoreState,
) -> Result<bool, AccessIpResolutionError> {
    let client_ip = request_access_ip(headers, state).await?;
    Ok(state.remote_access.is_remote_address(client_ip))
}

pub(super) async fn request_access_ip(
    headers: &HeaderMap,
    state: &CoreState,
) -> Result<Option<std::net::IpAddr>, AccessIpResolutionError> {
    let Some(peer) = current_request_peer_ip(headers)? else {
        return Ok(None);
    };
    let forwarded_for_values = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(|value| value.to_str().unwrap_or_default())
        .collect::<Vec<_>>();
    if forwarded_for_values.is_empty() {
        // Without a forwarded chain the answer is the peer, so skip the settings read entirely.
        return Ok(Some(peer));
    }
    let database = state
        .database
        .as_ref()
        .ok_or(AccessIpResolutionError::TrustedProxySettingsUnavailable)?;
    let configured_proxies = cached_trusted_proxy_cidrs(state, database)
        .await
        .map_err(|_| AccessIpResolutionError::TrustedProxySettingsUnavailable)?;
    let trusted_proxies = merge_trusted_proxy_networks(
        &configured_proxies,
        crate::application::container_gateway::implicit_trusted_proxy(),
    );
    crate::application::user_access_rules::resolve_client_ip_from_trusted_proxies(
        peer,
        &forwarded_for_values,
        &trusted_proxies,
    )
    .map(Some)
    .map_err(|_| AccessIpResolutionError::MalformedForwardedFor)
}

/// Reads the trusted-proxy CIDR setting through this process's cache.
///
/// The resolver consults the setting once per protected request that carries a forwarded chain,
/// and reading it means one `server_settings` row, a `serde_json` parse and CIDR normalization.
/// The parsed list is therefore cached on the state instance and stamped with the epoch the read
/// started under (`AccessChangeEpochs::trusted_proxy_cidrs_epoch`):
///
/// * a write bumps the epoch after its commit, so a read that starts once the writer returned
///   misses the cache and sees the new value - invalidation is immediate, not time based;
/// * a read that overlaps a write never publishes its (possibly old) value, because the epoch it
///   snapshotted no longer matches when it finishes;
/// * a failed read is not cached, so a corrupt or unreadable setting keeps failing closed instead
///   of being served from a previous value.
///
/// Only the parsed CIDR slice is cached. Which addresses are treated as trusted proxies, and which
/// forwarded hops are then accepted, is still decided per request by
/// `resolve_client_ip_from_trusted_proxies`; raw forwarded values never bypass that step.
pub(super) async fn cached_trusted_proxy_cidrs(
    state: &CoreState,
    database: &Database,
) -> Result<Arc<[crate::network::IpCidr]>, ()> {
    let epochs = database.access_changes();
    let epoch = epochs.trusted_proxy_cidrs_epoch();
    if let Some(values) = state.trusted_proxy_cidrs.get(database.server_id(), epoch) {
        return Ok(values);
    }
    let values = crate::application::settings::read_effective_trusted_proxy_cidrs(database).await?;
    let parsed: Arc<[crate::network::IpCidr]> = values
        .iter()
        .map(|value| crate::network::IpCidr::parse(value).map_err(|_| ()))
        .collect::<Result<Vec<_>, ()>>()?
        .into();
    if epochs.trusted_proxy_cidrs_epoch() == epoch {
        state
            .trusted_proxy_cidrs
            .insert(database.server_id(), epoch, Arc::clone(&parsed));
    }
    Ok(parsed)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) enum AccessIpResolutionError {
    InvalidPeerAddress,
    TrustedProxySettingsUnavailable,
    MalformedForwardedFor,
}

pub(super) fn merge_trusted_proxy_networks(
    configured: &[crate::network::IpCidr],
    implicit_gateway: Option<crate::network::IpCidr>,
) -> std::borrow::Cow<'_, [crate::network::IpCidr]> {
    match implicit_gateway {
        Some(gateway) if !configured.contains(&gateway) => {
            let mut merged = Vec::with_capacity(configured.len() + 1);
            merged.extend_from_slice(configured);
            merged.push(gateway);
            std::borrow::Cow::Owned(merged)
        }
        _ => std::borrow::Cow::Borrowed(configured),
    }
}

/// Merge the administrator-configured trusted proxy CIDRs with the container runtime gateway.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn trusted_proxy_networks(
    configured: &[String],
    implicit_gateway: Option<crate::network::IpCidr>,
) -> Result<Vec<crate::network::IpCidr>, AccessIpResolutionError> {
    let parsed = configured
        .iter()
        .map(|value| {
            crate::network::IpCidr::parse(value)
                .map_err(|_| AccessIpResolutionError::TrustedProxySettingsUnavailable)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(merge_trusted_proxy_networks(&parsed, implicit_gateway).into_owned())
}
/// Identity half of a login bucket for an account the handler resolved to a user row.
///
/// Keying on the resolved account is what makes every spelling and every route share one failure
/// budget: the web login name, the Emby display-name fallback and `/Users/{id}/Authenticate` all
/// end up here, so an attacker cannot multiply `MAX_FAILURES` by switching between them.
pub(super) fn login_attempt_identity_for_user(user_id: &str) -> String {
    format!(
        "user:{}",
        crate::auth::users::normalize_login_identity(user_id)
    )
}

/// Identity half of a login bucket for a name that matches no account.
///
/// Unknown names have no user row to share, so they keep one bucket per normalized spelling:
/// `Ädmin` and `ädmin` still count as the same guess, but two unrelated unknown names do not
/// share a budget (which would let one victim's failures lock out arbitrary other names).
pub(super) fn login_attempt_identity_for_unknown_name(username: &str) -> String {
    // Fold before adding the label: `trim()` on the composed `name:<submitted>` string cannot
    // remove padding that now sits between the label and the value, which would hand
    // `" ghost"` and `"ghost"` two different budgets.
    format!(
        "name:{}",
        crate::auth::users::normalize_login_identity(username)
    )
}

/// Identity half of a login bucket for an Emby user id that matches no account.
pub(super) fn login_attempt_identity_for_unknown_id(user_id: &str) -> String {
    format!(
        "id:{}",
        crate::auth::users::normalize_login_identity(user_id)
    )
}

/// Rate-limit bucket for one peer and one resolved login identity.
///
/// The identity half is folded with [`crate::auth::users::normalize_login_identity`], the same
/// function that produces the stored/looked-up username, so spelling differences never split one
/// account: `Ädmin` and `ädmin` are the same budget whether or not a user row was found.
pub(super) fn login_attempt_key(headers: &HeaderMap, identity: &str) -> String {
    let normalized = crate::auth::users::normalize_login_identity(identity);
    match current_request_peer_ip_lossy(headers) {
        Some(peer) => format!("{peer}:{normalized}"),
        None => format!("local:{normalized}"),
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn catalog_aggregation_path_matches_exact_segments_without_allocating() {
        for path in [
            "/api/v1/favorites",
            "/api/v1/search",
            "/api/v1/home",
            "/api/v1/continue-watching",
            "/api/v1/home/carousel",
            "/api/v1/tags",
            "/api/v1/libraries/lib-1/items",
            "/api/v1/libraries/lib-1/latest",
            "/api/v1/items/item-1/children",
            "/api/v1/items/item-1/similar",
            "/api/v1/collections/col-1",
            "/Users/u1/Items",
            "/emby/Users/u1/Items/Resume",
            "/emby/Shows/NextUp",
            "/Shows/s1/Episodes",
            "/Items",
            "/Items/Counts",
            "/Items/Root",
            "/Search/Hints",
            "/emby/Items/item-1/Children",
        ] {
            assert!(is_catalog_aggregation_path(path), "{path}");
        }

        for path in [
            "/api/v1/items/item-1",
            "/api/v1/items/item-1/children/extra",
            "/api/v1/libraries/lib-1/items/extra/deep",
            "/emby/Users/u1/Items/item-1",
            "/emby/Users/u1/Items/Resume/extra",
            "/health/live",
        ] {
            assert!(!is_catalog_aggregation_path(path), "{path}");
        }
    }

    #[test]
    fn lux_binary_media_path_matches_fixed_and_variable_depth_routes() {
        for path in [
            "/api/v1/playback/sessions/s1/direct",
            "/api/v1/playback/sessions/s1/range",
            "/api/v1/playback/sessions/s1/hls",
            "/api/v1/playback/sessions/s1/hls/master.m3u8",
            "/api/v1/playback/sessions/s1/hls/video/0001.m4s",
            "/api/v1/items/i1/stream",
            "/api/v1/items/i1/download",
            "/api/v1/items/i1/images/poster",
            "/api/v1/items/i1/images/poster/variant/wide",
            "/api/v1/items/i1/subtitles",
            "/api/v1/items/i1/subtitles/0",
            "/api/v1/items/i1/subtitles/0/track/raw",
            "/api/v1/items/i1/danmaku/raw",
            "/api/v1/libraries/l1/cover",
            "/api/v1/people/p1/image",
            "/api/v1/people/tmdb/12345/image",
        ] {
            assert!(is_lux_binary_media_path(path), "{path}");
        }

        for path in [
            "/emby/Videos/i1/stream",
            "/api/v1/playback/sessions/s1/direct/extra",
            "/api/v1/playback/sessions/s1/range/extra",
            "/api/v1/items/i1/stream/extra",
            "/api/v1/items/i1/download/extra",
            "/api/v1/items/i1/images",
            "/api/v1/items/i1/danmaku",
            "/api/v1/items/i1/danmaku/raw/extra",
            "/api/v1/libraries/l1/cover/extra",
            "/api/v1/people/p1/image/extra",
            "/api/v1/people/a/b/c/image",
        ] {
            assert!(!is_lux_binary_media_path(path), "{path}");
        }
    }

    #[test]
    fn emby_credential_from_request_borrows_headers_and_unencoded_query_tokens() {
        let header_request = Request::builder()
            .uri("/emby/Items?api_key=query-token")
            .header(
                "X-Emby-Authorization",
                r#"MediaBrowser Client="Infuse", Token="header-token""#,
            )
            .body(Body::empty())
            .expect("request");
        assert!(matches!(
            emby_credential_from_request(&header_request),
            Some(Cow::Borrowed("header-token"))
        ));

        let query_request = Request::builder()
            .uri("/emby/Items?Fields=Overview&API_KEY=luxpb_123_abc")
            .body(Body::empty())
            .expect("request");
        assert!(matches!(
            emby_credential_from_request(&query_request),
            Some(Cow::Borrowed("luxpb_123_abc"))
        ));

        let empty_then_valid = Request::builder()
            .uri("/emby/Items?api_key=&X-MediaBrowser-Token=fallback-token")
            .body(Body::empty())
            .expect("request");
        assert!(matches!(
            emby_credential_from_request(&empty_then_valid),
            Some(Cow::Borrowed("fallback-token"))
        ));

        let no_credential = Request::builder()
            .uri("/emby/Items?Fields=Overview&Limit=20")
            .body(Body::empty())
            .expect("request");
        assert!(emby_credential_from_request(&no_credential).is_none());
    }

    #[tokio::test]
    async fn web_logo_returns_static_etag_and_304_on_if_none_match() {
        let initial = web_logo(HeaderMap::new()).await;
        assert_eq!(initial.status(), StatusCode::OK);
        let etag = initial
            .headers()
            .get(axum::http::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .expect("logo etag")
            .to_owned();
        assert!(etag.starts_with('"') && etag.ends_with('"'));

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::IF_NONE_MATCH,
            HeaderValue::from_str(&etag).expect("etag header"),
        );
        let cached = web_logo(headers).await;
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            cached
                .headers()
                .get(axum::http::header::ETAG)
                .and_then(|value| value.to_str().ok()),
            Some(etag.as_str())
        );
    }

    #[test]
    fn playback_token_extractor_fast_paths_non_playback_queries() {
        let regular = Request::builder()
            .uri("/emby/Items?Fields=Overview&api_key=regular-token")
            .body(Body::empty())
            .expect("request");
        assert!(emby_playback_token_from_request(&regular).is_none());

        let playback = Request::builder()
            .uri("/emby/Items/123?api_key=luxpb_123_secret")
            .body(Body::empty())
            .expect("request");
        assert_eq!(
            emby_playback_token_from_request(&playback).as_deref(),
            Some("luxpb_123_secret")
        );
    }
}
