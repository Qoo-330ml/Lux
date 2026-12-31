use super::super::users::lux_user_token_from_headers;
use super::*;

pub(in super::super) async fn lux_get_playback(
    WebUser(user): WebUser,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    if let Some(vid) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id)
    {
        let is_favorite = state
            .virtual_catalog()
            .is_virtual_item_favorite(principal, vid)
            .await
            .ok_or(StatusCode::NOT_FOUND)?;
        return Ok(Json(json!({
            "itemId": item_id,
            "positionTicks": 0,
            "isPlayed": false,
            "isFavorite": is_favorite,
            "playCount": 0,
            "state": Value::Null,
            "isPaused": false,
            "lastEventAt": Value::Null,
        })));
    }
    if !state
        .access()
        .can_view_item(principal, &item_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let database = state.database();
    let user_id = user.id.to_string();
    let (user_state, active_session) = tokio::try_join!(
        database.find_user_item_state(&user_id, &item_id),
        database.find_active_playback_session(&user_id, &item_id),
    )
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "itemId": item_id,
        "positionTicks": user_state.as_ref().map(|value| value.position_ticks).unwrap_or_default(),
        "isPlayed": user_state.as_ref().map(|value| value.is_played).unwrap_or(false),
        "isFavorite": user_state.as_ref().map(|value| value.is_favorite).unwrap_or(false),
        "playCount": user_state.as_ref().map(|value| value.play_count).unwrap_or_default(),
        "state": active_session.as_ref().map(|value| value.state.as_str()),
        "isPaused": active_session.as_ref().map(|value| value.is_paused).unwrap_or(false),
        "lastEventAt": active_session.as_ref().map(|value| value.last_event_at),
    })))
}

pub(in super::super) async fn lux_list_playback_history(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let events = state
        .emby_migration()
        .list_playback_history(&user.id.to_string(), offset, limit)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "events": events,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct WebPlaybackCapabilitiesRequest {
    #[serde(default)]
    direct_play: bool,
    #[serde(default)]
    hls: bool,
    #[serde(default)]
    video_copy_to_fmp4: bool,
    #[serde(default)]
    audio_copy_to_fmp4: bool,
    #[serde(default)]
    hardware_transcode: bool,
    #[serde(default)]
    software_transcode: bool,
}

impl From<WebPlaybackCapabilitiesRequest> for PlaybackCapabilities {
    fn from(value: WebPlaybackCapabilitiesRequest) -> Self {
        Self {
            direct_play: value.direct_play,
            hls: value.hls,
            video_copy_to_fmp4: value.video_copy_to_fmp4,
            audio_copy_to_fmp4: value.audio_copy_to_fmp4,
            hardware_transcode: value.hardware_transcode,
            software_transcode: value.software_transcode,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct WebPlaybackSessionRequest {
    item_id: String,
    source_id: String,
    #[serde(default)]
    capabilities: WebPlaybackCapabilitiesRequest,
    #[serde(default)]
    audio_stream_index: Option<i64>,
    /// Optional user-selected output ceiling in bits per second.
    #[serde(default)]
    max_bitrate: Option<i64>,
    /// Optional user-selected output height ceiling in pixels.
    #[serde(default)]
    max_height: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct WebPlaybackResourceQuery {
    expires: i64,
    signature: String,
}

pub(in super::super) fn web_playback_error(
    headers: &HeaderMap,
    error: WebPlaybackSessionError,
) -> Response {
    let (status, code, message) = match error {
        WebPlaybackSessionError::Invalid(message) => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            message,
        ),
        WebPlaybackSessionError::PlaybackPolicyDenied => (
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::PermissionDenied,
            "当前用户策略未允许所需的服务端转码档位".to_owned(),
        ),
        WebPlaybackSessionError::NotFound => (
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "播放会话不存在".to_owned(),
        ),
        WebPlaybackSessionError::Expired => (
            StatusCode::GONE,
            lux::ApiErrorCode::NotFound,
            "播放会话已过期".to_owned(),
        ),
        WebPlaybackSessionError::NotActive => (
            StatusCode::GONE,
            lux::ApiErrorCode::NotFound,
            "播放会话已结束".to_owned(),
        ),
        WebPlaybackSessionError::AccessRulesUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "播放授权暂时不可用".to_owned(),
        ),
        WebPlaybackSessionError::Hls(_) => (
            StatusCode::BAD_GATEWAY,
            lux::ApiErrorCode::Internal,
            "服务端 HLS 暂时不可用".to_owned(),
        ),
        WebPlaybackSessionError::Storage(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "播放会话暂时不可用".to_owned(),
        ),
    };
    api_error(headers, status, code, &message).into_response()
}

impl IntoApiError for WebPlaybackSessionError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(web_playback_error(headers, self))
    }
}

/// Verifies a signed playback resource and returns the address it was judged with.
///
/// The caller reuses that address for the user-policy checks it runs after loading the live user
/// row, so a signed URL request resolves the trusted client address exactly once.
async fn authorize_web_playback_resource(
    headers: &HeaderMap,
    state: &ReadyAppState,
    service: &WebPlaybackSessionService,
    session_id: &str,
    resource: &str,
    expires_at: i64,
    signature: &str,
) -> Result<(AuthorizedWebPlaybackResource, Option<std::net::IpAddr>), WebPlaybackSessionError> {
    let verified =
        service.verify_resource_signature(session_id, resource, expires_at, signature)?;
    let client_ip = super::request_access_ip(headers, state)
        .await
        .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)?;
    let authorized = service
        .authorize_verified_resource_with_ip(verified, client_ip)
        .await?;
    Ok((authorized, client_ip))
}

fn web_playback_device_id(headers: &HeaderMap) -> Option<String> {
    let device_id = headers
        .get("x-lux-device-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| uuid::Uuid::parse_str(value).ok())?;
    (device_id.get_version_num() == 4).then(|| device_id.to_string())
}

#[derive(Clone)]
struct WebPlaybackClientIdentity {
    device_id: String,
    client: String,
    device_name: Option<String>,
    client_version: Option<String>,
    device_type: Option<String>,
}

impl WebPlaybackClientIdentity {
    fn web_default() -> Self {
        Self {
            device_id: "lux-web".to_owned(),
            client: "Lux".to_owned(),
            device_name: Some("Web".to_owned()),
            client_version: None,
            device_type: Some("Web".to_owned()),
        }
    }

    fn from_token_device(device: crate::auth::emby::EmbyDeviceInfo, headers: &HeaderMap) -> Self {
        let ua = headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .and_then(crate::auth::emby::parse_lux_player_user_agent);
        let raw_client = device.client.trim();
        let platform = ua
            .as_ref()
            .map(|parsed| parsed.platform.clone())
            .or_else(|| crate::auth::emby::lux_platform_from_client_name(raw_client));
        let client = if raw_client.is_empty() || raw_client.eq_ignore_ascii_case("Lux") {
            platform
                .as_deref()
                .map(crate::auth::emby::lux_client_name_for_platform)
                .unwrap_or_else(|| "Lux".to_owned())
        } else if let Some(canonical_platform) =
            crate::auth::emby::lux_platform_from_client_name(raw_client)
        {
            crate::auth::emby::lux_client_name_for_platform(&canonical_platform)
        } else {
            raw_client.to_owned()
        };
        let raw_device_id = device.device_id.trim();
        let device_id = if raw_device_id.is_empty() {
            "unknown".to_owned()
        } else {
            raw_device_id.to_owned()
        };
        let raw_device_name = device.device.trim();
        let device_name = (!raw_device_name.is_empty())
            .then(|| raw_device_name.to_owned())
            .or_else(|| platform.clone());
        let raw_version = device.version.trim();
        let client_version = (!raw_version.is_empty())
            .then(|| raw_version.to_owned())
            .or_else(|| ua.and_then(|parsed| parsed.version));
        Self {
            device_id,
            client,
            device_name,
            client_version,
            device_type: platform,
        }
    }
}

async fn resolve_web_playback_client_identity(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<WebPlaybackClientIdentity, StatusCode> {
    let Some(token) = lux_user_token_from_headers(headers) else {
        return Ok(WebPlaybackClientIdentity::web_default());
    };
    let device = state
        .emby_auth()
        .device_info(&token)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(match device {
        Some(device) => WebPlaybackClientIdentity::from_token_device(device, headers),
        None => {
            let ua = headers
                .get(axum::http::header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
                .and_then(crate::auth::emby::parse_lux_player_user_agent);
            match ua {
                Some(parsed) => WebPlaybackClientIdentity {
                    device_id: "unknown".to_owned(),
                    client: crate::auth::emby::lux_client_name_for_platform(&parsed.platform),
                    device_name: Some(parsed.platform.clone()),
                    client_version: parsed.version,
                    device_type: Some(parsed.platform),
                },
                None => WebPlaybackClientIdentity::web_default(),
            }
        }
    })
}

fn playback_activity_metadata(
    identity: &WebPlaybackClientIdentity,
    state_name: &str,
    remote_ip: Option<&str>,
) -> Value {
    json!({
        "client": identity.client,
        "clientVersion": identity.client_version,
        "deviceType": identity.device_type,
        "deviceName": identity.device_name,
        "state": state_name,
        "remoteIp": remote_ip,
    })
}

#[derive(Clone, Debug)]
struct WebPlaybackAuthorizationContext {
    device_id: Option<String>,
    client_name: Option<String>,
    device_name: Option<String>,
    client_version: Option<String>,
    client_ip: Option<std::net::IpAddr>,
    is_token_client: bool,
}

async fn web_playback_authorization_context(
    headers: &HeaderMap,
    state: &ReadyAppState,
    auth_request: &super::super::users::AuthenticatedWebRequest,
    expected_user_id: &str,
) -> Result<WebPlaybackAuthorizationContext, WebPlaybackSessionError> {
    if auth_request.user.id.to_string() != expected_user_id {
        return Err(WebPlaybackSessionError::NotFound);
    }
    if auth_request.is_client_token {
        let token = lux_user_token_from_headers(headers)
            .or_else(|| emby_token_from_headers(headers))
            .ok_or(WebPlaybackSessionError::NotFound)?;
        let device = state
            .emby_auth()
            .device_info(&token)
            .await
            .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)?
            .ok_or(WebPlaybackSessionError::NotFound)?;
        return Ok(web_playback_token_authorization_context(
            device,
            headers,
            auth_request.client_ip,
        ));
    }

    if let Some(token) = emby_token_from_headers(headers) {
        let auth = state.emby_auth();
        let client_ip = auth_request.client_ip;
        let user = auth
            .resolve_token_with_ip(&token, client_ip)
            .await
            .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)?
            .ok_or(WebPlaybackSessionError::NotFound)?;
        if user.id.to_string() != expected_user_id {
            return Err(WebPlaybackSessionError::NotFound);
        }
        let device = auth
            .device_info(&token)
            .await
            .map_err(|_| WebPlaybackSessionError::AccessRulesUnavailable)?
            .ok_or(WebPlaybackSessionError::NotFound)?;
        return Ok(web_playback_token_authorization_context(
            device, headers, client_ip,
        ));
    }

    let device_id = auth_request
        .session_device_id
        .as_deref()
        .and_then(bounded_emby_device_field)
        .or_else(|| web_playback_device_id(headers));
    Ok(WebPlaybackAuthorizationContext {
        device_id,
        client_name: Some("Lux Web".to_owned()),
        device_name: Some("Browser".to_owned()),
        client_version: Some("1".to_owned()),
        client_ip: auth_request.client_ip,
        is_token_client: false,
    })
}

fn web_playback_token_authorization_context(
    device: crate::auth::emby::EmbyDeviceInfo,
    headers: &HeaderMap,
    client_ip: Option<std::net::IpAddr>,
) -> WebPlaybackAuthorizationContext {
    let device_id = bounded_emby_device_field(&device.device_id);
    let has_declared_client = bounded_emby_device_field(&device.client).is_some();
    let identity = WebPlaybackClientIdentity::from_token_device(device, headers);
    // Preserve native client platform normalization (e.g. "Lux" + AndroidTV UA -> "Lux Android TV")
    // while keeping `client_name = None` when neither the token nor User-Agent identifies a
    // client so CLIENT ACL checks still fail closed.
    let client_name = (has_declared_client || identity.device_type.is_some())
        .then(|| bounded_emby_device_field(&identity.client))
        .flatten();
    WebPlaybackAuthorizationContext {
        device_id,
        client_name,
        device_name: identity
            .device_name
            .as_deref()
            .and_then(bounded_emby_device_field),
        client_version: identity
            .client_version
            .as_deref()
            .and_then(bounded_emby_device_field),
        client_ip,
        is_token_client: true,
    }
}

/// Expiry stamped into signed asset URLs.
///
/// A playlist is fetched once and embeds these URLs, so the signature has to outlive a single
/// heartbeat window; the live session row stays the actual authorization gate.
pub(super) fn web_playback_resource_expiry() -> i64 {
    crate::application::playback::session::unix_timestamp()
        .saturating_add(crate::application::playback::session::WEB_PLAYBACK_RESOURCE_TTL_SECONDS)
}

pub(in super::super) fn web_playback_resource_url(
    service: &WebPlaybackSessionService,
    session_id: &str,
    resource: &str,
    expires_at: i64,
) -> Option<String> {
    let signature = service.sign_resource(session_id, resource, expires_at)?;
    Some(format!(
        "/api/v1/playback/sessions/{session_id}/{resource}?expires={}&signature={}",
        signature.expires_at, signature.signature
    ))
}

pub(in super::super) fn web_playback_range_url(
    service: &WebPlaybackSessionService,
    session_id: &str,
    expires_at: i64,
) -> Option<String> {
    let signature = service.sign_resource(session_id, "range", expires_at)?;
    Some(format!(
        "/api/v1/playback/sessions/{session_id}/range?expires={}&signature={}",
        signature.expires_at, signature.signature
    ))
}

pub(in super::super) fn web_playback_hls_url(
    service: &WebPlaybackSessionService,
    session_id: &str,
    asset: &str,
    expires_at: i64,
) -> Option<String> {
    let resource = format!("hls:{asset}");
    let signature = service.sign_resource(session_id, &resource, expires_at)?;
    Some(format!(
        "/api/v1/playback/sessions/{session_id}/hls/{asset}?expires={}&signature={}",
        signature.expires_at, signature.signature
    ))
}

fn playback_admission_error(
    headers: &HeaderMap,
    result: &PlaybackAdmissionResult,
) -> Option<Response> {
    let limit = if result.max_simultaneous_playbacks == 0 {
        "不限".to_owned()
    } else {
        format!("{} 路", result.max_simultaneous_playbacks)
    };
    let (status, code, message) = match result.decision {
        PlaybackAdmissionDecision::Admitted => return None,
        PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::PlaybackDisabled) => (
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::PermissionDenied,
            format!(
                "当前账户不允许播放（当前 {} 路，策略上限 {}）",
                result.active_playback_count, limit
            ),
        ),
        PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::ConcurrentLimit) => (
            StatusCode::TOO_MANY_REQUESTS,
            lux::ApiErrorCode::RateLimited,
            format!(
                "同时播放数已达上限（当前 {} 路，上限 {}）",
                result.active_playback_count, limit
            ),
        ),
    };
    Some(api_error(headers, status, code, &message).into_response())
}

pub(super) async fn check_web_playback_admission(
    headers: &HeaderMap,
    service: &crate::application::playback::session::WebPlaybackSessionService,
    user_id: &str,
) -> Result<(), Box<Response>> {
    let result = service
        .check_playback_admission(user_id)
        .await
        .map_err(|error| Box::new(web_playback_error(headers, error)))?
        .ok_or_else(|| Box::new(StatusCode::NOT_FOUND.into_response()))?;
    if let Some(response) = playback_admission_error(headers, &result) {
        return Err(Box::new(response));
    }
    Ok(())
}

/// Admits an Emby direct-play request using the 30-second read-only admission lease.
///
/// Returns `Ok(false)` when a fresh active slot (with live `can_play != 0`) was verified with a
/// single read, or `Ok(true)` when the full admission ran and reserved/refreshed the slot.
pub(in super::super) async fn admit_emby_direct_playback(
    headers: &HeaderMap,
    state: &ReadyAppState,
    user_id: &str,
    play_session_id: &str,
) -> Result<bool, Box<Response>> {
    let service = state.web_playback();
    match service
        .admit_playback_asset_request(user_id, play_session_id, None)
        .await
        .map_err(|error| Box::new(web_playback_error(headers, error)))?
    {
        PlaybackAssetAdmission::Fresh => Ok(false),
        PlaybackAssetAdmission::NotFound => Err(Box::new(StatusCode::NOT_FOUND.into_response())),
        PlaybackAssetAdmission::Evaluated(result) => {
            if let Some(response) = playback_admission_error(headers, &result) {
                return Err(Box::new(response));
            }
            Ok(true)
        }
    }
}

/// Admits a Web direct-play or `.strm` range request using the 30-second read-only admission
/// lease so rapid Range chunks skip write transactions while still enforcing live access rules,
/// session state, and `can_play` revocations immediately.
async fn admit_web_playback_request(
    headers: &HeaderMap,
    service: &crate::application::playback::session::WebPlaybackSessionService,
    session: &StoredWebPlaybackSession,
    policy: Option<&UserPlaybackPolicy>,
) -> Result<(), Box<Response>> {
    admit_web_playback_hls_request(headers, service, session, policy).await
}

/// Admits the streaming asset request (HLS segment/manifest or direct-play chunk) about to be
/// served.
///
/// A live slot admitted less than the re-check interval ago (with live `can_play != 0`) is served
/// after one read, and everything else (initial request, reclaimed slot, expired interval, revoked
/// `can_play`) runs the full admission. Streaming requests arrive every few seconds, so the full
/// admission is the exception here — while still running every interval so limits never freeze.
pub(super) async fn admit_web_playback_hls_request(
    headers: &HeaderMap,
    service: &crate::application::playback::session::WebPlaybackSessionService,
    session: &StoredWebPlaybackSession,
    policy: Option<&UserPlaybackPolicy>,
) -> Result<(), Box<Response>> {
    match service
        .admit_playback_asset_request(&session.user_id, &session.play_session_id, policy)
        .await
        .map_err(|error| Box::new(web_playback_error(headers, error)))?
    {
        PlaybackAssetAdmission::Fresh => Ok(()),
        PlaybackAssetAdmission::NotFound => Err(Box::new(StatusCode::NOT_FOUND.into_response())),
        PlaybackAssetAdmission::Evaluated(result) => {
            if let Some(response) = playback_admission_error(headers, &result) {
                let _ = service.stop(&session.id, &session.user_id).await;
                return Err(Box::new(response));
            }
            Ok(())
        }
    }
}

const HARDWARE_START_HEALTH_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

#[allow(clippy::too_many_arguments)]
async fn create_web_playback_session_json(
    headers: &HeaderMap,
    state: &ReadyAppState,
    auth_request: &super::super::users::AuthenticatedWebRequest,
    item_id: &str,
    source: &crate::storage::StoredPlaybackSource,
    mut capabilities: PlaybackCapabilities,
    audio_stream_index: Option<i64>,
    max_bitrate_bps: Option<i64>,
    max_height: Option<i64>,
) -> Result<Value, Box<Response>> {
    let user = &auth_request.user;
    let source_kind = match source.source_kind.as_str() {
        "LOCAL_FILE" => PlaybackSourceKind::LocalFile,
        "STRM_URL" => PlaybackSourceKind::Strm,
        _ => return Err(Box::new(StatusCode::NOT_IMPLEMENTED.into_response())),
    };
    let service = state.web_playback();
    let user_id = user.id.to_string();
    let (admission_result, transcoding_settings) = tokio::join!(
        check_web_playback_admission(headers, service, &user_id),
        service.transcoding_settings(),
    );
    admission_result?;
    if source_kind == PlaybackSourceKind::LocalFile && audio_stream_index.is_some() {
        // Direct Play cannot select a non-first source audio stream. Reuse
        // the existing HLS plan so the selected track is fixed in the
        // server-side playback session.
        capabilities.direct_play = false;
    }
    // The ceilings apply to the measured container bitrate and picture of the source this request
    // plays; an unprobed source simply leaves both sides unknown and changes nothing.
    let bitrate = PlaybackBitrateLimit {
        source_bitrate_bps: source.bitrate,
        max_bitrate_bps,
    };
    let resolution = PlaybackResolutionLimit {
        source_height: source.video_height,
        max_height,
    };
    // The administrator cap is applied by the encoder itself; the response must report the same
    // number, so both sides read it from the snapshot that is passed to the HLS start.
    let admin_video_bitrate_cap = transcoding_settings
        .max_video_bitrate_kbps
        .saturating_mul(1_000);
    let admin_max_height = transcoding_settings.max_output_height;
    let mut created = service
        .create_with_settings(
            CreateWebPlaybackSession {
                user_id: &user_id,
                is_admin: user.is_admin,
                item_id,
                media_source_id: &source.source_id,
                play_session_prefix: "lux-web",
                source_kind,
                capabilities,
                bitrate,
                resolution,
            },
            &transcoding_settings,
        )
        .await
        .map_err(|error| Box::new(web_playback_error(headers, error)))?;
    let mut authorization_context = None;
    if !created.id.is_empty() {
        let context = match web_playback_authorization_context(
            headers,
            state,
            auth_request,
            &user_id,
        )
        .await
        {
            Ok(context) => context,
            Err(error) => {
                let _ = service
                    .fail(&created.id, &user_id, "AUTHORIZATION_FAILED")
                    .await;
                return Err(Box::new(web_playback_error(headers, error)));
            }
        };
        if let Err(error) = service
            .set_authorization_context(
                &created.id,
                &user_id,
                context.device_id.as_deref(),
                context.client_name.as_deref(),
            )
            .await
        {
            let _ = service
                .fail(&created.id, &user_id, "AUTHORIZATION_FAILED")
                .await;
            return Err(Box::new(web_playback_error(headers, error)));
        }
        authorization_context = Some(context);
    }
    if let WebPlaybackPlan::ServerHls { tier } = &created.plan {
        if source.source_kind != "LOCAL_FILE" {
            let _ = service
                .fail(&created.id, &user_id, "SOURCE_NOT_LOCAL")
                .await;
            return Err(Box::new(StatusCode::NOT_IMPLEMENTED.into_response()));
        }
        let input = match canonical_local_media_path(&source.root_path, &source.relative_path).await
        {
            Ok(path) => path,
            Err(LocalPathError::Missing) => {
                let _ = service.fail(&created.id, &user_id, "SOURCE_MISSING").await;
                return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
            }
            Err(LocalPathError::Forbidden) => {
                let _ = service
                    .fail(&created.id, &user_id, "SOURCE_FORBIDDEN")
                    .await;
                return Err(Box::new(StatusCode::FORBIDDEN.into_response()));
            }
        };
        let mut effective_tier = *tier;
        let start_failure = match service
            .start_hls_with_settings(
                &transcoding_settings,
                &created.id,
                effective_tier,
                &input,
                HlsWebStartOptions {
                    video_bitrate: created.target_video_bitrate_bps,
                    video_height: output_scale_height(created.target_video_height),
                    start_time_ticks: None,
                    runtime_ticks: None,
                    audio_stream_index,
                },
            )
            .await
        {
            Ok(()) if effective_tier == ServerTier::HardwareTranscode => {
                // Wait on the HLS process's event-driven Notify signal up to the short grace
                // window: returns immediately as soon as the encoder produces its first frame or
                // manifest, and fails fast on early GPU init exit so software fallback starts
                // without waiting out the full window.
                let healthy = service
                    .wait_for_hls_start_health(&created.id, HARDWARE_START_HEALTH_WINDOW)
                    .await;
                (!healthy).then_some(
                    crate::application::playback::session::WebPlaybackSessionError::Hls(
                        crate::application::playback::hls::HlsError::Failed,
                    ),
                )
            }
            Ok(()) => None,
            Err(error) => Some(error),
        };
        if let Some(error) = start_failure {
            if effective_tier != ServerTier::HardwareTranscode {
                let _ = service
                    .fail(&created.id, &user_id, "HLS_START_FAILED")
                    .await;
                return Err(Box::new(web_playback_error(headers, error)));
            }
            match service
                .restart_with_software(
                    &created.id,
                    &input,
                    created.target_video_bitrate_bps,
                    output_scale_height(created.target_video_height),
                    None,
                    audio_stream_index,
                )
                .await
            {
                Ok(tier) => effective_tier = tier,
                Err(fallback_error) => {
                    let _ = service
                        .fail(&created.id, &user_id, "SOFTWARE_FALLBACK_FAILED")
                        .await;
                    return Err(Box::new(web_playback_error(headers, fallback_error)));
                }
            }
        }
        created.plan = WebPlaybackPlan::ServerHls {
            tier: effective_tier,
        };
        // Persist what the server actually produces so the admin dashboard and the player's
        // information panel describe the same session instead of guessing.
        let output = web_transcoding_output(
            effective_tier,
            HlsSegmentContainer::FragmentedMp4,
            web_output_video_bitrate(
                effective_tier,
                created.target_video_bitrate_bps,
                admin_video_bitrate_cap,
            ),
        );
        if let Err(error) = service
            .set_transcoding_details(&created.id, &user_id, &output)
            .await
        {
            let _ = service
                .fail(&created.id, &user_id, "SESSION_UPDATE_FAILED")
                .await;
            return Err(Box::new(web_playback_error(headers, error)));
        }
    }
    let plan = match &created.plan {
        WebPlaybackPlan::Direct => {
            let proxy_url = if source.source_kind == "STRM_URL"
                && source.external_url.as_deref().is_some_and(|target| {
                    matches!(
                        classify_strm_target(target).kind,
                        StrmTargetKind::Url | StrmTargetKind::Path
                    )
                }) {
                Some(super::emby_catalog::emby_media_source_stream_url_parts(
                    item_id,
                    &source.source_id,
                    &source.source_kind,
                    source.container.as_deref(),
                ))
            } else {
                None
            };
            let direct_url = web_playback_resource_url(
                service,
                &created.id,
                "direct",
                web_playback_resource_expiry(),
            );
            let candidates = web_direct_candidates(
                state,
                service,
                user,
                item_id,
                source,
                &created,
                authorization_context.as_ref(),
                direct_url.as_deref(),
                proxy_url.as_deref(),
            )
            .await;
            json!({
                "type": "DIRECT",
                "url": direct_url,
                "proxyUrl": proxy_url,
                "candidates": candidates,
                "rangeUrl": (source.source_kind == "STRM_URL"
                    && source.external_url.as_deref().is_some_and(|target| {
                        matches!(classify_strm_target(target).kind, StrmTargetKind::Url)
                    }))
                    .then(|| web_playback_range_url(service, &created.id, web_playback_resource_expiry()))
                    .flatten(),
            })
        }
        WebPlaybackPlan::ServerHls { tier } => json!({
            "type": "SERVER_HLS",
            "manifestUrl": web_playback_hls_url(
                service,
                &created.id,
                "index.m3u8",
                created.expires_at,
            ),
            "tier": tier.number(),
        }),
        WebPlaybackPlan::Unsupported { reason } => json!({
            "type": "UNSUPPORTED",
            "reason": reason.to_string(),
        }),
    };
    // What the server actually decided about the caller's ceiling. Copy paths and Direct Play keep
    // the source bitrate, so only a re-encode reports a target the player can show as "limited",
    // and that target is exactly the `-b:v` FFmpeg was started with.
    let target_video_bitrate_bps = web_output_video_bitrate(
        created.plan.tier(),
        created.target_video_bitrate_bps,
        admin_video_bitrate_cap,
    );
    // What the server actually decided about the caller's resolution ceiling. Direct Play and the
    // copy tiers hand over the source picture, so only a re-encode can land on another height; an
    // unsupported decision produces no picture at all.
    let (scales_video, output_height) = match created.plan {
        WebPlaybackPlan::Unsupported { .. } => (false, None),
        WebPlaybackPlan::ServerHls {
            tier: ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode,
        } => (true, resolution.reencoded_height(admin_max_height)),
        WebPlaybackPlan::Direct | WebPlaybackPlan::ServerHls { .. } => (false, source.video_height),
    };
    Ok(json!({
        "sessionId": (!created.id.is_empty()).then_some(created.id),
        "playSessionId": (!created.play_session_id.is_empty()).then_some(created.play_session_id),
        "tier": created.plan.tier().number(),
        "expiresAt": created.expires_at,
        "plan": plan,
        "sourceId": created.media_source_id,
        "bitrate": {
            "sourceBitrate": source.bitrate,
            "maxBitrate": max_bitrate_bps,
            "targetBitrate": target_video_bitrate_bps,
            "limited": target_video_bitrate_bps.is_some(),
        },
        "resolution": {
            "sourceHeight": source.video_height,
            "maxHeight": max_height,
            "targetHeight": output_height,
            // Only a plan the server actually re-encoded can be scaled: an unsupported decision
            // scales nothing, so the ceiling changed nothing either.
            "limited": scales_video && resolution.requires_scale(),
        },
    }))
}

/// The scale cap one HLS start receives, from the height the decision committed to.
fn output_scale_height(target_video_height: Option<i64>) -> Option<u32> {
    target_video_height.and_then(|height| u32::try_from(height).ok())
}

/// Ordered Direct Play candidates: `proxy` is the standard Emby stream URL a 302 proxy intercepts
/// (carrying a short-lived playback-only token bound to this item), `lux` is Lux's own signed
/// entry, and `origin` is the `.strm` target itself, offered last and only for HTTP(S) targets.
/// A candidate that cannot be built (no token service, blacklisted client) is simply left out.
#[allow(clippy::too_many_arguments)]
async fn web_direct_candidates(
    state: &ReadyAppState,
    service: &crate::application::playback::session::WebPlaybackSessionService,
    user: &UserRecord,
    item_id: &str,
    source: &crate::storage::StoredPlaybackSource,
    created: &crate::application::playback::session::CreatedWebPlaybackSession,
    authorization_context: Option<&WebPlaybackAuthorizationContext>,
    lux_url: Option<&str>,
    proxy_path: Option<&str>,
) -> Vec<Value> {
    let mut candidates = Vec::new();
    if proxy_path.is_some()
        && !created.id.is_empty()
        && let Some(authorization_context) = authorization_context
        && let Some(url) = web_proxy_candidate_url(
            state,
            service,
            user,
            item_id,
            source,
            created,
            authorization_context,
        )
        .await
    {
        candidates.push(json!({ "kind": "proxy", "url": url }));
    }
    if let Some(url) = lux_url {
        candidates.push(json!({ "kind": "lux", "url": url }));
    }
    if let Some(target) = source.external_url.as_deref()
        && matches!(classify_strm_target(target).kind, StrmTargetKind::Url)
    {
        candidates.push(json!({ "kind": "origin", "url": target }));
    }
    candidates
}

#[allow(clippy::too_many_arguments)]
async fn web_proxy_candidate_url(
    state: &ReadyAppState,
    service: &crate::application::playback::session::WebPlaybackSessionService,
    user: &UserRecord,
    item_id: &str,
    source: &crate::storage::StoredPlaybackSource,
    created: &crate::application::playback::session::CreatedWebPlaybackSession,
    authorization_context: &WebPlaybackAuthorizationContext,
) -> Option<String> {
    let auth = state.emby_auth();
    let client_ip = authorization_context.client_ip;
    if service
        .direct_ticket_missing_context_blocked(
            &user.id.to_string(),
            authorization_context.device_id.as_deref(),
            authorization_context.client_name.as_deref(),
        )
        .await
        .unwrap_or(true)
    {
        return None;
    }
    let default_device_name = if authorization_context.is_token_client {
        "App"
    } else {
        "Browser"
    };
    let device = crate::auth::emby::EmbyDeviceInfo {
        client: authorization_context
            .client_name
            .clone()
            .unwrap_or_else(|| "Lux Client".to_owned()),
        device: authorization_context
            .device_name
            .clone()
            .unwrap_or_else(|| default_device_name.to_owned()),
        device_id: authorization_context
            .device_id
            .clone()
            .unwrap_or_else(|| created.id.clone()),
        version: authorization_context
            .client_version
            .clone()
            .unwrap_or_else(|| "1".to_owned()),
        user_id: None,
    };
    let public_item_id = super::emby_catalog::emby_public_id(item_id);
    let token = auth
        .issue_playback_token(
            user,
            &public_item_id,
            &created.id,
            &device,
            created.expires_at,
            client_ip,
        )
        .await
        .ok()??;
    let url = match super::emby_catalog::emby_signed_direct_stream_url_parts(
        service,
        item_id,
        super::emby_catalog::EmbyStreamSourceParts {
            id: &source.source_id,
            kind: &source.source_kind,
            container: source.container.as_deref(),
        },
        user,
        &created.play_session_id,
        created.expires_at,
        Some(&token),
        &device.device_id,
    ) {
        Some(url) => url,
        None => {
            if let Err(error) = auth.revoke_playback_tokens(&created.id).await {
                tracing::warn!(
                    session_id = %created.id,
                    %error,
                    "failed to revoke playback token after failing to build proxy candidate URL"
                );
            }
            return None;
        }
    };
    let ticket_created_at = current_unix_timestamp();
    if ticket_created_at < 0
        || ticket_created_at > created.expires_at
        || service
            .register_emby_direct_playback_ticket(
                &user.id.to_string(),
                &created.play_session_id,
                authorization_context.device_id.as_deref(),
                authorization_context.client_name.as_deref(),
                created.expires_at,
                ticket_created_at,
            )
            .await
            .is_err()
    {
        if let Err(error) = auth.revoke_playback_tokens(&created.id).await {
            tracing::warn!(
                session_id = %created.id,
                %error,
                "failed to revoke playback token after direct ticket registration failed"
            );
        }
        return None;
    }
    Some(url)
}

/// Validates the optional user-selected output ceiling at the protocol boundary.
///
/// A ceiling outside the accepted range is a malformed request, not an unsupported playback, so it
/// is refused with the standard Lux error body instead of reaching the decision.
fn web_playback_max_bitrate(
    headers: &HeaderMap,
    requested: Option<i64>,
) -> Result<Option<i64>, (StatusCode, Json<Value>)> {
    let Some(value) = requested else {
        return Ok(None);
    };
    if !valid_max_bitrate_bps(value) {
        return Err(api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            &format!(
                "码率上限必须在 {} kbps 到 {} kbps 之间",
                MIN_MAX_BITRATE_BPS / 1_000,
                MAX_MAX_BITRATE_BPS / 1_000
            ),
        ));
    }
    Ok(Some(value))
}

/// Validates the optional user-selected resolution ceiling at the protocol boundary.
///
/// A height outside the accepted range is a malformed request, not an unsupported playback, so it
/// is refused with the standard Lux error body instead of reaching the decision.
fn web_playback_max_height(
    headers: &HeaderMap,
    requested: Option<i64>,
) -> Result<Option<i64>, (StatusCode, Json<Value>)> {
    let Some(value) = requested else {
        return Ok(None);
    };
    if !valid_max_height(value) {
        return Err(api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            &format!("分辨率上限必须在 {MIN_MAX_HEIGHT}p 到 {MAX_MAX_HEIGHT}p 之间"),
        ));
    }
    Ok(Some(value))
}

fn validate_web_audio_stream_for_item(
    item: &crate::application::catalog::CatalogItem,
    source_id: &str,
    requested: Option<i64>,
) -> Result<Option<i64>, Box<Response>> {
    let Some(index) = requested else {
        return Ok(None);
    };
    if index < 0 {
        return Err(Box::new(StatusCode::BAD_REQUEST.into_response()));
    }
    let Some(source) = item
        .media_sources
        .iter()
        .find(|source| source.id == source_id)
    else {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    };
    if source
        .streams
        .iter()
        .any(|stream| stream.index == index && stream.stream_type.eq_ignore_ascii_case("AUDIO"))
    {
        Ok(Some(index))
    } else {
        Err(Box::new(StatusCode::BAD_REQUEST.into_response()))
    }
}

async fn validate_web_audio_stream(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    item_id: &str,
    source_id: &str,
    requested: Option<i64>,
) -> Result<Option<i64>, Box<Response>> {
    let Some(index) = requested else {
        return Ok(None);
    };
    if index < 0 {
        return Err(Box::new(StatusCode::BAD_REQUEST.into_response()));
    }
    let catalog = state.catalog();
    let item = match catalog.find_item(principal, item_id).await {
        Ok(Some(item)) => item,
        Ok(None) => return Err(Box::new(StatusCode::NOT_FOUND.into_response())),
        Err(CatalogError::Storage(_)) => {
            return Err(Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()));
        }
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
        }
    };
    validate_web_audio_stream_for_item(&item, source_id, Some(index))
}

pub(in super::super) async fn lux_create_web_playback_session(
    WebCsrfAuth(auth_request): WebCsrfAuth,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<WebPlaybackSessionRequest>,
) -> JsonResult {
    let user = &auth_request.user;
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let (source_result, audio_stream_result) = tokio::join!(
        state.access().authorized_playback_source(
            principal,
            &request.item_id,
            Some(&request.source_id)
        ),
        validate_web_audio_stream(
            &state,
            principal,
            &request.item_id,
            &request.source_id,
            request.audio_stream_index,
        ),
    );
    let source = source_result
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let max_bitrate_bps = web_playback_max_bitrate(&headers, request.max_bitrate)?;
    let max_height = web_playback_max_height(&headers, request.max_height)?;
    let audio_stream_index = audio_stream_result?;
    let session = create_web_playback_session_json(
        &headers,
        &state,
        &auth_request,
        &request.item_id,
        &source,
        request.capabilities.into(),
        audio_stream_index,
        max_bitrate_bps,
        max_height,
    )
    .await?;
    Ok(Json(session))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct WebPlaybackBootstrapRequest {
    item_id: String,
    source_id: Option<String>,
    #[serde(default)]
    capabilities: WebPlaybackCapabilitiesRequest,
    #[serde(default)]
    audio_stream_index: Option<i64>,
    /// Optional user-selected output ceiling in bits per second.
    #[serde(default)]
    max_bitrate: Option<i64>,
    /// Optional user-selected output height ceiling in pixels.
    #[serde(default)]
    max_height: Option<i64>,
}

pub(in super::super) async fn lux_create_web_playback_bootstrap(
    WebCsrfAuth(auth_request): WebCsrfAuth,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<WebPlaybackBootstrapRequest>,
) -> JsonResult {
    let user = &auth_request.user;
    let catalog = state.catalog();
    let access = state.access();
    let database = state.database();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let source_id = request
        .source_id
        .as_deref()
        .filter(|value| !value.is_empty());
    let (item_result, source_result) = tokio::join!(
        catalog.find_item(principal, &request.item_id),
        access.authorized_playback_source(principal, &request.item_id, source_id),
    );
    let mut item = item_result
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::NOT_FOUND,
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    if let Some(hexgate) = state.hexgate() {
        crate::application::hexgate_bridges::enrich_item_cloud_subtitles(hexgate, &mut item).await;
    }
    let source = source_result
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let user_id = user.id.to_string();
    let (detail_result, active_session_result) = tokio::join!(
        load_lux_item_detail(&state, &item, &user_id),
        database.find_active_playback_session(&user_id, &request.item_id),
    );
    let detail = detail_result.map_err(|()| StatusCode::SERVICE_UNAVAILABLE)?;
    let active_session = active_session_result.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let max_bitrate_bps = web_playback_max_bitrate(&headers, request.max_bitrate)?;
    let max_height = web_playback_max_height(&headers, request.max_height)?;
    let audio_stream_index =
        validate_web_audio_stream_for_item(&item, &source.source_id, request.audio_stream_index)?;
    let session = create_web_playback_session_json(
        &headers,
        &state,
        &auth_request,
        &request.item_id,
        &source,
        request.capabilities.into(),
        audio_stream_index,
        max_bitrate_bps,
        max_height,
    )
    .await?;
    let playback = json!({
        "itemId": request.item_id,
        "positionTicks": detail.user_state.as_ref().map(|value| value.position_ticks).unwrap_or_default(),
        "isPlayed": detail.user_state.as_ref().map(|value| value.is_played).unwrap_or(false),
        "isFavorite": detail.user_state.as_ref().map(|value| value.is_favorite).unwrap_or(false),
        "playCount": detail.user_state.as_ref().map(|value| value.play_count).unwrap_or_default(),
        "state": active_session.as_ref().map(|value| value.state.as_str()),
        "isPaused": active_session.as_ref().map(|value| value.is_paused).unwrap_or(false),
        "lastEventAt": active_session.as_ref().map(|value| value.last_event_at),
    });
    Ok(Json(json!({
        "item": detail.body,
        "playback": playback,
        "session": session,
    })))
}

pub(in super::super) async fn lux_web_playback_direct(
    headers: HeaderMap,
    method: Method,
    Path(session_id): Path<String>,
    Query(query): Query<WebPlaybackResourceQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let service = state.web_playback();
    let authorized = match authorize_web_playback_resource(
        &headers,
        &state,
        service,
        &session_id,
        "direct",
        query.expires,
        &query.signature,
    )
    .await
    {
        Ok(authorized) => authorized,
        Err(error) => return web_playback_error(&headers, error),
    };
    let (
        AuthorizedWebPlaybackResource {
            session,
            policy: admission_policy,
            user,
        },
        client_ip,
    ) = authorized;
    if session.plan != "DIRECT" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if method == Method::GET
        && let Err(response) =
            admit_web_playback_request(&headers, service, &session, admission_policy.as_ref()).await
    {
        return *response;
    }
    // A signature proves the URL was issued, not that its user may still reach this server from
    // here: the live user policy was read with the session row on every asset request.
    let is_remote = state.remote_access.is_remote_address(client_ip);
    let principal = match playback_resource_principal_from_state(&session, user, is_remote) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let response = serve_media_file(
        &state,
        principal,
        &headers,
        &method,
        &session.item_id,
        session.media_source_id.as_deref(),
        None,
    )
    .await;
    // `.strm` direct responses are 307 redirects; players re-request the same URL
    // (Range probes, moov seeks), so only real failures end the session.
    let status = response.status();
    if method == Method::GET && !(status.is_success() || status.is_redirection()) {
        let _ = service.stop(&session_id, &session.user_id).await;
    }
    response
}

pub(in super::super) async fn lux_web_playback_range(
    headers: HeaderMap,
    method: Method,
    Path(session_id): Path<String>,
    Query(query): Query<WebPlaybackResourceQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let service = state.web_playback();
    let authorized = match authorize_web_playback_resource(
        &headers,
        &state,
        service,
        &session_id,
        "range",
        query.expires,
        &query.signature,
    )
    .await
    {
        Ok(authorized) => authorized,
        Err(error) => return web_playback_error(&headers, error),
    };
    let (
        AuthorizedWebPlaybackResource {
            session,
            policy: admission_policy,
            user,
        },
        client_ip,
    ) = authorized;
    if session.plan != "DIRECT" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if method != Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(range) = headers.get("range").and_then(|value| value.to_str().ok()) else {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    };
    // A signature proves the URL was issued, not that its user may still reach this server from
    // here: the live user policy was read with the session row on every asset request.
    let is_remote = state.remote_access.is_remote_address(client_ip);
    let principal = match playback_resource_principal_from_state(&session, user, is_remote) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let access = state.access();
    let source = match access
        .authorized_playback_source(
            principal,
            &session.item_id,
            session.media_source_id.as_deref(),
        )
        .await
    {
        Ok(Some(source)) => source,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if source.source_kind != "STRM_URL" {
        return StatusCode::NOT_IMPLEMENTED.into_response();
    }
    let Some(external_url) = source.external_url.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !matches!(classify_strm_target(external_url).kind, StrmTargetKind::Url) {
        return StatusCode::NOT_IMPLEMENTED.into_response();
    }
    let resolver = require_service!(state.strm_playback);
    if let Err(response) =
        admit_web_playback_request(&headers, service, &session, admission_policy.as_ref()).await
    {
        return *response;
    }
    let user_agent = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok());
    let result = match resolver.fetch_range(external_url, range, user_agent).await {
        Ok(result) => result,
        Err(crate::application::strm_playback::StrmPlaybackError::InvalidRange) => {
            let _ = service.stop(&session_id, &session.user_id).await;
            return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        }
        Err(crate::application::strm_playback::StrmPlaybackError::UnsupportedStatus(status))
            if status == 401 || status == 403 =>
        {
            let _ = service.stop(&session_id, &session.user_id).await;
            return StatusCode::UNAUTHORIZED.into_response();
        }
        Err(_) => {
            let _ = service.stop(&session_id, &session.user_id).await;
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    {
        let strm_probe = state.strm_probe();
        strm_probe.schedule_playback_probe(
            &session.item_id,
            &source.source_id,
            client_user_agent(&headers),
        );
    }
    let mut response = Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header("Accept-Ranges", "bytes")
        .header("Content-Range", result.content_range)
        .header("Content-Length", result.content_length)
        .header("Cache-Control", "private, no-store");
    if let Some(content_type) = result.content_type {
        response = response.header("Content-Type", content_type);
    }
    if let Some(etag) = result.etag {
        response = response.header("ETag", etag);
    }
    response
        .body(Body::from(result.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(in super::super) async fn lux_web_playback_hls(
    headers: HeaderMap,
    method: Method,
    Path((session_id, asset)): Path<(String, String)>,
    Query(query): Query<WebPlaybackResourceQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let service = state.web_playback();
    let resource = format!("hls:{asset}");
    let authorized = match authorize_web_playback_resource(
        &headers,
        &state,
        service,
        &session_id,
        &resource,
        query.expires,
        &query.signature,
    )
    .await
    {
        Ok(authorized) => authorized,
        Err(error) => return web_playback_error(&headers, error),
    };
    let (
        AuthorizedWebPlaybackResource {
            session,
            policy: admission_policy,
            user,
        },
        client_ip,
    ) = authorized;
    if session.plan != "SERVER_HLS" {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Manifests and segments are signed resources like the direct/range ones, so they enforce the
    // same live user policy: a disabled account or a withdrawn remote-access grant stops segment
    // fetches without waiting for the playlist to expire.
    let is_remote = state.remote_access.is_remote_address(client_ip);
    if let Err(status) = playback_resource_principal_from_state(&session, user, is_remote) {
        return status.into_response();
    }
    if matches!(asset.as_str(), "index.m3u8") {
        let path = match service.wait_for_hls_manifest(&session_id).await {
            Ok(path) => path,
            Err(error) => return web_playback_error(&headers, error),
        };
        let Ok(bytes) = fs::read(path).await else {
            if method == Method::GET {
                let _ = service.stop(&session_id, &session.user_id).await;
            }
            return StatusCode::NOT_FOUND.into_response();
        };
        let Ok(manifest) = String::from_utf8(bytes) else {
            if method == Method::GET {
                let _ = service.stop(&session_id, &session.user_id).await;
            }
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let expires_at = web_playback_resource_expiry();
        let Some(manifest) = rewrite_web_hls_manifest(service, &session_id, &manifest, expires_at)
        else {
            if method == Method::GET {
                let _ = service.stop(&session_id, &session.user_id).await;
            }
            return StatusCode::BAD_GATEWAY.into_response();
        };
        if method == Method::GET
            && let Err(response) = admit_web_playback_hls_request(
                &headers,
                service,
                &session,
                admission_policy.as_ref(),
            )
            .await
        {
            return *response;
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header("Cache-Control", "private, no-store")
            .header("Content-Type", "application/vnd.apple.mpegurl")
            .header("Content-Length", manifest.len())
            .body(if method == Method::HEAD {
                Body::empty()
            } else {
                Body::from(manifest)
            })
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let path = match service.hls_asset_path(&session_id, &asset).await {
        Ok(path) => path,
        Err(error) => {
            if method == Method::GET {
                let _ = service.stop(&session_id, &session.user_id).await;
            }
            return web_playback_error(&headers, error);
        }
    };
    let (quota_result, asset_open_result) = if method == Method::HEAD {
        let (quota, metadata) =
            tokio::join!(service.hls_within_quota(&session_id), fs::metadata(&path));
        (quota, Ok(metadata.map(|meta| (None, meta))))
    } else {
        tokio::join!(
            service.hls_within_quota(&session_id),
            tokio::task::spawn_blocking(
                move || -> std::io::Result<(Option<fs::File>, std::fs::Metadata)> {
                    let file = std::fs::File::open(&path)?;
                    let metadata = file.metadata()?;
                    Ok((Some(fs::File::from_std(file)), metadata))
                }
            ),
        )
    };
    match quota_result {
        Ok(true) => {}
        Ok(false) => {
            let _ = service.stop(&session_id, &session.user_id).await;
            return StatusCode::INSUFFICIENT_STORAGE.into_response();
        }
        Err(error) => return web_playback_error(&headers, error),
    }
    let (opened_file, metadata) = match asset_open_result {
        Ok(Ok((opened_file, metadata))) if metadata.is_file() => (opened_file, metadata),
        _ => {
            if method == Method::GET {
                let _ = service.stop(&session_id, &session.user_id).await;
            }
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    if method == Method::GET
        && let Err(response) =
            admit_web_playback_hls_request(&headers, service, &session, admission_policy.as_ref())
                .await
    {
        return *response;
    }
    let content_type = if asset.ends_with(".m4s") || asset.ends_with(".mp4") {
        "video/mp4"
    } else {
        "application/octet-stream"
    };
    let body = if method == Method::HEAD {
        Body::empty()
    } else if let Some(file) = opened_file {
        crate::api::buffered_reader_body(
            file,
            metadata.len(),
            crate::api::MEDIA_STREAM_BUFFER_BYTES,
        )
    } else {
        let _ = service.stop(&session_id, &session.user_id).await;
        return StatusCode::NOT_FOUND.into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Cache-Control", "private, no-store")
        .header("Content-Type", content_type)
        .header("Content-Length", metadata.len())
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn rewrite_web_hls_manifest(
    service: &WebPlaybackSessionService,
    session_id: &str,
    manifest: &str,
    expires_at: i64,
) -> Option<String> {
    let prepared_signer = service.prepare_resource_signer(session_id, expires_at)?;
    let url_prefix = format!("/api/v1/playback/sessions/{session_id}/hls/");
    let url_suffix = format!("?expires={expires_at}&signature=");
    let per_asset_overhead = url_prefix.len() + url_suffix.len() + 48;
    let estimated_assets = manifest.bytes().filter(|&b| b == b'\n').count() + 2;
    let mut output = String::with_capacity(
        manifest
            .len()
            .saturating_add(estimated_assets.saturating_mul(per_asset_overhead)),
    );
    let mut resource_buf = String::with_capacity(4 + 32);
    resource_buf.push_str("hls:");
    let resource_prefix_len = resource_buf.len();

    let mut write_signed_url = |out: &mut String, asset: &str| {
        resource_buf.truncate(resource_prefix_len);
        resource_buf.push_str(asset);
        out.push_str(&url_prefix);
        out.push_str(asset);
        out.push_str(&url_suffix);
        prepared_signer.sign_into(&resource_buf, out);
    };

    for line in manifest.lines() {
        if let Some(uri_start) = line.find("URI=\"") {
            let value_start = uri_start + 5;
            let value_end = line[value_start..].find('\"')? + value_start;
            let asset = &line[value_start..value_end];
            output.push_str(&line[..value_start]);
            write_signed_url(&mut output, asset);
            output.push_str(&line[value_end..]);
        } else if !line.trim_start().starts_with('#') && !line.trim().is_empty() {
            let trimmed_start = line.trim_start();
            let leading_len = line.len() - trimmed_start.len();
            let asset = trimmed_start.trim_end();
            let trailing_start = leading_len + asset.len();
            output.push_str(&line[..leading_len]);
            write_signed_url(&mut output, asset);
            output.push_str(&line[trailing_start..]);
        } else {
            output.push_str(line);
        }
        output.push('\n');
    }
    Some(output)
}

#[cfg(test)]
pub(in super::super) fn rewrite_hls_manifest(
    manifest: &str,
    mut url_for_asset: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    let mut output = String::with_capacity(manifest.len().saturating_mul(3).saturating_add(256));
    for line in manifest.lines() {
        if let Some(uri_start) = line.find("URI=\"") {
            let value_start = uri_start + 5;
            let value_end = line[value_start..].find('\"')? + value_start;
            let asset = &line[value_start..value_end];
            let url = url_for_asset(asset)?;
            output.push_str(&line[..value_start]);
            output.push_str(&url);
            output.push_str(&line[value_end..]);
        } else if !line.trim_start().starts_with('#') && !line.trim().is_empty() {
            let trimmed_start = line.trim_start();
            let leading_len = line.len() - trimmed_start.len();
            let asset = trimmed_start.trim_end();
            let trailing_start = leading_len + asset.len();
            let url = url_for_asset(asset)?;
            output.push_str(&line[..leading_len]);
            output.push_str(&url);
            output.push_str(&line[trailing_start..]);
        } else {
            output.push_str(line);
        }
        output.push('\n');
    }
    Some(output)
}

const WEB_PLAYBACK_HEARTBEAT_COALESCE_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(30);
const WEB_PLAYBACK_WEBHOOK_PROGRESS_INTERVAL_SECONDS: i64 = 30;
const WEB_PLAYBACK_EVENT_CACHE_MAX_ENTRIES: usize = 4_096;
const WEB_PLAYBACK_SEEN_EVENT_IDS_CAP: usize = 32;
const HOME_TOP_ITEM_CACHE_MAX_ENTRIES: usize = 4_096;
const PLAYBACK_SEEK_MAX_SPEED_TICKS_PER_SECOND: i64 = 25_000_000;
const PLAYBACK_SEEK_GRACE_TICKS: i64 = 150_000_000;

type WebPlaybackEventCacheKey = (String, String, String);

#[derive(Clone)]
struct WebPlaybackEventSnapshot {
    session: StoredWebPlaybackSession,
    last_state: &'static str,
    last_sequence: i64,
    last_persisted_sequence: i64,
    seen_event_ids: std::collections::VecDeque<String>,
    last_position_ticks: i64,
    last_duration_ticks: Option<i64>,
    played_percent: i64,
    resume_min_ticks: i64,
    identity: WebPlaybackClientIdentity,
    remote_ip: Option<String>,
    last_db_event_persisted_at: std::time::Instant,
    last_admission_renewed_at: std::time::Instant,
    last_event_unix_secs: i64,
    last_webhook_progress_unix_secs: i64,
}

impl WebPlaybackEventSnapshot {
    fn record_seen_event_id(&mut self, event_id: &str) {
        if self.seen_event_ids.iter().any(|seen| seen == event_id) {
            return;
        }
        if self.seen_event_ids.len() >= WEB_PLAYBACK_SEEN_EVENT_IDS_CAP {
            self.seen_event_ids.pop_front();
        }
        self.seen_event_ids.push_back(event_id.to_owned());
    }
}

static WEB_PLAYBACK_EVENT_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<WebPlaybackEventCacheKey, WebPlaybackEventSnapshot>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static HOME_TOP_ITEM_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

pub(super) struct HomeInvalidationCheck<'a> {
    pub(super) server_id: &'a str,
    pub(super) user_id: &'a str,
    pub(super) item_id: &'a str,
    pub(super) state_name: &'a str,
    pub(super) previous_state: Option<&'a str>,
    pub(super) previous_position_ticks: Option<i64>,
    pub(super) position_ticks: i64,
    pub(super) resume_min_ticks: i64,
    pub(super) is_played_changed: bool,
    pub(super) container_scope_changed: bool,
}

/// True when a playback event can change the user's Home rails (Continue Watching / Next Up /
/// Recently Played), and updates the per-user top Continue Watching item tracker.
///
/// Steady-state `PLAYING -> PLAYING` progress ticks for an item already at the top of Continue
/// Watching that do not flip `is_played` or cross `resume_min_ticks` leave the Home cache warm.
pub(super) fn playback_event_changes_home(check: HomeInvalidationCheck<'_>) -> bool {
    let state_changed = check.previous_state != Some(check.state_name);
    let is_stopped = check.state_name == "STOPPED";
    let crossed_resume_threshold = check.previous_position_ticks.is_some_and(|previous| {
        (previous < check.resume_min_ticks) != (check.position_ticks < check.resume_min_ticks)
    });
    let mut cache = HOME_TOP_ITEM_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (check.server_id.to_owned(), check.user_id.to_owned());
    let already_top = cache
        .get(&key)
        .is_some_and(|top_item_id| top_item_id == check.item_id);
    if check.is_played_changed {
        cache.remove(&key);
    } else if !already_top {
        if cache.len() >= HOME_TOP_ITEM_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(key, check.item_id.to_owned());
    }
    state_changed
        || is_stopped
        || check.is_played_changed
        || check.container_scope_changed
        || crossed_resume_threshold
        || !already_top
}

fn is_playback_seek(
    previous_position_ticks: i64,
    new_position_ticks: i64,
    elapsed_secs: i64,
) -> bool {
    if new_position_ticks < previous_position_ticks {
        return true;
    }
    let delta = new_position_ticks.saturating_sub(previous_position_ticks);
    let max_steady_advance = elapsed_secs
        .max(1)
        .saturating_mul(PLAYBACK_SEEK_MAX_SPEED_TICKS_PER_SECOND)
        .saturating_add(PLAYBACK_SEEK_GRACE_TICKS);
    delta > max_steady_advance
}

fn can_coalesce_web_playback_heartbeat(
    snapshot: &WebPlaybackEventSnapshot,
    request: &WebPlaybackEventRequest,
    now: std::time::Instant,
    occurred_at: i64,
) -> bool {
    if !matches!(request.state, LuxPlaybackState::Playing) || snapshot.last_state != "PLAYING" {
        return false;
    }
    if occurred_at > snapshot.session.expires_at {
        return false;
    }
    if now.saturating_duration_since(snapshot.last_db_event_persisted_at)
        >= WEB_PLAYBACK_HEARTBEAT_COALESCE_WINDOW
    {
        return false;
    }
    if now.saturating_duration_since(snapshot.last_admission_renewed_at)
        >= WEB_PLAYBACK_HEARTBEAT_COALESCE_WINDOW
    {
        return false;
    }
    if occurred_at.saturating_sub(snapshot.last_webhook_progress_unix_secs)
        >= WEB_PLAYBACK_WEBHOOK_PROGRESS_INTERVAL_SECONDS
    {
        return false;
    }
    if snapshot.last_duration_ticks.is_none() && request.duration_ticks.is_some() {
        return false;
    }
    let elapsed_secs = occurred_at.saturating_sub(snapshot.last_event_unix_secs);
    if is_playback_seek(
        snapshot.last_position_ticks,
        request.position_ticks,
        elapsed_secs,
    ) {
        return false;
    }
    let effective_duration = request.duration_ticks.or(snapshot.last_duration_ticks);
    if effective_duration.is_some_and(|duration| {
        crate::storage::playback_reached_played_threshold(
            request.position_ticks,
            duration,
            snapshot.played_percent,
        )
    }) {
        return false;
    }
    if (snapshot.last_position_ticks < snapshot.resume_min_ticks)
        != (request.position_ticks < snapshot.resume_min_ticks)
    {
        return false;
    }
    true
}

enum FastWebEventDecision {
    CoalescedAccepted {
        session: StoredWebPlaybackSession,
        identity: WebPlaybackClientIdentity,
        remote_ip: Option<String>,
        previous_position_ticks: i64,
        duration_ticks: Option<i64>,
        played_percent: i64,
        resume_min_ticks: i64,
    },
    Duplicate {
        session: StoredWebPlaybackSession,
        needs_admission_renew: bool,
    },
    Stale,
    PersistToDb,
}

fn try_claim_coalesced_web_playback_event(
    key: &WebPlaybackEventCacheKey,
    request: &WebPlaybackEventRequest,
    now: std::time::Instant,
    occurred_at: i64,
) -> FastWebEventDecision {
    let mut cache = WEB_PLAYBACK_EVENT_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(entry) = cache.get_mut(key) else {
        return FastWebEventDecision::PersistToDb;
    };
    if occurred_at > entry.session.expires_at {
        return FastWebEventDecision::PersistToDb;
    }
    if entry
        .seen_event_ids
        .iter()
        .any(|seen| seen == &request.event_id)
    {
        if matches!(request.state, LuxPlaybackState::Stopped) {
            return FastWebEventDecision::PersistToDb;
        }
        let needs_admission_renew = now.saturating_duration_since(entry.last_admission_renewed_at)
            >= WEB_PLAYBACK_HEARTBEAT_COALESCE_WINDOW;
        return FastWebEventDecision::Duplicate {
            session: entry.session.clone(),
            needs_admission_renew,
        };
    }
    if request.sequence <= entry.last_sequence {
        return if request.sequence > entry.last_persisted_sequence {
            FastWebEventDecision::Stale
        } else {
            FastWebEventDecision::PersistToDb
        };
    }
    if !can_coalesce_web_playback_heartbeat(entry, request, now, occurred_at) {
        return FastWebEventDecision::PersistToDb;
    }
    let previous_position_ticks = entry.last_position_ticks;
    let duration_ticks = request.duration_ticks.or(entry.last_duration_ticks);
    entry.last_sequence = request.sequence;
    entry.record_seen_event_id(&request.event_id);
    entry.last_position_ticks = entry.last_position_ticks.max(request.position_ticks);
    entry.last_duration_ticks = duration_ticks;
    entry.last_event_unix_secs = occurred_at;
    FastWebEventDecision::CoalescedAccepted {
        session: entry.session.clone(),
        identity: entry.identity.clone(),
        remote_ip: entry.remote_ip.clone(),
        previous_position_ticks,
        duration_ticks,
        played_percent: entry.played_percent,
        resume_min_ticks: entry.resume_min_ticks,
    }
}

fn remove_web_playback_event_snapshot(server_id: &str, user_id: &str, session_id: &str) {
    let mut cache = WEB_PLAYBACK_EVENT_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.remove(&(
        server_id.to_owned(),
        user_id.to_owned(),
        session_id.to_owned(),
    ));
}

fn mark_web_playback_admission_renewed(
    key: &WebPlaybackEventCacheKey,
    renewed_at: std::time::Instant,
    expires_at: Option<i64>,
) {
    let mut cache = WEB_PLAYBACK_EVENT_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = cache.get_mut(key) {
        entry.last_admission_renewed_at = renewed_at;
        if let Some(expires_at) = expires_at {
            entry.session.expires_at = entry.session.expires_at.max(expires_at);
        }
    }
}

fn web_playback_duplicate_needs_admission_renew(
    key: &WebPlaybackEventCacheKey,
    now: std::time::Instant,
) -> bool {
    let cache = WEB_PLAYBACK_EVENT_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.get(key).is_none_or(|entry| {
        now.saturating_duration_since(entry.last_admission_renewed_at)
            >= WEB_PLAYBACK_HEARTBEAT_COALESCE_WINDOW
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct WebPlaybackEventRequest {
    event_id: String,
    sequence: i64,
    state: LuxPlaybackState,
    position_ticks: i64,
    duration_ticks: Option<i64>,
}

/// The client's User-Agent exactly as received, when it can be forwarded to a media probe.
///
/// The value is never trimmed or normalized: providers that bind a media link to the requesting
/// UA compare the bytes, so any rewrite would break the binding. Only values that a plugin can
/// safely receive as an argv entry are forwarded, and the value is never logged.
pub(in super::super) fn client_user_agent(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .filter(|value| crate::application::plugins::valid_media_probe_user_agent(value))
}

pub(in super::super) async fn lux_web_playback_event(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<WebPlaybackEventRequest>,
) -> JsonResult {
    if request.event_id.is_empty()
        || request.sequence < 0
        || request.position_ticks < 0
        || request.duration_ticks.is_some_and(|value| value < 0)
    {
        return Err(ApiError::from(web_playback_error(
            &headers,
            WebPlaybackSessionError::Invalid("invalid web playback event".to_owned()),
        )));
    }
    let service = state.web_playback();
    let user_id = user.id.to_string();
    let cache_key = (state.server_id.clone(), user_id.clone(), session_id.clone());
    let now = std::time::Instant::now();
    let occurred_at = current_unix_timestamp();

    match try_claim_coalesced_web_playback_event(&cache_key, &request, now, occurred_at) {
        FastWebEventDecision::CoalescedAccepted {
            session,
            identity,
            remote_ip,
            previous_position_ticks,
            duration_ticks,
            played_percent,
            resume_min_ticks,
        } => {
            let effects = state
                .playback_progress()
                .record(NewPlaybackEvent {
                    user_id: &session.user_id,
                    item_id: &session.item_id,
                    media_source_id: session.media_source_id.as_deref(),
                    play_session_id: &session.play_session_id,
                    device_id: &identity.device_id,
                    client: Some(&identity.client),
                    device_name: identity.device_name.as_deref(),
                    client_version: identity.client_version.as_deref(),
                    device_type: identity.device_type.as_deref(),
                    remote_ip: remote_ip.as_deref(),
                    state: request.state.as_str(),
                    position_ticks: request.position_ticks,
                    duration_ticks,
                    played_percent,
                    is_paused: false,
                    previous_state: Some("PLAYING"),
                    previous_position_ticks: Some(previous_position_ticks),
                    renew_admission: false,
                })
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let home_changed = playback_event_changes_home(HomeInvalidationCheck {
                server_id: &state.server_id,
                user_id: &session.user_id,
                item_id: &session.item_id,
                state_name: request.state.as_str(),
                previous_state: Some("PLAYING"),
                previous_position_ticks: Some(previous_position_ticks),
                position_ticks: request.position_ticks,
                resume_min_ticks,
                is_played_changed: effects.is_played_changed,
                container_scope_changed: effects.container_scope.is_some(),
            });
            if home_changed {
                state.home().invalidate_user(&session.user_id);
            }
            state
                .user_events
                .publish_progress_coalesced(&session.user_id, &session.item_id)
                .await;
            return Ok(Json(json!({
                "accepted": true,
                "duplicate": false,
                "stale": false,
            })));
        }
        FastWebEventDecision::Duplicate {
            session,
            needs_admission_renew,
        } => {
            if needs_admission_renew {
                service
                    .renew_playback_session_admission(&session.user_id, &session.play_session_id)
                    .await
                    .api_err(&headers)?;
                mark_web_playback_admission_renewed(&cache_key, now, None);
            }
            return Ok(Json(json!({
                "accepted": false,
                "duplicate": true,
                "stale": false,
            })));
        }
        FastWebEventDecision::Stale => {
            return Ok(Json(json!({
                "accepted": false,
                "duplicate": false,
                "stale": true,
            })));
        }
        FastWebEventDecision::PersistToDb => {}
    }

    let (claim, session) = service
        .claim_event(WebPlaybackEvent {
            session_id: &session_id,
            user_id: &user_id,
            event_id: &request.event_id,
            sequence: request.sequence,
            state: request.state.as_str(),
            position_ticks: request.position_ticks,
            duration_ticks: request.duration_ticks,
        })
        .await
        .api_err(&headers)?;
    let session = session.ok_or(StatusCode::NOT_FOUND)?;
    let mut admission_renewed_in_record = false;
    if claim == WebPlaybackEventClaim::Accepted {
        let database = state.database();
        let (previous_session, remote_ip, identity, (played_percent, resume_min_ticks)) = tokio::try_join!(
            async {
                state
                    .playback_progress()
                    .find_session(&user_id, &session.play_session_id)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            },
            async { Ok::<_, StatusCode>(request_client_ip(&headers, &state).await) },
            resolve_web_playback_client_identity(&headers, &state),
            async {
                database
                    .home_resume_settings(&user_id)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            },
        )?;
        let activity_event =
            playback_activity_event_type(previous_session.as_ref(), request.state.as_str());
        let resumed = playback_resumed(previous_session.as_ref(), request.state.as_str());
        let webhook_event = webhook_event_type_for_playback(
            activity_event,
            should_publish_playback_progress(
                previous_session.as_ref(),
                request.state.as_str(),
                request.position_ticks,
                occurred_at,
            ),
        );
        let activity_remote_ip = remote_ip.as_deref().or_else(|| {
            previous_session
                .as_ref()
                .and_then(|session| session.remote_ip.as_deref())
        });
        let previous_state = previous_session
            .as_ref()
            .map(|previous| previous.state.as_str());
        let previous_position_ticks = previous_session
            .as_ref()
            .map(|previous| previous.position_ticks);
        let will_flush_progress_immediately = !matches!(request.state, LuxPlaybackState::Stopped)
            && (previous_state != Some(request.state.as_str())
                || request.duration_ticks.is_some_and(|duration| {
                    crate::storage::playback_reached_played_threshold(
                        request.position_ticks,
                        duration,
                        played_percent,
                    )
                })
                || previous_position_ticks.is_some_and(|previous| {
                    (previous < resume_min_ticks) != (request.position_ticks < resume_min_ticks)
                }));
        let effects = state
            .playback_progress()
            .record(NewPlaybackEvent {
                user_id: &session.user_id,
                item_id: &session.item_id,
                media_source_id: session.media_source_id.as_deref(),
                play_session_id: &session.play_session_id,
                device_id: &identity.device_id,
                client: Some(&identity.client),
                device_name: identity.device_name.as_deref(),
                client_version: identity.client_version.as_deref(),
                device_type: identity.device_type.as_deref(),
                remote_ip: remote_ip.as_deref(),
                state: request.state.as_str(),
                position_ticks: request.position_ticks,
                duration_ticks: request.duration_ticks,
                played_percent,
                is_paused: matches!(request.state, LuxPlaybackState::Paused),
                previous_state,
                previous_position_ticks,
                renew_admission: will_flush_progress_immediately,
            })
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        admission_renewed_in_record = will_flush_progress_immediately;
        if effects.is_played_changed
            && let Some(scope) = effects.container_scope.as_ref()
        {
            database
                .sync_played_container_states_for_scope(&session.user_id, scope)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
        // A remote `.strm` may play from its own URL, so the browser never requests Lux's media
        // entry and the media-info probe would never run. Entering playback is the web equivalent
        // of the Emby `PLAYING` callback: it fills the played source's media information even
        // when the bytes come straight from the target.
        let entering_playback = matches!(request.state, LuxPlaybackState::Playing)
            && previous_session
                .as_ref()
                .is_none_or(|previous| previous.state != "PLAYING");
        if entering_playback && let Some(source_id) = session.media_source_id.as_deref() {
            state.strm_probe().schedule_playback_probe(
                &session.item_id,
                source_id,
                client_user_agent(&headers),
            );
        }
        if let Some(hexgate) = state.hexgate() {
            let external_url = if matches!(request.state, LuxPlaybackState::Stopped)
                && request.position_ticks > 0
                && request.position_ticks < 150_000_000
            {
                state
                    .catalog()
                    .find_item(
                        AccessPrincipal::new(user.id, user.is_admin),
                        &session.item_id,
                    )
                    .await
                    .ok()
                    .flatten()
                    .and_then(|item| {
                        session
                            .media_source_id
                            .as_deref()
                            .and_then(|sid| item.media_sources.iter().find(|s| s.id == sid))
                            .or_else(|| item.media_sources.iter().find(|s| s.is_default))
                            .or_else(|| item.media_sources.first())
                            .and_then(|s| s.external_url.clone())
                    })
            } else {
                None
            };
            let hex_state = if entering_playback {
                "PLAYING"
            } else if matches!(request.state, LuxPlaybackState::Playing) {
                "PROGRESS"
            } else {
                request.state.as_str()
            };
            crate::application::hexgate_bridges::record_lux_playback_event_to_hexgate(
                hexgate,
                &session.user_id,
                &session.item_id,
                &session.play_session_id,
                activity_remote_ip.unwrap_or(""),
                client_user_agent(&headers).unwrap_or(""),
                hex_state,
                request.position_ticks,
                external_url.as_deref(),
            )
            .await;
        }
        // Only invalidate this user's Home cache when the event can actually alter Home rails.
        let home_changed = playback_event_changes_home(HomeInvalidationCheck {
            server_id: &state.server_id,
            user_id: &session.user_id,
            item_id: &session.item_id,
            state_name: request.state.as_str(),
            previous_state,
            previous_position_ticks,
            position_ticks: request.position_ticks,
            resume_min_ticks,
            is_played_changed: effects.is_played_changed,
            container_scope_changed: effects.container_scope.is_some(),
        });
        if home_changed {
            state.home().invalidate_user(&session.user_id);
        }
        state
            .user_events
            .publish_progress_coalesced(&session.user_id, &session.item_id)
            .await;
        // A played flip changes the episode, season, series and library played
        // markers, which the narrow progress refresh does not cover. Notify the
        // user's other tabs with the full user-level item scope.
        if effects.is_played_changed {
            state
                .user_events
                .publish_for_user(UserEventScope::Item, &session.user_id);
        }
        if let Some(event_type) = activity_event {
            record_activity_event(
                Some(database),
                &state.admin_events,
                &user_id,
                event_type,
                Some(&session.item_id),
                playback_activity_metadata(&identity, request.state.as_str(), activity_remote_ip),
            )
            .await;
        }
        if let Some(event_type) = webhook_event {
            let played_to_completion =
                (event_type == WebhookEventType::PlaybackStopped).then(|| {
                    request.duration_ticks.is_some_and(|duration| {
                        duration > 0
                            && request.position_ticks.saturating_mul(10)
                                >= duration.saturating_mul(9)
                    })
                });
            publish_playback_webhook(
                &state,
                event_type,
                occurred_at,
                &session.item_id,
                session.media_source_id.as_deref(),
                &session.play_session_id,
                Some(identity.device_id.as_str()),
                request.state.as_str(),
                request.position_ticks,
                request.duration_ticks,
                matches!(request.state, LuxPlaybackState::Paused),
                Some(&identity.client),
                identity.device_name.as_deref(),
                identity.device_type.as_deref(),
                identity.client_version.as_deref(),
                &user.display_name,
                AccessPrincipal::new(user.id, user.is_admin),
                web_playback_notification_method(&session),
                activity_remote_ip,
                resumed,
                played_to_completion,
            )
            .await;
        }
        if matches!(request.state, LuxPlaybackState::Stopped) {
            remove_web_playback_event_snapshot(&state.server_id, &user_id, &session_id);
        } else {
            let mut cache = WEB_PLAYBACK_EVENT_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut seen_event_ids = cache
                .get(&cache_key)
                .map(|existing| existing.seen_event_ids.clone())
                .unwrap_or_default();
            if !seen_event_ids.iter().any(|seen| seen == &request.event_id) {
                if seen_event_ids.len() >= WEB_PLAYBACK_SEEN_EVENT_IDS_CAP {
                    seen_event_ids.pop_front();
                }
                seen_event_ids.push_back(request.event_id.clone());
            }
            let last_webhook_progress_unix_secs =
                if webhook_event == Some(WebhookEventType::PlaybackProgress) {
                    occurred_at
                } else {
                    previous_session
                        .as_ref()
                        .map(|previous| previous.last_event_at)
                        .unwrap_or(occurred_at)
                };
            if !cache.contains_key(&cache_key)
                && cache.len() >= WEB_PLAYBACK_EVENT_CACHE_MAX_ENTRIES
            {
                cache.clear();
            }
            cache.insert(
                cache_key.clone(),
                WebPlaybackEventSnapshot {
                    session: session.clone(),
                    last_state: request.state.as_str(),
                    last_sequence: request.sequence,
                    last_persisted_sequence: request.sequence,
                    seen_event_ids,
                    last_position_ticks: request.position_ticks,
                    last_duration_ticks: request.duration_ticks.or_else(|| {
                        previous_session
                            .as_ref()
                            .and_then(|previous| previous.duration_ticks)
                    }),
                    played_percent,
                    resume_min_ticks,
                    identity,
                    remote_ip,
                    last_db_event_persisted_at: now,
                    last_admission_renewed_at: now,
                    last_event_unix_secs: occurred_at,
                    last_webhook_progress_unix_secs,
                },
            );
        }
    }
    if matches!(
        claim,
        WebPlaybackEventClaim::Accepted | WebPlaybackEventClaim::Duplicate
    ) {
        if matches!(request.state, LuxPlaybackState::Stopped) {
            remove_web_playback_event_snapshot(&state.server_id, &user_id, &session_id);
            service
                .stop(&session.id, &session.user_id)
                .await
                .api_err(&headers)?;
        } else if !admission_renewed_in_record
            && (claim == WebPlaybackEventClaim::Accepted
                || web_playback_duplicate_needs_admission_renew(&cache_key, now))
        {
            service
                .renew_playback_session_admission(&session.user_id, &session.play_session_id)
                .await
                .api_err(&headers)?;
            mark_web_playback_admission_renewed(&cache_key, now, None);
        }
    }
    Ok(Json(json!({
        "accepted": claim == WebPlaybackEventClaim::Accepted,
        "duplicate": claim == WebPlaybackEventClaim::Duplicate,
        "stale": claim == WebPlaybackEventClaim::Stale,
    })))
}

fn web_playback_notification_method(
    session: &crate::storage::StoredWebPlaybackSession,
) -> Option<&'static str> {
    if session.plan != "SERVER_HLS" {
        return None;
    }
    if session.tier <= i64::from(ServerTier::Remux.number()) {
        Some("DirectStream")
    } else {
        Some("Transcode")
    }
}

pub(in super::super) async fn lux_web_playback_heartbeat(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let user_id = user.id.to_string();
    let expires_at = state
        .web_playback()
        .heartbeat(&session_id, &user_id)
        .await
        .api_err(&headers)?;
    mark_web_playback_admission_renewed(
        &(state.server_id.clone(), user_id, session_id.clone()),
        std::time::Instant::now(),
        Some(expires_at),
    );
    Ok(Json(json!({
        "sessionId": session_id,
        "expiresAt": expires_at,
    })))
}

/// Read-only live statistics for the player's information panel.
///
/// This is a `GET`, so it carries no CSRF token and performs no writes: it never extends the
/// session, never starts FFmpeg and never admits a playback request.
pub(in super::super) async fn lux_web_playback_stats(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let stats = state
        .web_playback()
        .stats(&session_id, &user.id.to_string())
        .await
        .api_err(&headers)?;
    Ok(Json(web_playback_stats_json(&stats)))
}

pub(in super::super) fn web_playback_stats_json(
    stats: &crate::application::playback::session::WebPlaybackStats,
) -> Value {
    let session = &stats.session;
    json!({
        "sessionId": session.id,
        "playSessionId": session.play_session_id,
        "sourceId": session.media_source_id,
        "plan": session.plan,
        "tier": session.tier,
        "state": session.state,
        "expiresAt": session.expires_at,
        "output": {
            "container": session.transcoding_container,
            "videoCodec": session.video_codec,
            "audioCodec": session.audio_codec,
            "videoBitrate": session.video_bitrate,
            "audioBitrate": session.audio_bitrate,
            // The stored plan does not carry dimensions, so they come from the source probe and
            // the encoder's captured scale cap; both are `null` for an unprobed source.
            "videoWidth": stats.video_width,
            "videoHeight": stats.video_height,
        },
        "progress": stats.progress.as_ref().map(|progress| json!({
            "generation": progress.generation,
            "frame": progress.frame,
            "fps": progress.fps,
            "bitrateKbps": progress.bitrate_kbps,
            "totalSize": progress.total_size,
            "outTimeSeconds": progress
                .out_time_us
                .map(|micros| micros as f64 / 1_000_000.0),
            "speed": progress.speed,
            "duplicatedFrames": progress.duplicated_frames,
            "droppedFrames": progress.dropped_frames,
            "finished": progress.finished,
            "updatedAt": progress.updated_at_ms,
            "latestSegmentBitrateKbps": stats.latest_segment_bitrate_kbps,
            "directoryBytes": stats.directory_bytes,
            "averageBitrateKbps": stats
                .directory_bytes
                .zip(progress.out_time_us)
                .filter(|(_, micros)| *micros > 0)
                .map(|(bytes, micros)| bytes as f64 * 8.0 * 1_000.0 / micros as f64),
        })),
    })
}

pub(in super::super) async fn lux_delete_web_playback_session(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let user_id = user.id.to_string();
    remove_web_playback_event_snapshot(&state.server_id, &user_id, &session_id);
    state
        .web_playback()
        .stop(&session_id, &user_id)
        .await
        .api_err(&headers)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(in super::super) enum LuxPlaybackState {
    #[default]
    Playing,
    Paused,
    Stopped,
}

impl LuxPlaybackState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Playing => "PLAYING",
            Self::Paused => "PAUSED",
            Self::Stopped => "STOPPED",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxProgressRequest {
    position_ticks: i64,
    duration_ticks: Option<i64>,
    #[serde(default)]
    state: LuxPlaybackState,
    #[serde(default)]
    play_method: Option<String>,
}

pub(in super::super) async fn lux_post_progress(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxProgressRequest>,
) -> ApiResult<StatusCode> {
    if request.position_ticks < 0 || request.duration_ticks.is_some_and(|duration| duration < 0) {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return Ok(StatusCode::NO_CONTENT);
    }
    // The web player posts progress every ~10 s for the same item, so this tick may reuse a recent
    // "allowed" answer instead of re-reading library access and content restrictions.
    if !state
        .access()
        .can_view_item_cached(AccessPrincipal::new(user.id, user.is_admin), &item_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let database = state.database();
    let user_id = user.id.to_string();
    let play_session_id = format!("lux-web:{user_id}:{item_id}");
    let playback_state = request.state;
    let (previous_session, remote_ip, identity, (played_percent, resume_min_ticks)) = tokio::try_join!(
        async {
            state
                .playback_progress()
                .find_session(&user_id, &play_session_id)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async { Ok::<_, StatusCode>(request_client_ip(&headers, &state).await) },
        resolve_web_playback_client_identity(&headers, &state),
        async {
            database
                .home_resume_settings(&user_id)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    )?;
    let activity_event =
        playback_activity_event_type(previous_session.as_ref(), playback_state.as_str());
    let resumed = playback_resumed(previous_session.as_ref(), playback_state.as_str());
    let occurred_at = current_unix_timestamp();
    let webhook_event = webhook_event_type_for_playback(
        activity_event,
        should_publish_playback_progress(
            previous_session.as_ref(),
            playback_state.as_str(),
            request.position_ticks,
            occurred_at,
        ),
    );
    let activity_remote_ip = remote_ip.as_deref().or_else(|| {
        previous_session
            .as_ref()
            .and_then(|session| session.remote_ip.as_deref())
    });
    let effects = state
        .playback_progress()
        .record(NewPlaybackEvent {
            user_id: &user_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: &play_session_id,
            device_id: &identity.device_id,
            client: Some(&identity.client),
            device_name: identity.device_name.as_deref(),
            client_version: identity.client_version.as_deref(),
            device_type: identity.device_type.as_deref(),
            remote_ip: remote_ip.as_deref(),
            state: playback_state.as_str(),
            position_ticks: request.position_ticks,
            duration_ticks: request.duration_ticks,
            played_percent,
            is_paused: matches!(playback_state, LuxPlaybackState::Paused),
            previous_state: previous_session
                .as_ref()
                .map(|previous| previous.state.as_str()),
            previous_position_ticks: previous_session
                .as_ref()
                .map(|previous| previous.position_ticks),
            renew_admission: false,
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if effects.is_played_changed
        && let Some(scope) = effects.container_scope.as_ref()
    {
        database
            .sync_played_container_states_for_scope(&user_id, scope)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    let home_changed = playback_event_changes_home(HomeInvalidationCheck {
        server_id: &state.server_id,
        user_id: &user_id,
        item_id: &item_id,
        state_name: playback_state.as_str(),
        previous_state: previous_session
            .as_ref()
            .map(|previous| previous.state.as_str()),
        previous_position_ticks: previous_session
            .as_ref()
            .map(|previous| previous.position_ticks),
        position_ticks: request.position_ticks,
        resume_min_ticks,
        is_played_changed: effects.is_played_changed,
        container_scope_changed: effects.container_scope.is_some(),
    });
    if home_changed {
        state.home().invalidate_user(&user_id);
        state.user_events.publish_home_coalesced_for(&user_id).await;
    }
    if let Some(event_type) = activity_event {
        record_activity_event(
            Some(database),
            &state.admin_events,
            &user_id,
            event_type,
            Some(&item_id),
            playback_activity_metadata(&identity, playback_state.as_str(), activity_remote_ip),
        )
        .await;
    }
    if let Some(event_type) = webhook_event {
        let played_to_completion = (event_type == WebhookEventType::PlaybackStopped).then(|| {
            request.duration_ticks.is_some_and(|duration| {
                duration > 0
                    && request.position_ticks.saturating_mul(10) >= duration.saturating_mul(9)
            })
        });
        publish_playback_webhook(
            &state,
            event_type,
            occurred_at,
            &item_id,
            None,
            &play_session_id,
            Some(identity.device_id.as_str()),
            playback_state.as_str(),
            request.position_ticks,
            request.duration_ticks,
            matches!(playback_state, LuxPlaybackState::Paused),
            Some(&identity.client),
            identity.device_name.as_deref(),
            identity.device_type.as_deref(),
            identity.client_version.as_deref(),
            &user.display_name,
            AccessPrincipal::new(user.id, user.is_admin),
            request.play_method.as_deref(),
            activity_remote_ip,
            resumed,
            played_to_completion,
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::{
        extract::{Path, State},
        http::StatusCode,
    };

    use super::{WebUser, lux_get_playback, validate_web_audio_stream_for_item};
    use crate::{
        api::AppState,
        application::{
            catalog::{CatalogItem, CatalogSource, CatalogStream},
            libraries::LibraryService,
            setup::SetupService,
        },
        auth::{emby::EmbyAuthService, sessions::WebAuthService},
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    fn sample_item_with_streams() -> CatalogItem {
        CatalogItem {
            id: "item-audio".to_owned(),
            library_id: "lib-1".to_owned(),
            item_type: "MOVIE".to_owned(),
            parent_id: None,
            series_id: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            title: "Sample".to_owned(),
            sort_title: "Sample".to_owned(),
            original_title: None,
            overview: None,
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            provider_ids: BTreeMap::new(),
            season_count: None,
            episode_count: None,
            production_year: None,
            rating: None,
            rating_source: None,
            runtime_ticks: None,
            added_at: 0,
            updated_at: 0,
            poster_image_tag: None,
            series_primary_image_tag: None,
            series_fanart_image_tags: Vec::new(),
            series_logo_image_tag: None,
            series_thumb_image_tag: None,
            fanart_image_tag: None,
            fanart_image_tags: Vec::new(),
            thumb_image_tag: None,
            logo_image_tag: None,
            banner_image_tag: None,
            disc_image_tag: None,
            art_image_tag: None,
            wallpaper_image_tag: None,
            media_sources: vec![CatalogSource {
                id: "source-1".to_owned(),
                source_kind: "LOCAL_FILE".to_owned(),
                file_name: Some("sample.mkv".to_owned()),
                container: Some("mkv".to_owned()),
                size: Some(1_000),
                external_url: None,
                edition_name: None,
                quality_label: None,
                bitrate: None,
                duration_ticks: None,
                is_default: true,
                probe_status: "READY".to_owned(),
                streams: vec![
                    CatalogStream {
                        index: 0,
                        stream_type: "VIDEO".to_owned(),
                        codec: Some("h264".to_owned()),
                        language: None,
                        title: None,
                        is_external: false,
                        is_default: true,
                        is_forced: false,
                        details: BTreeMap::new(),
                    },
                    CatalogStream {
                        index: 1,
                        stream_type: "AUDIO".to_owned(),
                        codec: Some("aac".to_owned()),
                        language: Some("eng".to_owned()),
                        title: None,
                        is_external: false,
                        is_default: true,
                        is_forced: false,
                        details: BTreeMap::new(),
                    },
                ],
                chapters: Vec::new(),
            }],
            has_recent_playback: false,
            recent_arrival_rank: None,
        }
    }

    #[test]
    fn validate_web_audio_stream_for_item_matches_stream_and_error_statuses() {
        let item = sample_item_with_streams();

        assert_eq!(
            validate_web_audio_stream_for_item(&item, "source-1", None).ok(),
            Some(None)
        );
        assert_eq!(
            validate_web_audio_stream_for_item(&item, "source-1", Some(1)).ok(),
            Some(Some(1))
        );
        assert_eq!(
            validate_web_audio_stream_for_item(&item, "source-1", Some(-1))
                .expect_err("negative audio index")
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            validate_web_audio_stream_for_item(&item, "source-1", Some(0))
                .expect_err("video stream index")
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            validate_web_audio_stream_for_item(&item, "source-1", Some(9))
                .expect_err("missing audio stream index")
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            validate_web_audio_stream_for_item(&item, "missing-source", Some(1))
                .expect_err("missing source")
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn lux_get_playback_reads_user_state_and_active_session_concurrently()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let setup = SetupService::new(database.clone())?;
        let user = setup.complete("Admin", "Admin", "correct password").await?;
        let app_state = AppState::ready(
            config,
            database.clone(),
            setup,
            WebAuthService::new(database.clone())?,
            EmbyAuthService::new(database.clone())?,
        );
        let state = app_state.as_ready().ok_or("test state is not ready")?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let item_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Concurrent Playback', 'concurrent playback', 'LOCAL_CONFIRMED')",
        )
        .bind(&item_id)
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        let user_id = user.id.to_string();
        database
            .set_user_item_favorite(&user_id, &item_id, true)
            .await?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(1_700_000_123);
        sqlx::query(
            "INSERT INTO playback_sessions (
                 id, user_id, item_id, play_session_id, device_id, state, position_ticks,
                 is_paused, started_at, last_event_at
             ) VALUES ('ps-1', ?, ?, 'play-1', 'dev-1', 'PAUSED', 42000, 1, ?, ?)",
        )
        .bind(&user_id)
        .bind(&item_id)
        .bind(now - 10)
        .bind(now)
        .execute(database.pool())
        .await?;

        let response = lux_get_playback(WebUser(user), Path(item_id.clone()), State(state))
            .await
            .map_err(|_| "lux_get_playback failed")?;
        let body = response.0;
        assert_eq!(body["itemId"], item_id);
        assert_eq!(body["isFavorite"], true);
        assert_eq!(body["state"], "PAUSED");
        assert_eq!(body["isPaused"], true);
        assert_eq!(body["lastEventAt"], now);

        app_state.shutdown_background_workers().await;
        Ok(())
    }

    #[test]
    fn rewrite_hls_manifest_rewrites_uri_and_segment_lines_preserving_whitespace() {
        let manifest = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:7\n",
            "#EXT-X-MAP:URI=\"init.mp4\"\n",
            "#EXTINF:4.000,\n",
            "  segment_000001.m4s  \n",
            "\n",
            "#EXT-X-ENDLIST\n",
        );
        let rewritten =
            super::rewrite_hls_manifest(manifest, |asset| Some(format!("/signed/{asset}?sig=ok")))
                .expect("manifest rewrite");
        assert_eq!(
            rewritten,
            concat!(
                "#EXTM3U\n",
                "#EXT-X-VERSION:7\n",
                "#EXT-X-MAP:URI=\"/signed/init.mp4?sig=ok\"\n",
                "#EXTINF:4.000,\n",
                "  /signed/segment_000001.m4s?sig=ok  \n",
                "\n",
                "#EXT-X-ENDLIST\n",
            )
        );
    }

    #[test]
    fn web_playback_heartbeat_coalescing_throttles_steady_ticks_but_persists_transitions_and_seeks()
    {
        use super::{
            HomeInvalidationCheck, LuxPlaybackState, WEB_PLAYBACK_HEARTBEAT_COALESCE_WINDOW,
            WebPlaybackClientIdentity, WebPlaybackEventRequest, WebPlaybackEventSnapshot,
            can_coalesce_web_playback_heartbeat, playback_event_changes_home,
        };
        use crate::storage::StoredWebPlaybackSession;
        use std::{
            collections::VecDeque,
            time::{Duration, Instant},
        };

        let now = Instant::now();
        let snapshot = WebPlaybackEventSnapshot {
            session: StoredWebPlaybackSession {
                id: "sess-1".to_owned(),
                user_id: "user-1".to_owned(),
                item_id: "item-1".to_owned(),
                media_source_id: Some("src-1".to_owned()),
                play_session_id: "lux-web:sess-1".to_owned(),
                tier: 0,
                plan: "DIRECT".to_owned(),
                state: "ACTIVE".to_owned(),
                temp_dir: None,
                is_admin: false,
                expires_at: 2_000,
                last_heartbeat_at: 1_000,
                last_sequence: 1,
                video_codec: None,
                audio_codec: None,
                video_bitrate: None,
                audio_bitrate: None,
                transcoding_container: None,
                created_at: 1_000,
                updated_at: 1_000,
            },
            last_state: "PLAYING",
            last_sequence: 1,
            last_persisted_sequence: 1,
            seen_event_ids: VecDeque::from(["evt-1".to_owned()]),
            last_position_ticks: 1_500_000_000,
            last_duration_ticks: Some(10_000_000_000),
            played_percent: 90,
            resume_min_ticks: 1_200_000_000,
            identity: WebPlaybackClientIdentity::web_default(),
            remote_ip: None,
            last_db_event_persisted_at: now,
            last_admission_renewed_at: now,
            last_event_unix_secs: 1_000,
            last_webhook_progress_unix_secs: 1_000,
        };

        // Steady-state 10s PLAYING tick -> coalesced.
        let steady = WebPlaybackEventRequest {
            event_id: "evt-2".to_owned(),
            sequence: 2,
            state: LuxPlaybackState::Playing,
            position_ticks: 1_600_000_000,
            duration_ticks: Some(10_000_000_000),
        };
        assert!(can_coalesce_web_playback_heartbeat(
            &snapshot,
            &steady,
            now + Duration::from_secs(10),
            1_010
        ));

        // After 30s -> must persist to DB.
        assert!(!can_coalesce_web_playback_heartbeat(
            &snapshot,
            &steady,
            now + WEB_PLAYBACK_HEARTBEAT_COALESCE_WINDOW,
            1_030
        ));

        // State transition (PAUSE / STOP) -> must persist immediately.
        let paused = WebPlaybackEventRequest {
            event_id: "evt-pause".to_owned(),
            sequence: 2,
            state: LuxPlaybackState::Paused,
            position_ticks: 1_600_000_000,
            duration_ticks: Some(10_000_000_000),
        };
        assert!(!can_coalesce_web_playback_heartbeat(
            &snapshot,
            &paused,
            now + Duration::from_secs(5),
            1_005
        ));

        // Backward seek -> must persist immediately.
        let seek_back = WebPlaybackEventRequest {
            event_id: "evt-seek-back".to_owned(),
            sequence: 2,
            state: LuxPlaybackState::Playing,
            position_ticks: 1_300_000_000,
            duration_ticks: Some(10_000_000_000),
        };
        assert!(!can_coalesce_web_playback_heartbeat(
            &snapshot,
            &seek_back,
            now + Duration::from_secs(5),
            1_005
        ));

        // Large forward seek -> must persist immediately.
        let seek_forward = WebPlaybackEventRequest {
            event_id: "evt-seek-fwd".to_owned(),
            sequence: 2,
            state: LuxPlaybackState::Playing,
            position_ticks: 5_000_000_000,
            duration_ticks: Some(10_000_000_000),
        };
        assert!(!can_coalesce_web_playback_heartbeat(
            &snapshot,
            &seek_forward,
            now + Duration::from_secs(5),
            1_005
        ));

        // Reaching played threshold -> must persist immediately.
        let near_end = WebPlaybackEventRequest {
            event_id: "evt-end".to_owned(),
            sequence: 2,
            state: LuxPlaybackState::Playing,
            position_ticks: 9_100_000_000,
            duration_ticks: Some(10_000_000_000),
        };
        assert!(!can_coalesce_web_playback_heartbeat(
            &snapshot,
            &near_end,
            now + Duration::from_secs(5),
            1_005
        ));

        // Selective Home invalidation: first start invalidates, steady-state tick skips, pause &
        // item switch invalidate.
        let server_id = format!("srv-home-test-{}", uuid::Uuid::now_v7());
        assert!(playback_event_changes_home(HomeInvalidationCheck {
            server_id: &server_id,
            user_id: "u1",
            item_id: "item-a",
            state_name: "PLAYING",
            previous_state: None,
            previous_position_ticks: None,
            position_ticks: 1_500_000_000,
            resume_min_ticks: 1_200_000_000,
            is_played_changed: false,
            container_scope_changed: false,
        }));
        assert!(!playback_event_changes_home(HomeInvalidationCheck {
            server_id: &server_id,
            user_id: "u1",
            item_id: "item-a",
            state_name: "PLAYING",
            previous_state: Some("PLAYING"),
            previous_position_ticks: Some(1_500_000_000),
            position_ticks: 1_600_000_000,
            resume_min_ticks: 1_200_000_000,
            is_played_changed: false,
            container_scope_changed: false,
        }));
        assert!(playback_event_changes_home(HomeInvalidationCheck {
            server_id: &server_id,
            user_id: "u1",
            item_id: "item-a",
            state_name: "PAUSED",
            previous_state: Some("PLAYING"),
            previous_position_ticks: Some(1_600_000_000),
            position_ticks: 1_650_000_000,
            resume_min_ticks: 1_200_000_000,
            is_played_changed: false,
            container_scope_changed: false,
        }));
        assert!(playback_event_changes_home(HomeInvalidationCheck {
            server_id: &server_id,
            user_id: "u1",
            item_id: "item-b",
            state_name: "PLAYING",
            previous_state: Some("PLAYING"),
            previous_position_ticks: Some(1_500_000_000),
            position_ticks: 1_600_000_000,
            resume_min_ticks: 1_200_000_000,
            is_played_changed: false,
            container_scope_changed: false,
        }));
    }
}
