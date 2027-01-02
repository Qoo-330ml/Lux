use super::*;

const EMBY_HLS_HEARTBEAT_COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
const EMBY_SESSION_CACHE_MAX_ENTRIES: usize = 4_096;
const EMBY_CAPABILITIES_CACHE_MAX_ENTRIES: usize = 4_096;

type EmbySessionCacheKey = (String, String, String);

#[derive(Clone, Copy)]
struct CachedEmbyResumeSettings {
    played_percent: i64,
    resume_min_ticks: i64,
    cached_at: std::time::Instant,
}

#[derive(Clone)]
struct CachedEmbyCapabilities {
    #[allow(dead_code)]
    payload: Value,
    #[allow(dead_code)]
    updated_at: std::time::Instant,
}

static EMBY_HLS_HEARTBEAT_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<EmbySessionCacheKey, std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static EMBY_RESUME_SETTINGS_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<EmbySessionCacheKey, CachedEmbyResumeSettings>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static EMBY_SESSION_CAPABILITIES_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<EmbySessionCacheKey, CachedEmbyCapabilities>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn emby_hls_heartbeat_due(
    server_id: &str,
    user_id: &str,
    session_id: &str,
    plain_progress_tick: bool,
    now: std::time::Instant,
) -> bool {
    if !plain_progress_tick {
        return true;
    }
    let cache = EMBY_HLS_HEARTBEAT_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (
        server_id.to_owned(),
        user_id.to_owned(),
        session_id.to_owned(),
    );
    cache.get(&key).is_none_or(|last| {
        now.saturating_duration_since(*last) >= EMBY_HLS_HEARTBEAT_COALESCE_WINDOW
    })
}

fn record_emby_hls_heartbeat(
    server_id: &str,
    user_id: &str,
    session_id: &str,
    now: std::time::Instant,
) {
    let mut cache = EMBY_HLS_HEARTBEAT_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (
        server_id.to_owned(),
        user_id.to_owned(),
        session_id.to_owned(),
    );
    if !cache.contains_key(&key) && cache.len() >= EMBY_SESSION_CACHE_MAX_ENTRIES {
        cache.clear();
    }
    cache.insert(key, now);
}

fn clear_emby_hls_heartbeat(server_id: &str, user_id: &str, session_id: &str) {
    let mut cache = EMBY_HLS_HEARTBEAT_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.remove(&(
        server_id.to_owned(),
        user_id.to_owned(),
        session_id.to_owned(),
    ));
}

fn cached_emby_resume_settings(
    server_id: &str,
    user_id: &str,
    play_session_id: &str,
    now: std::time::Instant,
) -> Option<(i64, i64)> {
    let cache = EMBY_RESUME_SETTINGS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (
        server_id.to_owned(),
        user_id.to_owned(),
        play_session_id.to_owned(),
    );
    cache.get(&key).and_then(|entry| {
        (now.saturating_duration_since(entry.cached_at) < EMBY_HLS_HEARTBEAT_COALESCE_WINDOW)
            .then_some((entry.played_percent, entry.resume_min_ticks))
    })
}

fn store_emby_resume_settings(
    server_id: &str,
    user_id: &str,
    play_session_id: &str,
    played_percent: i64,
    resume_min_ticks: i64,
    now: std::time::Instant,
) {
    let mut cache = EMBY_RESUME_SETTINGS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (
        server_id.to_owned(),
        user_id.to_owned(),
        play_session_id.to_owned(),
    );
    if !cache.contains_key(&key) && cache.len() >= EMBY_SESSION_CACHE_MAX_ENTRIES {
        cache.clear();
    }
    cache.insert(
        key,
        CachedEmbyResumeSettings {
            played_percent,
            resume_min_ticks,
            cached_at: now,
        },
    );
}

fn clear_emby_resume_settings(server_id: &str, user_id: &str, play_session_id: &str) {
    let mut cache = EMBY_RESUME_SETTINGS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.remove(&(
        server_id.to_owned(),
        user_id.to_owned(),
        play_session_id.to_owned(),
    ));
}

#[derive(Deserialize, Default)]
pub(in super::super) struct PlaybackEventRequest {
    #[serde(rename = "ItemId", alias = "itemId", alias = "mediaServerItemId")]
    item_id: String,
    #[serde(
        default,
        deserialize_with = "deserialize_emby_optional_media_source_id",
        rename = "MediaSourceId",
        alias = "mediaSourceId",
        alias = "mediaServerMediaSourceId"
    )]
    media_source_id: Option<String>,
    #[serde(
        rename = "PlaySessionId",
        alias = "playSessionId",
        alias = "mediaServerPlaySessionId"
    )]
    play_session_id: Option<String>,
    #[serde(
        rename = "PositionTicks",
        alias = "positionTicks",
        alias = "PlaybackPositionTicks",
        alias = "playbackPositionTicks",
        default
    )]
    position_ticks: i64,
    #[serde(rename = "RunTimeTicks", alias = "runTimeTicks")]
    duration_ticks: Option<i64>,
    #[serde(rename = "IsPaused", alias = "isPaused", default)]
    is_paused: bool,
    #[serde(rename = "DeviceId", alias = "deviceId")]
    device_id: Option<String>,
    #[serde(rename = "Client", alias = "client")]
    client: Option<String>,
    #[serde(rename = "DeviceName", alias = "deviceName", alias = "Device")]
    device_name: Option<String>,
    #[serde(
        rename = "ApplicationVersion",
        alias = "applicationVersion",
        alias = "ClientVersion",
        alias = "clientVersion",
        alias = "Version"
    )]
    client_version: Option<String>,
    #[serde(rename = "DeviceType", alias = "deviceType")]
    device_type: Option<String>,
    #[serde(rename = "PlayMethod", alias = "playMethod")]
    play_method: Option<String>,
}

fn parse_emby_playback_event(body: &Bytes) -> Result<PlaybackEventRequest, StatusCode> {
    serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)
}

pub(in super::super) async fn emby_playing(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_playback_event(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    handle_emby_playback_event(headers, query, state, request, "PLAYING", false).await
}

pub(in super::super) async fn emby_playing_progress(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_playback_event(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    let state_name = if request.is_paused {
        "PAUSED"
    } else {
        "PLAYING"
    };
    handle_emby_playback_event(headers, query, state, request, state_name, true).await
}

pub(in super::super) async fn emby_playing_stopped(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_playback_event(&body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    handle_emby_playback_event(headers, query, state, request, "STOPPED", false).await
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyCapabilitiesQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(rename = "Id", alias = "id", default)]
    pub(in super::super) id: Option<String>,
    #[serde(rename = "PlayableMediaTypes", alias = "playableMediaTypes", default)]
    pub(in super::super) playable_media_types: Option<String>,
    #[serde(rename = "SupportedCommands", alias = "supportedCommands", default)]
    pub(in super::super) supported_commands: Option<String>,
    #[serde(
        rename = "SupportsMediaControl",
        alias = "supportsMediaControl",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) supports_media_control: Option<bool>,
    #[serde(
        rename = "SupportsSync",
        alias = "supportsSync",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) supports_sync: Option<bool>,
    #[serde(
        rename = "SupportsPersistentIdentifier",
        alias = "supportsPersistentIdentifier",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(in super::super) supports_persistent_identifier: Option<bool>,
}

/// `POST /Sessions/Capabilities` and `POST /Sessions/Capabilities/Full`.
///
/// Emby clients post their client capabilities right after authentication so the server knows
/// which media types and remote-control commands the device supports. Lux records the latest
/// report in a bounded per-device memory cache and answers `204 No Content`.
pub(in super::super) async fn emby_session_capabilities(
    headers: HeaderMap,
    Query(query): Query<EmbyCapabilitiesQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let payload = if body.iter().all(u8::is_ascii_whitespace) {
        json!({
            "PlayableMediaTypes": query.playable_media_types,
            "SupportedCommands": query.supported_commands,
            "SupportsMediaControl": query.supports_media_control,
            "SupportsSync": query.supports_sync,
            "SupportsPersistentIdentifier": query.supports_persistent_identifier,
        })
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) if value.is_object() => value,
            _ => return StatusCode::BAD_REQUEST.into_response(),
        }
    };
    let header_device = emby_device_info_from_headers(&headers);
    let device_key = query
        .id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            (!header_device.device_id.trim().is_empty()).then_some(header_device.device_id.as_str())
        })
        .unwrap_or("unknown")
        .to_owned();
    let principal_key = auth_principal
        .user_id()
        .map(|id| id.to_string())
        .unwrap_or_else(|| "shared-admin-api-key".to_owned());
    let mut cache = EMBY_SESSION_CAPABILITIES_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (state.server_id.clone(), principal_key, device_key);
    if !cache.contains_key(&key) && cache.len() >= EMBY_CAPABILITIES_CACHE_MAX_ENTRIES {
        cache.clear();
    }
    cache.insert(
        key,
        CachedEmbyCapabilities {
            payload,
            updated_at: std::time::Instant::now(),
        },
    );
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyPlayingPingQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(
        rename = "PlaySessionId",
        alias = "playSessionId",
        alias = "playsessionid",
        default
    )]
    pub(in super::super) play_session_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct EmbyPlayingPingBody {
    #[serde(
        rename = "PlaySessionId",
        alias = "playSessionId",
        alias = "playsessionid",
        default
    )]
    play_session_id: Option<String>,
}

/// `POST /Sessions/Playing/Ping`: keeps an active playback / HLS transcoding session alive
/// without writing a full progress report.
pub(in super::super) async fn emby_playing_ping(
    headers: HeaderMap,
    Query(query): Query<EmbyPlayingPingQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let user = match require_emby_user(&headers, &state, query.auth.api_key.as_deref()).await {
        Ok(user) => user,
        Err(status) => return status.into_response(),
    };
    let body_play_session_id = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        match serde_json::from_slice::<EmbyPlayingPingBody>(&body) {
            Ok(parsed) => parsed.play_session_id,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
    };
    let play_session_id = query
        .play_session_id
        .as_deref()
        .or(body_play_session_id.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let user_id = user.id.to_string();
    if let Some(transcode_session_id) =
        play_session_id.and_then(emby_transcode_session_id_from_play_session)
    {
        let now_instant = std::time::Instant::now();
        if emby_hls_heartbeat_due(
            &state.server_id,
            &user_id,
            transcode_session_id,
            true,
            now_instant,
        ) && state
            .web_playback()
            .heartbeat(transcode_session_id, &user_id)
            .await
            .is_ok()
        {
            record_emby_hls_heartbeat(
                &state.server_id,
                &user_id,
                transcode_session_id,
                now_instant,
            );
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyActiveEncodingsQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(rename = "DeviceId", alias = "deviceId", alias = "deviceid", default)]
    pub(in super::super) device_id: Option<String>,
    #[serde(
        rename = "PlaySessionId",
        alias = "playSessionId",
        alias = "playsessionid",
        default
    )]
    pub(in super::super) play_session_id: Option<String>,
}

/// `DELETE /Videos/ActiveEncodings` and `POST /Videos/ActiveEncodings/Delete`.
///
/// Clients call this when switching media sources, changing quality, or closing the player so the
/// server immediately terminates FFmpeg and reclaims temporary HLS segments.
pub(in super::super) async fn emby_delete_active_encodings(
    headers: HeaderMap,
    Query(query): Query<EmbyActiveEncodingsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let caller_user_id = auth_principal.user_id().map(|id| id.to_string());
    let can_manage_server = auth_principal.can_manage_server();
    let play_session_id = query
        .play_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let header_device = emby_device_info_from_headers(&headers);
    let device_id = query
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            (!header_device.device_id.trim().is_empty()).then_some(header_device.device_id.as_str())
        });

    if let Some(play_session_id) = play_session_id {
        if let Some(transcode_session_id) =
            emby_transcode_session_id_from_play_session(play_session_id)
        {
            if let Some(user_id) = caller_user_id.as_deref() {
                clear_emby_hls_heartbeat(&state.server_id, user_id, transcode_session_id);
                clear_emby_resume_settings(&state.server_id, user_id, play_session_id);
            }
            if let Err(error) = state
                .web_playback()
                .stop_emby_active_encoding(
                    transcode_session_id,
                    caller_user_id.as_deref(),
                    can_manage_server,
                )
                .await
            {
                tracing::warn!(
                    error = %error,
                    "failed to stop Emby active encoding by play session id"
                );
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        }
        return StatusCode::NO_CONTENT.into_response();
    }

    let Some(device_id) = device_id else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let user_scope = if can_manage_server {
        None
    } else {
        caller_user_id.as_deref()
    };
    let sessions = match state
        .playback_progress()
        .list_sessions(user_scope, None)
        .await
    {
        Ok(sessions) => sessions,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    for session in sessions {
        if session.state.eq_ignore_ascii_case("STOPPED") || session.device_id != device_id {
            continue;
        }
        let Some(transcode_session_id) =
            emby_transcode_session_id_from_play_session(&session.play_session_id)
        else {
            continue;
        };
        clear_emby_hls_heartbeat(&state.server_id, &session.user_id, transcode_session_id);
        clear_emby_resume_settings(&state.server_id, &session.user_id, &session.play_session_id);
        if let Err(error) = state
            .web_playback()
            .stop(transcode_session_id, &session.user_id)
            .await
        {
            tracing::warn!(
                session_id = %session.id,
                error = %error,
                "failed to stop Emby active encoding by device id"
            );
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(in super::super) async fn handle_emby_playback_event(
    headers: HeaderMap,
    query: EmbyTokenQuery,
    state: ReadyAppState,
    request: PlaybackEventRequest,
    state_name: &'static str,
    is_progress_callback: bool,
) -> Response {
    let (user, client_ip) =
        match require_emby_user_with_ip(&headers, &state, query.api_key.as_deref()).await {
            Ok(resolved) => resolved,
            Err(status) => {
                tracing::warn!(
                    event = "emby_playback_callback_rejected",
                    stage = "authentication",
                    status_code = status.as_u16(),
                    playback_state = state_name,
                    "rejected emby playback callback"
                );
                return status.into_response();
            }
        };
    if request.position_ticks < 0
        || request.duration_ticks.is_some_and(|duration| duration < 0)
        || request.item_id.is_empty()
    {
        tracing::warn!(
            event = "emby_playback_callback_rejected",
            stage = "validation",
            status_code = StatusCode::BAD_REQUEST.as_u16(),
            playback_state = state_name,
            item_id_present = !request.item_id.is_empty(),
            position_ticks = request.position_ticks,
            duration_ticks_present = request.duration_ticks.is_some(),
            "rejected invalid emby playback callback"
        );
        return StatusCode::BAD_REQUEST.into_response();
    }
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&request.item_id).is_some()
    {
        return StatusCode::NO_CONTENT.into_response();
    }
    let item_id_prefix = playback_identifier_prefix(&request.item_id);
    let database = state.database();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let mut internal_item_id = emby_internal_id(&request.item_id);
    let requested_media_source_id = request
        .media_source_id
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut media_source_id = requested_media_source_id.clone();
    let requested_play_session_id = request
        .play_session_id
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let user_id_for_lookup = user.id.to_string();
    let (requested_previous_session, resolved_item_library_id) = match tokio::try_join!(
        async {
            if let Some(play_session_id) = requested_play_session_id.as_deref() {
                state
                    .playback_progress()
                    .find_session(&user_id_for_lookup, play_session_id)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            } else {
                Ok(None)
            }
        },
        async {
            database
                .find_item_library_id(&internal_item_id)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    ) {
        Ok(resolved) => resolved,
        Err(status) => return status.into_response(),
    };
    let is_global_collection_work = resolved_item_library_id
        .as_deref()
        .is_some_and(|library_id| library_id == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID);
    if is_global_collection_work {
        let catalog = state.catalog();
        let logical_item = match catalog.find_item(principal, &internal_item_id).await {
            Ok(Some(item)) if item.item_type == "MOVIE" => item,
            Ok(Some(_)) => return StatusCode::NOT_FOUND.into_response(),
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(CatalogError::Storage(_)) => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
                return StatusCode::NOT_FOUND.into_response();
            }
        };
        let playback_sources = match catalog
            .global_collection_playback_sources(principal, &logical_item.id)
            .await
        {
            Ok(Some(sources)) => sources,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(CatalogError::Storage(_)) => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
                return StatusCode::NOT_FOUND.into_response();
            }
        };
        let matching_copy = if let Some(source_id) = requested_media_source_id.as_deref() {
            let mut matches = playback_sources.copies.iter().filter(|copy| {
                copy.media_sources
                    .iter()
                    .any(|source| source.id == source_id)
            });
            let Some(copy) = matches.next() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if matches.next().is_some() {
                return StatusCode::NOT_FOUND.into_response();
            }
            copy
        } else if let Some(previous_session) = requested_previous_session.as_ref() {
            let Some(copy) = playback_sources
                .copies
                .iter()
                .find(|copy| copy.id == previous_session.item_id)
            else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if previous_session
                .media_source_id
                .as_ref()
                .is_some_and(|source_id| {
                    !copy
                        .media_sources
                        .iter()
                        .any(|source| source.id == *source_id)
                })
            {
                return StatusCode::NOT_FOUND.into_response();
            }
            media_source_id = previous_session.media_source_id.clone();
            copy
        } else if playback_sources.copies.len() == 1 {
            &playback_sources.copies[0]
        } else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        internal_item_id = matching_copy.id.clone();
    }
    let access = state.access();
    let item_access = if is_global_collection_work {
        access.can_view_item(principal, &internal_item_id).await
    } else {
        // A progress tick repeats this check every ~10 s for the same session, so it may reuse a
        // recent "allowed" answer. The global collection branch above keeps its own lookup.
        access
            .can_view_item_in_library_cached(
                principal,
                &internal_item_id,
                resolved_item_library_id.as_deref(),
            )
            .await
    };
    match item_access {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                event = "emby_playback_callback_rejected",
                stage = "item_access",
                status_code = StatusCode::NOT_FOUND.as_u16(),
                playback_state = state_name,
                item_id_prefix = %item_id_prefix,
                "playback item is not accessible"
            );
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(error) => {
            tracing::error!(
                event = "emby_playback_callback_rejected",
                stage = "item_access",
                status_code = StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                playback_state = state_name,
                item_id_prefix = %item_id_prefix,
                error = %error,
                "failed to check playback item access"
            );
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    let mut header_device = emby_device_info_from_headers(&headers);
    if header_device.client.is_empty()
        || header_device.device.is_empty()
        || header_device.device_id.is_empty()
        || header_device.version.is_empty()
    {
        let token = emby_token_from_headers(&headers).or_else(|| query.api_key.clone());
        if let Some(token) = token {
            match state.emby_auth().device_info(&token).await {
                Ok(Some(device)) => merge_emby_device_info(&mut header_device, device),
                Ok(None) => {}
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
    }
    let device_id = request
        .device_id
        .filter(|value| !value.is_empty())
        .or_else(|| (!header_device.device_id.is_empty()).then_some(header_device.device_id))
        .unwrap_or_else(|| "unknown".to_owned());
    let client = request
        .client
        .as_deref()
        .or_else(|| (!header_device.client.is_empty()).then_some(header_device.client.as_str()));
    let device_name = request
        .device_name
        .as_deref()
        .or_else(|| (!header_device.device.is_empty()).then_some(header_device.device.as_str()));
    let client_version = request
        .client_version
        .as_deref()
        .or_else(|| (!header_device.version.is_empty()).then_some(header_device.version.as_str()));
    let device_type = request
        .device_type
        .as_deref()
        .or_else(|| (!header_device.device.is_empty()).then_some(header_device.device.as_str()));
    let mut play_session_id = requested_play_session_id
        .clone()
        .unwrap_or_else(|| format!("{}:{device_id}", internal_item_id));
    if state_name == "STOPPED" && requested_play_session_id.is_none() {
        let stop_device_id = {
            let trimmed = device_id.trim();
            (!trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("unknown")).then_some(trimmed)
        };
        match database
            .find_active_playback_session_for_stop(
                &user.id.to_string(),
                &internal_item_id,
                media_source_id.as_deref(),
                stop_device_id,
            )
            .await
        {
            Ok(Some(session)) => play_session_id = session.play_session_id,
            Ok(None) => {}
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    let previous_session = if requested_previous_session
        .as_ref()
        .is_some_and(|session| session.play_session_id == play_session_id)
    {
        requested_previous_session
    } else {
        match state
            .playback_progress()
            .find_session(&user.id.to_string(), &play_session_id)
            .await
        {
            Ok(session) => session,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    };
    if is_global_collection_work && let Some(session) = previous_session.as_ref() {
        let source_mismatch = media_source_id
            .as_deref()
            .zip(session.media_source_id.as_deref())
            .is_some_and(|(requested, stored)| requested != stored);
        let device_mismatch = !device_id.trim().is_empty()
            && !device_id.eq_ignore_ascii_case("unknown")
            && !session.device_id.trim().is_empty()
            && !session.device_id.eq_ignore_ascii_case("unknown")
            && session.device_id != device_id;
        if session.item_id != internal_item_id || source_mismatch || device_mismatch {
            return StatusCode::NOT_FOUND.into_response();
        }
        if media_source_id.is_none() {
            media_source_id = session.media_source_id.clone();
        }
    }
    let activity_event = playback_activity_event_type(previous_session.as_ref(), state_name);
    // A plain progress tick repeats the state the stored session already has. Start, pause,
    // resume and stop are state changes and always re-read the catalog, so a runtime the catalog
    // only gains mid-playback still replaces the value an earlier tick stored.
    let plain_progress_tick = is_plain_progress_tick(previous_session.as_ref(), state_name);
    let same_session_source = is_same_session_source_progress_tick(
        previous_session.as_ref(),
        state_name,
        &internal_item_id,
        media_source_id.as_deref(),
    );
    if is_global_collection_work {
        match access
            .authorized_playback_source(principal, &internal_item_id, media_source_id.as_deref())
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else if let Some(media_source_id) = media_source_id.as_deref()
        && !same_session_source
    {
        match database
            .media_source_belongs_to_item(media_source_id, &internal_item_id)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    event = "emby_playback_callback_rejected",
                    stage = "media_source",
                    status_code = StatusCode::NOT_FOUND.as_u16(),
                    playback_state = state_name,
                    item_id_prefix = %item_id_prefix,
                    "playback media source does not belong to item"
                );
                return StatusCode::NOT_FOUND.into_response();
            }
            Err(error) => {
                tracing::error!(
                    event = "emby_playback_callback_rejected",
                    stage = "media_source",
                    status_code = StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                    playback_state = state_name,
                    item_id_prefix = %item_id_prefix,
                    error = %error,
                    "failed to check playback media source"
                );
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        }
    }
    let playback_probe_source_id = if !same_session_source
        && state_name == "PLAYING"
        && !request.is_paused
    {
        match access
            .authorized_playback_source(principal, &internal_item_id, media_source_id.as_deref())
            .await
        {
            Ok(Some(source)) if source.source_kind == "STRM_URL" => Some(source.source_id),
            _ => None,
        }
    } else {
        None
    };
    let emby_transcode_session_id = emby_transcode_session_id_from_play_session(&play_session_id);
    let user_id = user.id.to_string();
    // Stop only the HLS session selected by the callback's play session ID or
    // by the active session matching its item, source, and device.
    if state_name == "STOPPED"
        && let Some(session_id) = emby_transcode_session_id
    {
        clear_emby_hls_heartbeat(&state.server_id, &user_id, session_id);
        let service = state.web_playback();
        if let Err(error) = service.stop(session_id, &user_id).await {
            tracing::warn!(
                event = "emby_transcoding_session_stop_failed",
                item_id_prefix = %item_id_prefix,
                playback_state = state_name,
                error = %error,
                "failed to stop Emby transcoding session"
            );
        }
    }
    let now_instant = std::time::Instant::now();
    let (played_percent, resume_min_ticks) = if plain_progress_tick
        && let Some(cached) =
            cached_emby_resume_settings(&state.server_id, &user_id, &play_session_id, now_instant)
    {
        cached
    } else {
        let settings = match database.home_resume_settings(&user_id).await {
            Ok(value) => value,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        if state_name == "STOPPED" {
            clear_emby_resume_settings(&state.server_id, &user_id, &play_session_id);
        } else {
            store_emby_resume_settings(
                &state.server_id,
                &user_id,
                &play_session_id,
                settings.0,
                settings.1,
                now_instant,
            );
        }
        settings
    };
    // A client playing a growing HLS playlist may report the currently
    // available playlist length here. Prefer the canonical duration: on a
    // plain progress tick the one this play session already stored (it went
    // through the same catalog-first resolution), otherwise the catalog
    // runtime/source, so that callbacks cannot replace the catalog duration
    // with that partial value. Fall back to the client only when neither knows
    // a usable runtime at all.
    let duration_ticks = emby_playback_event_duration_ticks(
        database,
        &internal_item_id,
        media_source_id.as_deref(),
        previous_session.as_ref(),
        plain_progress_tick,
        request.duration_ticks,
    )
    .await;
    let resumed = playback_resumed(previous_session.as_ref(), state_name);
    let occurred_at = current_unix_timestamp();
    let webhook_event = webhook_event_type_for_playback(
        activity_event,
        should_publish_playback_progress(
            previous_session.as_ref(),
            state_name,
            request.position_ticks,
            occurred_at,
        ),
    );
    let remote_ip = client_ip.map(|ip| ip.to_string());
    let activity_remote_ip = remote_ip.as_deref().or_else(|| {
        previous_session
            .as_ref()
            .and_then(|session| session.remote_ip.as_deref())
    });
    match state
        .playback_progress()
        .record(NewPlaybackEvent {
            user_id: &user_id,
            item_id: &internal_item_id,
            media_source_id: media_source_id.as_deref(),
            play_session_id: &play_session_id,
            device_id: &device_id,
            client,
            device_name,
            client_version,
            device_type,
            remote_ip: remote_ip.as_deref(),
            state: state_name,
            position_ticks: request.position_ticks,
            duration_ticks,
            played_percent,
            is_paused: request.is_paused || state_name == "PAUSED",
            previous_state: previous_session
                .as_ref()
                .map(|session| session.state.as_str()),
            previous_position_ticks: previous_session
                .as_ref()
                .map(|session| session.position_ticks),
            // The renewal joins the event transaction instead of committing on its own.
            renew_admission: state_name != "STOPPED",
        })
        .await
    {
        Ok(effects) => {
            if effects.is_played_changed
                && let Some(scope) = effects.container_scope.as_ref()
                && database
                    .sync_played_container_states_for_scope(&user_id, scope)
                    .await
                    .is_err()
            {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if state_name == "STOPPED"
                && let Err(error) = state
                    .web_playback()
                    .release_playback_session_admission(&user_id, &play_session_id)
                    .await
            {
                return web_playback_error(&headers, error);
            }
            // Only invalidate this user's Home cache and notify Home listeners when the event can
            // actually alter Home rails (start/pause/resume/stop, played flip, resume crossing, or
            // item not already at the top of Continue Watching).
            let home_changed = super::lux_web::playback_event_changes_home(
                super::lux_web::HomeInvalidationCheck {
                    server_id: &state.server_id,
                    user_id: &user_id,
                    item_id: &internal_item_id,
                    state_name,
                    previous_state: previous_session
                        .as_ref()
                        .map(|session| session.state.as_str()),
                    previous_position_ticks: previous_session
                        .as_ref()
                        .map(|session| session.position_ticks),
                    position_ticks: request.position_ticks,
                    resume_min_ticks,
                    is_played_changed: effects.is_played_changed,
                    container_scope_changed: effects.container_scope.is_some(),
                },
            );
            if home_changed {
                state.home().invalidate_user(&user_id);
                state.user_events.publish_home_coalesced_for(&user_id).await;
            }
            if state_name != "STOPPED"
                && let Some(session_id) = emby_transcode_session_id
                && emby_hls_heartbeat_due(
                    &state.server_id,
                    &user_id,
                    session_id,
                    plain_progress_tick,
                    now_instant,
                )
            {
                let service = state.web_playback();
                match service.heartbeat(session_id, &user_id).await {
                    Ok(_) => record_emby_hls_heartbeat(
                        &state.server_id,
                        &user_id,
                        session_id,
                        now_instant,
                    ),
                    Err(error) => {
                        tracing::warn!(
                            event = "emby_transcoding_session_refresh_failed",
                            session_id = %session_id,
                            playback_state = state_name,
                            error = %error,
                            "failed to refresh Emby transcoding session"
                        );
                    }
                }
            }
            if let Some(event_type) = activity_event {
                record_activity_event(
                    Some(database),
                    &state.admin_events,
                    &user_id,
                    event_type,
                    Some(&internal_item_id),
                    json!({
                        "client": client,
                        "clientVersion": client_version,
                        "deviceName": device_name,
                        "deviceType": device_type,
                        "state": state_name,
                        "remoteIp": activity_remote_ip,
                    }),
                )
                .await;
            }
            if let Some(event_type) = webhook_event {
                let played_to_completion =
                    (event_type == WebhookEventType::PlaybackStopped).then(|| {
                        effects.is_played_changed
                            || duration_ticks.is_some_and(|duration| {
                                duration > 0
                                    && request.position_ticks.saturating_mul(10)
                                        >= duration.saturating_mul(9)
                            })
                    });
                publish_playback_webhook(
                    &state,
                    event_type,
                    occurred_at,
                    &internal_item_id,
                    media_source_id.as_deref(),
                    &play_session_id,
                    Some(device_id.as_str()),
                    state_name,
                    request.position_ticks,
                    duration_ticks,
                    request.is_paused || state_name == "PAUSED",
                    client,
                    device_name,
                    device_type,
                    client_version,
                    &user.display_name,
                    AccessPrincipal::new(user.id, user.is_admin),
                    request.play_method.as_deref(),
                    activity_remote_ip,
                    resumed,
                    played_to_completion,
                )
                .await;
            }
            if let Some(source_id) = playback_probe_source_id {
                let strm_probe = state.strm_probe();
                strm_probe.schedule_playback_probe(
                    &internal_item_id,
                    &source_id,
                    client_user_agent(&headers),
                );
            }
            if let Some(hexgate) = state.hexgate() {
                let external_url = if state_name == "STOPPED"
                    && request.position_ticks > 0
                    && request.position_ticks < 150_000_000
                {
                    state
                        .catalog()
                        .find_item(
                            AccessPrincipal::new(user.id, user.is_admin),
                            &internal_item_id,
                        )
                        .await
                        .ok()
                        .flatten()
                        .and_then(|item| {
                            media_source_id
                                .as_deref()
                                .and_then(|sid| item.media_sources.iter().find(|s| s.id == sid))
                                .or_else(|| item.media_sources.iter().find(|s| s.is_default))
                                .or_else(|| item.media_sources.first())
                                .and_then(|s| s.external_url.clone())
                        })
                } else {
                    None
                };
                let hex_state = emby_hexgate_playback_state(
                    state_name,
                    is_progress_callback,
                    previous_session.as_ref(),
                    &internal_item_id,
                );
                crate::application::hexgate_bridges::record_lux_playback_event_to_hexgate(
                    hexgate,
                    &user.id.to_string(),
                    &internal_item_id,
                    &play_session_id,
                    activity_remote_ip.unwrap_or(""),
                    client_user_agent(&headers).unwrap_or(""),
                    hex_state,
                    request.position_ticks,
                    external_url.as_deref(),
                )
                .await;
            }
            tracing::info!(
                event = "emby_playback_callback_recorded",
                playback_state = state_name,
                item_id_prefix = %item_id_prefix,
                position_ticks = request.position_ticks,
                duration_ticks_present = duration_ticks.is_some(),
                is_paused = request.is_paused || state_name == "PAUSED",
                client = playback_client_label(client),
                "recorded emby playback callback"
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::error!(
                event = "emby_playback_callback_rejected",
                stage = "storage",
                status_code = StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                playback_state = state_name,
                item_id_prefix = %item_id_prefix,
                error = %error,
                "failed to record emby playback callback"
            );
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

/// Maps an Emby playback callback state to the Hexgate bridge lifecycle state.
///
/// Continuing playback of the same item (periodic `/Sessions/Playing/Progress` heartbeats, seeks,
/// unpauses, or duplicate `/Sessions/Playing` starts on an already-playing session) maps to
/// `"PROGRESS"` so Hexgate renews the 8-second lease without duplicating `playback_stats` rows or
/// re-triggering next-episode preheating.
pub(super) fn emby_hexgate_playback_state(
    state_name: &'static str,
    is_progress_callback: bool,
    previous_session: Option<&StoredPlaybackSession>,
    item_id: &str,
) -> &'static str {
    if state_name != "PLAYING" {
        return state_name;
    }
    let continuing_same_item = previous_session.is_some_and(|session| {
        session.item_id == item_id && (is_progress_callback || session.state == "PLAYING")
    });
    if continuing_same_item {
        "PROGRESS"
    } else {
        "PLAYING"
    }
}

/// True when a callback repeats the state its stored play session already has.
///
/// This reuses the activity-event comparison instead of a second state table: "no activity event"
/// means the callback changed nothing. A stop always counts as a state change, including a stop
/// that arrives without a stored session.
pub(super) fn is_plain_progress_tick(
    previous_session: Option<&StoredPlaybackSession>,
    state_name: &str,
) -> bool {
    state_name != "STOPPED" && playback_activity_event_type(previous_session, state_name).is_none()
}

/// True when a plain progress tick continues the exact same `(item_id, media_source_id)` already
/// validated and stored on `previous_session`.
///
/// Only in this case may a hot progress tick skip re-verifying `media_source_belongs_to_item` and
/// re-checking `authorized_playback_source` for STRM probe scheduling. Any state transition
/// (start, pause, resume, stop) or item/source switch still runs both checks.
pub(super) fn is_same_session_source_progress_tick(
    previous_session: Option<&StoredPlaybackSession>,
    state_name: &str,
    item_id: &str,
    media_source_id: Option<&str>,
) -> bool {
    is_plain_progress_tick(previous_session, state_name)
        && previous_session.is_some_and(|session| {
            session.item_id == item_id && session.media_source_id.as_deref() == media_source_id
        })
}

/// Duration recorded for one Emby playback callback.
///
/// The order is the contract: on a plain progress tick the value this play session already stored
/// is reused and the catalog is not read, because that value went through this same resolution.
/// Every state change (start, pause, resume, stop) reads the catalog first, so a stored value that
/// came from a client while the catalog had no runtime yet cannot stick to the session for the rest
/// of the playback: the next state change replaces it. Only when neither knows a usable runtime may
/// the client decide, because a growing HLS playlist reports just the currently available length
/// and must not replace the catalog duration with that partial value.
pub(super) async fn emby_playback_event_duration_ticks(
    database: &crate::storage::Database,
    item_id: &str,
    media_source_id: Option<&str>,
    previous_session: Option<&StoredPlaybackSession>,
    is_plain_progress_tick: bool,
    client_reported_ticks: Option<i64>,
) -> Option<i64> {
    if is_plain_progress_tick
        && let Some(session) = previous_session
        && session.item_id == item_id
        // The stored duration belongs to the source that tick reported; a different source has a
        // different runtime, so it must come from the catalog instead.
        && session.media_source_id.as_deref() == media_source_id
        && let Some(ticks) = session.duration_ticks.filter(|ticks| *ticks > 0)
    {
        return Some(ticks);
    }
    if let Some(ticks) = catalog_playback_duration_ticks(database, item_id, media_source_id).await {
        return Some(ticks);
    }
    client_reported_ticks.filter(|ticks| *ticks > 0)
}

/// Catalog duration for one item, read as a single narrow statement.
///
/// Same precedence as the item detail: the item runtime first, then the requested media source,
/// then the default source, then the first source that reports any duration. A zero or negative
/// value never counts as a usable runtime.
async fn catalog_playback_duration_ticks(
    database: &crate::storage::Database,
    item_id: &str,
    media_source_id: Option<&str>,
) -> Option<i64> {
    let durations = database
        .find_item_playback_durations(item_id, media_source_id)
        .await
        .ok()
        .flatten()?;
    durations
        .runtime_ticks
        .filter(|ticks| *ticks > 0)
        .or_else(|| durations.requested_source_ticks.filter(|ticks| *ticks > 0))
        .or_else(|| durations.default_source_ticks.filter(|ticks| *ticks > 0))
        .or_else(|| durations.first_source_ticks.filter(|ticks| *ticks > 0))
}

pub(in super::super) fn playback_identifier_prefix(value: &str) -> String {
    value.chars().take(8).collect()
}

pub(in super::super) fn playback_client_label(value: Option<&str>) -> &'static str {
    match value.map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("vidhub") => "vidhub",
        Some(value) if value.eq_ignore_ascii_case("senplayer") => "senplayer",
        Some(value) if value.eq_ignore_ascii_case("infuse") => "infuse",
        Some(_) => "other",
        None => "unknown",
    }
}

const PLAYBACK_WEBHOOK_PROGRESS_INTERVAL_SECONDS: i64 = 30;

pub(in super::super) fn current_unix_timestamp() -> i64 {
    crate::clock::unix_timestamp()
}

pub(in super::super) fn should_publish_playback_progress(
    previous: Option<&StoredPlaybackSession>,
    state_name: &str,
    position_ticks: i64,
    occurred_at: i64,
) -> bool {
    matches!(state_name, "PLAYING" | "PAUSED")
        && previous.is_some_and(|session| {
            occurred_at.saturating_sub(session.last_event_at)
                >= PLAYBACK_WEBHOOK_PROGRESS_INTERVAL_SECONDS
                && position_ticks > session.position_ticks
        })
}

pub(in super::super) fn webhook_event_type_for_playback(
    activity_event: Option<&str>,
    progress_due: bool,
) -> Option<WebhookEventType> {
    match activity_event {
        Some("PLAYBACK_STARTED") => Some(WebhookEventType::PlaybackStarted),
        Some("PLAYBACK_PAUSED") => Some(WebhookEventType::PlaybackPaused),
        Some("PLAYBACK_STOPPED") => Some(WebhookEventType::PlaybackStopped),
        _ if progress_due => Some(WebhookEventType::PlaybackProgress),
        _ => None,
    }
}

pub(in super::super) fn playback_resumed(
    previous: Option<&StoredPlaybackSession>,
    state_name: &str,
) -> bool {
    state_name == "PLAYING" && previous.is_some_and(|session| session.state == "PAUSED")
}

#[derive(Clone, Debug, Default)]
struct PlaybackNotificationContext {
    item_title: Option<String>,
    series_id: Option<String>,
    series_title: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    series_season_count: Option<i64>,
    library_name: Option<String>,
    container: Option<String>,
    video_resolution: Option<String>,
    video_codec: Option<String>,
    video_range: Option<String>,
    audio_codec: Option<String>,
    audio_channels: Option<String>,
    subtitle_summary: Option<String>,
    size: Option<i64>,
    bitrate: Option<i64>,
    overview: Option<String>,
    play_method: Option<String>,
    item_type: Option<String>,
    production_year: Option<i64>,
    rating: Option<f64>,
    runtime_ticks: Option<i64>,
    provider_ids: Option<serde_json::Map<String, Value>>,
    series_provider_ids: Option<serde_json::Map<String, Value>>,
    item_path: Option<String>,
    file_name: Option<String>,
    media_source: Option<Value>,
}

async fn playback_notification_context(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    item_id: &str,
    media_source_id: Option<&str>,
    requested_play_method: Option<&str>,
) -> PlaybackNotificationContext {
    let catalog = state.catalog();
    let item = match catalog.find_item(principal, item_id).await {
        Ok(Some(item)) => item,
        Ok(None) | Err(_) => {
            return PlaybackNotificationContext {
                play_method: requested_play_method.map(normalize_play_method),
                ..PlaybackNotificationContext::default()
            };
        }
    };
    let source = media_source_id
        .and_then(|source_id| {
            item.media_sources
                .iter()
                .find(|source| source.id == source_id)
        })
        .or_else(|| item.media_sources.iter().find(|source| source.is_default))
        .or_else(|| item.media_sources.first());
    let play_method = requested_play_method
        .map(normalize_play_method)
        .or_else(|| source.map(|source| default_play_method(&source.source_kind).to_owned()));
    let series = if item.item_type == "EPISODE" {
        match item.series_id.as_deref() {
            Some(series_id) => catalog.find_item(principal, series_id).await.ok().flatten(),
            None => None,
        }
    } else {
        None
    };
    let series_title = (item.item_type == "EPISODE")
        .then(|| {
            series
                .as_ref()
                .map(|series| series.title.as_str())
                .or(item.series_name.as_deref())
        })
        .flatten()
        .and_then(|title| bounded_playback_text(Some(title)));
    let library_name = match item.library_id.parse::<crate::domain::ids::LibraryId>() {
        Ok(library_id) => state
            .libraries()
            .get_library(library_id)
            .await
            .ok()
            .and_then(|library| bounded_playback_text(Some(&library.name))),
        Err(_) => None,
    };
    let location = match source {
        Some(source) => state
            .database()
            .media_source_local_location(&source.id)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let (item_path, file_name) = location
        .map(|(root, relative_path)| local_item_path(&root, &relative_path))
        .unwrap_or((None, None));
    let (video_resolution, video_codec, video_range, audio_codec, audio_channels, subtitle_summary) =
        source
            .map(extract_playback_stream_specs)
            .unwrap_or_default();
    let series_season_count = series
        .as_ref()
        .and_then(|series| series.season_count)
        .filter(|count| *count > 0);
    let series_provider_ids = series
        .as_ref()
        .filter(|series| !series.provider_ids.is_empty())
        .map(|series| {
            series
                .provider_ids
                .iter()
                .map(|(key, value)| (key.clone(), json!(value)))
                .collect()
        });
    let effective_production_year = item.production_year.filter(|value| *value > 0).or_else(|| {
        series
            .as_ref()
            .and_then(|series| series.production_year)
            .filter(|value| *value > 0)
    });
    let effective_rating = item
        .rating
        .filter(|value| value.is_finite() && *value > 0.0)
        .or_else(|| {
            series
                .as_ref()
                .and_then(|series| series.rating)
                .filter(|value| value.is_finite() && *value > 0.0)
        });
    let effective_overview = bounded_playback_overview(item.overview.as_deref()).or_else(|| {
        series
            .as_ref()
            .and_then(|series| bounded_playback_overview(series.overview.as_deref()))
    });
    PlaybackNotificationContext {
        item_title: bounded_playback_text(Some(&item.title)),
        series_id: item.series_id.clone(),
        series_title,
        season_number: item.season_number.filter(|number| *number >= 0),
        episode_number: item.episode_number.filter(|number| *number > 0),
        series_season_count,
        library_name,
        container: source.and_then(|source| bounded_playback_text(source.container.as_deref())),
        video_resolution,
        video_codec,
        video_range,
        audio_codec,
        audio_channels,
        subtitle_summary,
        size: source.and_then(|source| source.size.filter(|value| *value >= 0)),
        bitrate: source.and_then(|source| source.bitrate.filter(|value| *value >= 0)),
        overview: effective_overview,
        play_method,
        item_path,
        file_name,
        media_source: source.map(|source| playback_media_source_json(item_id, source)),
        item_type: bounded_playback_text(Some(&item.item_type)),
        production_year: effective_production_year,
        rating: effective_rating,
        runtime_ticks: item.runtime_ticks.filter(|value| *value >= 0),
        provider_ids: (!item.provider_ids.is_empty()).then(|| {
            item.provider_ids
                .iter()
                .map(|(key, value)| (key.clone(), json!(value)))
                .collect()
        }),
        series_provider_ids,
    }
}

type PlaybackStreamSpecs = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn extract_playback_stream_specs(
    source: &crate::application::catalog::CatalogSource,
) -> PlaybackStreamSpecs {
    let video = source
        .streams
        .iter()
        .find(|stream| stream.stream_type.eq_ignore_ascii_case("video"));
    let audio = source
        .streams
        .iter()
        .find(|stream| stream.stream_type.eq_ignore_ascii_case("audio") && stream.is_default)
        .or_else(|| {
            source
                .streams
                .iter()
                .find(|stream| stream.stream_type.eq_ignore_ascii_case("audio"))
        });
    let subtitle = source.streams.iter().find(|stream| {
        stream.stream_type.eq_ignore_ascii_case("subtitle")
            && (stream.is_default || stream.is_forced)
    });

    let video_resolution = video
        .and_then(format_video_resolution)
        .or_else(|| bounded_playback_text(source.quality_label.as_deref()));
    let video_codec = video
        .and_then(|stream| stream.codec.as_deref())
        .and_then(normalize_video_codec);
    let video_range = video.and_then(format_video_range);
    let audio_codec = audio
        .and_then(|stream| stream.codec.as_deref())
        .and_then(normalize_audio_codec);
    let audio_channels = audio.and_then(format_audio_channels);
    let subtitle_summary = subtitle.and_then(format_subtitle_summary);

    (
        video_resolution,
        video_codec,
        video_range,
        audio_codec,
        audio_channels,
        subtitle_summary,
    )
}

fn stream_detail_i64(
    stream: &crate::application::catalog::CatalogStream,
    keys: &[&str],
) -> Option<i64> {
    keys.iter().find_map(|key| {
        stream.details.get(*key).and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
    })
}

fn stream_detail_str<'a>(
    stream: &'a crate::application::catalog::CatalogStream,
    keys: &[&str],
) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        stream
            .details
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn format_video_resolution(stream: &crate::application::catalog::CatalogStream) -> Option<String> {
    let width = stream_detail_i64(stream, &["Width", "width"]).unwrap_or(0);
    let height = stream_detail_i64(stream, &["Height", "height"]).unwrap_or(0);
    if height <= 0 && width <= 0 {
        return None;
    }
    let label = if height >= 2100 || width >= 3800 {
        "4K".to_owned()
    } else if height >= 1400 || width >= 2500 {
        "1440P".to_owned()
    } else if height >= 1000 || width >= 1900 {
        "1080P".to_owned()
    } else if height >= 700 || width >= 1200 {
        "720P".to_owned()
    } else if height >= 460 {
        "480P".to_owned()
    } else if height > 0 {
        format!("{height}P")
    } else {
        format!("{width}px")
    };
    Some(label)
}

fn normalize_video_codec(codec: &str) -> Option<String> {
    let trimmed = codec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let label = match trimmed.to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "h.265" => "HEVC".to_owned(),
        "h264" | "h.264" | "avc" => "H.264".to_owned(),
        "av1" => "AV1".to_owned(),
        "vp9" => "VP9".to_owned(),
        "mpeg2video" => "MPEG2".to_owned(),
        _ => trimmed.to_ascii_uppercase(),
    };
    Some(label)
}

fn format_video_range(stream: &crate::application::catalog::CatalogStream) -> Option<String> {
    let raw = stream_detail_str(
        stream,
        &[
            "VideoRangeType",
            "videoRangeType",
            "ExtendedVideoType",
            "VideoRange",
            "videoRange",
        ],
    )?;
    let lower = raw.to_ascii_lowercase();
    if lower == "sdr" || lower == "none" || lower == "unknown" {
        return None;
    }
    if lower.contains("dovi") || lower.contains("dolby") {
        if lower.contains("hdr10") {
            return Some("DV/HDR10".to_owned());
        }
        return Some("Dolby Vision".to_owned());
    }
    if lower.contains("hdr10+") || lower.contains("hdr10plus") {
        return Some("HDR10+".to_owned());
    }
    if lower.contains("hdr10") {
        return Some("HDR10".to_owned());
    }
    if lower.contains("hlg") {
        return Some("HLG".to_owned());
    }
    if lower.contains("hdr") {
        return Some("HDR".to_owned());
    }
    None
}

fn normalize_audio_codec(codec: &str) -> Option<String> {
    let trimmed = codec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let label = match trimmed.to_ascii_lowercase().as_str() {
        "eac3" | "ec-3" | "e-ac-3" => "EAC3".to_owned(),
        "ac3" | "ac-3" => "AC3".to_owned(),
        "truehd" => "TrueHD".to_owned(),
        "dts" | "dca" => "DTS".to_owned(),
        "aac" => "AAC".to_owned(),
        "flac" => "FLAC".to_owned(),
        "opus" => "Opus".to_owned(),
        "mp3" => "MP3".to_owned(),
        _ => trimmed.to_ascii_uppercase(),
    };
    Some(label)
}

fn format_audio_channels(stream: &crate::application::catalog::CatalogStream) -> Option<String> {
    if let Some(layout) = stream_detail_str(stream, &["ChannelLayout", "channelLayout"]) {
        let normalized = match layout.to_ascii_lowercase().as_str() {
            "stereo" => "2.0".to_owned(),
            "mono" => "1.0".to_owned(),
            other => other.trim_end_matches("(side)").trim().to_owned(),
        };
        if !normalized.is_empty() {
            return Some(normalized);
        }
    }
    let channels = stream_detail_i64(stream, &["Channels", "channels"])?;
    match channels {
        8 => Some("7.1".to_owned()),
        6 => Some("5.1".to_owned()),
        2 => Some("2.0".to_owned()),
        1 => Some("1.0".to_owned()),
        n if n > 0 => Some(format!("{n}ch")),
        _ => None,
    }
}

fn format_subtitle_summary(stream: &crate::application::catalog::CatalogStream) -> Option<String> {
    let label = stream
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            stream
                .language
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });
    let codec = stream
        .codec
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| match value.to_ascii_lowercase().as_str() {
            "subrip" => "SRT".to_owned(),
            "hdmv_pgs_subtitle" => "PGS".to_owned(),
            "webvtt" => "VTT".to_owned(),
            _ => value.to_ascii_uppercase(),
        });
    match (label, codec) {
        (Some(label), Some(codec)) => bounded_playback_text(Some(&format!("{label} ({codec})"))),
        (Some(label), None) => bounded_playback_text(Some(label)),
        (None, Some(codec)) => Some(codec),
        (None, None) => None,
    }
}

/// Builds the Emby-style media source used by playback webhooks. It carries stream details and
/// local container facts only; external `.strm` URLs and signed stream addresses are never included.
pub(super) fn playback_media_source_json(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
) -> Value {
    let streams = source
        .streams
        .iter()
        .map(super::emby_catalog::emby_media_stream_json)
        .collect::<Vec<_>>();
    json!({
        "Id": emby_public_id(item_id),
        "ItemId": emby_public_id(item_id),
        "Protocol": "File",
        "Type": "Default",
        "Container": source.container,
        "Size": source.size,
        "Bitrate": source.bitrate,
        "RunTimeTicks": source.duration_ticks,
        "IsRemote": false,
        "MediaStreams": streams,
    })
}

/// Joins a library root with a root-relative file path for Emby-style `Item.Path` and `FileName`.
pub(super) fn local_item_path(root: &str, relative_path: &str) -> (Option<String>, Option<String>) {
    let path = std::path::Path::new(root).join(relative_path);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    (path.to_str().map(str::to_owned), file_name)
}

fn normalize_play_method(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "directplay" | "direct_play" => "DirectPlay".to_owned(),
        "directstream" | "direct_stream" => "DirectStream".to_owned(),
        "remux" => "Remux".to_owned(),
        "transcode" | "transcoding" => "Transcode".to_owned(),
        _ => bounded_playback_text(Some(value)).unwrap_or_else(|| "DirectPlay".to_owned()),
    }
}

fn default_play_method(source_kind: &str) -> &'static str {
    if source_kind.eq_ignore_ascii_case("STRM_URL") {
        "DirectStream"
    } else {
        "DirectPlay"
    }
}

fn bounded_playback_overview(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(crate::application::notification_template::bounded_display_text(trimmed))
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) async fn publish_playback_webhook(
    state: &ReadyAppState,
    event_type: WebhookEventType,
    occurred_at: i64,
    item_id: &str,
    media_source_id: Option<&str>,
    play_session_id: &str,
    device_id: Option<&str>,
    state_name: &str,
    position_ticks: i64,
    duration_ticks: Option<i64>,
    is_paused: bool,
    client: Option<&str>,
    device_name: Option<&str>,
    device_type: Option<&str>,
    client_version: Option<&str>,
    user_name: &str,
    principal: AccessPrincipal,
    requested_play_method: Option<&str>,
    remote_ip: Option<&str>,
    resumed: bool,
    played_to_completion: Option<bool>,
) {
    let Some(webhooks) = state.webhooks() else {
        return;
    };
    if !webhooks.has_subscribers(event_type.as_str()).await {
        return;
    }
    let dedupe_key = format!(
        "playback:{play_session_id}:{}:{occurred_at}:{position_ticks}",
        event_type.as_str(),
    );
    let user_id = principal.user_id.map(|id| emby_public_id(&id.to_string()));
    let server_name = state
        .database()
        .server_name()
        .await
        .ok()
        .flatten()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| crate::application::admin_dashboard::DEFAULT_SERVER_NAME.to_owned());
    let context = playback_notification_context(
        state,
        principal,
        item_id,
        media_source_id,
        requested_play_method,
    )
    .await;
    let (image_url, detail_url) = webhooks
        .resolve_item_media_urls(item_id, context.series_id.as_deref())
        .await;
    let item_name_parent = context.season_number.map(|number| {
        if number == 0 {
            "Specials".to_owned()
        } else {
            format!("Season {number}")
        }
    });
    let mut data_map = serde_json::Map::new();
    data_map.insert("itemId".to_owned(), json!(emby_public_id(item_id)));
    if let Some(series_id) = context.series_id.as_deref() {
        data_map.insert("seriesId".to_owned(), json!(emby_public_id(series_id)));
    }
    data_map.insert("itemType".to_owned(), json!(context.item_type));
    data_map.insert("itemName".to_owned(), json!(context.item_title));
    data_map.insert("itemNameParent".to_owned(), json!(item_name_parent));
    data_map.insert(
        "itemNameGrandparent".to_owned(),
        json!(context.series_title),
    );
    data_map.insert("indexNumber".to_owned(), json!(context.episode_number));
    data_map.insert("parentIndexNumber".to_owned(), json!(context.season_number));
    data_map.insert("productionYear".to_owned(), json!(context.production_year));
    data_map.insert("rating".to_owned(), json!(context.rating));
    data_map.insert("runtimeTicks".to_owned(), json!(context.runtime_ticks));
    data_map.insert("providerIds".to_owned(), json!(context.provider_ids));
    if let Some(series_provider_ids) = context.series_provider_ids {
        data_map.insert(
            "seriesProviderIds".to_owned(),
            Value::Object(series_provider_ids),
        );
    }
    data_map.insert("itemPath".to_owned(), json!(context.item_path));
    data_map.insert("fileName".to_owned(), json!(context.file_name));
    data_map.insert("mediaSource".to_owned(), json!(context.media_source));
    data_map.insert("itemTitle".to_owned(), json!(context.item_title));
    data_map.insert("seriesTitle".to_owned(), json!(context.series_title));
    data_map.insert("seasonNumber".to_owned(), json!(context.season_number));
    data_map.insert("episodeNumber".to_owned(), json!(context.episode_number));
    data_map.insert(
        "seriesSeasonCount".to_owned(),
        json!(context.series_season_count),
    );
    data_map.insert("libraryName".to_owned(), json!(context.library_name));
    data_map.insert("userId".to_owned(), json!(user_id));
    data_map.insert(
        "userName".to_owned(),
        json!(bounded_playback_text(Some(user_name))),
    );
    data_map.insert("serverName".to_owned(), json!(server_name));
    data_map.insert("mediaSourceId".to_owned(), json!(media_source_id));
    data_map.insert("playSessionId".to_owned(), json!(play_session_id));
    data_map.insert("sessionId".to_owned(), json!(play_session_id));
    data_map.insert(
        "deviceId".to_owned(),
        json!(bounded_playback_text(device_id)),
    );
    data_map.insert("state".to_owned(), json!(state_name));
    data_map.insert("positionTicks".to_owned(), json!(position_ticks));
    data_map.insert("durationTicks".to_owned(), json!(duration_ticks));
    data_map.insert("isPaused".to_owned(), json!(is_paused));
    data_map.insert("playedToCompletion".to_owned(), json!(played_to_completion));
    data_map.insert("container".to_owned(), json!(context.container));
    data_map.insert(
        "videoResolution".to_owned(),
        json!(context.video_resolution),
    );
    data_map.insert("videoCodec".to_owned(), json!(context.video_codec));
    data_map.insert("videoRange".to_owned(), json!(context.video_range));
    data_map.insert("audioCodec".to_owned(), json!(context.audio_codec));
    data_map.insert("audioChannels".to_owned(), json!(context.audio_channels));
    data_map.insert(
        "subtitleSummary".to_owned(),
        json!(context.subtitle_summary),
    );
    data_map.insert("size".to_owned(), json!(context.size));
    data_map.insert("bitrate".to_owned(), json!(context.bitrate));
    data_map.insert("overview".to_owned(), json!(context.overview));
    if let Some(image_url) = image_url {
        data_map.insert("imageUrl".to_owned(), json!(image_url));
    }
    if let Some(detail_url) = detail_url {
        data_map.insert("detailUrl".to_owned(), json!(detail_url));
    }
    data_map.insert("playMethod".to_owned(), json!(context.play_method));
    data_map.insert("remoteIp".to_owned(), json!(remote_ip.map(str::to_owned)));
    data_map.insert("resumed".to_owned(), json!(resumed));
    data_map.insert("client".to_owned(), json!(bounded_playback_text(client)));
    data_map.insert(
        "deviceName".to_owned(),
        json!(bounded_playback_text(device_name)),
    );
    data_map.insert(
        "deviceType".to_owned(),
        json!(bounded_playback_text(device_type)),
    );
    data_map.insert(
        "clientVersion".to_owned(),
        json!(bounded_playback_text(client_version)),
    );
    let data = Value::Object(data_map);
    if let Err(error) = webhooks
        .publish(event_type, &dedupe_key, occurred_at, data)
        .await
    {
        tracing::warn!(
            event = "playback_webhook_enqueue_failed",
            webhook_event_type = event_type.as_str(),
            error = %error,
            "failed to enqueue playback webhook"
        );
    }
}

pub(in super::super) fn bounded_playback_text(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    (value.chars().count() <= 128).then(|| value.to_owned())
}

pub(in super::super) async fn emby_sessions(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let active_within_seconds = match query.active_within_seconds {
        Some(seconds) if (1..=MAX_PLAYBACK_SESSION_WINDOW_SECONDS).contains(&seconds) => {
            Some(seconds)
        }
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
        None => None,
    };
    match emby_session_entries(&state, &auth_principal, active_within_seconds).await {
        Ok(entries) => Json(entries).into_response(),
        Err(status) => status.into_response(),
    }
}

/// Owned snapshot of active Emby playback sessions that serializes directly via borrowed
/// [`EmbySessionView`] elements without allocating intermediate `serde_json::Value` DOM trees.
pub(in super::super) struct EmbySessionSnapshot {
    sessions: Vec<crate::storage::StoredPlaybackSession>,
    web_sessions: std::collections::HashMap<String, crate::storage::StoredWebPlaybackSession>,
    user_names: std::collections::HashMap<String, String>,
    catalog_items: std::collections::HashMap<String, CatalogItem>,
}

impl Serialize for EmbySessionSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.sessions.len()))?;
        for session in &self.sessions {
            let view = EmbySessionView::new(
                session,
                self.catalog_items.get(&session.item_id),
                self.web_sessions.get(&session.play_session_id),
                self.user_names.get(&session.user_id).map(String::as_str),
            );
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

/// Builds the `Data` array of `GET /Sessions`, shared with the `/embywebsocket` `Sessions`
/// message.
///
/// Keeping the one builder is what makes a pushed session identical to a polled one: the
/// authorization scope (an administrator sees every session, everyone else only their own) and
/// the `NowPlayingItem`/`PlayState` projection come from the same code path, so the WebSocket can
/// never widen what the HTTP endpoint exposes.
pub(in super::super) async fn emby_session_entries(
    state: &ReadyAppState,
    auth_principal: &crate::auth::users::AuthenticationPrincipal,
    active_within_seconds: Option<i64>,
) -> Result<EmbySessionSnapshot, StatusCode> {
    let database = state.database();
    let user_id = auth_principal
        .user_id()
        .map(|user_id| user_id.to_string())
        .unwrap_or_default();
    // Server managers (`can_manage_server`) poll every session, exactly like
    // `/api/v1/admin/playback-sessions`; everyone else only sees their own.
    let sessions = state
        .playback_progress()
        .list_sessions(
            (!auth_principal.can_manage_server()).then_some(user_id.as_str()),
            active_within_seconds,
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if sessions.is_empty() {
        return Ok(EmbySessionSnapshot {
            sessions,
            web_sessions: std::collections::HashMap::new(),
            user_names: std::collections::HashMap::new(),
            catalog_items: std::collections::HashMap::new(),
        });
    }
    let emby_play_session_ids = sessions
        .iter()
        .filter(|session| session.play_session_id.starts_with("lux-emby:"))
        .map(|session| session.play_session_id.clone())
        .collect::<Vec<_>>();
    let session_user_ids = if auth_principal.can_manage_server() {
        sessions
            .iter()
            .map(|session| session.user_id.clone())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let item_ids = sessions
        .iter()
        .map(|session| session.item_id.clone())
        .collect::<Vec<_>>();
    let catalog = state.catalog();
    let access_principal = emby_access_principal(auth_principal, None)?;

    let web_sessions_future = async {
        if emby_play_session_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        database
            .find_web_playback_sessions_for_playbacks(&emby_play_session_ids)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|session| (session.play_session_id.clone(), session))
                    .collect::<std::collections::HashMap<_, _>>()
            })
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    };
    let user_names_future = async {
        if auth_principal.can_manage_server() {
            database
                .find_user_display_names(&session_user_ids)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        } else {
            Ok(auth_principal
                .user()
                .map(|user| {
                    std::collections::HashMap::from([(user_id.clone(), user.display_name.clone())])
                })
                .unwrap_or_default())
        }
    };
    let catalog_items_future = async {
        catalog
            .find_items(access_principal, &item_ids)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    };
    let (web_sessions, user_names, catalog_items) =
        tokio::try_join!(web_sessions_future, user_names_future, catalog_items_future)?;
    Ok(EmbySessionSnapshot {
        sessions,
        web_sessions,
        user_names,
        catalog_items,
    })
}

pub(in super::super) async fn emby_stop_session(
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let database = state.database();
    let session = match database.find_playback_session_by_id(&session_id).await {
        Ok(Some(session)) => session,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    // Stopping another user's session is the same server-management capability the Lux admin
    // playback-session endpoint requires; a plain user may only stop their own.
    if !auth_principal.can_manage_server()
        && auth_principal
            .user()
            .is_some_and(|user| session.user_id != user.id.to_string())
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(transcode_session_id) =
        emby_transcode_session_id_from_play_session(&session.play_session_id)
    {
        clear_emby_hls_heartbeat(&state.server_id, &session.user_id, transcode_session_id);
        if let Err(error) = state
            .web_playback()
            .stop(transcode_session_id, &session.user_id)
            .await
        {
            tracing::warn!(
                session_id = %session.id,
                error = %error,
                "failed to stop Emby web playback session"
            );
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    clear_emby_resume_settings(&state.server_id, &session.user_id, &session.play_session_id);
    match database
        .stop_playback_session(&session.id, current_unix_timestamp())
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

struct EmbySessionImageTagsView<'a>(Option<&'a CatalogItem>);

impl Serialize for EmbySessionImageTagsView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let Some(item) = self.0 else {
            return serializer.serialize_map(Some(0))?.end();
        };
        let mut map = serializer.serialize_map(None)?;
        if let Some(tag) = item.poster_image_tag.as_deref() {
            map.serialize_entry("Primary", tag)?;
        } else if item.item_type == "EPISODE"
            && let Some(tag) = item.thumb_image_tag.as_deref()
        {
            map.serialize_entry("Primary", tag)?;
        }
        for (name, tag) in [
            ("Logo", item.logo_image_tag.as_deref()),
            ("Thumb", item.thumb_image_tag.as_deref()),
            ("Banner", item.banner_image_tag.as_deref()),
            ("Disc", item.disc_image_tag.as_deref()),
            ("Art", item.art_image_tag.as_deref()),
            ("Wallpaper", item.wallpaper_image_tag.as_deref()),
        ] {
            if let Some(tag) = tag {
                map.serialize_entry(name, tag)?;
            }
        }
        map.end()
    }
}

struct EmbySessionBackdropTagsView<'a>(Option<&'a CatalogItem>);

impl Serialize for EmbySessionBackdropTagsView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let Some(item) = self.0 else {
            return serializer.serialize_seq(Some(0))?.end();
        };
        if !item.fanart_image_tags.is_empty() {
            item.fanart_image_tags.serialize(serializer)
        } else if let Some(tag) = item.fanart_image_tag.as_deref() {
            let mut seq = serializer.serialize_seq(Some(1))?;
            seq.serialize_element(tag)?;
            seq.end()
        } else {
            serializer.serialize_seq(Some(0))?.end()
        }
    }
}

struct EmbySessionProviderIdsView<'a>(Option<&'a CatalogItem>);

impl Serialize for EmbySessionProviderIdsView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let Some(item) = self.0 else {
            return serializer.serialize_map(Some(0))?.end();
        };
        let mut normalized = BTreeMap::new();
        for (name, value) in &item.provider_ids {
            let key = if name.eq_ignore_ascii_case("tmdb") {
                "Tmdb"
            } else if name.eq_ignore_ascii_case("tvdb") {
                "Tvdb"
            } else if name.eq_ignore_ascii_case("imdb") {
                "Imdb"
            } else {
                name.as_str()
            };
            normalized.insert(key, value.as_str());
        }
        let mut map = serializer.serialize_map(Some(normalized.len()))?;
        for (k, v) in normalized {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

struct EmbySessionNowPlayingItemView<'a> {
    public_item_id: &'a str,
    runtime_ticks: i64,
    catalog_item: Option<&'a CatalogItem>,
}

impl Serialize for EmbySessionNowPlayingItemView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        const EMPTY_STRINGS: &[String] = &[];
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("Id", self.public_item_id)?;
        map.serialize_entry("RunTimeTicks", &self.runtime_ticks)?;
        map.serialize_entry(
            "Overview",
            self.catalog_item
                .and_then(|item| item.overview.as_deref())
                .unwrap_or_default(),
        )?;
        map.serialize_entry(
            "OriginalTitle",
            self.catalog_item
                .and_then(|item| item.original_title.as_deref())
                .unwrap_or_default(),
        )?;
        map.serialize_entry(
            "ProductionYear",
            &self
                .catalog_item
                .and_then(|item| item.production_year)
                .unwrap_or_default(),
        )?;
        map.serialize_entry("ImageTags", &EmbySessionImageTagsView(self.catalog_item))?;
        map.serialize_entry(
            "BackdropImageTags",
            &EmbySessionBackdropTagsView(self.catalog_item),
        )?;
        map.serialize_entry(
            "ParentBackdropImageTags",
            self.catalog_item
                .map(|item| item.series_fanart_image_tags.as_slice())
                .unwrap_or(EMPTY_STRINGS),
        )?;
        map.serialize_entry(
            "ProviderIds",
            &EmbySessionProviderIdsView(self.catalog_item),
        )?;
        if let Some(item) = self.catalog_item {
            let parent_id = emby_public_id(item.parent_id.as_deref().unwrap_or(&item.library_id));
            let series_id = item
                .series_id
                .as_deref()
                .or_else(|| (item.item_type == "SEASON").then_some(item.parent_id.as_deref())?)
                .map(emby_public_id);
            let season_name: Option<std::borrow::Cow<'_, str>> = match item.item_type.as_str() {
                "SEASON" => Some(std::borrow::Cow::Borrowed(item.title.as_str())),
                "EPISODE" => item
                    .season_number
                    .map(|number| std::borrow::Cow::Owned(format!("Season {number:02}"))),
                _ => None,
            };
            map.serialize_entry("ParentId", &parent_id)?;
            map.serialize_entry("SeriesId", series_id.as_deref().unwrap_or_default())?;
            map.serialize_entry("SeasonName", season_name.as_deref().unwrap_or_default())?;
            map.serialize_entry("Name", &item.title)?;
            map.serialize_entry("Type", emby_item_type(&item.item_type))?;
            map.serialize_entry(
                "SeriesName",
                item.series_name.as_deref().unwrap_or_default(),
            )?;
            if let Some(season_number) = item.season_number {
                map.serialize_entry("ParentIndexNumber", &season_number)?;
            }
            if let Some(episode_number) = item.episode_number {
                map.serialize_entry("IndexNumber", &episode_number)?;
                // Older Emby clients, including some session-card consumers, use
                // the legacy Index alias instead of IndexNumber.
                map.serialize_entry("Index", &episode_number)?;
            }
        } else {
            map.serialize_entry("ParentId", "")?;
            map.serialize_entry("SeriesId", "")?;
            map.serialize_entry("SeasonName", "")?;
        }
        map.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbySessionPlayStateView {
    position_ticks: i64,
    is_paused: bool,
    can_seek: bool,
    play_method: &'static str,
    volume_level: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbySessionTranscodingInfoView<'a> {
    container: &'a str,
    video_codec: &'a str,
    audio_codec: &'a str,
    video_bitrate: i64,
    audio_bitrate: i64,
    bitrate: i64,
    is_video_direct: bool,
    is_audio_direct: bool,
}

pub(in super::super) struct EmbySessionView<'a> {
    session: &'a crate::storage::StoredPlaybackSession,
    catalog_item: Option<&'a CatalogItem>,
    web_session: Option<&'a crate::storage::StoredWebPlaybackSession>,
    user_name: Option<&'a str>,
}

impl<'a> EmbySessionView<'a> {
    pub(in super::super) fn new(
        session: &'a crate::storage::StoredPlaybackSession,
        catalog_item: Option<&'a CatalogItem>,
        web_session: Option<&'a crate::storage::StoredWebPlaybackSession>,
        user_name: Option<&'a str>,
    ) -> Self {
        Self {
            session,
            catalog_item,
            web_session,
            user_name,
        }
    }
}

impl Serialize for EmbySessionView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let session = self.session;
        let runtime_ticks = session_runtime_ticks(session, self.catalog_item);
        let (play_method, transcoding_info) =
            emby_session_playback_details(session, self.web_session);
        let public_item_id = emby_public_id(&session.item_id);
        let last_activity_date = emby_session_timestamp(session.last_event_at);

        // Session consumers perform arithmetic and comparisons on these fields.
        // Never serialize an Option here: null values from a partial playback
        // callback make otherwise valid sessions unusable to those clients.
        let mut map = serializer.serialize_map(Some(18))?;
        map.serialize_entry("Id", &session.id)?;
        map.serialize_entry("UserId", &session.user_id)?;
        map.serialize_entry("UserName", self.user_name.unwrap_or("Unknown"))?;
        map.serialize_entry("UserPrimaryImageTag", &Option::<&str>::None)?;
        map.serialize_entry("ItemId", &public_item_id)?;
        map.serialize_entry(
            "MediaSourceId",
            session.media_source_id.as_deref().unwrap_or(""),
        )?;
        map.serialize_entry("PlaySessionId", &session.play_session_id)?;
        map.serialize_entry("Client", session.client.as_deref().unwrap_or("Unknown"))?;
        map.serialize_entry("DeviceId", &session.device_id)?;
        map.serialize_entry(
            "DeviceName",
            session.device_name.as_deref().unwrap_or("Unknown"),
        )?;
        map.serialize_entry(
            "DeviceType",
            session.device_type.as_deref().unwrap_or("Unknown"),
        )?;
        map.serialize_entry(
            "ApplicationVersion",
            session.client_version.as_deref().unwrap_or("Unknown"),
        )?;
        map.serialize_entry("RemoteEndPoint", session.remote_ip.as_deref().unwrap_or(""))?;
        map.serialize_entry(
            "PlayState",
            &EmbySessionPlayStateView {
                position_ticks: session.position_ticks.max(0),
                is_paused: session.is_paused,
                can_seek: true,
                play_method,
                volume_level: 100,
            },
        )?;
        map.serialize_entry(
            "NowPlayingItem",
            &EmbySessionNowPlayingItemView {
                public_item_id: &public_item_id,
                runtime_ticks,
                catalog_item: self.catalog_item,
            },
        )?;
        map.serialize_entry("RunTimeTicks", &runtime_ticks)?;
        map.serialize_entry("LastActivityDate", &last_activity_date)?;
        map.serialize_entry("TranscodingInfo", &transcoding_info)?;
        map.end()
    }
}

fn emby_session_timestamp(unix_seconds: i64) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp(unix_seconds)
        .ok()
        .and_then(|timestamp| {
            timestamp
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
}

fn emby_session_playback_details<'a>(
    session: &crate::storage::StoredPlaybackSession,
    web_session: Option<&'a crate::storage::StoredWebPlaybackSession>,
) -> (&'static str, EmbySessionTranscodingInfoView<'a>) {
    let Some(web_session) = web_session.filter(|session| session.plan == "SERVER_HLS") else {
        let play_method = if session.play_session_id.starts_with("lux-emby:") {
            "Transcode"
        } else {
            "DirectPlay"
        };
        return (
            play_method,
            EmbySessionTranscodingInfoView {
                // Session-card consumers perform arithmetic on these fields,
                // including for direct play and sessions without probe data.
                container: "",
                video_codec: "",
                audio_codec: "",
                video_bitrate: 0,
                audio_bitrate: 0,
                bitrate: 0,
                is_video_direct: play_method == "DirectPlay",
                is_audio_direct: play_method == "DirectPlay",
            },
        );
    };
    let play_method = if web_session.tier <= i64::from(ServerTier::Remux.number()) {
        "DirectStream"
    } else {
        "Transcode"
    };
    let total_bitrate = web_session
        .video_bitrate
        .unwrap_or_default()
        .saturating_add(web_session.audio_bitrate.unwrap_or_default());
    let container = web_session.transcoding_container.as_deref().unwrap_or("");
    let video_codec = web_session.video_codec.as_deref().unwrap_or("");
    let audio_codec = web_session.audio_codec.as_deref().unwrap_or("");
    let video_bitrate = web_session.video_bitrate.unwrap_or_default();
    let audio_bitrate = web_session.audio_bitrate.unwrap_or_default();
    (
        play_method,
        EmbySessionTranscodingInfoView {
            container,
            video_codec,
            audio_codec,
            video_bitrate,
            audio_bitrate,
            bitrate: total_bitrate,
            is_video_direct: web_session.tier <= i64::from(ServerTier::AudioTranscode.number()),
            is_audio_direct: web_session.tier == i64::from(ServerTier::Remux.number()),
        },
    )
}

fn session_runtime_ticks(
    session: &crate::storage::StoredPlaybackSession,
    catalog_item: Option<&CatalogItem>,
) -> i64 {
    let catalog_runtime = catalog_item.and_then(|item| {
        session
            .media_source_id
            .as_deref()
            .and_then(|source_id| {
                item.media_sources
                    .iter()
                    .find(|source| source.id == source_id)
            })
            .and_then(|source| super::emby_catalog::emby_source_runtime_ticks(item, source))
            .or_else(|| super::emby_catalog::emby_item_runtime_ticks(item))
    });
    catalog_runtime
        .or_else(|| session.duration_ticks.filter(|ticks| *ticks > 0))
        .unwrap_or_default()
}

#[cfg(test)]
mod notification_context_tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{bounded_playback_overview, extract_playback_stream_specs};
    use crate::application::catalog::{CatalogSource, CatalogStream};

    #[test]
    fn bounded_playback_overview_truncates_long_text_instead_of_dropping_it() {
        let long = "简介".repeat(320);
        let truncated = bounded_playback_overview(Some(&long)).expect("truncated overview");
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated.chars().count(), 512);
        assert_eq!(bounded_playback_overview(Some("   ")), None);
    }

    #[test]
    fn extract_playback_stream_specs_reads_video_audio_and_default_subtitle() {
        let mut video_details = BTreeMap::new();
        video_details.insert("Width".to_owned(), json!(3840));
        video_details.insert("Height".to_owned(), json!(2160));
        video_details.insert("VideoRangeType".to_owned(), json!("DOVIWithHDR10"));

        let mut audio_details = BTreeMap::new();
        audio_details.insert("Channels".to_owned(), json!(8));

        let source = CatalogSource {
            id: "src-1".to_owned(),
            source_kind: "LOCAL_FILE".to_owned(),
            file_name: Some("movie.mkv".to_owned()),
            container: Some("mkv".to_owned()),
            size: Some(12_345_678),
            external_url: None,
            edition_name: None,
            quality_label: Some("1080p".to_owned()),
            bitrate: Some(25_000_000),
            duration_ticks: Some(72_000_000_000),
            is_default: true,
            probe_status: "READY".to_owned(),
            streams: vec![
                CatalogStream {
                    index: 0,
                    stream_type: "Video".to_owned(),
                    codec: Some("hevc".to_owned()),
                    language: None,
                    title: None,
                    is_external: false,
                    is_default: true,
                    is_forced: false,
                    details: video_details,
                },
                CatalogStream {
                    index: 1,
                    stream_type: "Audio".to_owned(),
                    codec: Some("truehd".to_owned()),
                    language: Some("eng".to_owned()),
                    title: None,
                    is_external: false,
                    is_default: true,
                    is_forced: false,
                    details: audio_details,
                },
                CatalogStream {
                    index: 2,
                    stream_type: "Subtitle".to_owned(),
                    codec: Some("subrip".to_owned()),
                    language: Some("chi".to_owned()),
                    title: Some("简中".to_owned()),
                    is_external: true,
                    is_default: true,
                    is_forced: false,
                    details: BTreeMap::new(),
                },
            ],
            chapters: Vec::new(),
        };

        let (resolution, video_codec, video_range, audio_codec, audio_channels, subtitle) =
            extract_playback_stream_specs(&source);
        assert_eq!(resolution.as_deref(), Some("4K"));
        assert_eq!(video_codec.as_deref(), Some("HEVC"));
        assert_eq!(video_range.as_deref(), Some("DV/HDR10"));
        assert_eq!(audio_codec.as_deref(), Some("TrueHD"));
        assert_eq!(audio_channels.as_deref(), Some("7.1"));
        assert_eq!(subtitle.as_deref(), Some("简中 (SRT)"));
    }

    #[test]
    fn same_session_source_progress_tick_gates_redundant_checks_accurately() {
        use super::is_same_session_source_progress_tick;
        use crate::storage::StoredPlaybackSession;

        let playing_session = StoredPlaybackSession {
            id: "sess-1".to_owned(),
            user_id: "user-1".to_owned(),
            item_id: "item-1".to_owned(),
            media_source_id: Some("src-1".to_owned()),
            play_session_id: "play-1".to_owned(),
            device_id: "dev-1".to_owned(),
            client: Some("Infuse".to_owned()),
            device_name: Some("Apple TV".to_owned()),
            client_version: Some("1.0".to_owned()),
            device_type: Some("tvOS".to_owned()),
            remote_ip: None,
            state: "PLAYING".to_owned(),
            position_ticks: 100,
            duration_ticks: Some(1_000),
            is_paused: false,
            started_at: 1,
            last_event_at: 10,
        };

        // Start (no prior session): must run source ownership + STRM probe checks.
        assert!(!is_same_session_source_progress_tick(
            None,
            "PLAYING",
            "item-1",
            Some("src-1"),
        ));
        // Plain PLAYING -> PLAYING tick for the exact same (item, source): may skip.
        assert!(is_same_session_source_progress_tick(
            Some(&playing_session),
            "PLAYING",
            "item-1",
            Some("src-1"),
        ));
        // Source or item change within the same play_session_id: must NOT skip.
        assert!(!is_same_session_source_progress_tick(
            Some(&playing_session),
            "PLAYING",
            "item-1",
            Some("src-2"),
        ));
        assert!(!is_same_session_source_progress_tick(
            Some(&playing_session),
            "PLAYING",
            "item-2",
            Some("src-1"),
        ));
        // Pause, resume, and stop state transitions: must NOT skip.
        assert!(!is_same_session_source_progress_tick(
            Some(&playing_session),
            "PAUSED",
            "item-1",
            Some("src-1"),
        ));
        assert!(!is_same_session_source_progress_tick(
            Some(&playing_session),
            "STOPPED",
            "item-1",
            Some("src-1"),
        ));
        let paused_session = StoredPlaybackSession {
            state: "PAUSED".to_owned(),
            is_paused: true,
            ..playing_session
        };
        assert!(!is_same_session_source_progress_tick(
            Some(&paused_session),
            "PLAYING",
            "item-1",
            Some("src-1"),
        ));
        assert!(is_same_session_source_progress_tick(
            Some(&paused_session),
            "PAUSED",
            "item-1",
            Some("src-1"),
        ));
    }

    #[test]
    fn emby_hls_heartbeat_throttles_plain_progress_ticks_to_thirty_second_intervals() {
        use super::{
            EMBY_HLS_HEARTBEAT_COALESCE_WINDOW, clear_emby_hls_heartbeat, emby_hls_heartbeat_due,
            record_emby_hls_heartbeat,
        };
        use std::time::{Duration, Instant};

        let server_id = format!("emby-hb-{}", uuid::Uuid::now_v7());
        let start = Instant::now();
        // Initial tick is always due even if flagged plain.
        assert!(emby_hls_heartbeat_due(
            &server_id, "u1", "sess-1", true, start
        ));
        record_emby_hls_heartbeat(&server_id, "u1", "sess-1", start);

        // Steady plain progress ticks within 30s are throttled.
        assert!(!emby_hls_heartbeat_due(
            &server_id,
            "u1",
            "sess-1",
            true,
            start + Duration::from_secs(10),
        ));
        assert!(!emby_hls_heartbeat_due(
            &server_id,
            "u1",
            "sess-1",
            true,
            start + Duration::from_secs(29),
        ));

        // State transition (`!plain_progress_tick`) refreshes immediately.
        assert!(emby_hls_heartbeat_due(
            &server_id,
            "u1",
            "sess-1",
            false,
            start + Duration::from_secs(10),
        ));

        // After 30s a plain progress tick is due again.
        assert!(emby_hls_heartbeat_due(
            &server_id,
            "u1",
            "sess-1",
            true,
            start + EMBY_HLS_HEARTBEAT_COALESCE_WINDOW,
        ));

        clear_emby_hls_heartbeat(&server_id, "u1", "sess-1");
        assert!(emby_hls_heartbeat_due(
            &server_id,
            "u1",
            "sess-1",
            true,
            start + Duration::from_secs(1),
        ));
    }

    #[test]
    fn emby_hexgate_playback_state_maps_progress_and_duplicate_starts_to_progress() {
        use super::emby_hexgate_playback_state;
        use crate::storage::StoredPlaybackSession;

        let playing_session = StoredPlaybackSession {
            id: "sess-1".to_owned(),
            user_id: "u1".to_owned(),
            item_id: "ep-21".to_owned(),
            media_source_id: Some("src-21".to_owned()),
            play_session_id: "ps-1".to_owned(),
            device_id: "dev-1".to_owned(),
            client: Some("SenPlayer".to_owned()),
            device_name: None,
            client_version: None,
            device_type: None,
            remote_ip: Some("203.0.113.10".to_owned()),
            state: "PLAYING".to_owned(),
            position_ticks: 60_000_000,
            duration_ticks: Some(27_000_000_000),
            is_paused: false,
            started_at: 100,
            last_event_at: 120,
        };
        let paused_session = StoredPlaybackSession {
            state: "PAUSED".to_owned(),
            is_paused: true,
            ..playing_session.clone()
        };

        // Initial /Sessions/Playing with no stored session starts playback ("PLAYING").
        assert_eq!(
            emby_hexgate_playback_state("PLAYING", false, None, "ep-21"),
            "PLAYING"
        );
        // Periodic /Sessions/Playing/Progress heartbeat and seek callbacks map to "PROGRESS".
        assert_eq!(
            emby_hexgate_playback_state("PLAYING", true, Some(&playing_session), "ep-21"),
            "PROGRESS"
        );
        // Resuming from PAUSED via /Sessions/Playing/Progress on the same item maps to "PROGRESS".
        assert_eq!(
            emby_hexgate_playback_state("PLAYING", true, Some(&paused_session), "ep-21"),
            "PROGRESS"
        );
        // Duplicate /Sessions/Playing on an already-playing session for the same item maps to "PROGRESS".
        assert_eq!(
            emby_hexgate_playback_state("PLAYING", false, Some(&playing_session), "ep-21"),
            "PROGRESS"
        );
        // Client sending /Sessions/Playing/Progress without an earlier /Playing still fires once.
        assert_eq!(
            emby_hexgate_playback_state("PLAYING", true, None, "ep-21"),
            "PLAYING"
        );
        // Switching to a different episode on the same play_session_id starts a new episode ("PLAYING").
        assert_eq!(
            emby_hexgate_playback_state("PLAYING", true, Some(&playing_session), "ep-22"),
            "PLAYING"
        );
        // Pause and stop states pass through unchanged.
        assert_eq!(
            emby_hexgate_playback_state("PAUSED", true, Some(&playing_session), "ep-21"),
            "PAUSED"
        );
        assert_eq!(
            emby_hexgate_playback_state("STOPPED", false, Some(&playing_session), "ep-21"),
            "STOPPED"
        );
    }
}
