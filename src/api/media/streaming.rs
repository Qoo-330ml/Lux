use std::sync::{Mutex, OnceLock};

use super::*;

pub(in super::super) async fn lux_subtitle(
    WebUser(user): WebUser,
    headers: HeaderMap,
    method: Method,
    Path((item_id, stream_index)): Path<(String, String)>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let stream_index = stream_index
        .parse::<i64>()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return Err(StatusCode::NOT_FOUND.into());
    }
    Ok(serve_subtitle(
        &state,
        AccessPrincipal::new(user.id, user.is_admin),
        &headers,
        &method,
        &item_id,
        query.source_id.as_deref(),
        stream_index,
    )
    .await)
}

pub(in super::super) async fn lux_danmaku_info(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult<WebDanmakuInfo> {
    ensure_lux_item_visible(&state, &headers, &user, &item_id).await?;
    let available = state
        .danmaku()
        .has_for_playback(
            &item_id,
            query.source_id.as_deref(),
            DanmakuSidecarScope::RegisteredTrack,
        )
        .await
        .map_err(|_| ApiError::from(lux_danmaku_unavailable(&headers)))?;
    if !available {
        return Err(ApiError::from(lux_danmaku_not_found(&headers)));
    }
    Ok(Json(danmaku_info_json(
        query.source_id.as_deref(),
        &lux_danmaku_raw_url(&item_id, query.source_id.as_deref()),
    )))
}

fn danmaku_etag(content_length: u64, metadata: &std::fs::Metadata) -> Option<String> {
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "\"dm-{}-{}-{}\"",
        content_length,
        modified.as_secs(),
        modified.subsec_nanos()
    ))
}

pub(in super::super) async fn lux_danmaku_raw(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    ensure_lux_item_visible(&state, &headers, &user, &item_id).await?;
    let stream = state
        .danmaku()
        .open_for_playback(
            &item_id,
            query.source_id.as_deref(),
            DanmakuSidecarScope::RegisteredTrack,
        )
        .await
        .map_err(|_| ApiError::from(lux_danmaku_unavailable(&headers)))?
        .ok_or_else(|| ApiError::from(lux_danmaku_not_found(&headers)))?;
    let etag = stream
        .file
        .metadata()
        .await
        .ok()
        .and_then(|meta| danmaku_etag(stream.content_length, &meta));
    if let Some(etag) = etag.as_deref()
        && if_none_match_matches(&headers, etag)
    {
        return Ok(Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(axum::http::header::ETAG, etag)
            .header("Cache-Control", "private, no-cache")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()));
    }
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/xml; charset=utf-8")
        .header("Content-Length", stream.content_length)
        .header("Cache-Control", "private, no-cache");
    if let Some(etag) = etag.as_deref() {
        builder = builder.header(axum::http::header::ETAG, etag);
    }
    Ok(builder
        .body(crate::api::buffered_reader_body(
            tokio::io::AsyncReadExt::take(stream.file, stream.content_length),
            stream.content_length,
            crate::api::ASSET_STREAM_BUFFER_BYTES,
        ))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

pub(in super::super) fn lux_danmaku_not_found(headers: &HeaderMap) -> Response {
    api_error(
        headers,
        StatusCode::NOT_FOUND,
        lux::ApiErrorCode::NotFound,
        "当前媒体源没有可用弹幕",
    )
    .into_response()
}

pub(in super::super) fn lux_danmaku_unavailable(headers: &HeaderMap) -> Response {
    api_error(
        headers,
        StatusCode::SERVICE_UNAVAILABLE,
        lux::ApiErrorCode::DatabaseUnavailable,
        "弹幕读取服务暂时不可用",
    )
    .into_response()
}

pub(in super::super) async fn ensure_lux_item_visible(
    state: &ReadyAppState,
    headers: &HeaderMap,
    user: &UserRecord,
    item_id: &str,
) -> Result<(), Box<Response>> {
    let access = state.access();
    match access
        .can_view_item(AccessPrincipal::new(user.id, user.is_admin), item_id)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(Box::new(
            api_error(
                headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "媒体条目不存在",
            )
            .into_response(),
        )),
        Err(_) => Err(Box::new(
            api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "媒体访问服务暂时不可用",
            )
            .into_response(),
        )),
    }
}

pub(in super::super) fn lux_danmaku_raw_url(item_id: &str, source_id: Option<&str>) -> String {
    let mut url = format!(
        "/api/v1/items/{}/danmaku/raw",
        percent_encode_filename(item_id)
    );
    if let Some(source_id) = source_id {
        url.push_str("?sourceId=");
        url.push_str(&percent_encode_filename(source_id));
    }
    url
}

/// Sidecar format of a registered Web danmaku file.
///
/// A single-variant enum keeps the literal wire value (`"BILIBILI_XML"`) in the
/// generated TypeScript instead of widening it to `string`.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(in super::super) enum DanmakuFormat {
    BilibiliXml,
}

/// Body of `GET /api/v1/items/{item_id}/danmaku`.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct WebDanmakuInfo {
    pub(in super::super) available: bool,
    pub(in super::super) format: DanmakuFormat,
    pub(in super::super) raw_url: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(in super::super) source_id: Option<String>,
}

pub(super) fn danmaku_info_json(source_id: Option<&str>, raw_url: &str) -> WebDanmakuInfo {
    WebDanmakuInfo {
        available: true,
        format: DanmakuFormat::BilibiliXml,
        raw_url: raw_url.to_owned(),
        source_id: source_id.map(str::to_owned),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxStreamQuery {
    #[serde(alias = "MediaSourceId")]
    pub(in super::super) source_id: Option<String>,
}

pub(in super::super) async fn lux_stream(
    WebUser(user): WebUser,
    headers: HeaderMap,
    method: Method,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_media_file(
        &state,
        AccessPrincipal::new(user.id, user.is_admin),
        &headers,
        &method,
        &item_id,
        query.source_id.as_deref(),
        None,
    )
    .await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct ExternalPlayUrlResponse {
    pub(in super::super) url: String,
    pub(in super::super) expires_at: i64,
}

/// Issues a short-lived, cookie-free signed direct playback URL (`POST /api/v1/items/{item_id}/external-play-url`)
/// so external players (Infuse / IINA / MPV / PotPlayer / VLC) can stream local files and
/// `hexgate://` STRM items without browser cookies while honoring Lux auth, ACL, and expiry rules.
pub(in super::super) async fn lux_external_play_url(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult<ExternalPlayUrlResponse> {
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let source = state
        .access()
        .authorized_playback_source(
            AccessPrincipal::new(user.id, user.is_admin),
            &item_id,
            query.source_id.as_deref(),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;

    let now = current_unix_timestamp();
    let expires_at = now.saturating_add(4 * 60 * 60);
    let play_session_id = Uuid::new_v4().simple().to_string();
    let device_id = format!("lux-ext-{play_session_id}");
    let client_ip = request_access_ip(&headers, state.core())
        .await
        .ok()
        .flatten();
    let device = crate::auth::emby::EmbyDeviceInfo {
        client: "Lux External Player".to_owned(),
        device: "External".to_owned(),
        device_id: device_id.clone(),
        version: "1".to_owned(),
        user_id: None,
    };
    let public_item_id = super::emby_catalog::emby_public_id(&item_id);
    let token = state
        .emby_auth()
        .issue_playback_token(
            &user,
            &public_item_id,
            &play_session_id,
            &device,
            expires_at,
            client_ip,
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let url = super::emby_catalog::emby_signed_direct_stream_url_parts(
        state.web_playback(),
        &item_id,
        super::emby_catalog::EmbyStreamSourceParts {
            id: &source.source_id,
            kind: &source.source_kind,
            container: source.container.as_deref(),
        },
        &user,
        &play_session_id,
        expires_at,
        Some(&token),
        &device_id,
    )
    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    if state
        .web_playback()
        .register_emby_direct_playback_ticket(
            &user.id.to_string(),
            &play_session_id,
            Some(&device_id),
            Some("Lux External Player"),
            expires_at,
            now,
        )
        .await
        .is_err()
    {
        let _ = state
            .emby_auth()
            .revoke_playback_tokens(&play_session_id)
            .await;
        return Err(StatusCode::SERVICE_UNAVAILABLE.into());
    }

    Ok(Json(ExternalPlayUrlResponse { url, expires_at }))
}

pub(in super::super) async fn lux_download(
    WebUser(user): WebUser,
    headers: HeaderMap,
    method: Method,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let source = state
        .access()
        .authorized_playback_source(
            AccessPrincipal::new(user.id, user.is_admin),
            &item_id,
            query.source_id.as_deref(),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if !user.can_download {
        return Err(StatusCode::FORBIDDEN.into());
    }
    if let Some(response) = strm_download_redirect(
        &state,
        &source,
        &headers,
        &method,
        AccessPrincipal::new(user.id, user.is_admin),
        &user.username_normalized,
    )
    .await
    {
        return Ok(response);
    }
    let downloads = state.downloads().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let artifact = downloads
        .prepare_authorized_source(&source)
        .await
        .map_err(download_error_response)?;
    let mut response = serve_media_path(&headers, &method, artifact.path()).await;
    add_download_header_with_name(&mut response, artifact.file_name());
    Ok(response)
}

pub(in super::super) async fn emby_subtitle_with_source(
    headers: HeaderMap,
    method: Method,
    Path((item_id, media_source_id, stream_index)): Path<(String, String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(stream_index) = stream_index.parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let item_id = emby_internal_id(&item_id);
    let media_source_id = emby_internal_source_id(&media_source_id);
    serve_subtitle(
        &state,
        principal,
        &headers,
        &method,
        &item_id,
        Some(&media_source_id),
        stream_index,
    )
    .await
}

/// `Stream.<format>` variant advertised in `DeliveryUrl`. The suffix is only a format hint for
/// clients; the track is served exactly like the extensionless route.
pub(in super::super) async fn emby_subtitle_with_source_and_format(
    headers: HeaderMap,
    method: Method,
    Path((item_id, media_source_id, stream_index, _format)): Path<(String, String, String, String)>,
    query: Query<EmbyTokenQuery>,
    state: State<ReadyAppState>,
) -> Response {
    emby_subtitle_with_source(
        headers,
        method,
        Path((item_id, media_source_id, stream_index)),
        query,
        state,
    )
    .await
}

pub(in super::super) async fn emby_subtitle_without_source(
    headers: HeaderMap,
    method: Method,
    Path((item_id, stream_index)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(stream_index) = stream_index.parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let item_id = emby_internal_id(&item_id);
    serve_subtitle(
        &state,
        principal,
        &headers,
        &method,
        &item_id,
        None,
        stream_index,
    )
    .await
}

/// `GET` / `HEAD /Items/{item_id}/Subtitles/{stream_index}/Stream.{format}`:
/// format-suffixed variant of `emby_subtitle_without_source`.
pub(in super::super) async fn emby_subtitle_without_source_and_format(
    headers: HeaderMap,
    method: Method,
    Path((item_id, stream_index, _format)): Path<(String, String, String)>,
    query: Query<EmbyTokenQuery>,
    state: State<ReadyAppState>,
) -> Response {
    emby_subtitle_without_source(headers, method, Path((item_id, stream_index)), query, state).await
}

#[derive(Default)]
pub(in super::super) struct EmbyStreamQuery {
    pub(in super::super) api_key: Option<String>,
    pub(in super::super) client: Option<String>,
    pub(in super::super) media_source_id: Option<String>,
    pub(in super::super) play_session_id: Option<String>,
    pub(in super::super) playback_user_id: Option<String>,
    pub(in super::super) playback_is_admin: Option<bool>,
    pub(in super::super) playback_ticket_version: Option<String>,
    pub(in super::super) playback_expires: Option<i64>,
    pub(in super::super) playback_signature: Option<String>,
}

pub(in super::super) fn emby_stream_query_from_raw(raw_query: RawQuery) -> EmbyStreamQuery {
    let mut query = EmbyStreamQuery::default();
    let Some(raw_query) = raw_query.0 else {
        return query;
    };

    for (name, value) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        if query.api_key.is_none()
            && (name.eq_ignore_ascii_case("api_key")
                || name.eq_ignore_ascii_case("apiKey")
                || name.eq_ignore_ascii_case("ApiKey")
                || name.eq_ignore_ascii_case("X-Emby-Token")
                || name.eq_ignore_ascii_case("X-MediaBrowser-Token")
                || name.eq_ignore_ascii_case("x-media-browser-token"))
        {
            query.api_key = Some(value.into_owned());
        } else if query.media_source_id.is_none()
            && (name.eq_ignore_ascii_case("mediaSourceId")
                || name.eq_ignore_ascii_case("MediaSourceId")
                || name.eq_ignore_ascii_case("media_source_id"))
        {
            query.media_source_id = Some(value.into_owned());
        } else if query.play_session_id.is_none()
            && (name.eq_ignore_ascii_case("PlaySessionId")
                || name.eq_ignore_ascii_case("playSessionId"))
        {
            query.play_session_id = Some(value.into_owned());
        } else if query.client.is_none()
            && (name.eq_ignore_ascii_case("X-Emby-Client") || name.eq_ignore_ascii_case("client"))
        {
            query.client = Some(value.into_owned());
        } else if query.playback_user_id.is_none() && name.eq_ignore_ascii_case("luxPlaybackUserId")
        {
            query.playback_user_id = Some(value.into_owned());
        } else if query.playback_is_admin.is_none() && name.eq_ignore_ascii_case("luxPlaybackAdmin")
        {
            query.playback_is_admin = match value.as_ref() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            };
        } else if query.playback_ticket_version.is_none()
            && name.eq_ignore_ascii_case("luxPlaybackTicketVersion")
        {
            query.playback_ticket_version = Some(value.into_owned());
        } else if query.playback_expires.is_none()
            && name.eq_ignore_ascii_case("luxPlaybackExpires")
        {
            query.playback_expires = value.parse().ok();
        } else if query.playback_signature.is_none()
            && name.eq_ignore_ascii_case("luxPlaybackSignature")
        {
            query.playback_signature = Some(value.into_owned());
        }
    }

    // External proxies echo whatever id PlaybackInfo returned. Resolve it once here so every
    // downstream lookup (authorization, signed-ticket verification, subtitle routes) sees the
    // stored identifier, while UUIDs from older clients and cached payloads keep working.
    query.media_source_id = query
        .media_source_id
        .map(|source_id| emby_internal_source_id(&source_id));
    query
}

pub(in super::super) fn emby_stream_query_has_playback_ticket(query: &EmbyStreamQuery) -> bool {
    query.playback_user_id.is_some()
        || query.playback_is_admin.is_some()
        || query.playback_ticket_version.is_some()
        || query.playback_expires.is_some()
        || query.playback_signature.is_some()
}

fn emby_direct_admission_session_id(
    headers: &HeaderMap,
    query: &EmbyStreamQuery,
    item_id: &str,
) -> String {
    if emby_stream_query_has_playback_ticket(query)
        && let Some(play_session_id) = query.play_session_id.as_deref()
    {
        return play_session_id.to_owned();
    }
    let device_id = super::emby_handlers::emby_device_info_from_headers(headers).device_id;
    let device_id = if device_id.trim().is_empty() {
        "unknown"
    } else {
        device_id.as_str()
    };
    format!("{item_id}:{device_id}")
}

pub(in super::super) fn emby_stream_query_from_path(
    mut query: EmbyStreamQuery,
    container: &str,
) -> (String, EmbyStreamQuery) {
    let Some((container, embedded_query)) = container.split_once('?') else {
        return (container.to_owned(), query);
    };
    let embedded = emby_stream_query_from_raw(RawQuery(Some(embedded_query.to_owned())));
    if query.api_key.is_none() {
        query.api_key = embedded.api_key;
    }
    if query.media_source_id.is_none() {
        query.media_source_id = embedded.media_source_id;
    }
    if query.play_session_id.is_none() {
        query.play_session_id = embedded.play_session_id;
    }
    if query.client.is_none() {
        query.client = embedded.client;
    }
    if query.playback_user_id.is_none() {
        query.playback_user_id = embedded.playback_user_id;
    }
    if query.playback_is_admin.is_none() {
        query.playback_is_admin = embedded.playback_is_admin;
    }
    if query.playback_ticket_version.is_none() {
        query.playback_ticket_version = embedded.playback_ticket_version;
    }
    if query.playback_expires.is_none() {
        query.playback_expires = embedded.playback_expires;
    }
    if query.playback_signature.is_none() {
        query.playback_signature = embedded.playback_signature;
    }
    (container.to_owned(), query)
}

pub(in super::super) async fn emby_stream_principal(
    headers: &HeaderMap,
    state: &ReadyAppState,
    query: &EmbyStreamQuery,
    item_id: &str,
    media_source_id: Option<&str>,
) -> Result<AccessPrincipal, StatusCode> {
    if emby_stream_query_has_playback_ticket(query) {
        let (
            Some(user_id),
            Some(is_admin),
            Some(expires_at),
            Some(signature),
            Some(source_id),
            Some(play_session_id),
        ) = (
            query.playback_user_id.as_deref(),
            query.playback_is_admin,
            query.playback_expires,
            query.playback_signature.as_deref(),
            media_source_id,
            query.play_session_id.as_deref(),
        )
        else {
            return Err(StatusCode::UNAUTHORIZED);
        };
        let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
            return Err(StatusCode::UNAUTHORIZED);
        };
        let service = state.web_playback();
        let ticket_user_id = user_id.to_string();
        let legacy_ticket = query.playback_ticket_version.is_none();
        let is_valid = match query.playback_ticket_version.as_deref() {
            None => service.verify_emby_direct_stream(
                &ticket_user_id,
                is_admin,
                item_id,
                source_id,
                play_session_id,
                expires_at,
                signature,
            ),
            Some(EMBY_DIRECT_STREAM_TICKET_VERSION) => service.verify_emby_direct_stream_v2(
                &ticket_user_id,
                is_admin,
                item_id,
                source_id,
                play_session_id,
                expires_at,
                signature,
            ),
            Some(_) => false,
        };
        if !is_valid {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let client_ip = super::request_access_ip(headers, state)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let live_user = match service
            .authorize_emby_direct_playback_ticket_with_ip(
                &ticket_user_id,
                play_session_id,
                expires_at,
                legacy_ticket,
                client_ip,
            )
            .await
        {
            Ok(live_user) => live_user,
            Err(crate::application::playback::session::WebPlaybackSessionError::NotFound) => {
                return Err(StatusCode::UNAUTHORIZED);
            }
            Err(
                crate::application::playback::session::WebPlaybackSessionError::PlaybackPolicyDenied,
            ) => return Err(StatusCode::FORBIDDEN),
            Err(
                crate::application::playback::session::WebPlaybackSessionError::Expired
                | crate::application::playback::session::WebPlaybackSessionError::NotActive,
            ) => return Err(StatusCode::GONE),
            Err(
                crate::application::playback::session::WebPlaybackSessionError::AccessRulesUnavailable
                | crate::application::playback::session::WebPlaybackSessionError::Storage(_),
            ) => return Err(StatusCode::SERVICE_UNAVAILABLE),
            Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
        };
        return Ok(AccessPrincipal::new(user_id, live_user.is_admin));
    }

    // `/Videos/{id}/stream` is on the playback allow-list, so a playback-only token is honored here.
    let auth_principal =
        require_playback_route_principal(headers, state, query.api_key.as_deref()).await?;
    emby_access_principal(&auth_principal, None)
}

pub(in super::super) async fn emby_stream(
    headers: HeaderMap,
    method: Method,
    Path(item_id): Path<String>,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let query = emby_stream_query_from_raw(raw_query);
    let item_id = emby_internal_id(&item_id);
    let principal = match emby_stream_principal(
        &headers,
        &state,
        &query,
        &item_id,
        query.media_source_id.as_deref(),
    )
    .await
    {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    serve_emby_media_file(
        &state,
        principal,
        &headers,
        &method,
        &item_id,
        query.media_source_id.as_deref(),
        &emby_direct_admission_session_id(&headers, &query, &item_id),
        None,
    )
    .await
}

pub(in super::super) async fn emby_stream_with_container(
    headers: HeaderMap,
    method: Method,
    Path((item_id, container)): Path<(String, String)>,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let query = emby_stream_query_from_raw(raw_query);
    let (container, query) = emby_stream_query_from_path(query, &container);
    let item_id = emby_internal_id(&item_id);
    let principal = match emby_stream_principal(
        &headers,
        &state,
        &query,
        &item_id,
        query.media_source_id.as_deref(),
    )
    .await
    {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    serve_emby_media_file(
        &state,
        principal,
        &headers,
        &method,
        &item_id,
        query.media_source_id.as_deref(),
        &emby_direct_admission_session_id(&headers, &query, &item_id),
        Some(&container),
    )
    .await
}

pub(in super::super) async fn emby_stream_with_source(
    headers: HeaderMap,
    method: Method,
    Path((item_id, media_source_id)): Path<(String, String)>,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let query = emby_stream_query_from_raw(raw_query);
    let item_id = emby_internal_id(&item_id);
    let media_source_id = emby_internal_source_id(&media_source_id);
    let principal =
        match emby_stream_principal(&headers, &state, &query, &item_id, Some(&media_source_id))
            .await
        {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    serve_emby_media_file(
        &state,
        principal,
        &headers,
        &method,
        &item_id,
        Some(&media_source_id),
        &emby_direct_admission_session_id(&headers, &query, &item_id),
        None,
    )
    .await
}

pub(in super::super) async fn emby_stream_with_source_and_container(
    headers: HeaderMap,
    method: Method,
    Path((item_id, media_source_id, container)): Path<(String, String, String)>,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let query = emby_stream_query_from_raw(raw_query);
    let (container, query) = emby_stream_query_from_path(query, &container);
    let item_id = emby_internal_id(&item_id);
    let media_source_id = emby_internal_source_id(&media_source_id);
    let principal =
        match emby_stream_principal(&headers, &state, &query, &item_id, Some(&media_source_id))
            .await
        {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    serve_emby_media_file(
        &state,
        principal,
        &headers,
        &method,
        &item_id,
        Some(&media_source_id),
        &emby_direct_admission_session_id(&headers, &query, &item_id),
        Some(&container),
    )
    .await
}

pub(in super::super) async fn emby_download(
    headers: HeaderMap,
    method: Method,
    Path(item_id): Path<String>,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let query = emby_stream_query_from_raw(raw_query);
    let item_id = emby_internal_id(&item_id);
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let access = state.access();
    let source = match access
        .authorized_playback_source(principal, &item_id, query.media_source_id.as_deref())
        .await
    {
        Ok(Some(source)) => source,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if !auth_principal.can_download() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(response) =
        strm_download_redirect(&state, &source, &headers, &method, principal, "").await
    {
        return response;
    }
    let downloads = require_service!(state.downloads);
    let artifact = match downloads.prepare_authorized_source(&source).await {
        Ok(artifact) => artifact,
        Err(error) => return download_error_response(error),
    };
    let mut response = serve_media_path(&headers, &method, artifact.path()).await;
    add_download_header_with_name(&mut response, artifact.file_name());
    response
}

/// Mirrors the playback route for `.strm` downloads: URL and SMB/FTP targets are handed to the
/// client (or an external proxy) as a redirect, so Lux never relays their bytes. Path targets and
/// local files return `None` and are served by Lux.
async fn strm_download_redirect(
    state: &ReadyAppState,
    source: &crate::storage::StoredPlaybackSource,
    headers: &HeaderMap,
    method: &Method,
    principal: AccessPrincipal,
    user_name: &str,
) -> Option<Response> {
    if source.source_kind != "STRM_URL" {
        return None;
    }
    let Some(external_url) = source.external_url.as_deref() else {
        return Some(StatusCode::NOT_FOUND.into_response());
    };
    match classify_strm_target(external_url).kind {
        StrmTargetKind::Url => {
            if let Some(hexgate) = state.hexgate() {
                let effective_ip = request_access_ip(headers, state.core())
                    .await
                    .ok()
                    .flatten()
                    .map(|ip| ip.to_string())
                    .unwrap_or_default();
                let ctx = hexgate_server::redirect302::EmbeddedPlaybackContext {
                    effective_ip,
                    user_id: principal.user_id_string(),
                    user_name: user_name.to_owned(),
                    is_admin: principal.is_admin,
                    is_disabled: false,
                    emby_group_id: String::new(),
                };
                if let Some(response) =
                    hexgate_server::redirect302::resolve_embedded_strm_response_with_context(
                        hexgate.state(),
                        external_url,
                        method,
                        headers,
                        &ctx,
                    )
                    .await
                {
                    return Some(response);
                }
            }
            Some(redirect_emby_strm_playback(external_url))
        }
        StrmTargetKind::Smb | StrmTargetKind::Ftp | StrmTargetKind::Plugin => Some(
            match state
                .plugins()
                .resolve_strm_target(external_url, super::playback::client_user_agent(headers))
                .await
            {
                Ok(Some(location)) => redirect_emby_strm_playback(&location),
                Ok(None) => StatusCode::NOT_IMPLEMENTED.into_response(),
                Err(PluginServiceError::InvalidResponse) => StatusCode::BAD_GATEWAY.into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            },
        ),
        StrmTargetKind::Path | StrmTargetKind::Empty | StrmTargetKind::Unsupported => None,
    }
}

pub(in super::super) fn add_download_header_with_name(response: &mut Response, file_name: &str) {
    if !response.status().is_success() {
        return;
    }
    let encoded = percent_encode_filename(file_name);
    let fallback = ascii_download_filename(file_name);
    let value = format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}");
    if let Ok(value) = HeaderValue::from_str(&value) {
        response.headers_mut().insert("Content-Disposition", value);
    }
}

pub(in super::super) fn ascii_download_filename(value: &str) -> String {
    let fallback = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if fallback.is_empty() {
        "download".to_owned()
    } else {
        fallback
    }
}

pub(in super::super) fn percent_encode_filename(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .flat_map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                vec![char::from(*byte)]
            } else {
                format!("%{byte:02X}").chars().collect()
            }
        })
        .collect()
}

struct MediaFileRequest<'a> {
    item_id: &'a str,
    media_source_id: Option<&'a str>,
    play_session_id: Option<&'a str>,
    pass_through_external_url: bool,
}

pub(in super::super) async fn serve_media_file(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    headers: &HeaderMap,
    method: &Method,
    item_id: &str,
    media_source_id: Option<&str>,
    _requested_container: Option<&str>,
) -> Response {
    serve_media_file_internal(
        state,
        principal,
        headers,
        method,
        MediaFileRequest {
            item_id,
            media_source_id,
            play_session_id: None,
            pass_through_external_url: false,
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) async fn serve_emby_media_file(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    headers: &HeaderMap,
    method: &Method,
    item_id: &str,
    media_source_id: Option<&str>,
    play_session_id: &str,
    _requested_container: Option<&str>,
) -> Response {
    // Emby is also the handoff boundary for external proxies. Once Lux has
    // authenticated the request, let the player issue the original URL
    // request so its User-Agent, Range, cookies, and redirect state reach the
    // 302 service unchanged.
    serve_media_file_internal(
        state,
        principal,
        headers,
        method,
        MediaFileRequest {
            item_id,
            media_source_id,
            play_session_id: Some(play_session_id),
            pass_through_external_url: true,
        },
    )
    .await
}

async fn serve_media_file_internal(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    headers: &HeaderMap,
    method: &Method,
    request: MediaFileRequest<'_>,
) -> Response {
    let access = state.access();
    let source = match access
        .authorized_playback_source(principal, request.item_id, request.media_source_id)
        .await
    {
        Ok(Some(source)) => source,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let playback_probe_source =
        (source.source_kind == "STRM_URL").then_some((request.item_id, source.source_id.as_str()));
    if source.source_kind == "STRM_URL" {
        let Some(external_url) = source.external_url else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let target_kind = classify_strm_target(&external_url).kind;
        match target_kind {
            StrmTargetKind::Url => {
                if let Some(hexgate) = state.hexgate() {
                    let effective_ip = request_access_ip(headers, state.core())
                        .await
                        .ok()
                        .flatten()
                        .map(|ip| ip.to_string())
                        .unwrap_or_default();
                    let ctx = hexgate_server::redirect302::EmbeddedPlaybackContext {
                        effective_ip,
                        user_id: principal.user_id_string(),
                        user_name: String::new(),
                        is_admin: principal.is_admin,
                        is_disabled: false,
                        emby_group_id: String::new(),
                    };
                    if let Some(response) =
                        hexgate_server::redirect302::resolve_embedded_strm_response_with_context(
                            hexgate.state(),
                            &external_url,
                            method,
                            headers,
                            &ctx,
                        )
                        .await
                    {
                        return admit_emby_media_response(
                            headers,
                            state,
                            principal,
                            method,
                            request.play_session_id,
                            response,
                            playback_probe_source,
                        )
                        .await;
                    }
                }
                if request.pass_through_external_url {
                    // Do not consume a load-balanced redirect with Lux's
                    // server-side Range: bytes=0-0 probe.
                    let response = redirect_emby_strm_playback(&external_url);
                    return admit_emby_media_response(
                        headers,
                        state,
                        principal,
                        method,
                        request.play_session_id,
                        response,
                        playback_probe_source,
                    )
                    .await;
                }
                let resolver = require_service!(state.strm_playback);
                let user_agent = headers
                    .get("user-agent")
                    .and_then(|value| value.to_str().ok());
                let location = match resolver.resolve(&external_url, user_agent).await {
                    Ok(url) => url,
                    Err(StrmPlaybackError::ClientBuild(_)) => {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
                };
                let response = redirect_strm_playback(location.as_str());
                return admit_emby_media_response(
                    headers,
                    state,
                    principal,
                    method,
                    request.play_session_id,
                    response,
                    playback_probe_source,
                )
                .await;
            }
            StrmTargetKind::Path => {
                let admitted_session = match admit_emby_direct_request_before_io(
                    headers,
                    state,
                    principal,
                    method,
                    request.play_session_id,
                )
                .await
                {
                    Ok(admitted_session) => admitted_session,
                    Err(response) => return *response,
                };
                let response = serve_local_strm_media_file(
                    headers,
                    method,
                    &source.root_path,
                    &source.relative_path,
                    &external_url,
                )
                .await;
                if !(response.status().is_success() || response.status().is_redirection()) {
                    if matches!(
                        response.status(),
                        StatusCode::NOT_FOUND | StatusCode::FORBIDDEN | StatusCode::NOT_IMPLEMENTED
                    ) {
                        release_failed_emby_direct_admission(state, admitted_session).await;
                    }
                    return response;
                }
                if *method == Method::GET
                    && let Some((item_id, source_id)) = playback_probe_source
                {
                    state.strm_probe().schedule_playback_probe(
                        item_id,
                        source_id,
                        super::playback::client_user_agent(headers),
                    );
                }
                return response;
            }
            StrmTargetKind::Smb | StrmTargetKind::Ftp | StrmTargetKind::Plugin => {}
            StrmTargetKind::Empty | StrmTargetKind::Unsupported => {
                return StatusCode::NOT_IMPLEMENTED.into_response();
            }
        }
        let plugins = state.plugins();
        let location = match plugins
            .resolve_strm_target(&external_url, super::playback::client_user_agent(headers))
            .await
        {
            Ok(Some(url)) => url,
            Ok(None) => return StatusCode::NOT_IMPLEMENTED.into_response(),
            Err(PluginServiceError::InvalidResponse) => {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        let response = redirect_strm_playback(&location);
        let playback_probe_source = if target_kind == StrmTargetKind::Plugin {
            None
        } else {
            playback_probe_source
        };
        return admit_emby_media_response(
            headers,
            state,
            principal,
            method,
            request.play_session_id,
            response,
            playback_probe_source,
        )
        .await;
    }
    if source.source_kind != "LOCAL_FILE" {
        return StatusCode::NOT_IMPLEMENTED.into_response();
    }
    let admitted_session = match admit_emby_direct_request_before_io(
        headers,
        state,
        principal,
        method,
        request.play_session_id,
    )
    .await
    {
        Ok(admitted_session) => admitted_session,
        Err(response) => return *response,
    };
    let response =
        serve_local_media_file(headers, method, &source.root_path, &source.relative_path).await;
    if matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
    ) {
        release_failed_emby_direct_admission(state, admitted_session).await;
    }
    response
}

/// Runs Emby direct-play admission before touching local disk so rejected or over-limit requests
/// perform no filesystem I/O. Returns `Ok(Some((user_id, play_session_id)))` only when a full
/// admission ran (so an immediate `404`/`403` from local file open can release a freshly reserved
/// slot without touching already-active leased slots).
async fn admit_emby_direct_request_before_io<'a>(
    headers: &HeaderMap,
    state: &ReadyAppState,
    principal: AccessPrincipal,
    method: &Method,
    play_session_id: Option<&'a str>,
) -> Result<Option<(String, &'a str)>, Box<Response>> {
    if *method != Method::GET {
        return Ok(None);
    }
    let Some(play_session_id) = play_session_id else {
        return Ok(None);
    };
    let user_id = principal.user_id_string();
    // The shared server-admin key has no user identity, and playback admission is per-user
    // (concurrent stream limits and progress). It must not turn a trusted admin credential
    // into a 401 for read-only media requests.
    if user_id.is_empty() {
        return Ok(None);
    }
    let evaluated =
        super::playback::admit_emby_direct_playback(headers, state, &user_id, play_session_id)
            .await?;
    Ok(evaluated.then_some((user_id, play_session_id)))
}

async fn release_failed_emby_direct_admission(
    state: &ReadyAppState,
    admitted_session: Option<(String, &str)>,
) {
    if let Some((user_id, play_session_id)) = admitted_session {
        let _ = state
            .web_playback()
            .release_playback_session_admission(&user_id, play_session_id)
            .await;
    }
}

async fn admit_emby_media_response(
    headers: &HeaderMap,
    state: &ReadyAppState,
    principal: AccessPrincipal,
    method: &Method,
    play_session_id: Option<&str>,
    response: Response,
    playback_probe_source: Option<(&str, &str)>,
) -> Response {
    if *method != Method::GET
        || !(response.status().is_success() || response.status().is_redirection())
    {
        return response;
    }
    if let Some(play_session_id) = play_session_id {
        let user_id = principal.user_id_string();
        // The shared server-admin key has no user identity, and playback admission is per-user
        // (concurrent stream limits and progress). It must not turn a trusted admin credential
        // into a 401 for read-only media requests.
        if !user_id.is_empty()
            && let Err(response) = super::playback::admit_emby_direct_playback(
                headers,
                state,
                &user_id,
                play_session_id,
            )
            .await
        {
            return *response;
        }
    }
    if let Some((item_id, source_id)) = playback_probe_source {
        let strm_probe = state.strm_probe();
        strm_probe.schedule_playback_probe(
            item_id,
            source_id,
            super::playback::client_user_agent(headers),
        );
    }
    response
}

pub(in super::super) fn redirect_strm_playback(location: &str) -> Response {
    redirect_strm_playback_with_status(location, StatusCode::TEMPORARY_REDIRECT)
}

fn redirect_emby_strm_playback(location: &str) -> Response {
    redirect_strm_playback_with_status(location, StatusCode::FOUND)
}

fn redirect_strm_playback_with_status(location: &str, status: StatusCode) -> Response {
    let Some(location) = normalize_strm_http_location(location) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    match Response::builder()
        .status(status)
        .header("Location", location)
        .body(Body::empty())
    {
        Ok(response) => response,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(in super::super) fn download_error_response(error: DownloadError) -> Response {
    let status = match error {
        DownloadError::ItemNotFound => StatusCode::NOT_FOUND,
        DownloadError::PathOutsideRoot(_) => StatusCode::FORBIDDEN,
        DownloadError::InvalidFileName(_) | DownloadError::UnsupportedStrmTarget => {
            StatusCode::BAD_REQUEST
        }
        DownloadError::Io(_) | DownloadError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    status.into_response()
}

enum PreparedMedia {
    NotModified {
        etag: String,
        last_modified: Option<String>,
    },
    Unsatisfiable {
        size: u64,
        etag: String,
        last_modified: Option<String>,
        extension: Option<String>,
    },
    Head {
        status: StatusCode,
        length: u64,
        content_range: Option<String>,
        etag: String,
        last_modified: Option<String>,
        extension: Option<String>,
    },
    Stream {
        file: std::fs::File,
        status: StatusCode,
        length: u64,
        content_range: Option<String>,
        etag: String,
        last_modified: Option<String>,
        extension: Option<String>,
    },
}

enum PreparedMediaError {
    Missing,
    Forbidden,
    NotImplemented,
}

fn media_last_modified(modified: Option<std::time::SystemTime>) -> Option<String> {
    modified.and_then(|value| {
        value
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|_| httpdate::fmt_http_date(value))
    })
}

fn prepare_media_from_metadata_blocking(
    metadata: &std::fs::Metadata,
    extension: Option<String>,
    is_head: bool,
    range_header: Option<&str>,
    if_none_match: Option<&str>,
) -> Option<PreparedMedia> {
    let size = metadata.len();
    let modified = metadata.modified().ok();
    let etag = media_etag(size, modified);
    let last_modified = media_last_modified(modified);
    if if_none_match.is_some_and(|value| if_none_match_value_matches(value, &etag)) {
        return Some(PreparedMedia::NotModified {
            etag,
            last_modified,
        });
    }
    if is_head {
        return Some(match parse_single_range(range_header, size) {
            Ok(ByteRange::Full) | Err(RangeError::Invalid) => PreparedMedia::Head {
                status: StatusCode::OK,
                length: size,
                content_range: None,
                etag,
                last_modified,
                extension,
            },
            Ok(ByteRange::Partial { start, end }) => PreparedMedia::Head {
                status: StatusCode::PARTIAL_CONTENT,
                length: end - start + 1,
                content_range: Some(format!("bytes {start}-{end}/{size}")),
                etag,
                last_modified,
                extension,
            },
            Err(RangeError::Unsatisfiable) => PreparedMedia::Unsatisfiable {
                size,
                etag,
                last_modified,
                extension,
            },
        });
    }
    None
}

fn prepare_media_from_open_file_blocking(
    mut file: std::fs::File,
    metadata: &std::fs::Metadata,
    extension: Option<String>,
    range_header: Option<&str>,
) -> Result<PreparedMedia, PreparedMediaError> {
    if !metadata.is_file() {
        return Err(PreparedMediaError::Missing);
    }
    let size = metadata.len();
    let modified = metadata.modified().ok();
    let etag = media_etag(size, modified);
    let last_modified = media_last_modified(modified);
    let range = match parse_single_range(range_header, size) {
        Ok(range) => range,
        // An unparseable Range header must be ignored (RFC 9110 §14.2 sends the full body);
        // only a syntactically valid but unsatisfiable range earns a 416.
        Err(RangeError::Invalid) => ByteRange::Full,
        Err(RangeError::Unsatisfiable) => {
            return Ok(PreparedMedia::Unsatisfiable {
                size,
                etag,
                last_modified,
                extension,
            });
        }
    };
    let (status, start, length, content_range) = match range {
        ByteRange::Full => (StatusCode::OK, 0, size, None),
        ByteRange::Partial { start, end } => (
            StatusCode::PARTIAL_CONTENT,
            start,
            end - start + 1,
            Some(format!("bytes {start}-{end}/{size}")),
        ),
    };
    if start > 0 && std::io::Seek::seek(&mut file, SeekFrom::Start(start)).is_err() {
        return Err(PreparedMediaError::Missing);
    }
    Ok(PreparedMedia::Stream {
        file,
        status,
        length,
        content_range,
        etag,
        last_modified,
        extension,
    })
}

fn prepare_media_path_blocking(
    path: &FsPath,
    is_head: bool,
    range_header: Option<&str>,
    if_none_match: Option<&str>,
) -> Result<PreparedMedia, PreparedMediaError> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());

    if is_head || if_none_match.is_some() {
        let metadata = std::fs::metadata(path).map_err(|_| PreparedMediaError::Missing)?;
        if !metadata.is_file() {
            return Err(PreparedMediaError::Missing);
        }
        if let Some(prepared) = prepare_media_from_metadata_blocking(
            &metadata,
            extension.clone(),
            is_head,
            range_header,
            if_none_match,
        ) {
            return Ok(prepared);
        }
    }

    let file = std::fs::File::open(path).map_err(|_| PreparedMediaError::Missing)?;
    let metadata = file.metadata().map_err(|_| PreparedMediaError::Missing)?;
    prepare_media_from_open_file_blocking(file, &metadata, extension, range_header)
}

fn media_response_from_prepared(
    prepared: Result<Result<PreparedMedia, PreparedMediaError>, tokio::task::JoinError>,
) -> Response {
    let prepared = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PreparedMediaError::Missing)) => return StatusCode::NOT_FOUND.into_response(),
        Ok(Err(PreparedMediaError::Forbidden)) => return StatusCode::FORBIDDEN.into_response(),
        Ok(Err(PreparedMediaError::NotImplemented)) => {
            return StatusCode::NOT_IMPLEMENTED.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match prepared {
        PreparedMedia::NotModified {
            etag,
            last_modified,
        } => {
            let mut response = Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header("ETag", etag);
            if let Some(last_modified) = last_modified {
                response = response.header("Last-Modified", last_modified);
            }
            response
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        PreparedMedia::Unsatisfiable {
            size,
            etag,
            last_modified,
            extension,
        } => {
            let mut response = Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("Accept-Ranges", "bytes")
                .header("Content-Range", format!("bytes */{size}"))
                .header("Content-Length", 0)
                .header("ETag", etag)
                .header("Content-Type", media_content_type(extension.as_deref()));
            if let Some(last_modified) = last_modified {
                response = response.header("Last-Modified", last_modified);
            }
            response
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        PreparedMedia::Head {
            status,
            length,
            content_range,
            etag,
            last_modified,
            extension,
        } => {
            let mut response = Response::builder()
                .status(status)
                .header("Accept-Ranges", "bytes")
                .header("Content-Length", length)
                .header("Content-Type", media_content_type(extension.as_deref()))
                .header("ETag", etag);
            if let Some(content_range) = content_range {
                response = response.header("Content-Range", content_range);
            }
            if let Some(last_modified) = last_modified {
                response = response.header("Last-Modified", last_modified);
            }
            response
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        PreparedMedia::Stream {
            file,
            status,
            length,
            content_range,
            etag,
            last_modified,
            extension,
        } => {
            let body = crate::api::buffered_reader_body(
                fs::File::from_std(file).take(length),
                length,
                crate::api::MEDIA_STREAM_BUFFER_BYTES,
            );
            let mut response = Response::builder()
                .status(status)
                .header("Accept-Ranges", "bytes")
                .header("Content-Length", length)
                .header("Content-Type", media_content_type(extension.as_deref()))
                .header("ETag", etag);
            if let Some(content_range) = content_range {
                response = response.header("Content-Range", content_range);
            }
            if let Some(last_modified) = last_modified {
                response = response.header("Last-Modified", last_modified);
            }
            response
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

const CANONICAL_MEDIA_PATH_CACHE_CAPACITY: usize = 256;
const CANONICAL_MEDIA_PATH_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
struct CachedCanonicalMediaPath {
    canonical_root: PathBuf,
    canonical_file: PathBuf,
    #[cfg(unix)]
    file_identity: (u64, u64),
    #[cfg(unix)]
    link_identity: Option<(u64, u64)>,
    cached_at: Instant,
    last_used: u64,
}

struct CanonicalMediaPathCache {
    capacity: usize,
    ttl: Duration,
    entries: HashMap<(String, String), CachedCanonicalMediaPath>,
    order: BTreeMap<u64, (String, String)>,
    clock: u64,
}

impl CanonicalMediaPathCache {
    fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            entries: HashMap::new(),
            order: BTreeMap::new(),
            clock: 0,
        }
    }

    fn get(&mut self, key: &(String, String), now: Instant) -> Option<CachedCanonicalMediaPath> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|entry| now.saturating_duration_since(entry.cached_at) >= self.ttl);
        if expired {
            self.invalidate(key);
            return None;
        }
        let entry = self.entries.get_mut(key)?;
        self.order.remove(&entry.last_used);
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        self.order.insert(self.clock, key.clone());
        Some(entry.clone())
    }

    fn insert(&mut self, key: (String, String), mut entry: CachedCanonicalMediaPath) {
        if self.capacity == 0 {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.order.remove(&previous.last_used);
        }
        while self.entries.len() >= self.capacity {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        self.order.insert(self.clock, key.clone());
        self.entries.insert(key, entry);
    }

    fn invalidate(&mut self, key: &(String, String)) {
        if let Some(previous) = self.entries.remove(key) {
            self.order.remove(&previous.last_used);
        }
    }
}

static CANONICAL_MEDIA_PATH_CACHE: OnceLock<Mutex<CanonicalMediaPathCache>> = OnceLock::new();

fn canonical_media_path_cache() -> &'static Mutex<CanonicalMediaPathCache> {
    CANONICAL_MEDIA_PATH_CACHE.get_or_init(|| {
        Mutex::new(CanonicalMediaPathCache::new(
            CANONICAL_MEDIA_PATH_CACHE_CAPACITY,
            CANONICAL_MEDIA_PATH_CACHE_TTL,
        ))
    })
}

#[cfg(unix)]
fn file_identity_from_metadata(metadata: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(unix)]
fn open_file_nofollow(path: &FsPath) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

fn canonical_local_media_path_with_root_blocking(
    root_path: &str,
    relative_path: &str,
) -> Result<(PathBuf, PathBuf), LocalPathError> {
    let relative = FsPath::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(LocalPathError::Forbidden);
    }
    let root = std::fs::canonicalize(root_path).map_err(|_| LocalPathError::Missing)?;
    let path = std::fs::canonicalize(root.join(relative)).map_err(|_| LocalPathError::Missing)?;
    if path == root
        || (!path.starts_with(&root)
            && !crate::application::scanner::symlink::path_is_allowed(&root, &path))
    {
        return Err(LocalPathError::Forbidden);
    }
    Ok((root, path))
}

fn canonical_local_media_path_blocking(
    root_path: &str,
    relative_path: &str,
) -> Result<PathBuf, LocalPathError> {
    canonical_local_media_path_with_root_blocking(root_path, relative_path).map(|(_, path)| path)
}

#[cfg(unix)]
fn prepare_cached_local_media_blocking(
    cached: &CachedCanonicalMediaPath,
    relative_path: &str,
    is_head: bool,
    range_header: Option<&str>,
    if_none_match: Option<&str>,
) -> Option<PreparedMedia> {
    if cached.canonical_file == cached.canonical_root {
        return None;
    }
    if let Some(expected_link) = cached.link_identity {
        let link_meta =
            std::fs::symlink_metadata(cached.canonical_root.join(relative_path)).ok()?;
        if file_identity_from_metadata(&link_meta) != expected_link {
            return None;
        }
    }
    let extension = cached
        .canonical_file
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());

    if is_head || if_none_match.is_some() {
        let metadata = if cached.link_identity.is_none() {
            let meta = std::fs::symlink_metadata(&cached.canonical_file).ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            meta
        } else {
            let meta = std::fs::metadata(&cached.canonical_file).ok()?;
            if !meta.is_file() {
                return None;
            }
            meta
        };
        if file_identity_from_metadata(&metadata) != cached.file_identity {
            return None;
        }
        if let Some(prepared) = prepare_media_from_metadata_blocking(
            &metadata,
            extension.clone(),
            is_head,
            range_header,
            if_none_match,
        ) {
            return Some(prepared);
        }
    }

    let file = if cached.link_identity.is_none() {
        open_file_nofollow(&cached.canonical_file).ok()?
    } else {
        std::fs::File::open(&cached.canonical_file).ok()?
    };
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || file_identity_from_metadata(&metadata) != cached.file_identity {
        return None;
    }
    prepare_media_from_open_file_blocking(file, &metadata, extension, range_header).ok()
}

#[cfg(not(unix))]
fn prepare_cached_local_media_blocking(
    cached: &CachedCanonicalMediaPath,
    _relative_path: &str,
    is_head: bool,
    range_header: Option<&str>,
    if_none_match: Option<&str>,
) -> Option<PreparedMedia> {
    if cached.canonical_file == cached.canonical_root {
        return None;
    }
    let symlink_meta = std::fs::symlink_metadata(&cached.canonical_file).ok()?;
    if !symlink_meta.file_type().is_file() {
        return None;
    }
    prepare_media_path_blocking(&cached.canonical_file, is_head, range_header, if_none_match).ok()
}

fn cache_canonical_local_media_path(
    key: (String, String),
    canonical_root: PathBuf,
    canonical_file: PathBuf,
) {
    #[cfg(unix)]
    let entry = {
        let joined = canonical_root.join(&key.1);
        match std::fs::symlink_metadata(&joined) {
            Ok(link_meta) if canonical_file == joined && link_meta.file_type().is_file() => {
                Some(CachedCanonicalMediaPath {
                    canonical_root,
                    canonical_file,
                    file_identity: file_identity_from_metadata(&link_meta),
                    link_identity: None,
                    cached_at: Instant::now(),
                    last_used: 0,
                })
            }
            Ok(link_meta) => std::fs::metadata(&canonical_file)
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|target_meta| CachedCanonicalMediaPath {
                    canonical_root,
                    canonical_file,
                    file_identity: file_identity_from_metadata(&target_meta),
                    link_identity: Some(file_identity_from_metadata(&link_meta)),
                    cached_at: Instant::now(),
                    last_used: 0,
                }),
            Err(_) => None,
        }
    };
    #[cfg(not(unix))]
    let entry = Some(CachedCanonicalMediaPath {
        canonical_root,
        canonical_file,
        cached_at: Instant::now(),
        last_used: 0,
    });

    if let Some(entry) = entry {
        canonical_media_path_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, entry);
    }
}

const CANONICAL_STRM_PATH_CACHE_CAPACITY: usize = 1_024;
const CANONICAL_STRM_PATH_CACHE_TTL: Duration = Duration::from_secs(30);

type LocalStrmCacheKey = (String, String, String);

#[derive(Clone, Debug)]
struct CachedCanonicalLocalStrmPath {
    canonical_root: PathBuf,
    canonical_strm_file: PathBuf,
    canonical_target_file: PathBuf,
    #[cfg(unix)]
    strm_identity: (u64, u64),
    #[cfg(unix)]
    target_identity: (u64, u64),
    cached_at: Instant,
    last_used: u64,
}

struct CanonicalLocalStrmPathCache {
    capacity: usize,
    ttl: Duration,
    entries: HashMap<LocalStrmCacheKey, CachedCanonicalLocalStrmPath>,
    order: BTreeMap<u64, LocalStrmCacheKey>,
    clock: u64,
}

impl CanonicalLocalStrmPathCache {
    fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            entries: HashMap::new(),
            order: BTreeMap::new(),
            clock: 0,
        }
    }

    fn get(
        &mut self,
        key: &LocalStrmCacheKey,
        now: Instant,
    ) -> Option<CachedCanonicalLocalStrmPath> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|entry| now.saturating_duration_since(entry.cached_at) >= self.ttl);
        if expired {
            self.invalidate(key);
            return None;
        }
        let entry = self.entries.get_mut(key)?;
        self.order.remove(&entry.last_used);
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        self.order.insert(self.clock, key.clone());
        Some(entry.clone())
    }

    fn insert(&mut self, key: LocalStrmCacheKey, mut entry: CachedCanonicalLocalStrmPath) {
        if self.capacity == 0 {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.order.remove(&previous.last_used);
        }
        while self.entries.len() >= self.capacity {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        self.order.insert(self.clock, key.clone());
        self.entries.insert(key, entry);
    }

    fn invalidate(&mut self, key: &LocalStrmCacheKey) {
        if let Some(previous) = self.entries.remove(key) {
            self.order.remove(&previous.last_used);
        }
    }
}

static CANONICAL_LOCAL_STRM_PATH_CACHE: OnceLock<Mutex<CanonicalLocalStrmPathCache>> =
    OnceLock::new();

fn canonical_local_strm_path_cache() -> &'static Mutex<CanonicalLocalStrmPathCache> {
    CANONICAL_LOCAL_STRM_PATH_CACHE.get_or_init(|| {
        Mutex::new(CanonicalLocalStrmPathCache::new(
            CANONICAL_STRM_PATH_CACHE_CAPACITY,
            CANONICAL_STRM_PATH_CACHE_TTL,
        ))
    })
}

fn canonical_local_strm_target_with_parts_blocking(
    root_path: &str,
    strm_relative_path: &str,
    target: &str,
) -> Result<(PathBuf, PathBuf, PathBuf), StrmLocalPathError> {
    let root = std::fs::canonicalize(root_path).map_err(|_| StrmLocalPathError::Missing)?;
    let strm_path = std::fs::canonicalize(root.join(strm_relative_path))
        .map_err(|_| StrmLocalPathError::Missing)?;
    if !strm_path.starts_with(&root) || strm_path == root {
        return Err(StrmLocalPathError::Forbidden);
    }
    let target_path = FsPath::new(target);
    let requested = if target_path.is_absolute() {
        target_path.to_owned()
    } else {
        strm_path
            .parent()
            .unwrap_or(root.as_path())
            .join(target_path)
    };
    let canonical_target =
        std::fs::canonicalize(requested).map_err(|_| StrmLocalPathError::Missing)?;
    Ok((root, strm_path, canonical_target))
}

#[cfg(unix)]
fn prepare_cached_local_strm_media_blocking(
    cached: &CachedCanonicalLocalStrmPath,
    strm_relative_path: &str,
    is_head: bool,
    range_header: Option<&str>,
    if_none_match: Option<&str>,
) -> Option<PreparedMedia> {
    if !cached
        .canonical_strm_file
        .starts_with(&cached.canonical_root)
        || cached.canonical_strm_file == cached.canonical_root
    {
        return None;
    }
    if cached
        .canonical_target_file
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("strm"))
    {
        return None;
    }
    // Verify the .strm path inside canonical_root still points to the same regular file inode
    // without following symlinks; any swap falls back to full 3x canonicalize.
    let joined_strm = cached.canonical_root.join(strm_relative_path);
    if joined_strm != cached.canonical_strm_file {
        return None;
    }
    let strm_file = open_file_nofollow(&cached.canonical_strm_file).ok()?;
    let strm_meta = strm_file.metadata().ok()?;
    if !strm_meta.is_file() || file_identity_from_metadata(&strm_meta) != cached.strm_identity {
        return None;
    }
    drop(strm_file);

    let extension = cached
        .canonical_target_file
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    let target_file = open_file_nofollow(&cached.canonical_target_file).ok()?;
    let target_meta = target_file.metadata().ok()?;
    if !target_meta.is_file() || file_identity_from_metadata(&target_meta) != cached.target_identity
    {
        return None;
    }
    if (is_head || if_none_match.is_some())
        && let Some(prepared) = prepare_media_from_metadata_blocking(
            &target_meta,
            extension.clone(),
            is_head,
            range_header,
            if_none_match,
        )
    {
        return Some(prepared);
    }
    prepare_media_from_open_file_blocking(target_file, &target_meta, extension, range_header).ok()
}

#[cfg(not(unix))]
fn prepare_cached_local_strm_media_blocking(
    _cached: &CachedCanonicalLocalStrmPath,
    _strm_relative_path: &str,
    _is_head: bool,
    _range_header: Option<&str>,
    _if_none_match: Option<&str>,
) -> Option<PreparedMedia> {
    None
}

fn cache_canonical_local_strm_path(
    key: LocalStrmCacheKey,
    canonical_root: PathBuf,
    canonical_strm_file: PathBuf,
    canonical_target_file: PathBuf,
) {
    #[cfg(unix)]
    let entry = {
        let joined_strm = canonical_root.join(&key.1);
        if joined_strm != canonical_strm_file {
            None
        } else {
            match (
                std::fs::symlink_metadata(&canonical_strm_file),
                std::fs::symlink_metadata(&canonical_target_file),
            ) {
                (Ok(strm_meta), Ok(target_meta))
                    if strm_meta.file_type().is_file() && target_meta.file_type().is_file() =>
                {
                    Some(CachedCanonicalLocalStrmPath {
                        canonical_root,
                        canonical_strm_file,
                        canonical_target_file,
                        strm_identity: file_identity_from_metadata(&strm_meta),
                        target_identity: file_identity_from_metadata(&target_meta),
                        cached_at: Instant::now(),
                        last_used: 0,
                    })
                }
                _ => None,
            }
        }
    };
    #[cfg(not(unix))]
    let entry: Option<CachedCanonicalLocalStrmPath> = {
        let _ = (canonical_root, canonical_strm_file, canonical_target_file);
        None
    };

    if let Some(entry) = entry {
        canonical_local_strm_path_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, entry);
    }
}

async fn serve_local_media_file(
    headers: &HeaderMap,
    method: &Method,
    root_path: &str,
    relative_path: &str,
) -> Response {
    let relative = FsPath::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let is_head = method == Method::HEAD;
    let range_header = headers
        .get("range")
        .map(|value| value.to_str().unwrap_or("").to_owned());
    let if_none_match = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let root_path = root_path.to_owned();
    let relative_path = relative_path.to_owned();
    let prepared = tokio::task::spawn_blocking(move || {
        let key = (root_path, relative_path);
        let cached = canonical_media_path_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key, Instant::now());
        if let Some(cached) = cached {
            if let Some(prepared) = prepare_cached_local_media_blocking(
                &cached,
                &key.1,
                is_head,
                range_header.as_deref(),
                if_none_match.as_deref(),
            ) {
                return Ok(prepared);
            }
            canonical_media_path_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .invalidate(&key);
        }

        let (canonical_root, canonical_file) =
            canonical_local_media_path_with_root_blocking(&key.0, &key.1).map_err(|error| {
                match error {
                    LocalPathError::Missing => PreparedMediaError::Missing,
                    LocalPathError::Forbidden => PreparedMediaError::Forbidden,
                }
            })?;
        let prepared = prepare_media_path_blocking(
            &canonical_file,
            is_head,
            range_header.as_deref(),
            if_none_match.as_deref(),
        )?;
        cache_canonical_local_media_path(key, canonical_root, canonical_file);
        Ok(prepared)
    })
    .await;
    media_response_from_prepared(prepared)
}

async fn serve_local_strm_media_file(
    headers: &HeaderMap,
    method: &Method,
    root_path: &str,
    strm_relative_path: &str,
    target: &str,
) -> Response {
    let is_head = method == Method::HEAD;
    let range_header = headers
        .get("range")
        .map(|value| value.to_str().unwrap_or("").to_owned());
    let if_none_match = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let root_path = root_path.to_owned();
    let strm_relative_path = strm_relative_path.to_owned();
    let target = target.to_owned();
    let prepared = tokio::task::spawn_blocking(move || {
        let key = (root_path, strm_relative_path, target);
        let cached = canonical_local_strm_path_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key, Instant::now());
        if let Some(cached) = cached {
            if let Some(prepared) = prepare_cached_local_strm_media_blocking(
                &cached,
                &key.1,
                is_head,
                range_header.as_deref(),
                if_none_match.as_deref(),
            ) {
                return Ok(prepared);
            }
            canonical_local_strm_path_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .invalidate(&key);
        }

        let (canonical_root, canonical_strm, canonical_target) =
            canonical_local_strm_target_with_parts_blocking(&key.0, &key.1, &key.2).map_err(
                |error| match error {
                    StrmLocalPathError::Missing => PreparedMediaError::Missing,
                    StrmLocalPathError::Forbidden => PreparedMediaError::Forbidden,
                },
            )?;
        if canonical_target
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("strm"))
        {
            let metadata =
                std::fs::metadata(&canonical_target).map_err(|_| PreparedMediaError::Missing)?;
            if !metadata.is_file() {
                return Err(PreparedMediaError::Missing);
            }
            return Err(PreparedMediaError::NotImplemented);
        }
        let prepared = prepare_media_path_blocking(
            &canonical_target,
            is_head,
            range_header.as_deref(),
            if_none_match.as_deref(),
        )?;
        cache_canonical_local_strm_path(key, canonical_root, canonical_strm, canonical_target);
        Ok(prepared)
    })
    .await;
    media_response_from_prepared(prepared)
}

pub(in super::super) async fn serve_media_path(
    headers: &HeaderMap,
    method: &Method,
    path: &FsPath,
) -> Response {
    let is_head = method == Method::HEAD;
    let range_header = headers
        .get("range")
        .map(|value| value.to_str().unwrap_or("").to_owned());
    let if_none_match = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let path = path.to_path_buf();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_media_path_blocking(
            &path,
            is_head,
            range_header.as_deref(),
            if_none_match.as_deref(),
        )
    })
    .await;
    media_response_from_prepared(prepared)
}

pub(in super::super) enum LocalPathError {
    Missing,
    Forbidden,
}

pub(in super::super) async fn canonical_local_media_path(
    root_path: &str,
    relative_path: &str,
) -> Result<PathBuf, LocalPathError> {
    let relative = FsPath::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(LocalPathError::Forbidden);
    }
    let root_path = root_path.to_owned();
    let relative_path = relative_path.to_owned();
    tokio::task::spawn_blocking(move || {
        canonical_local_media_path_blocking(&root_path, &relative_path)
    })
    .await
    .unwrap_or(Err(LocalPathError::Missing))
}

pub(in super::super) fn media_etag(size: u64, modified: Option<std::time::SystemTime>) -> String {
    let modified = modified
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map(|value| format!("{}-{}", value.as_secs(), value.subsec_nanos()))
        .unwrap_or_else(|| "unknown".to_owned());
    format!("\"{size:x}-{modified}\"")
}

pub(in super::super) fn media_content_type(extension: Option<&str>) -> &'static str {
    match extension {
        Some("mkv") => "video/x-matroska",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("ts" | "m2ts") => "video/mp2t",
        Some("flv") => "video/x-flv",
        _ => "application/octet-stream",
    }
}

enum PreparedSubtitle {
    NotModified {
        etag: String,
    },
    Head {
        content_type: &'static str,
        content_length: u64,
        etag: String,
    },
    Stream {
        file: std::fs::File,
        content_type: &'static str,
        content_length: u64,
        etag: String,
    },
}

enum PreparedSubtitleError {
    Missing,
    Forbidden,
    TooLarge,
}

async fn serve_external_subtitle_file(
    headers: &HeaderMap,
    method: &Method,
    root_path: &str,
    metadata_dir: Option<&std::path::Path>,
    external_path: &str,
    language: Option<String>,
) -> Response {
    let (base_root, relative_path, reject_symlinks) =
        if crate::application::metadata_paths::is_metadata_managed_path(external_path) {
            let Some(relative) =
                crate::application::metadata_paths::parse_metadata_managed_relative_path(
                    external_path,
                )
            else {
                return StatusCode::FORBIDDEN.into_response();
            };
            let Some(metadata_root) = metadata_dir else {
                return StatusCode::NOT_FOUND.into_response();
            };
            (metadata_root.to_path_buf(), relative.to_path_buf(), true)
        } else {
            let relative = std::path::Path::new(external_path);
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|component| matches!(component, Component::ParentDir))
            {
                return StatusCode::FORBIDDEN.into_response();
            }
            (
                std::path::PathBuf::from(root_path),
                relative.to_path_buf(),
                false,
            )
        };
    let is_head = method == Method::HEAD;
    let if_none_match = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let prepared = tokio::task::spawn_blocking(move || {
        if reject_symlinks
            && std::fs::symlink_metadata(&base_root).is_ok_and(|meta| meta.file_type().is_symlink())
        {
            return Err(PreparedSubtitleError::Forbidden);
        }
        let root = std::fs::canonicalize(&base_root).map_err(|_| PreparedSubtitleError::Missing)?;
        let joined = root.join(&relative_path);
        if reject_symlinks {
            let link_meta =
                std::fs::symlink_metadata(&joined).map_err(|_| PreparedSubtitleError::Missing)?;
            if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
                return Err(PreparedSubtitleError::Forbidden);
            }
        }
        let path = std::fs::canonicalize(&joined).map_err(|_| PreparedSubtitleError::Missing)?;
        if !path.starts_with(&root) || path == root {
            return Err(PreparedSubtitleError::Forbidden);
        }
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase());
        let content_type = match extension.as_deref() {
            Some("vtt") => "text/vtt; charset=utf-8",
            Some("srt" | "ass" | "ssa" | "sub") => "text/plain; charset=utf-8",
            _ => "application/octet-stream",
        };
        if is_head || if_none_match.is_some() {
            let metadata = std::fs::metadata(&path).map_err(|_| PreparedSubtitleError::Missing)?;
            if !metadata.is_file() {
                return Err(PreparedSubtitleError::Missing);
            }
            if metadata.len() > 10 * 1024 * 1024 {
                return Err(PreparedSubtitleError::TooLarge);
            }
            let etag = media_etag(metadata.len(), metadata.modified().ok());
            if if_none_match
                .as_deref()
                .is_some_and(|value| if_none_match_value_matches(value, &etag))
            {
                return Ok(PreparedSubtitle::NotModified { etag });
            }
            if is_head {
                return Ok(PreparedSubtitle::Head {
                    content_type,
                    content_length: metadata.len(),
                    etag,
                });
            }
        }
        let file = std::fs::File::open(&path).map_err(|_| PreparedSubtitleError::Missing)?;
        let metadata = file
            .metadata()
            .map_err(|_| PreparedSubtitleError::Missing)?;
        if !metadata.is_file() {
            return Err(PreparedSubtitleError::Missing);
        }
        if metadata.len() > 10 * 1024 * 1024 {
            return Err(PreparedSubtitleError::TooLarge);
        }
        let etag = media_etag(metadata.len(), metadata.modified().ok());
        Ok(PreparedSubtitle::Stream {
            file,
            content_type,
            content_length: metadata.len(),
            etag,
        })
    })
    .await;

    let prepared = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PreparedSubtitleError::Missing)) => return StatusCode::NOT_FOUND.into_response(),
        Ok(Err(PreparedSubtitleError::Forbidden)) => return StatusCode::FORBIDDEN.into_response(),
        Ok(Err(PreparedSubtitleError::TooLarge)) => {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match prepared {
        PreparedSubtitle::NotModified { etag } => {
            let mut builder = Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header("ETag", etag)
                .header("Cache-Control", "private, max-age=300");
            if let Some(language) = language {
                builder = builder.header("Content-Language", language);
            }
            builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        PreparedSubtitle::Head {
            content_type,
            content_length,
            etag,
        } => {
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", content_type)
                .header("Content-Length", content_length)
                .header("ETag", etag)
                .header("Cache-Control", "private, max-age=300");
            if let Some(language) = language {
                builder = builder.header("Content-Language", language);
            }
            builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        PreparedSubtitle::Stream {
            file,
            content_type,
            content_length,
            etag,
        } => {
            let body = crate::api::buffered_reader_body(
                fs::File::from_std(file).take(content_length),
                content_length,
                crate::api::ASSET_STREAM_BUFFER_BYTES,
            );
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", content_type)
                .header("Content-Length", content_length)
                .header("ETag", etag)
                .header("Cache-Control", "private, max-age=300");
            if let Some(language) = language {
                builder = builder.header("Content-Language", language);
            }
            builder
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

pub(in super::super) async fn serve_subtitle(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    headers: &HeaderMap,
    method: &Method,
    item_id: &str,
    media_source_id: Option<&str>,
    stream_index: i64,
) -> Response {
    let access = state.access();
    match access.can_view_item(principal, item_id).await {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    if stream_index >= crate::application::hexgate_bridges::CLOUD_SUBTITLE_INDEX_BASE {
        let Some(hexgate) = state.hexgate() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let Ok(Some(item)) = state.catalog().find_item(principal, item_id).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let source = media_source_id
            .and_then(|sid| item.media_sources.iter().find(|s| s.id == sid))
            .or_else(|| item.media_sources.iter().find(|s| s.is_default))
            .or_else(|| item.media_sources.first());
        let Some(external_url) = source.and_then(|s| s.external_url.as_deref()) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let payload = match crate::application::hexgate_bridges::fetch_cloud_subtitle_bytes(
            hexgate,
            external_url,
            stream_index,
        )
        .await
        {
            Ok(Some(payload)) => payload,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(error) => {
                tracing::warn!(
                    item_id = %item_id,
                    stream_index,
                    error = %error,
                    "cloud subtitle on-demand fetch failed"
                );
                return StatusCode::BAD_GATEWAY.into_response();
            }
        };
        if if_none_match_matches(headers, &payload.etag) {
            let mut response = Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header("ETag", &payload.etag)
                .header("Cache-Control", "private, max-age=300");
            if let Some(language) = payload.language {
                response = response.header("Content-Language", language);
            }
            return response
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        let mut response = Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", payload.content_type)
            .header("Content-Length", payload.bytes.len())
            .header("ETag", &payload.etag)
            .header("Cache-Control", "private, max-age=300");
        if let Some(language) = payload.language {
            response = response.header("Content-Language", language);
        }
        let body = if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(Bytes::from_owner(payload.bytes))
        };
        return response
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let subtitle = match state
        .catalog()
        .find_external_subtitle(item_id, media_source_id, stream_index)
        .await
    {
        Ok(Some(subtitle)) => subtitle,
        Ok(None) => {
            let Some(stream) = (match state
                .catalog()
                .find_subtitle_stream_by_index(item_id, media_source_id, stream_index)
                .await
            {
                Ok(stream) => stream,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if stream.is_external {
                return StatusCode::NOT_FOUND.into_response();
            }
            let service = state.embedded_subtitle();
            if method == Method::HEAD {
                let Some(content_type) = embedded_subtitle_content_type(stream.codec.as_deref())
                else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", content_type)
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            let language = stream.language.clone();
            let result = match service.extract(&stream).await {
                Ok(result) => result,
                Err(error) => return embedded_subtitle_error(error),
            };
            if if_none_match_matches(headers, &result.etag) {
                let mut response = Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header("ETag", &result.etag)
                    .header("Cache-Control", "private, max-age=300");
                if let Some(language) = language {
                    response = response.header("Content-Language", language);
                }
                return response
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            let mut response = Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", result.content_type)
                .header("Content-Length", result.bytes.len())
                .header("ETag", &result.etag)
                .header("Cache-Control", "private, max-age=300");
            if let Some(language) = language {
                response = response.header("Content-Language", language);
            }
            return response
                .body(Body::from(Bytes::from_owner(result.bytes)))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    serve_external_subtitle_file(
        headers,
        method,
        &subtitle.root_path,
        state.metadata_dir.as_deref(),
        &subtitle.external_path,
        subtitle.language,
    )
    .await
}

fn embedded_subtitle_content_type(codec: Option<&str>) -> Option<&'static str> {
    match codec.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("srt" | "subrip") => Some("text/plain; charset=utf-8"),
        Some("ass" | "ssa") => Some("text/x-ass; charset=utf-8"),
        _ => None,
    }
}

fn embedded_subtitle_error(
    error: crate::application::embedded_subtitle::EmbeddedSubtitleError,
) -> Response {
    use crate::application::embedded_subtitle::EmbeddedSubtitleError;

    let status = match error {
        EmbeddedSubtitleError::InvalidSource
        | EmbeddedSubtitleError::UnsupportedFormat
        | EmbeddedSubtitleError::Missing => StatusCode::NOT_FOUND,
        EmbeddedSubtitleError::Forbidden => StatusCode::FORBIDDEN,
        EmbeddedSubtitleError::Limit => StatusCode::PAYLOAD_TOO_LARGE,
        EmbeddedSubtitleError::Timeout
        | EmbeddedSubtitleError::Spawn
        | EmbeddedSubtitleError::Io
        | EmbeddedSubtitleError::ProcessFailed => StatusCode::SERVICE_UNAVAILABLE,
    };
    status.into_response()
}

#[cfg(test)]
mod streaming_tests {
    use axum::{
        body::to_bytes,
        http::{HeaderMap, HeaderValue, Method, StatusCode},
    };

    use super::{serve_external_subtitle_file, serve_local_media_file, serve_media_path};

    #[tokio::test]
    async fn serve_media_path_handles_full_range_head_not_modified_and_invalid_range()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let media = directory.path().join("sample.mp4");
        let payload = b"0123456789abcdef";
        std::fs::write(&media, payload)?;

        // Full GET (start == 0, no seek).
        let full = serve_media_path(&HeaderMap::new(), &Method::GET, &media).await;
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.headers()["accept-ranges"], "bytes");
        assert_eq!(full.headers()["content-type"], "video/mp4");
        assert_eq!(full.headers()["content-length"], "16");
        let etag = full.headers()["etag"].to_str()?.to_owned();
        let full_body = to_bytes(full.into_body(), usize::MAX).await?;
        assert_eq!(full_body.as_ref(), payload.as_slice());

        // Partial GET with start > 0.
        let mut range_headers = HeaderMap::new();
        range_headers.insert("range", HeaderValue::from_static("bytes=4-9"));
        let partial = serve_media_path(&range_headers, &Method::GET, &media).await;
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(partial.headers()["content-range"], "bytes 4-9/16");
        assert_eq!(partial.headers()["content-length"], "6");
        let partial_body = to_bytes(partial.into_body(), usize::MAX).await?;
        assert_eq!(partial_body.as_ref(), b"456789".as_slice());

        // HEAD returns metadata without body.
        let head = serve_media_path(&HeaderMap::new(), &Method::HEAD, &media).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()["content-length"], "16");
        assert_eq!(head.headers()["etag"], etag.as_str());
        assert!(to_bytes(head.into_body(), usize::MAX).await?.is_empty());

        // If-None-Match short-circuits with 304 without opening body.
        let mut inm_headers = HeaderMap::new();
        inm_headers.insert("if-none-match", HeaderValue::from_str(&etag)?);
        let not_modified = serve_media_path(&inm_headers, &Method::GET, &media).await;
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(not_modified.headers()["etag"], etag.as_str());
        assert!(
            to_bytes(not_modified.into_body(), usize::MAX)
                .await?
                .is_empty()
        );

        // Unsatisfiable range returns 416.
        let mut bad_range = HeaderMap::new();
        bad_range.insert("range", HeaderValue::from_static("bytes=100-200"));
        let unsatisfiable = serve_media_path(&bad_range, &Method::GET, &media).await;
        assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(unsatisfiable.headers()["content-range"], "bytes */16");
        assert_eq!(unsatisfiable.headers()["content-length"], "0");
        Ok(())
    }

    #[tokio::test]
    async fn serve_local_media_file_enforces_root_confinement_and_streams_valid_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("library");
        let outside = directory.path().join("outside");
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir_all(&outside)?;
        std::fs::write(root.join("movie.mkv"), b"inside-root")?;
        std::fs::write(outside.join("secret.mkv"), b"outside-root")?;
        let root_str = root.to_string_lossy().into_owned();

        let traversal = serve_local_media_file(
            &HeaderMap::new(),
            &Method::GET,
            &root_str,
            "../outside/secret.mkv",
        )
        .await;
        assert_eq!(traversal.status(), StatusCode::FORBIDDEN);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.mkv"), root.join("escape.mkv"))?;
            let symlink_escape =
                serve_local_media_file(&HeaderMap::new(), &Method::GET, &root_str, "escape.mkv")
                    .await;
            assert_eq!(symlink_escape.status(), StatusCode::FORBIDDEN);
        }

        let allowed =
            serve_local_media_file(&HeaderMap::new(), &Method::GET, &root_str, "movie.mkv").await;
        assert_eq!(allowed.status(), StatusCode::OK);
        assert_eq!(allowed.headers()["content-type"], "video/x-matroska");
        let body = to_bytes(allowed.into_body(), usize::MAX).await?;
        assert_eq!(body.as_ref(), b"inside-root".as_slice());

        // Subsequent Range chunks reuse the cached canonical path.
        let mut range_headers = HeaderMap::new();
        range_headers.insert("range", HeaderValue::from_static("bytes=0-5"));
        let partial =
            serve_local_media_file(&range_headers, &Method::GET, &root_str, "movie.mkv").await;
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            to_bytes(partial.into_body(), usize::MAX).await?.as_ref(),
            b"inside".as_slice()
        );

        // Replacing a cached file with a symlink outside the root must invalidate the cache and
        // fail closed with 403 for both HEAD and GET.
        #[cfg(unix)]
        {
            std::fs::remove_file(root.join("movie.mkv"))?;
            std::os::unix::fs::symlink(outside.join("secret.mkv"), root.join("movie.mkv"))?;
            let escaped_head =
                serve_local_media_file(&HeaderMap::new(), &Method::HEAD, &root_str, "movie.mkv")
                    .await;
            assert_eq!(escaped_head.status(), StatusCode::FORBIDDEN);
            let escaped_get =
                serve_local_media_file(&HeaderMap::new(), &Method::GET, &root_str, "movie.mkv")
                    .await;
            assert_eq!(escaped_get.status(), StatusCode::FORBIDDEN);
        }

        // Deleting a cached file must invalidate the cache and return 404.
        std::fs::write(root.join("transient.mkv"), b"gone-soon")?;
        let first_transient =
            serve_local_media_file(&HeaderMap::new(), &Method::GET, &root_str, "transient.mkv")
                .await;
        assert_eq!(first_transient.status(), StatusCode::OK);
        std::fs::remove_file(root.join("transient.mkv"))?;
        let missing_transient =
            serve_local_media_file(&HeaderMap::new(), &Method::GET, &root_str, "transient.mkv")
                .await;
        assert_eq!(missing_transient.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[test]
    fn canonical_media_path_cache_enforces_lru_capacity_and_ttl() {
        use std::path::PathBuf;
        use std::time::{Duration, Instant};

        use super::{CachedCanonicalMediaPath, CanonicalMediaPathCache};

        let now = Instant::now();
        let make_entry = |name: &str, cached_at: Instant| CachedCanonicalMediaPath {
            canonical_root: PathBuf::from("/root"),
            canonical_file: PathBuf::from(format!("/root/{name}")),
            #[cfg(unix)]
            file_identity: (1, 1),
            #[cfg(unix)]
            link_identity: None,
            cached_at,
            last_used: 0,
        };

        let mut cache = CanonicalMediaPathCache::new(2, Duration::from_secs(30));
        let k1 = ("/root".to_owned(), "a.mkv".to_owned());
        let k2 = ("/root".to_owned(), "b.mkv".to_owned());
        let k3 = ("/root".to_owned(), "c.mkv".to_owned());

        cache.insert(k1.clone(), make_entry("a.mkv", now));
        cache.insert(k2.clone(), make_entry("b.mkv", now));
        // Touch k1 so k2 becomes least recently used.
        assert!(cache.get(&k1, now + Duration::from_secs(5)).is_some());
        cache.insert(
            k3.clone(),
            make_entry("c.mkv", now + Duration::from_secs(5)),
        );

        assert!(cache.get(&k1, now + Duration::from_secs(10)).is_some());
        assert!(cache.get(&k2, now + Duration::from_secs(10)).is_none());
        assert!(cache.get(&k3, now + Duration::from_secs(10)).is_some());

        // Entries expire once TTL has elapsed.
        assert!(cache.get(&k1, now + Duration::from_secs(30)).is_none());
    }

    #[tokio::test]
    async fn serve_external_subtitle_file_handles_get_head_304_and_traversal()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("subs");
        std::fs::create_dir_all(&root)?;
        let content = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n";
        std::fs::write(root.join("movie.vtt"), content)?;
        let root_str = root.to_string_lossy().into_owned();

        let traversal = serve_external_subtitle_file(
            &HeaderMap::new(),
            &Method::GET,
            &root_str,
            None,
            "../escape.vtt",
            None,
        )
        .await;
        assert_eq!(traversal.status(), StatusCode::FORBIDDEN);

        let full = serve_external_subtitle_file(
            &HeaderMap::new(),
            &Method::GET,
            &root_str,
            None,
            "movie.vtt",
            Some("eng".to_owned()),
        )
        .await;
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.headers()["content-type"], "text/vtt; charset=utf-8");
        assert_eq!(full.headers()["content-language"], "eng");
        assert_eq!(full.headers()["cache-control"], "private, max-age=300");
        let etag = full.headers()["etag"].to_str()?.to_owned();
        assert_eq!(
            to_bytes(full.into_body(), usize::MAX).await?.as_ref(),
            content.as_slice()
        );

        let head = serve_external_subtitle_file(
            &HeaderMap::new(),
            &Method::HEAD,
            &root_str,
            None,
            "movie.vtt",
            None,
        )
        .await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()["content-length"],
            content.len().to_string().as_str()
        );
        assert!(to_bytes(head.into_body(), usize::MAX).await?.is_empty());

        let mut inm = HeaderMap::new();
        inm.insert("if-none-match", HeaderValue::from_str(&etag)?);
        let not_modified = serve_external_subtitle_file(
            &inm,
            &Method::GET,
            &root_str,
            None,
            "movie.vtt",
            Some("eng".to_owned()),
        )
        .await;
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(not_modified.headers()["etag"], etag.as_str());
        assert!(
            to_bytes(not_modified.into_body(), usize::MAX)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn serve_external_subtitle_file_serves_metadata_managed_subtitles_and_rejects_escape()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let media_root = directory.path().join("media");
        let metadata_root = directory.path().join("custom-metadata");
        std::fs::create_dir_all(&media_root)?;
        let (abs_path, logical_path) =
            crate::application::metadata_paths::metadata_managed_subtitle_path(
                &metadata_root,
                "item-1",
                "src-1",
                "zh-CN",
                "srt",
                false,
            )?;
        std::fs::create_dir_all(abs_path.parent().expect("subtitle parent"))?;
        let content = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";
        std::fs::write(&abs_path, content)?;
        let media_root_str = media_root.to_string_lossy().into_owned();

        let escape = serve_external_subtitle_file(
            &HeaderMap::new(),
            &Method::GET,
            &media_root_str,
            Some(&metadata_root),
            "lux-metadata:../escape.srt",
            None,
        )
        .await;
        assert_eq!(escape.status(), StatusCode::FORBIDDEN);

        let full = serve_external_subtitle_file(
            &HeaderMap::new(),
            &Method::GET,
            &media_root_str,
            Some(&metadata_root),
            &logical_path,
            Some("zh-CN".to_owned()),
        )
        .await;
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.headers()["content-type"], "text/plain; charset=utf-8");
        assert_eq!(full.headers()["content-language"], "zh-CN");
        assert_eq!(
            to_bytes(full.into_body(), usize::MAX).await?.as_ref(),
            content.as_slice()
        );
        Ok(())
    }
}
