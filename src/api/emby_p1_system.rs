use super::*;
use axum::http::header::CONTENT_LENGTH;

const EMBY_BITRATE_TEST_DEFAULT_BYTES: i64 = 500_000;
const EMBY_BITRATE_TEST_MAX_BYTES: i64 = 10_000_000;

#[derive(Deserialize, Default)]
pub(super) struct EmbyBitrateTestQuery {
    #[serde(flatten)]
    auth: EmbyTokenQuery,
    #[serde(
        rename = "Size",
        alias = "size",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    size: Option<i64>,
}

/// `GET` / `HEAD /Playback/BitrateTest`: streams bounded synthetic bytes so clients can estimate
/// available bandwidth for automatic bitrate selection without touching disk or allocating a large
/// response buffer.
pub(super) async fn emby_bitrate_test(
    headers: HeaderMap,
    method: Method,
    Query(query): Query<EmbyBitrateTestQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) =
        require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await
    {
        return status.into_response();
    }
    let size = match query.size {
        None => EMBY_BITRATE_TEST_DEFAULT_BYTES,
        Some(value) if (1..=EMBY_BITRATE_TEST_MAX_BYTES).contains(&value) => value,
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let size_u64 = size as u64;
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        crate::api::buffered_reader_body(
            tokio::io::repeat(0x55u8).take(size_u64),
            size_u64,
            crate::api::ASSET_STREAM_BUFFER_BYTES,
        )
    };
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(length) = HeaderValue::from_str(&size_u64.to_string()) {
        response.headers_mut().insert(CONTENT_LENGTH, length);
    }
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn is_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// `GET /System/Endpoint`: reports whether the caller's resolved client address (via Lux's
/// trusted-proxy access-IP resolver) is loopback (`IsLocal`) or private/LAN (`IsInNetwork`).
pub(super) async fn emby_system_endpoint(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) = require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    let (is_local, is_in_network) = match request_access_ip(&headers, &state).await {
        Ok(Some(ip)) => (
            is_loopback_ip(ip),
            crate::network::is_private_or_loopback(ip),
        ),
        Ok(None) => (false, false),
        Err(http_middleware::AccessIpResolutionError::TrustedProxySettingsUnavailable) => {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Err(_) => (false, false),
    };
    Json(json!({
        "IsLocal": is_local,
        "IsInNetwork": is_in_network,
    }))
    .into_response()
}

/// `GET /Branding/Configuration`: public branding metadata queried by Emby login screens.
pub(super) async fn emby_branding_configuration() -> Response {
    let mut response = Json(json!({
        "LoginDisclaimer": "",
        "CustomCss": "",
        "SplashscreenEnabled": false,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// `GET /Branding/Css` and `/Branding/Css.css`: empty custom stylesheet to avoid 404 noise.
pub(super) async fn emby_branding_css() -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

const EMBY_DEVICES_DEFAULT_LIMIT: i64 = 100;
const EMBY_DEVICES_MAX_LIMIT: i64 = 200;
const EMBY_SESSION_MESSAGE_MAX_HEADER_CHARS: usize = 256;
const EMBY_SESSION_MESSAGE_MAX_TEXT_CHARS: usize = 4_096;
const EMBY_SESSION_MESSAGE_MAX_TIMEOUT_MS: i64 = 600_000;

#[derive(Deserialize, Default)]
pub(super) struct EmbyDevicesQuery {
    #[serde(flatten)]
    auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", default)]
    user_id: Option<String>,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    limit: Option<i64>,
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyDeviceIdQuery {
    #[serde(flatten)]
    auth: EmbyTokenQuery,
    #[serde(rename = "Id", alias = "id", default)]
    id: Option<String>,
}

fn emby_device_info_json(device: &crate::storage::StoredAdminDevice) -> Value {
    let name = device
        .device_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(device.client_name.as_str());
    let mut object = serde_json::Map::from_iter([
        ("Name".to_owned(), json!(name)),
        ("Id".to_owned(), json!(device.device_id)),
        ("ReportedDeviceId".to_owned(), json!(device.device_id)),
        ("LastUserName".to_owned(), json!(device.user_display_name)),
        ("AppName".to_owned(), json!(device.client_name)),
        (
            "AppVersion".to_owned(),
            json!(device.client_version.as_deref().unwrap_or_default()),
        ),
        ("LastUserId".to_owned(), json!(device.user_id)),
        ("Capabilities".to_owned(), json!({})),
    ]);
    if let Some(date_last_activity) = emby_timestamp(device.last_seen_at) {
        object.insert("DateLastActivity".to_owned(), json!(date_last_activity));
    }
    Value::Object(object)
}

/// `GET /Devices`: server-wide observed device inventory (admin-only).
pub(super) async fn emby_devices(
    headers: HeaderMap,
    Query(query): Query<EmbyDevicesQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let offset = match query.start_index {
        None => 0,
        Some(value) if value >= 0 => value,
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let limit = match query.limit {
        None => EMBY_DEVICES_DEFAULT_LIMIT,
        Some(value) if value > 0 => value.min(EMBY_DEVICES_MAX_LIMIT),
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let user_id_filter = query
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (devices, total_count) = match state
        .user_store()
        .list_admin_devices_page(user_id_filter, offset, limit)
        .await
    {
        Ok(page) => page,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let items: Vec<Value> = devices.iter().map(emby_device_info_json).collect();
    Json(json!({
        "Items": items,
        "TotalRecordCount": total_count,
    }))
    .into_response()
}

/// `GET /Devices/Info`: single device summary by `Id` (admin-only).
pub(super) async fn emby_device_info(
    headers: HeaderMap,
    Query(query): Query<EmbyDeviceIdQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(device_id) = query
        .id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match state.user_store().find_admin_device_by_id(device_id).await {
        Ok(Some(device)) => Json(emby_device_info_json(&device)).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// `DELETE /Devices` and `POST /Devices/Delete`: removes a device record and revokes all active
/// Emby access tokens and web sessions associated with that `device_id` (admin-only).
pub(super) async fn emby_delete_device(
    headers: HeaderMap,
    Query(query): Query<EmbyDeviceIdQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(device_id) = query
        .id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match state
        .user_store()
        .delete_device_and_revoke_tokens(device_id)
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct EmbySessionMessageQuery {
    #[serde(flatten)]
    auth: EmbyTokenQuery,
    #[serde(rename = "Header", alias = "header", default)]
    header: Option<String>,
    #[serde(rename = "Text", alias = "text", default)]
    text: Option<String>,
    #[serde(
        rename = "TimeoutMs",
        alias = "timeoutMs",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    timeout_ms: Option<i64>,
}

#[derive(Deserialize, Default)]
struct EmbySessionMessageBody {
    #[serde(rename = "Header", alias = "header", default)]
    header: Option<String>,
    #[serde(rename = "Text", alias = "text", default)]
    text: Option<String>,
    #[serde(rename = "TimeoutMs", alias = "timeoutMs", default)]
    timeout_ms: Option<i64>,
}

/// `POST /Sessions/{session_id}/Message`: delivers an Emby `DisplayMessage` general command to
/// matching active `/embywebsocket` session(s) (admin-only).
pub(super) async fn emby_session_message(
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(query): Query<EmbySessionMessageQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let parsed_body = if body.iter().all(u8::is_ascii_whitespace) {
        EmbySessionMessageBody::default()
    } else {
        match serde_json::from_slice::<EmbySessionMessageBody>(&body) {
            Ok(parsed) => parsed,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
    };
    let header = parsed_body.header.or(query.header).unwrap_or_default();
    let header = header.trim();
    let text = parsed_body.text.or(query.text).unwrap_or_default();
    let text = text.trim();
    let timeout_ms = parsed_body.timeout_ms.or(query.timeout_ms);
    if text.is_empty()
        || header.chars().count() > EMBY_SESSION_MESSAGE_MAX_HEADER_CHARS
        || text.chars().count() > EMBY_SESSION_MESSAGE_MAX_TEXT_CHARS
        || timeout_ms.is_some_and(|ms| !(0..=EMBY_SESSION_MESSAGE_MAX_TIMEOUT_MS).contains(&ms))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let sessions = match state.playback_progress().list_sessions(None, None).await {
        Ok(sessions) => sessions,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let (target_user_id, target_device_id) = if let Some(matched) = sessions.iter().find(|s| {
        s.id == session_id || s.play_session_id == session_id || s.device_id == session_id
    }) {
        (
            Some(matched.user_id.clone()),
            (!matched.device_id.is_empty() && matched.device_id != "unknown")
                .then(|| matched.device_id.clone()),
        )
    } else {
        (None, Some(session_id.to_owned()))
    };

    let mut arguments = serde_json::Map::from_iter([
        ("Header".to_owned(), json!(header)),
        ("Text".to_owned(), json!(text)),
    ]);
    if let Some(timeout_ms) = timeout_ms {
        arguments.insert("TimeoutMs".to_owned(), json!(timeout_ms.to_string()));
    }
    let frame = json!({
        "MessageType": "GeneralCommand",
        "Data": {
            "Name": "DisplayMessage",
            "Arguments": Value::Object(arguments),
        }
    })
    .to_string();
    let _delivered = deliver_emby_session_message(
        &state.server_id,
        target_user_id.as_deref(),
        target_device_id.as_deref(),
        &frame,
    );
    StatusCode::NO_CONTENT.into_response()
}
