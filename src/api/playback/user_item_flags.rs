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
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxFavoriteRequest>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    match apply_user_item_flag(
        &state,
        AccessPrincipal::new(user.id, user.is_admin),
        &item_id,
        UserItemFlag::Favorite(request.favorite),
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(status) => status.into_response(),
    }
}

pub(in super::super) async fn lux_set_played(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxPlayedRequest>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    match apply_user_item_flag(
        &state,
        AccessPrincipal::new(user.id, user.is_admin),
        &item_id,
        UserItemFlag::Played(request.played),
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(status) => status.into_response(),
    }
}

pub(in super::super) async fn lux_remove_continue_watching(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    match state
        .catalog()
        .set_resume_hidden(principal, &item_id, true)
        .await
    {
        Ok(_) => {
            state.home().invalidate_user(&user_id);
            state.user_events.publish_home_coalesced_for(&user_id).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
