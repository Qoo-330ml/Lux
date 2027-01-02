use super::*;

pub(in super::super) async fn emby_ping(
    _headers: HeaderMap,
    Query(_query): Query<EmbyTokenQuery>,
) -> Response {
    StatusCode::OK.into_response()
}

pub(in super::super) async fn emby_public_users(State(state): State<ReadyAppState>) -> Json<Value> {
    let (server_name, users) = tokio::join!(current_emby_server_name(&state), async {
        state.emby_auth().public_users().await.unwrap_or_default()
    });
    let snapshots = emby_user_access_snapshots(&state, &users).await;
    Json(Value::Array(
        users
            .iter()
            .map(|user| {
                emby_user_json(
                    user,
                    &state.server_id,
                    &server_name,
                    emby_user_configuration_json(&[]),
                    snapshots.get(&user.id.to_string()),
                )
            })
            .collect(),
    ))
}

/// Fixed `GET /Users/Public` response for the setup and not-ready compatibility trees, where no
/// users (or services) exist.
pub(in super::super) async fn emby_empty_public_users() -> Json<Value> {
    Json(json!([]))
}

pub(in super::super) async fn emby_users(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let auth = state.emby_auth();
    let users = match auth.public_users().await {
        Ok(users) => users,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let (server_name, snapshots) = tokio::join!(
        current_emby_server_name(&state),
        emby_user_access_snapshots(&state, &users),
    );
    Json(Value::Array(
        users
            .iter()
            .map(|user| {
                emby_user_json(
                    user,
                    &state.server_id,
                    &server_name,
                    emby_user_configuration_json(&[]),
                    snapshots.get(&user.id.to_string()),
                )
            })
            .collect(),
    ))
    .into_response()
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyUsersQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(
        rename = "IsHidden",
        alias = "isHidden",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(super) is_hidden: Option<bool>,
    #[serde(
        rename = "IsDisabled",
        alias = "isDisabled",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(super) is_disabled: Option<bool>,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(super) start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(super) limit: Option<i64>,
    #[serde(
        rename = "NameStartsWithOrGreater",
        alias = "nameStartsWithOrGreater",
        default
    )]
    pub(super) name_starts_with_or_greater: Option<String>,
    #[serde(rename = "SortOrder", alias = "sortOrder", default)]
    pub(super) sort_order: Option<String>,
}

pub(in super::super) async fn emby_query_users(
    headers: HeaderMap,
    Query(query): Query<EmbyUsersQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let acting_principal =
        match require_emby_principal_with_query(&headers, &state, &query.auth).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !acting_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (offset, limit) = match emby_users_page_params(&query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let descending = match query
        .sort_order
        .as_deref()
        .unwrap_or("Ascending")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "ascending" => false,
        "descending" => true,
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let name_starts_with_or_greater = query
        .name_starts_with_or_greater
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    if query.is_hidden == Some(true) {
        return Json(json!({
            "Items": [],
            "TotalRecordCount": 0
        }))
        .into_response();
    }
    let auth = state.emby_auth();
    let (users, total_count) = match auth
        .query_users(
            query.is_disabled,
            name_starts_with_or_greater.as_deref(),
            descending,
            offset,
            limit,
        )
        .await
    {
        Ok(result) => result,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if users.is_empty() {
        return Json(json!({
            "Items": [],
            "TotalRecordCount": total_count,
        }))
        .into_response();
    }
    let user_ids = users
        .iter()
        .map(|user| user.id.to_string())
        .collect::<Vec<_>>();
    // Reading the order and the Emby configuration per user made this listing cost a handful of
    // queries per page entry. Resolve both for the whole page instead.
    let access_requests = users
        .iter()
        .zip(&user_ids)
        .map(|(user, user_id)| (user_id.clone(), user.is_admin))
        .collect::<Vec<_>>();
    let database = state.database();
    let access = state.access();
    let (
        server_name,
        snapshots,
        accessible_libraries,
        stored_configurations,
        force_admin_library_order,
    ) = tokio::join!(
        current_emby_server_name(&state),
        emby_user_access_snapshots(&state, &users),
        async {
            access
                .accessible_library_ids_for_users(&access_requests)
                .await
                .unwrap_or_default()
        },
        async {
            database
                .list_user_emby_configurations(&user_ids)
                .await
                .unwrap_or_default()
        },
        async { database.force_admin_library_order().await.unwrap_or(false) },
    );
    let order_requests = {
        // Users sharing identical effective library access and content restrictions observe the
        // exact same global collection count, so deduplicate across the page.
        let mut collection_counts = HashMap::<GlobalCollectionVisibilityKey<'_>, i64>::new();
        let mut order_requests = Vec::with_capacity(users.len());
        for (user, user_id) in users.iter().zip(&user_ids) {
            let snapshot = snapshots.get(user_id);
            let effective_restrictions = (!user.is_admin)
                .then(|| snapshot.and_then(|snapshot| snapshot.restrictions.as_ref()))
                .flatten();
            let accessible = accessible_libraries
                .get(user_id)
                .cloned()
                .unwrap_or_default();
            let visibility_key =
                global_collection_visibility_key(user_id, snapshot, effective_restrictions);
            let order_scope =
                if let Some(&collection_count) = collection_counts.get(&visibility_key) {
                    let mut order_scope = accessible;
                    if collection_count > 0 {
                        order_scope.push(crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned());
                    }
                    order_scope
                } else {
                    let principal = AccessPrincipal::new(user.id, user.is_admin);
                    let Ok((order_scope, collection_count)) =
                        super::emby_catalog::emby_library_order_scope_with_access(
                            &state,
                            principal,
                            accessible,
                            effective_restrictions,
                        )
                        .await
                    else {
                        continue;
                    };
                    collection_counts.insert(visibility_key, collection_count);
                    order_scope
                };
            order_requests.push((user_id.clone(), user.is_admin, order_scope));
        }
        order_requests
    };
    let ordered_views = {
        let libraries = state.libraries();
        libraries
            .saved_library_orders_for_users(&order_requests)
            .await
            .unwrap_or_default()
    };
    let mut items = Vec::with_capacity(users.len());
    for (user, user_id) in users.into_iter().zip(user_ids) {
        let views = ordered_views
            .get(&user_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|library_id| emby_public_id(&library_id))
            .collect::<Vec<_>>();
        let configuration = emby_user_configuration_from_stored(
            stored_configurations.get(&user_id).map(String::as_str),
            &user,
            &views,
            force_admin_library_order,
        );
        items.push(emby_user_json(
            &user,
            &state.server_id,
            &server_name,
            configuration,
            snapshots.get(&user_id),
        ));
    }
    Json(json!({
        "Items": items,
        "TotalRecordCount": total_count,
    }))
    .into_response()
}

#[derive(Eq, Hash, PartialEq)]
enum GlobalCollectionAccessScope<'a> {
    AllLibraries,
    SelectedLibraries(&'a [String]),
    User(&'a str),
}

#[derive(Eq, Hash, PartialEq)]
struct ContentRestrictionKey<'a> {
    rating_system: &'a str,
    maximum_rating: Option<&'a str>,
    allow_unrated: bool,
    allowed_tags: &'a [String],
    blocked_tags: &'a [String],
}

#[derive(Eq, Hash, PartialEq)]
struct GlobalCollectionVisibilityKey<'a> {
    access_scope: GlobalCollectionAccessScope<'a>,
    restrictions: Option<ContentRestrictionKey<'a>>,
}

fn global_collection_visibility_key<'a>(
    user_id: &'a str,
    snapshot: Option<&'a crate::storage::UserAccessSnapshot>,
    effective_restrictions: Option<&'a crate::storage::UserContentRestrictions>,
) -> GlobalCollectionVisibilityKey<'a> {
    let access_scope = match snapshot {
        Some(snapshot) if snapshot.library_access_mode == "ALL" => {
            GlobalCollectionAccessScope::AllLibraries
        }
        Some(snapshot) if snapshot.library_access_mode == "SELECTED" => {
            GlobalCollectionAccessScope::SelectedLibraries(&snapshot.library_ids)
        }
        _ => GlobalCollectionAccessScope::User(user_id),
    };
    let restrictions = effective_restrictions.map(|restrictions| ContentRestrictionKey {
        rating_system: restrictions.rating_system.as_str(),
        maximum_rating: restrictions.maximum_rating.as_deref(),
        allow_unrated: restrictions.allow_unrated,
        allowed_tags: restrictions.allowed_tags.as_slice(),
        blocked_tags: restrictions.blocked_tags.as_slice(),
    });
    GlobalCollectionVisibilityKey {
        access_scope,
        restrictions,
    }
}

pub(super) fn emby_users_page_params(query: &EmbyUsersQuery) -> Result<(i64, i64), StatusCode> {
    let offset = query.start_index.unwrap_or(0);
    let limit = match query.limit {
        Some(value) if value > 0 => value,
        _ => 50,
    };
    if offset < 0 || !(1..=100).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((offset, limit))
}

pub(in super::super) async fn emby_user(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let principal = match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let _access_principal =
        match emby_access_principal_for_target(&state, &principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let auth = state.emby_auth();
    let user = match auth.user_by_id(&user_id).await {
        Ok(Some(user)) if !user.is_disabled => user,
        Ok(Some(_) | None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    Json(emby_user_response_json(&state, &user).await).into_response()
}

/// GET /Users/Me: the authenticated user, in exactly the shape `GET /Users/{Id}` returns.
///
/// Emby clients (and Yamby) resolve the signed-in account through this alias instead of caching
/// the user id from the login response. Disabled accounts are rejected during token resolution
/// (401), so the disabled check below is only a defensive fallback.
pub(in super::super) async fn emby_current_user(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_emby_user(&headers, &state, query.api_key.as_deref()).await {
        Ok(user) => user,
        Err(status) => return status.into_response(),
    };
    if user.is_disabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(emby_user_response_json(&state, &user).await).into_response()
}

/// Builds the Emby user DTO shared by `/Users/{Id}` and `/Users/Me`.
pub(super) async fn emby_user_response_json(state: &ReadyAppState, user: &UserRecord) -> Value {
    let user_id = user.id.to_string();
    let database = state.database();
    let (server_name, ordered_views, stored_configuration, force_admin_library_order, snapshots) = tokio::join!(
        current_emby_server_name(state),
        emby_ordered_views(state, user),
        async {
            database
                .find_user_emby_configuration(&user_id)
                .await
                .ok()
                .flatten()
        },
        async {
            if user.is_admin {
                false
            } else {
                database.force_admin_library_order().await.unwrap_or(false)
            }
        },
        emby_user_access_snapshots(state, std::slice::from_ref(user)),
    );
    let configuration = emby_user_configuration_from_stored(
        stored_configuration.as_deref(),
        user,
        &ordered_views,
        force_admin_library_order,
    );
    emby_user_json(
        user,
        &state.server_id,
        &server_name,
        configuration,
        snapshots.get(&user_id),
    )
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyCollectionMutationQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(rename = "Name", alias = "name", default)]
    pub(in super::super) name: Option<String>,
    #[serde(rename = "Ids", alias = "ids", default)]
    pub(in super::super) ids: Option<String>,
}

pub(super) fn parse_emby_collection_item_ids(ids: Option<&str>) -> Result<Vec<String>, StatusCode> {
    let ids = ids
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(emby_internal_id)
        .collect::<Vec<_>>();
    if ids.len() > 1_000 {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(ids)
}

pub(in super::super) async fn emby_create_collection(
    headers: HeaderMap,
    Query(query): Query<EmbyCollectionMutationQuery>,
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
    let Some(name) = query
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if name.chars().count() > 256 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let ids = match parse_emby_collection_item_ids(query.ids.as_deref()) {
        Ok(ids) => ids,
        Err(status) => return status.into_response(),
    };
    let collections = state.collections();
    match collections.create_emby_collection(name, &ids).await {
        Ok(Some(collection)) => Json(json!({
            "Id": emby_public_id(&collection.collection_item_id),
            "Name": collection.title,
            "Type": "BoxSet",
            "IsFolder": true,
            "CollectionType": "movies"
        }))
        .into_response(),
        Ok(None) => StatusCode::BAD_REQUEST.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_add_collection_items(
    headers: HeaderMap,
    Path(collection_id): Path<String>,
    Query(query): Query<EmbyCollectionMutationQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_mutate_collection_items(&headers, &collection_id, query, &state, true).await
}

pub(in super::super) async fn emby_remove_collection_items(
    headers: HeaderMap,
    Path(collection_id): Path<String>,
    Query(query): Query<EmbyCollectionMutationQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_mutate_collection_items(&headers, &collection_id, query, &state, false).await
}

pub(super) async fn emby_mutate_collection_items(
    headers: &HeaderMap,
    collection_id: &str,
    query: EmbyCollectionMutationQuery,
    state: &ReadyAppState,
    add: bool,
) -> Response {
    let principal =
        match require_emby_principal(headers, state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let ids = match parse_emby_collection_item_ids(query.ids.as_deref()) {
        Ok(ids) => ids,
        Err(status) => return status.into_response(),
    };
    let collections = state.collections();
    let collection_id = emby_internal_id(collection_id);
    let result = if add {
        collections
            .add_emby_collection_items(&collection_id, &ids)
            .await
    } else {
        collections
            .remove_emby_collection_items(&collection_id, &ids)
            .await
    };
    match result {
        Ok(Some(_)) => StatusCode::NO_CONTENT.into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(in super::super) struct EmbyCreateUserRequest {
    pub(super) name: Option<String>,
    pub(super) copy_from_user_id: Option<String>,
    pub(super) user_copy_options: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyCreateUserQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "Name", alias = "name", default)]
    pub(super) name: Option<String>,
}

pub(in super::super) async fn emby_create_user(
    headers: HeaderMap,
    Query(query): Query<EmbyCreateUserQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_create_user_request(&headers, &body, query.name.as_deref()) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    let acting_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !acting_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(name) = request
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let database = state.database();
    let users = state.user_store();
    let source = if let Some(source_id) = request.copy_from_user_id.as_deref() {
        if source_id.parse::<UserId>().is_err() {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let auth = state.emby_auth();
        match auth.user_by_id(source_id).await {
            Ok(Some(source)) => Some(source),
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else {
        None
    };
    let copy_policy = source.is_some()
        && request
            .user_copy_options
            .as_deref()
            .is_some_and(|options| has_emby_copy_option(options, "UserPolicy"));
    let copy_configuration = source.is_some()
        && request
            .user_copy_options
            .as_deref()
            .is_some_and(|options| has_emby_copy_option(options, "UserConfiguration"));
    let mut default_permissions =
        match crate::application::settings::read_new_user_permissions(database).await {
            Ok(permissions) => permissions,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    let is_admin = copy_policy && source.as_ref().is_some_and(|user| user.is_admin);
    if is_admin {
        default_permissions.library_access_mode = "ALL".to_owned();
        default_permissions.library_ids.clear();
    }
    let mut created = match users
        .create_user_without_password_with_permission_snapshot(
            name,
            name,
            is_admin,
            default_permissions.stored_snapshot(),
        )
        .await
    {
        Ok(user) => user,
        Err(UserStoreError::InvalidUsername) => return StatusCode::BAD_REQUEST.into_response(),
        Err(UserStoreError::Storage(error)) if error.is_unique_violation() => {
            return StatusCode::CONFLICT.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if copy_policy {
        let Some(source) = source.as_ref() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        created = match users
            .update_user(
                &created.id.to_string(),
                UserUpdate {
                    is_admin: Some(source.is_admin),
                    can_manage_server: Some(source.can_manage_server),
                    is_disabled: Some(source.is_disabled),
                    can_remote_access: Some(source.can_remote_access),
                    can_download: Some(source.can_download),
                    ..UserUpdate::default()
                },
            )
            .await
        {
            Ok(Some(user)) => user,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(UserStoreError::LastManager) => return StatusCode::CONFLICT.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    }
    if copy_configuration {
        let Some(source) = source.as_ref() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let source_id = source.id.to_string();
        let target_id = created.id.to_string();
        if let Err(error) = database
            .copy_user_library_settings(&source_id, &target_id)
            .await
        {
            tracing::error!(error = %error, "failed to copy emby user library settings");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        if let Ok(Some(configuration)) = database.find_user_emby_configuration(&source_id).await
            && let Err(error) = database
                .set_user_emby_configuration(&target_id, &configuration)
                .await
        {
            tracing::error!(error = %error, "failed to copy emby user configuration");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        created = match users.find_by_id(&target_id).await {
            Ok(Some(user)) => user,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    }
    Json(emby_user_response_json(&state, &created).await).into_response()
}

pub(in super::super) async fn emby_delete_user(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if user_id.parse::<UserId>().is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let acting_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !acting_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let users = state.user_store();
    match users.soft_delete_user(&user_id).await {
        Ok(Some(hls_session_ids)) => {
            {
                let web_playback = state.web_playback();
                web_playback
                    .stop_server_hls_sessions(&hls_session_ids)
                    .await;
            }
            crate::application::hexgate_bridges::sync_lux_user_soft_deleted_to_hexgate(
                state.hexgate(),
                &user_id,
            )
            .await;
            StatusCode::OK.into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(UserStoreError::LastManager) => StatusCode::CONFLICT.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(in super::super) struct EmbyUserUpdateRequest {
    pub(super) id: Option<String>,
    pub(super) name: Option<String>,
    pub(super) configuration: Option<Value>,
    pub(super) policy: Option<EmbyUserPolicyRequest>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(in super::super) struct EmbyUserPolicyRequest {
    pub(super) is_administrator: Option<bool>,
    pub(super) is_disabled: Option<bool>,
    pub(super) enable_remote_access: Option<bool>,
    pub(super) enable_content_downloading: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(in super::super) struct EmbyUpdateUserPasswordRequest {
    pub(super) id: Option<String>,
    pub(super) current_pw: Option<String>,
    pub(super) new_pw: Option<String>,
    pub(super) reset_password: Option<bool>,
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyUserImageQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(
        rename = "Index",
        alias = "index",
        default,
        deserialize_with = "deserialize_optional_i32"
    )]
    pub(super) index: Option<i32>,
}

pub(super) fn emby_request_content_type(headers: &HeaderMap) -> &str {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .unwrap_or_default()
}

pub(super) fn parse_emby_xml_fields(body: &[u8]) -> Result<HashMap<String, String>, StatusCode> {
    let mut reader = Reader::from_reader(body);
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    let mut stack = Vec::new();
    let mut fields = HashMap::new();

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(element)) => {
                stack.push(xml_element_name(element.name().as_ref())?);
            }
            Ok(Event::Empty(element)) => {
                fields.insert(xml_element_name(element.name().as_ref())?, String::new());
            }
            Ok(Event::Text(text)) => {
                if let Some(field) = stack.last() {
                    let decoded = text.decode().map_err(|_| StatusCode::BAD_REQUEST)?;
                    let value = unescape(decoded.as_ref())
                        .map_err(|_| StatusCode::BAD_REQUEST)?
                        .into_owned();
                    fields.insert(field.clone(), value);
                }
            }
            Ok(Event::CData(text)) => {
                if let Some(field) = stack.last() {
                    let value = text
                        .decode()
                        .map_err(|_| StatusCode::BAD_REQUEST)?
                        .into_owned();
                    fields.insert(field.clone(), value);
                }
            }
            Ok(Event::End(_)) => {
                if stack.pop().is_none() {
                    return Err(StatusCode::BAD_REQUEST);
                }
            }
            Ok(Event::Eof) => break,
            Ok(
                Event::Decl(_)
                | Event::Comment(_)
                | Event::PI(_)
                | Event::DocType(_)
                | Event::GeneralRef(_),
            ) => {}
            Err(_) => return Err(StatusCode::BAD_REQUEST),
        }
        buffer.clear();
    }

    if stack.is_empty() {
        Ok(fields)
    } else {
        Err(StatusCode::BAD_REQUEST)
    }
}

pub(super) fn xml_element_name(name: &[u8]) -> Result<String, StatusCode> {
    let name = std::str::from_utf8(name).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(name.rsplit(':').next().unwrap_or(name).to_owned())
}

pub(super) fn xml_optional_bool(
    fields: &HashMap<String, String>,
    name: &str,
) -> Result<Option<bool>, StatusCode> {
    let Some(value) = fields.get(name) else {
        return Ok(None);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(Some(true)),
        "false" | "0" => Ok(Some(false)),
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

pub(super) fn parse_emby_user_update_request(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<EmbyUserUpdateRequest, StatusCode> {
    match emby_request_content_type(headers) {
        "application/json" => serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST),
        "application/xml" | "text/xml" => {
            let fields = parse_emby_xml_fields(body)?;
            Ok(EmbyUserUpdateRequest {
                id: fields.get("Id").cloned(),
                name: fields.get("Name").cloned(),
                configuration: None,
                policy: None,
            })
        }
        _ => Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
}

pub(super) fn parse_emby_create_user_request(
    headers: &HeaderMap,
    body: &[u8],
    query_name: Option<&str>,
) -> Result<EmbyCreateUserRequest, StatusCode> {
    if body.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(EmbyCreateUserRequest {
            name: query_name.map(str::to_owned),
            ..EmbyCreateUserRequest::default()
        });
    }
    match emby_request_content_type(headers) {
        "application/json" => serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST),
        "application/xml" | "text/xml" => {
            let fields = parse_emby_xml_fields(body)?;
            let user_copy_options = fields.get("UserCopyOptions").map(|value| {
                value
                    .split([',', ';'])
                    .map(str::trim)
                    .filter(|option| !option.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            });
            Ok(EmbyCreateUserRequest {
                name: fields.get("Name").cloned(),
                copy_from_user_id: fields.get("CopyFromUserId").cloned(),
                user_copy_options,
            })
        }
        _ => Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
}

pub(super) fn has_emby_copy_option(options: &[String], requested: &str) -> bool {
    options
        .iter()
        .any(|option| option.trim().eq_ignore_ascii_case(requested))
}

pub(super) fn parse_emby_user_policy_request(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<EmbyUserPolicyRequest, StatusCode> {
    match emby_request_content_type(headers) {
        "application/json" => serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST),
        "application/xml" | "text/xml" => {
            let fields = parse_emby_xml_fields(body)?;
            Ok(EmbyUserPolicyRequest {
                is_administrator: xml_optional_bool(&fields, "IsAdministrator")?,
                is_disabled: xml_optional_bool(&fields, "IsDisabled")?,
                enable_remote_access: xml_optional_bool(&fields, "EnableRemoteAccess")?,
                enable_content_downloading: xml_optional_bool(&fields, "EnableContentDownloading")?,
            })
        }
        _ => Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
}

pub(super) fn parse_emby_password_request(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<EmbyUpdateUserPasswordRequest, StatusCode> {
    match emby_request_content_type(headers) {
        "application/json" => serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST),
        "application/xml" | "text/xml" => {
            let fields = parse_emby_xml_fields(body)?;
            Ok(EmbyUpdateUserPasswordRequest {
                id: fields.get("Id").cloned(),
                current_pw: fields.get("CurrentPw").cloned(),
                new_pw: fields.get("NewPw").cloned(),
                reset_password: xml_optional_bool(&fields, "ResetPassword")?,
            })
        }
        _ => Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
}

pub(super) fn check_emby_target_id(body_id: Option<&str>, path_id: &str) -> Result<(), StatusCode> {
    if body_id.is_some_and(|body_id| body_id != path_id) || path_id.parse::<UserId>().is_err() {
        Err(StatusCode::BAD_REQUEST)
    } else {
        Ok(())
    }
}

pub(super) fn check_emby_image_index(index: Option<i32>) -> Result<(), StatusCode> {
    match index {
        None | Some(0) => Ok(()),
        Some(index) if index < 0 => Err(StatusCode::BAD_REQUEST),
        Some(_) => Err(StatusCode::NOT_FOUND),
    }
}

pub(super) fn check_primary_user_image(image_type: &str) -> Result<(), StatusCode> {
    if image_type.eq_ignore_ascii_case("Primary") {
        Ok(())
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

pub(in super::super) async fn emby_update_user(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_user_update_request(&headers, &body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    if let Err(status) = check_emby_target_id(request.id.as_deref(), &user_id) {
        return status.into_response();
    }
    let acting_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !acting_principal.can_manage_server()
        && acting_principal
            .user_id()
            .is_none_or(|id| id.to_string() != user_id)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if request.policy.is_some() && !acting_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let database = state.database();
    let users = state.user_store();
    if request
        .name
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if request
        .configuration
        .as_ref()
        .is_some_and(|configuration| !configuration.is_object())
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let policy = request.policy.as_ref();
    match users
        .update_user_with_hls_session_ids(
            &user_id,
            UserUpdate {
                display_name: request.name.as_deref(),
                is_admin: policy.and_then(|policy| policy.is_administrator),
                can_manage_server: policy.and_then(|policy| policy.is_administrator),
                is_disabled: policy.and_then(|policy| policy.is_disabled),
                can_remote_access: policy.and_then(|policy| policy.enable_remote_access),
                can_download: policy.and_then(|policy| policy.enable_content_downloading),
                ..UserUpdate::default()
            },
        )
        .await
    {
        Ok(Some((user, hls_session_ids))) => {
            {
                let web_playback = state.web_playback();
                web_playback
                    .stop_server_hls_sessions(&hls_session_ids)
                    .await;
            }
            if let Some(incoming) = request.configuration {
                let ordered_views = emby_ordered_views(&state, &user).await;
                let mut configuration =
                    emby_user_configuration(&state, &user, &ordered_views).await;
                merge_emby_json_object(&mut configuration, incoming);
                let Ok(serialized) = serde_json::to_string(&configuration) else {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                };
                if let Err(error) = database
                    .set_user_emby_configuration(&user_id, &serialized)
                    .await
                {
                    tracing::error!(error = %error, "failed to persist emby user configuration");
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
            }
            StatusCode::OK.into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(UserStoreError::LastManager) => StatusCode::CONFLICT.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) fn parse_emby_json_object_body(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Value, StatusCode> {
    let content_type = emby_request_content_type(headers);
    if !content_type.is_empty()
        && !content_type.eq_ignore_ascii_case("application/json")
        && !content_type.eq_ignore_ascii_case("text/plain")
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !value.is_object() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(value)
}

const MAX_EMBY_USER_CONFIGURATION_BYTES: usize = 64 * 1024;

pub(in super::super) async fn emby_update_user_configuration(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    if let Err(status) = check_emby_target_id(None, &user_id) {
        return status.into_response();
    }
    let acting_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !acting_principal.can_manage_server()
        && acting_principal
            .user_id()
            .is_none_or(|id| id.to_string() != user_id)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let incoming = match parse_emby_json_object_body(&headers, &body) {
        Ok(value) => value,
        Err(status) => return status.into_response(),
    };
    let user = match state.emby_auth().user_by_id(&user_id).await {
        Ok(Some(user)) => user,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let ordered_views = emby_ordered_views(&state, &user).await;
    let mut configuration = emby_user_configuration(&state, &user, &ordered_views).await;
    merge_emby_json_object(&mut configuration, incoming);
    normalize_emby_ordered_views(&mut configuration);
    let Ok(serialized) = serde_json::to_string(&configuration) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if serialized.len() > MAX_EMBY_USER_CONFIGURATION_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    if let Err(error) = state
        .user_store()
        .set_emby_configuration(&user_id, &serialized)
        .await
    {
        tracing::error!(error = %error, "failed to persist emby user configuration");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(in super::super) async fn emby_update_user_policy(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_user_policy_request(&headers, &body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    if let Err(status) = check_emby_target_id(None, &user_id) {
        return status.into_response();
    }
    let acting_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !acting_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let users = state.user_store();
    match users
        .update_user_with_hls_session_ids(
            &user_id,
            UserUpdate {
                is_admin: request.is_administrator,
                can_manage_server: request.is_administrator,
                is_disabled: request.is_disabled,
                can_remote_access: request.enable_remote_access,
                can_download: request.enable_content_downloading,
                ..UserUpdate::default()
            },
        )
        .await
    {
        Ok(Some((_, hls_session_ids))) => {
            {
                let web_playback = state.web_playback();
                web_playback
                    .stop_server_hls_sessions(&hls_session_ids)
                    .await;
            }
            StatusCode::OK.into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(UserStoreError::LastManager) => StatusCode::CONFLICT.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_update_user_password(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let request = match parse_emby_password_request(&headers, &body) {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    if let Err(status) = check_emby_target_id(request.id.as_deref(), &user_id) {
        return status.into_response();
    }
    let acting_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !acting_principal.can_manage_server()
        && acting_principal
            .user_id()
            .is_none_or(|id| id.to_string() != user_id)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(new_password) = request.new_pw.as_deref() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if new_password.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let users = state.user_store();
    let require_current_password = !acting_principal.can_manage_server()
        && acting_principal.user().is_none_or(|user| user.has_password);
    if require_current_password {
        let Some(acting_user) = acting_principal.user() else {
            return StatusCode::FORBIDDEN.into_response();
        };
        let Some(current_password) = request
            .current_pw
            .as_deref()
            .filter(|password| !password.is_empty())
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        match users
            .authenticate(&acting_user.username_normalized, current_password)
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => return StatusCode::FORBIDDEN.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else if let Some(current_password) = request.current_pw.as_deref() {
        let Some(acting_user) = acting_principal.user() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        match users
            .authenticate(&acting_user.username_normalized, current_password)
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => return StatusCode::FORBIDDEN.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    let _ = request.reset_password;
    match users
        .update_user(
            &user_id,
            UserUpdate {
                password: Some(new_password),
                ..UserUpdate::default()
            },
        )
        .await
    {
        Ok(Some(_)) => StatusCode::OK.into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(UserStoreError::LastManager) => StatusCode::CONFLICT.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn emby_user_avatar_response(
    headers: &HeaderMap,
    image_type: &str,
    user_id: &str,
    index: Option<i32>,
    state: &ReadyAppState,
    head_only: bool,
) -> Response {
    if let Err(status) = check_primary_user_image(image_type)
        .and_then(|_| check_emby_target_id(None, user_id))
        .and_then(|_| check_emby_image_index(index))
    {
        return status.into_response();
    }
    let avatars = state.user_avatars();
    let Some(target_user_id) = user_id.parse::<UserId>().ok() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // HEAD and conditional GET inspect metadata only (stat + cached format/ETag) so 304 and HEAD
    // responses never read the avatar body into memory.
    if head_only || headers.contains_key("if-none-match") {
        match avatars.inspect(target_user_id).await {
            Ok(Some(metadata)) => {
                if if_none_match_matches(headers, &metadata.etag) {
                    return Response::builder()
                        .status(StatusCode::NOT_MODIFIED)
                        .header("ETag", &metadata.etag)
                        .header(CACHE_CONTROL, "private, no-cache")
                        .body(Body::empty())
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
                if head_only {
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, metadata.content_type)
                        .header(CACHE_CONTROL, "private, no-cache")
                        .header("ETag", &metadata.etag)
                        .header("Content-Length", metadata.content_length.to_string())
                        .body(Body::empty())
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
            }
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    match avatars.open_stream(target_user_id).await {
        Ok(Some(avatar)) => {
            if if_none_match_matches(headers, &avatar.etag) {
                return Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header("ETag", &avatar.etag)
                    .header(CACHE_CONTROL, "private, no-cache")
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, avatar.content_type)
                .header(CACHE_CONTROL, "private, no-cache")
                .header("ETag", &avatar.etag)
                .header("Content-Length", avatar.content_length.to_string())
                .body(crate::api::buffered_reader_body(
                    avatar.file,
                    avatar.content_length,
                    crate::api::ASSET_STREAM_BUFFER_BYTES,
                ))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_user_avatar(
    headers: HeaderMap,
    Path((user_id, image_type)): Path<(String, String)>,
    Query(query): Query<EmbyUserImageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    // Avatars are user data: require a valid Emby credential before serving them.
    if let Err(status) =
        require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await
    {
        return status.into_response();
    }
    emby_user_avatar_response(&headers, &image_type, &user_id, query.index, &state, false).await
}

pub(in super::super) async fn emby_user_avatar_head(
    headers: HeaderMap,
    Path((user_id, image_type)): Path<(String, String)>,
    Query(query): Query<EmbyUserImageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) =
        require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await
    {
        return status.into_response();
    }
    emby_user_avatar_response(&headers, &image_type, &user_id, query.index, &state, true).await
}

pub(super) async fn update_emby_user_avatar(
    headers: HeaderMap,
    user_id: String,
    image_type: String,
    query: EmbyUserImageQuery,
    state: ReadyAppState,
    body: Bytes,
    index: Option<i32>,
) -> Response {
    if let Err(status) = check_primary_user_image(&image_type)
        .and_then(|_| check_emby_target_id(None, &user_id))
        .and_then(|_| check_emby_image_index(index))
    {
        return status.into_response();
    }
    let principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !principal.can_manage_server()
        && principal
            .user_id()
            .is_none_or(|id| id.to_string() != user_id)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let avatars = state.user_avatars();
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match avatars
        .store(
            match user_id.parse::<UserId>() {
                Ok(user_id) => user_id,
                Err(_) => return StatusCode::BAD_REQUEST.into_response(),
            },
            content_type,
            &body,
        )
        .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(UserAvatarError::UnsupportedContentType | UserAvatarError::InvalidContent) => {
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(UserAvatarError::TooLarge { .. }) => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(UserAvatarError::InvalidPath(_) | UserAvatarError::Io { .. }) => {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

pub(in super::super) async fn emby_update_user_avatar(
    headers: HeaderMap,
    Path((user_id, image_type)): Path<(String, String)>,
    Query(query): Query<EmbyUserImageQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let index = query.index;
    update_emby_user_avatar(headers, user_id, image_type, query, state, body, index).await
}

pub(in super::super) async fn emby_user_avatar_at_index(
    headers: HeaderMap,
    Path((user_id, image_type, image_index)): Path<(String, String, i32)>,
    Query(query): Query<EmbyUserImageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) =
        require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await
    {
        return status.into_response();
    }
    emby_user_avatar_response(
        &headers,
        &image_type,
        &user_id,
        Some(image_index),
        &state,
        false,
    )
    .await
}

pub(in super::super) async fn emby_user_avatar_at_index_head(
    headers: HeaderMap,
    Path((user_id, image_type, image_index)): Path<(String, String, i32)>,
    Query(query): Query<EmbyUserImageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) =
        require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await
    {
        return status.into_response();
    }
    emby_user_avatar_response(
        &headers,
        &image_type,
        &user_id,
        Some(image_index),
        &state,
        true,
    )
    .await
}

pub(in super::super) async fn emby_update_user_avatar_at_index(
    headers: HeaderMap,
    Path((user_id, image_type, image_index)): Path<(String, String, i32)>,
    Query(query): Query<EmbyUserImageQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    update_emby_user_avatar(
        headers,
        user_id,
        image_type,
        query,
        state,
        body,
        Some(image_index),
    )
    .await
}

pub(in super::super) async fn emby_delete_user_avatar_at_index(
    headers: HeaderMap,
    Path((user_id, image_type, image_index)): Path<(String, String, i32)>,
    Query(query): Query<EmbyUserImageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    delete_emby_user_avatar(
        headers,
        user_id,
        image_type,
        query,
        state,
        Some(image_index),
    )
    .await
}

pub(super) async fn delete_emby_user_avatar(
    headers: HeaderMap,
    user_id: String,
    image_type: String,
    query: EmbyUserImageQuery,
    state: ReadyAppState,
    index: Option<i32>,
) -> Response {
    if let Err(status) = check_primary_user_image(&image_type)
        .and_then(|_| check_emby_target_id(None, &user_id))
        .and_then(|_| check_emby_image_index(index))
    {
        return status.into_response();
    }
    let principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !principal.can_manage_server()
        && principal
            .user_id()
            .is_none_or(|id| id.to_string() != user_id)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let avatars = state.user_avatars();
    let Some(target_user_id) = user_id.parse::<UserId>().ok() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match avatars.remove(target_user_id).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_delete_user_avatar(
    headers: HeaderMap,
    Path((user_id, image_type)): Path<(String, String)>,
    Query(query): Query<EmbyUserImageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let index = query.index;
    delete_emby_user_avatar(headers, user_id, image_type, query, state, index).await
}

pub(in super::super) async fn emby_ordered_views(
    state: &ReadyAppState,
    user: &UserRecord,
) -> Vec<String> {
    let libraries = state.libraries();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let Ok((order_scope, _)) =
        super::emby_catalog::emby_library_order_scope(state, principal).await
    else {
        return Vec::new();
    };
    libraries
        .saved_library_order_for_user(&user.id.to_string(), user.is_admin, &order_scope)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|library_id| emby_public_id(&library_id))
        .collect()
}

#[derive(Deserialize)]
pub(in super::super) struct EmbyAuthenticateRequest {
    #[serde(rename = "Username")]
    pub(super) username: String,
    #[serde(rename = "Pw")]
    pub(super) password: String,
}

#[derive(Deserialize)]
pub(in super::super) struct EmbyAuthenticateUserRequest {
    #[serde(rename = "Pw")]
    pub(super) password: String,
}

#[cfg(test)]
mod avatar_streaming_tests {
    use super::*;

    #[tokio::test]
    async fn emby_user_avatar_supports_head_strong_etag_304_and_streaming_get()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = crate::storage::Database::connect(&config).await?;
        let setup = crate::application::setup::SetupService::new(database.clone())?;
        let user = setup.complete("Admin", "Admin", "correct password").await?;
        let app_state = crate::api::AppState::ready(
            config,
            database.clone(),
            setup,
            crate::auth::sessions::WebAuthService::new(database.clone())?,
            crate::auth::emby::EmbyAuthService::new(database.clone())?,
        );
        let state = app_state.as_ready().ok_or("ready state")?;

        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2).write_to(&mut png, image::ImageFormat::Png)?;
        let png = png.into_inner();
        state
            .user_avatars()
            .store(user.id, "image/png", &png)
            .await?;

        let user_id = user.id.to_string();
        let head =
            emby_user_avatar_response(&HeaderMap::new(), "Primary", &user_id, None, &state, true)
                .await;
        assert_eq!(head.status(), StatusCode::OK);
        let etag = head.headers()["etag"].to_str()?.to_owned();
        assert_eq!(head.headers()[CONTENT_TYPE], "image/png");
        assert_eq!(head.headers()["content-length"], png.len().to_string());
        assert!(to_bytes(head.into_body(), 1024).await?.is_empty());

        let mut conditional_headers = HeaderMap::new();
        conditional_headers.insert("if-none-match", etag.parse()?);
        let not_modified = emby_user_avatar_response(
            &conditional_headers,
            "Primary",
            &user_id,
            None,
            &state,
            false,
        )
        .await;
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(not_modified.headers()["etag"], etag);
        assert_eq!(not_modified.headers()[CACHE_CONTROL], "private, no-cache");
        assert!(to_bytes(not_modified.into_body(), 1024).await?.is_empty());

        let get =
            emby_user_avatar_response(&HeaderMap::new(), "Primary", &user_id, None, &state, false)
                .await;
        assert_eq!(get.status(), StatusCode::OK);
        assert_eq!(get.headers()["etag"], etag);
        assert_eq!(
            to_bytes(get.into_body(), 1024 * 1024).await?.as_ref(),
            png.as_slice()
        );

        app_state.shutdown_background_workers().await;
        Ok(())
    }
}
