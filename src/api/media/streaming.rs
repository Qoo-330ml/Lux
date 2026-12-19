use super::*;

pub(in super::super) async fn lux_subtitle(
    headers: HeaderMap,
    method: Method,
    Path((item_id, stream_index)): Path<(String, String)>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let Ok(stream_index) = stream_index.parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    serve_subtitle(
        &state,
        AccessPrincipal::new(user.id, user.is_admin),
        &method,
        &item_id,
        query.source_id.as_deref(),
        stream_index,
    )
    .await
}

pub(in super::super) async fn lux_danmaku_info(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = ensure_lux_item_visible(&state, &headers, &user, &item_id).await {
        return *response;
    }
    let service = state.danmaku();
    match service
        .has_for_playback(
            &item_id,
            query.source_id.as_deref(),
            DanmakuSidecarScope::RegisteredTrack,
        )
        .await
    {
        Ok(true) => Json(danmaku_info_json(
            query.source_id.as_deref(),
            &lux_danmaku_raw_url(&item_id, query.source_id.as_deref()),
        ))
        .into_response(),
        Ok(false) => lux_danmaku_not_found(&headers),
        Err(_) => lux_danmaku_unavailable(&headers),
    }
}

pub(in super::super) async fn lux_danmaku_raw(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = ensure_lux_item_visible(&state, &headers, &user, &item_id).await {
        return *response;
    }
    let service = state.danmaku();
    match service
        .open_for_playback(
            &item_id,
            query.source_id.as_deref(),
            DanmakuSidecarScope::RegisteredTrack,
        )
        .await
    {
        Ok(Some(stream)) => Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/xml; charset=utf-8")
            .header("Content-Length", stream.content_length)
            .header("Cache-Control", "private, no-cache")
            .body(crate::api::buffered_reader_body(
                tokio::io::AsyncReadExt::take(stream.file, stream.content_length),
                stream.content_length,
                crate::api::ASSET_STREAM_BUFFER_BYTES,
            ))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Ok(None) => lux_danmaku_not_found(&headers),
        Err(_) => lux_danmaku_unavailable(&headers),
    }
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
    headers: HeaderMap,
    method: Method,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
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

pub(in super::super) async fn lux_download(
    headers: HeaderMap,
    method: Method,
    Path(item_id): Path<String>,
    Query(query): Query<LuxStreamQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let access = state.access();
    let source = match access
        .authorized_playback_source(
            AccessPrincipal::new(user.id, user.is_admin),
            &item_id,
            query.source_id.as_deref(),
        )
        .await
    {
        Ok(Some(source)) => source,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if !user.can_download {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(response) = strm_download_redirect(&state, &source).await {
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
    let Ok(stream_index) = stream_index.parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let item_id = emby_internal_id(&item_id);
    let media_source_id = emby_internal_source_id(&media_source_id);
    serve_subtitle(
        &state,
        principal,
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
    let Ok(stream_index) = stream_index.parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let item_id = emby_internal_id(&item_id);
    serve_subtitle(&state, principal, &method, &item_id, None, stream_index).await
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
        match service
            .authorize_emby_direct_playback_ticket_with_ip(
                &ticket_user_id,
                play_session_id,
                expires_at,
                legacy_ticket,
                client_ip,
            )
            .await
        {
            Ok(()) => {}
            Err(crate::application::playback::session::WebPlaybackSessionError::NotFound) => {
                return Err(StatusCode::UNAUTHORIZED);
            }
            Err(
                crate::application::playback::session::WebPlaybackSessionError::Expired
                | crate::application::playback::session::WebPlaybackSessionError::NotActive,
            ) => return Err(StatusCode::GONE),
            Err(
                crate::application::playback::session::WebPlaybackSessionError::AccessRulesUnavailable
                | crate::application::playback::session::WebPlaybackSessionError::Storage(_),
            ) => return Err(StatusCode::SERVICE_UNAVAILABLE),
            Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
        }
        return Ok(AccessPrincipal::new(user_id, is_admin));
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
    if let Some(response) = strm_download_redirect(&state, &source).await {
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
) -> Option<Response> {
    if source.source_kind != "STRM_URL" {
        return None;
    }
    let Some(external_url) = source.external_url.as_deref() else {
        return Some(StatusCode::NOT_FOUND.into_response());
    };
    match classify_strm_target(external_url).kind {
        StrmTargetKind::Url => Some(redirect_emby_strm_playback(external_url)),
        StrmTargetKind::Smb | StrmTargetKind::Ftp => Some(
            match state.plugins().resolve_strm_target(external_url).await {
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
        match classify_strm_target(&external_url).kind {
            StrmTargetKind::Url => {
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
                let path = match canonical_local_strm_target(
                    &source.root_path,
                    &source.relative_path,
                    &external_url,
                )
                .await
                {
                    Ok(path) => path,
                    Err(StrmLocalPathError::Missing) => {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    Err(StrmLocalPathError::Forbidden) => {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                };
                if path
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("strm"))
                {
                    return StatusCode::NOT_IMPLEMENTED.into_response();
                }
                let response = serve_media_path(headers, method, &path).await;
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
            StrmTargetKind::Smb | StrmTargetKind::Ftp => {}
            StrmTargetKind::Empty | StrmTargetKind::Unsupported => {
                return StatusCode::NOT_IMPLEMENTED.into_response();
            }
        }
        let plugins = state.plugins();
        let location = match plugins.resolve_strm_target(&external_url).await {
            Ok(Some(url)) => url,
            Ok(None) => return StatusCode::NOT_IMPLEMENTED.into_response(),
            Err(PluginServiceError::InvalidResponse) => {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        let response = redirect_strm_playback(&location);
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
    let path = match canonical_local_media_path(&source.root_path, &source.relative_path).await {
        Ok(path) => path,
        Err(LocalPathError::Missing) => return StatusCode::NOT_FOUND.into_response(),
        Err(LocalPathError::Forbidden) => return StatusCode::FORBIDDEN.into_response(),
    };
    let response = serve_media_path(headers, method, &path).await;
    admit_emby_media_response(
        headers,
        state,
        principal,
        method,
        request.play_session_id,
        response,
        playback_probe_source,
    )
    .await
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

pub(in super::super) async fn serve_media_path(
    headers: &HeaderMap,
    method: &Method,
    path: &FsPath,
) -> Response {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    let metadata = match fs::metadata(&path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let size = metadata.len();
    let modified = metadata.modified().ok();
    let etag = media_etag(size, modified);
    let last_modified = modified.and_then(|value| {
        value
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|_| httpdate::fmt_http_date(value))
    });
    let range = match parse_single_range(
        headers
            .get("range")
            .map(|value| value.to_str().unwrap_or("")),
        size,
    ) {
        Ok(range) => range,
        // An unparseable Range header must be ignored (RFC 9113 §14.2 sends the full body);
        // only a syntactically valid but unsatisfiable range earns a 416.
        Err(RangeError::Invalid) => ByteRange::Full,
        Err(RangeError::Unsatisfiable) => {
            let mut response = Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("Accept-Ranges", "bytes")
                .header("Content-Range", format!("bytes */{size}"))
                .header("Content-Length", 0)
                .header("ETag", &etag)
                .header("Content-Type", media_content_type(extension.as_deref()));
            if let Some(last_modified) = &last_modified {
                response = response.header("Last-Modified", last_modified);
            }
            return response
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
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
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let Ok(mut file) = fs::File::open(&path).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if file.seek(SeekFrom::Start(start)).await.is_err() {
            return StatusCode::NOT_FOUND.into_response();
        }
        crate::api::buffered_reader_body(
            file.take(length),
            length,
            crate::api::MEDIA_STREAM_BUFFER_BYTES,
        )
    };
    let mut response = Response::builder()
        .status(status)
        .header("Accept-Ranges", "bytes")
        .header("Content-Length", length)
        .header("Content-Type", media_content_type(extension.as_deref()))
        .header("ETag", &etag);
    if let Some(content_range) = content_range {
        response = response.header("Content-Range", content_range);
    }
    if let Some(last_modified) = &last_modified {
        response = response.header("Last-Modified", last_modified);
    }
    response
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
    let root = fs::canonicalize(root_path)
        .await
        .map_err(|_| LocalPathError::Missing)?;
    let path = fs::canonicalize(root.join(relative))
        .await
        .map_err(|_| LocalPathError::Missing)?;
    if path == root
        || (!path.starts_with(&root)
            && !crate::application::scanner::symlink::path_is_allowed(&root, &path))
    {
        return Err(LocalPathError::Forbidden);
    }
    Ok(path)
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

pub(in super::super) async fn serve_subtitle(
    state: &ReadyAppState,
    principal: AccessPrincipal,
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
    let subtitle = match state
        .catalog()
        .find_external_subtitle(item_id, media_source_id, stream_index)
        .await
    {
        Ok(Some(subtitle)) => subtitle,
        Ok(None) => {
            let streams = match state
                .catalog()
                .list_subtitle_streams(item_id, media_source_id, 0, 500)
                .await
            {
                Ok(streams) => streams,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            let Some(stream) = streams
                .into_iter()
                .find(|stream| stream.stream_index == stream_index)
            else {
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
            let mut response = Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", result.content_type)
                .header("Content-Length", result.bytes.len());
            if let Some(language) = language {
                response = response.header("Content-Language", language);
            }
            return response
                .body(Body::from(result.bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let relative = std::path::Path::new(&subtitle.external_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let root = match tokio::fs::canonicalize(&subtitle.root_path).await {
        Ok(root) => root,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let path = root.join(relative);
    let path = match tokio::fs::canonicalize(&path).await {
        Ok(path) => path,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    if !path.starts_with(&root) || path == root {
        return StatusCode::FORBIDDEN.into_response();
    }
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    if metadata.len() > 10 * 1024 * 1024 {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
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
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let Ok(file) = tokio::fs::File::open(&path).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        crate::api::buffered_reader_body(
            file,
            metadata.len(),
            crate::api::ASSET_STREAM_BUFFER_BYTES,
        )
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Content-Length", metadata.len());
    if let Some(language) = subtitle.language {
        builder = builder.header("Content-Language", language);
    }
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
