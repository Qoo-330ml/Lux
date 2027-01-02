use super::*;

pub(in super::super) async fn emby_mark_played(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    handle_emby_user_flag(headers, user_id, item_id, query, state, true, true).await
}

pub(in super::super) async fn emby_unmark_played(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    handle_emby_user_flag(headers, user_id, item_id, query, state, true, false).await
}

pub(in super::super) async fn emby_mark_favorite(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    handle_emby_user_flag(headers, user_id, item_id, query, state, false, true).await
}

pub(in super::super) async fn emby_unmark_favorite(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    handle_emby_user_flag(headers, user_id, item_id, query, state, false, false).await
}

#[derive(Deserialize, Default)]
struct EmbyUpdateUserItemDataRequest {
    #[serde(rename = "Played", alias = "played", default)]
    played: Option<bool>,
    #[serde(rename = "IsFavorite", alias = "isFavorite", default)]
    is_favorite: Option<bool>,
    #[serde(
        rename = "PlaybackPositionTicks",
        alias = "playbackPositionTicks",
        alias = "PositionTicks",
        alias = "positionTicks",
        default
    )]
    playback_position_ticks: Option<i64>,
    #[serde(rename = "PlayCount", alias = "playCount", default)]
    play_count: Option<i64>,
    #[serde(rename = "LastPlayedDate", alias = "lastPlayedDate", default)]
    last_played_date: Option<String>,
    #[serde(rename = "HideFromResume", alias = "hideFromResume", default)]
    hide_from_resume: Option<bool>,
}

fn parse_emby_rfc3339_timestamp(raw: &str) -> Result<i64, StatusCode> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    time::OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339)
        .map(|dt| dt.unix_timestamp())
        .map_err(|_| StatusCode::BAD_REQUEST)
}

async fn resolve_emby_display_username(
    state: &ReadyAppState,
    auth_principal: &crate::auth::users::AuthenticationPrincipal,
    principal: AccessPrincipal,
    target_user_id: &str,
) -> String {
    if let Some(user) = auth_principal
        .user()
        .filter(|u| Some(u.id) == principal.user_id)
    {
        if !user.display_name.trim().is_empty() {
            return user.display_name.clone();
        }
        return user.username_normalized.clone();
    }
    if let Ok(Some(user)) = state.user_store().find_by_id(target_user_id).await {
        if !user.display_name.trim().is_empty() {
            return user.display_name;
        }
        return user.username_normalized;
    }
    target_user_id.to_owned()
}

/// `GET /Users/{user_id}/Items/{item_id}/UserData`
pub(in super::super) async fn emby_get_user_item_data(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let target_user_id = principal.user_id_string();
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id)
    {
        return match state
            .virtual_catalog()
            .is_virtual_item_favorite(principal, virtual_id)
            .await
        {
            Some(is_favorite) => {
                Json(crate::application::virtual_catalog::emby_virtual_user_data_json(is_favorite))
                    .into_response()
            }
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
    let item_id = emby_internal_id(&item_id);
    match state.access().can_view_item(principal, &item_id).await {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let user_state = match state
        .catalog()
        .find_user_item_state(&target_user_id, &item_id)
        .await
    {
        Ok(user_state) => user_state,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    Json(emby_user_item_data_json(&item_id, user_state.as_ref())).into_response()
}

/// `POST /Users/{user_id}/Items/{item_id}/UserData`
pub(in super::super) async fn emby_update_user_item_data(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let request: EmbyUpdateUserItemDataRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if request
        .playback_position_ticks
        .is_some_and(|ticks| ticks < 0)
        || request.play_count.is_some_and(|count| count < 0)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let last_played_at = match request.last_played_date.as_deref() {
        Some(raw) => match parse_emby_rfc3339_timestamp(raw) {
            Ok(ts) => Some(ts),
            Err(status) => return status.into_response(),
        },
        None => None,
    };
    let target_user_id = principal.user_id_string();
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id)
    {
        if request.played.is_some()
            || request.playback_position_ticks.is_some()
            || request.play_count.is_some()
            || last_played_at.is_some()
            || request.hide_from_resume.is_some()
        {
            return StatusCode::UNPROCESSABLE_ENTITY.into_response();
        }
        if let Some(favorite) = request.is_favorite {
            let username =
                resolve_emby_display_username(&state, &auth_principal, principal, &target_user_id)
                    .await;
            let client_name = emby_client_name_from_headers(&headers);
            return match state
                .virtual_catalog()
                .handle_emby_favorite(
                    principal,
                    &username,
                    client_name.as_deref().unwrap_or(""),
                    virtual_id,
                    favorite,
                )
                .await
            {
                Ok(user_data) => {
                    state
                        .user_events
                        .publish_for_user(UserEventScope::Favorites, &target_user_id);
                    Json(user_data).into_response()
                }
                Err(crate::application::virtual_catalog::VirtualFavoriteError::NotFound) => {
                    StatusCode::NOT_FOUND.into_response()
                }
                Err(crate::application::virtual_catalog::VirtualFavoriteError::Forbidden(msg)) => {
                    (StatusCode::FORBIDDEN, Json(json!({ "error": msg }))).into_response()
                }
                Err(
                    crate::application::virtual_catalog::VirtualFavoriteError::TooManyRequests(msg),
                ) => (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": msg }))).into_response(),
                Err(crate::application::virtual_catalog::VirtualFavoriteError::Unavailable) => {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
            };
        }
        return match state
            .virtual_catalog()
            .is_virtual_item_favorite(principal, virtual_id)
            .await
        {
            Some(is_favorite) => {
                Json(crate::application::virtual_catalog::emby_virtual_user_data_json(is_favorite))
                    .into_response()
            }
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }

    let item_id = emby_internal_id(&item_id);
    match state.access().can_view_item(principal, &item_id).await {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let patch = crate::storage::UserItemDataPatch {
        is_played: request.played,
        is_favorite: request.is_favorite,
        position_ticks: request.playback_position_ticks,
        play_count: request.play_count,
        last_played_at,
        hide_from_resume: request.hide_from_resume,
    };
    let touches_favorite = patch.is_favorite.is_some();
    let touches_item = patch.is_played.is_some()
        || patch.position_ticks.is_some()
        || patch.play_count.is_some()
        || patch.last_played_at.is_some()
        || patch.hide_from_resume.is_some();
    if state
        .catalog()
        .update_user_item_data(&target_user_id, &item_id, patch)
        .await
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if touches_favorite || touches_item {
        state.home().invalidate_user(&target_user_id);
    }
    if touches_favorite {
        state
            .user_events
            .publish_for_user(UserEventScope::Favorites, &target_user_id);
    }
    if touches_item {
        state
            .user_events
            .publish_for_user(UserEventScope::Item, &target_user_id);
    }
    let user_state = match state
        .catalog()
        .find_user_item_state(&target_user_id, &item_id)
        .await
    {
        Ok(user_state) => user_state,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    Json(emby_user_item_data_json(&item_id, user_state.as_ref())).into_response()
}

#[derive(Copy, Clone)]
enum UserItemFlag {
    Played(bool),
    Favorite(bool),
}

async fn apply_user_item_flag(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    item_id: &str,
    flag: UserItemFlag,
) -> Result<(), StatusCode> {
    match state.access().can_view_item(principal, item_id).await {
        Ok(true) => {}
        Ok(false) => return Err(StatusCode::NOT_FOUND),
        Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
    }
    let user_id = principal.user_id_string();
    let catalog = state.catalog();
    match flag {
        UserItemFlag::Played(value) => {
            catalog
                .set_user_item_played_and_sync(&user_id, item_id, value)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
        UserItemFlag::Favorite(value) => {
            catalog
                .set_user_item_favorite(&user_id, item_id, value)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
    }
    // Played and favorite flags change only this user's rails.
    state.home().invalidate_user(&user_id);
    state.user_events.publish_for_user(
        match flag {
            UserItemFlag::Played(_) => UserEventScope::Item,
            UserItemFlag::Favorite(_) => UserEventScope::Favorites,
        },
        &user_id,
    );
    Ok(())
}

fn emby_client_name_from_headers(headers: &HeaderMap) -> Option<String> {
    for header_name in ["x-emby-authorization", "authorization"] {
        if let Some(raw) = header_str(headers, header_name) {
            let params = raw.split_once(' ').map_or(raw, |(_, rest)| rest);
            for part in params.split(',') {
                if let Some((key, val)) = part.trim().split_once('=')
                    && key.trim().eq_ignore_ascii_case("Client")
                {
                    let client = val.trim().trim_matches('"');
                    if !client.is_empty() {
                        return Some(client.to_owned());
                    }
                }
            }
        }
    }
    header_str(headers, "user-agent")
        .map(str::trim)
        .filter(|ua| !ua.is_empty())
        .map(|ua| ua.chars().take(64).collect())
}

pub(in super::super) async fn handle_emby_user_flag(
    headers: HeaderMap,
    user_id: String,
    item_id: String,
    query: EmbyTokenQuery,
    state: ReadyAppState,
    played: bool,
    value: bool,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let target_user_id = principal.user_id_string();
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id)
    {
        if played {
            return StatusCode::UNPROCESSABLE_ENTITY.into_response();
        }
        let username = if let Some(user) = auth_principal
            .user()
            .filter(|u| Some(u.id) == principal.user_id)
        {
            if !user.display_name.trim().is_empty() {
                user.display_name.clone()
            } else {
                user.username_normalized.clone()
            }
        } else if let Ok(Some(user)) = state.user_store().find_by_id(&target_user_id).await {
            if !user.display_name.trim().is_empty() {
                user.display_name
            } else {
                user.username_normalized
            }
        } else {
            target_user_id.clone()
        };
        let client_name = emby_client_name_from_headers(&headers);
        return match state
            .virtual_catalog()
            .handle_emby_favorite(
                principal,
                &username,
                client_name.as_deref().unwrap_or(""),
                virtual_id,
                value,
            )
            .await
        {
            Ok(user_data) => {
                state
                    .user_events
                    .publish_for_user(UserEventScope::Favorites, &target_user_id);
                Json(user_data).into_response()
            }
            Err(crate::application::virtual_catalog::VirtualFavoriteError::NotFound) => {
                StatusCode::NOT_FOUND.into_response()
            }
            Err(crate::application::virtual_catalog::VirtualFavoriteError::Forbidden(msg)) => {
                (StatusCode::FORBIDDEN, Json(json!({ "error": msg }))).into_response()
            }
            Err(crate::application::virtual_catalog::VirtualFavoriteError::TooManyRequests(
                msg,
            )) => (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": msg }))).into_response(),
            Err(crate::application::virtual_catalog::VirtualFavoriteError::Unavailable) => {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        };
    }
    let item_id = emby_internal_id(&item_id);
    let flag = if played {
        UserItemFlag::Played(value)
    } else {
        UserItemFlag::Favorite(value)
    };
    if let Err(status) = apply_user_item_flag(&state, principal, &item_id, flag).await {
        return status.into_response();
    }
    let user_state = match state
        .catalog()
        .find_user_item_state(&target_user_id, &item_id)
        .await
    {
        Ok(user_state) => user_state,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    Json(emby_user_item_data_json(&item_id, user_state.as_ref())).into_response()
}

/// Emby's PlayedItems and FavoriteItems mutations return UserItemDataDto, not
/// an empty 204 response. Some clients deserialize this response immediately
/// after toggling the state, so keep the response shape aligned with the
/// public Emby contract.
pub(super) fn emby_user_item_data_json(
    item_id: &str,
    user_state: Option<&crate::storage::StoredUserItemState>,
) -> Value {
    let mut object = serde_json::Map::from_iter([
        (
            "PlaybackPositionTicks".to_owned(),
            json!(
                user_state
                    .map(|state| state.position_ticks)
                    .unwrap_or_default()
            ),
        ),
        (
            "PlayCount".to_owned(),
            json!(user_state.map(|state| state.play_count).unwrap_or_default()),
        ),
        (
            "IsFavorite".to_owned(),
            json!(user_state.map(|state| state.is_favorite).unwrap_or(false)),
        ),
        (
            "Played".to_owned(),
            json!(user_state.map(|state| state.is_played).unwrap_or(false)),
        ),
        (
            "HideFromResume".to_owned(),
            json!(
                user_state
                    .map(|state| state.hide_from_resume)
                    .unwrap_or(false)
            ),
        ),
        ("ItemId".to_owned(), json!(emby_public_id(item_id))),
        ("Key".to_owned(), json!(emby_public_id(item_id))),
    ]);
    if let Some(last_played_at) = user_state.and_then(|state| state.last_played_at)
        && let Some(last_played_date) = emby_timestamp(last_played_at)
    {
        object.insert("LastPlayedDate".to_owned(), json!(last_played_date));
    }
    Value::Object(object)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxFavoriteRequest {
    pub(in super::super) favorite: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxPlayedRequest {
    pub(in super::super) played: bool,
}

pub(in super::super) async fn lux_set_favorite(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxFavoriteRequest>,
) -> ApiResult<StatusCode> {
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id)
    {
        let username = if !user.display_name.trim().is_empty() {
            user.display_name.as_str()
        } else {
            user.username_normalized.as_str()
        };
        let client_name = header_str(&headers, "user-agent")
            .map(str::trim)
            .filter(|ua| !ua.is_empty())
            .map(|ua| ua.chars().take(64).collect::<String>())
            .unwrap_or_else(|| "Lux".to_owned());
        return match state
            .virtual_catalog()
            .handle_lux_favorite(
                principal,
                username,
                &client_name,
                virtual_id,
                request.favorite,
            )
            .await
        {
            Ok(_) => {
                state
                    .user_events
                    .publish_for_user(UserEventScope::Favorites, &user.id.to_string());
                Ok(StatusCode::NO_CONTENT)
            }
            Err(crate::application::virtual_catalog::VirtualFavoriteError::NotFound) => Err(
                ApiError::not_found(&headers, "未入库求片功能未开启或条目不存在"),
            ),
            Err(crate::application::virtual_catalog::VirtualFavoriteError::Forbidden(msg)) => {
                Err(ApiError::new(
                    &headers,
                    StatusCode::FORBIDDEN,
                    lux::ApiErrorCode::PermissionDenied,
                    &msg,
                ))
            }
            Err(crate::application::virtual_catalog::VirtualFavoriteError::TooManyRequests(
                msg,
            )) => Err(ApiError::new(
                &headers,
                StatusCode::TOO_MANY_REQUESTS,
                lux::ApiErrorCode::RateLimited,
                &msg,
            )),
            Err(crate::application::virtual_catalog::VirtualFavoriteError::Unavailable) => {
                Err(ApiError::service_unavailable(&headers, "服务暂时不可用"))
            }
        };
    }
    apply_user_item_flag(
        &state,
        principal,
        &item_id,
        UserItemFlag::Favorite(request.favorite),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(in super::super) async fn lux_set_played(
    WebCsrfUser(user): WebCsrfUser,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxPlayedRequest>,
) -> ApiResult<StatusCode> {
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    apply_user_item_flag(
        &state,
        AccessPrincipal::new(user.id, user.is_admin),
        &item_id,
        UserItemFlag::Played(request.played),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(in super::super) async fn lux_remove_continue_watching(
    WebCsrfUser(user): WebCsrfUser,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return Ok(StatusCode::NO_CONTENT);
    }
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    state
        .catalog()
        .set_resume_hidden(principal, &item_id, true)
        .await
        .map_err(|error| match error {
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::NOT_FOUND,
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    state.home().invalidate_user(&user_id);
    state.user_events.publish_home_coalesced_for(&user_id).await;
    Ok(StatusCode::NO_CONTENT)
}
