use super::super::users::lux_user_token_from_headers;
use super::*;

pub(in super::super) async fn lux_get_playback(
    WebUser(user): WebUser,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    if !state
        .access()
        .can_view_item(AccessPrincipal::new(user.id, user.is_admin), &item_id)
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
    let item = item_result
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::NOT_FOUND,
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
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
        let Some(manifest) = rewrite_hls_manifest(&manifest, |asset| {
            web_playback_hls_url(service, &session_id, asset, web_playback_resource_expiry())
        }) else {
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
    let (quota_result, metadata_result) =
        tokio::join!(service.hls_within_quota(&session_id), fs::metadata(&path));
    match quota_result {
        Ok(true) => {}
        Ok(false) => {
            let _ = service.stop(&session_id, &session.user_id).await;
            return StatusCode::INSUFFICIENT_STORAGE.into_response();
        }
        Err(error) => return web_playback_error(&headers, error),
    }
    let metadata = match metadata_result {
        Ok(metadata) if metadata.is_file() => metadata,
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
    } else {
        let Ok(file) = fs::File::open(path).await else {
            let _ = service.stop(&session_id, &session.user_id).await;
            return StatusCode::NOT_FOUND.into_response();
        };
        crate::api::buffered_reader_body(
            file,
            metadata.len(),
            crate::api::MEDIA_STREAM_BUFFER_BYTES,
        )
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Cache-Control", "private, no-store")
        .header("Content-Type", content_type)
        .header("Content-Length", metadata.len())
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(in super::super) fn rewrite_hls_manifest(
    manifest: &str,
    mut url_for_asset: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    let mut output = String::with_capacity(manifest.len() + 256);
    for line in manifest.lines() {
        let mut rewritten = line.to_owned();
        if let Some(uri_start) = line.find("URI=\"") {
            let value_start = uri_start + 5;
            let value_end = line[value_start..].find('\"')? + value_start;
            let asset = &line[value_start..value_end];
            let url = url_for_asset(asset)?;
            rewritten.replace_range(value_start..value_end, &url);
        } else if !line.trim_start().starts_with('#') && !line.trim().is_empty() {
            let asset = line.trim();
            let url = url_for_asset(asset)?;
            rewritten = line.replace(asset, &url);
        }
        output.push_str(&rewritten);
        output.push('\n');
    }
    Some(output)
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
    let service = state.web_playback();
    let (claim, session) = service
        .claim_event(WebPlaybackEvent {
            session_id: &session_id,
            user_id: &user.id.to_string(),
            event_id: &request.event_id,
            sequence: request.sequence,
            state: request.state.as_str(),
            position_ticks: request.position_ticks,
            duration_ticks: request.duration_ticks,
        })
        .await
        .api_err(&headers)?;
    let session = session.ok_or(StatusCode::NOT_FOUND)?;
    if claim == WebPlaybackEventClaim::Accepted {
        let database = state.database();
        let user_id = user.id.to_string();
        let (previous_session, remote_ip, identity, played_percent) = tokio::try_join!(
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
                    .user_played_percent(&user_id)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            },
        )?;
        let activity_event =
            playback_activity_event_type(previous_session.as_ref(), request.state.as_str());
        let resumed = playback_resumed(previous_session.as_ref(), request.state.as_str());
        let occurred_at = current_unix_timestamp();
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
        // Progress and played flags only change this user's rails; other users keep their cached
        // home snapshots.
        state.home().invalidate_user(&session.user_id);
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
    }
    if matches!(
        claim,
        WebPlaybackEventClaim::Accepted | WebPlaybackEventClaim::Duplicate
    ) {
        if matches!(request.state, LuxPlaybackState::Stopped) {
            service
                .stop(&session.id, &session.user_id)
                .await
                .api_err(&headers)?;
        } else {
            service
                .renew_playback_session_admission(&session.user_id, &session.play_session_id)
                .await
                .api_err(&headers)?;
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
    let expires_at = state
        .web_playback()
        .heartbeat(&session_id, &user.id.to_string())
        .await
        .api_err(&headers)?;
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
    state
        .web_playback()
        .stop(&session_id, &user.id.to_string())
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
    let (previous_session, remote_ip, identity, played_percent) = tokio::try_join!(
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
                .user_played_percent(&user_id)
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
    state.home().invalidate_user(&user_id);
    state.user_events.publish_home_coalesced_for(&user_id).await;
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
}
