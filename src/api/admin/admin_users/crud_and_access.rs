use super::*;

pub(crate) async fn admin_list_users(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminUsersQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let status = match query.status.as_deref().unwrap_or("all") {
        "all" => crate::storage::AdminUserStatusFilter::All,
        "active" => crate::storage::AdminUserStatusFilter::Active,
        "disabled" => crate::storage::AdminUserStatusFilter::Disabled,
        "deleted" => crate::storage::AdminUserStatusFilter::Deleted,
        _ => return Err(ApiError::bad_request(&headers, "用户状态筛选项无效")),
    };
    let sort_by = match query.sort_by.as_deref().unwrap_or("lastActivityAt") {
        "createdAt" => crate::storage::AdminUserSortField::Created,
        "lastLoginAt" => crate::storage::AdminUserSortField::LastLogin,
        "lastActivityAt" => crate::storage::AdminUserSortField::LastActivity,
        _ => return Err(ApiError::bad_request(&headers, "用户排序项无效")),
    };
    let descending = match query.sort_order.as_deref().unwrap_or("desc") {
        "asc" => false,
        "desc" => true,
        _ => return Err(ApiError::bad_request(&headers, "排序方向无效")),
    };
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|search| !search.is_empty());
    if search.is_some_and(|search| search.chars().count() > 200) {
        return Err(ApiError::bad_request(
            &headers,
            "搜索内容不能超过 200 个字符",
        ));
    }
    let page = i64::from(query.page.unwrap_or(1).max(1));
    let page_size = i64::from(query.page_size.unwrap_or(20).clamp(1, 100));
    let result = state
        .user_store()
        .list_admin_users(status, search, sort_by, descending, page, page_size)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "users": result.entries.iter().map(admin_user_list_entry_json).collect::<Vec<_>>(),
        "page": result.page,
        "pageSize": result.page_size,
        "totalCount": result.total_count,
    })))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminUsersQuery {
    pub(super) page: Option<u32>,
    pub(super) page_size: Option<u32>,
    pub(super) search: Option<String>,
    pub(super) status: Option<String>,
    pub(super) sort_by: Option<String>,
    pub(super) sort_order: Option<String>,
}

pub(super) fn admin_user_list_entry_json(entry: &crate::auth::users::AdminUserListEntry) -> Value {
    let mut user = user_json(&entry.user);
    user["email"] = json!(entry.email);
    user["emailVerifiedAt"] = json!(entry.email_verified_at);
    user["deletedAt"] = json!(entry.deleted_at);
    user["deletionPurgeAt"] = json!(entry.deletion_purge_at);
    user["createdAt"] = json!(entry.created_at);
    user["lastLoginAt"] = json!(entry.user.last_login_at);
    user["lastActivityAt"] = json!(entry.user.last_activity_at);
    user["currentPlaybackCount"] = json!(entry.current_playback_count);
    admin_user_permission_preset_source_fields(&mut user, entry.preset_source.as_ref());
    user
}

pub(super) fn admin_user_permission_preset_source_fields(
    user: &mut Value,
    source: Option<&crate::storage::StoredUserPermissionPresetSource>,
) {
    user["presetSource"] = source
        .map(|source| json!(source.preset_name))
        .unwrap_or(Value::Null);
    user["presetSourceDetails"] = source
        .map(|source| {
            json!({
                "id": source.preset_id,
                "name": source.preset_name,
                "version": source.preset_version,
                "appliedAt": source.applied_at,
            })
        })
        .unwrap_or(Value::Null);
}

pub(crate) async fn admin_get_user(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?;
    let entry = state
        .user_store()
        .find_admin_user_by_id(&user_id.to_string())
        .await
        .api_err(&headers)?
        .ok_or_else(|| ApiError::not_found(&headers, "用户不存在"))?;
    Ok(Json(json!({ "user": admin_user_list_entry_json(&entry) })))
}

pub(crate) async fn admin_get_user_account_preferences(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?;
    let profile = state
        .user_store()
        .find_admin_profile_by_id(&user_id.to_string())
        .await
        .api_err(&headers)?
        .ok_or_else(|| ApiError::not_found(&headers, "用户不存在"))?;
    let mut preferences = crate::application::user_account_preferences::get_account_preferences(
        state.database(),
        &user_id.to_string(),
    )
    .await
    .map_err(|error| match error {
        crate::application::user_account_preferences::AccountPreferencesError::UserUnavailable => {
            ApiError::not_found(&headers, "用户不存在")
        }
        _ => StatusCode::SERVICE_UNAVAILABLE.into(),
    })?;
    let principal =
        crate::application::access::AccessPrincipal::new(profile.user.id, profile.user.is_admin);
    let mut accessible_library_ids = state
        .access()
        .accessible_library_ids(principal)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let collections = state
        .catalog()
        .list_global_collection_cards(principal, 0, 1)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if collections.total > 0 {
        accessible_library_ids.push(crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned());
    }
    preferences
        .library_order
        .retain(|library_id| accessible_library_ids.contains(library_id));
    let mut response = Json(preferences).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateUserProfileRequest {
    pub(crate) display_name: Option<String>,
    pub(crate) email: Option<String>,
}

pub(crate) async fn admin_update_user_profile(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdateUserProfileRequest>,
) -> JsonResult {
    let entry = state
        .user_store()
        .update_admin_user_profile(
            &user_id,
            request.display_name.as_deref(),
            request.email.as_deref().map(|email| {
                if email.trim().is_empty() {
                    None
                } else {
                    Some(email)
                }
            }),
        )
        .await
        .api_err(&headers)?
        .ok_or_else(|| ApiError::not_found(&headers, "用户不存在"))?;
    Ok(Json(json!({ "user": admin_user_list_entry_json(&entry) })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetUserPlaybackPolicyRequest {
    pub(super) can_play: bool,
    pub(super) max_simultaneous_playbacks: i64,
    pub(super) allow_remux: bool,
    pub(super) allow_audio_transcode: bool,
    pub(super) allow_video_transcode: bool,
}

pub(crate) async fn admin_get_user_playback_policy(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let policy = state
        .user_store()
        .get_playback_policy(&user_id)
        .await
        .api_err(&headers)?
        .ok_or_else(|| ApiError::not_found(&headers, "用户不存在"))?;
    Ok(Json(
        json!({ "policy": admin_user_playback_policy_json(policy) }),
    ))
}

pub(crate) async fn admin_set_user_playback_policy(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<SetUserPlaybackPolicyRequest>,
) -> JsonResult {
    let policy = crate::storage::UserPlaybackPolicy {
        can_play: request.can_play,
        max_simultaneous_playbacks: request.max_simultaneous_playbacks,
        allow_remux: request.allow_remux,
        allow_audio_transcode: request.allow_audio_transcode,
        allow_video_transcode: request.allow_video_transcode,
    };
    if !state
        .user_store()
        .update_playback_policy(&user_id, policy)
        .await
        .api_err(&headers)?
    {
        return Err(ApiError::not_found(&headers, "用户不存在"));
    }
    let metadata = json!({
        "canPlay": policy.can_play,
        "maxSimultaneousPlaybacks": policy.max_simultaneous_playbacks,
        "allowRemux": policy.allow_remux,
        "allowAudioTranscode": policy.allow_audio_transcode,
        "allowVideoTranscode": policy.allow_video_transcode,
    })
    .to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_PLAYBACK_POLICY_UPDATED",
        Some("user"),
        Some(&user_id),
        &metadata,
    )
    .await;
    Ok(Json(
        json!({ "policy": admin_user_playback_policy_json(policy) }),
    ))
}

pub(super) async fn admin_get_user_content_restrictions(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?;
    let policy = crate::application::user_content_restrictions::get_user_content_restrictions(
        state.database(),
        user_id,
    )
    .await
    .api_err(&headers)?;
    Ok(Json(json!({ "policy": policy })))
}

pub(super) async fn admin_update_user_content_restrictions(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<
        crate::application::user_content_restrictions::UpdateUserContentRestrictionsInput,
    >,
) -> JsonResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?;
    let policy = crate::application::user_content_restrictions::update_user_content_restrictions(
        state.database(),
        user_id,
        request,
    )
    .await
    .api_err(&headers)?;
    let metadata = json!({
        "ratingSystem": policy.rating_system,
        "hasMaximumRating": policy.maximum_rating.is_some(),
        "allowUnrated": policy.allow_unrated,
        "allowedTagCount": policy.allowed_tags.len(),
        "blockedTagCount": policy.blocked_tags.len(),
        "version": policy.version,
    })
    .to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_CONTENT_RESTRICTIONS_UPDATED",
        Some("user"),
        Some(&user_id.to_string()),
        &metadata,
    )
    .await;
    Ok(Json(json!({ "policy": policy })))
}

impl IntoApiError for crate::application::user_content_restrictions::UserContentRestrictionsError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(user_content_restrictions_error(headers, self))
    }
}

pub(super) fn user_content_restrictions_error(
    headers: &HeaderMap,
    error: crate::application::user_content_restrictions::UserContentRestrictionsError,
) -> Response {
    use crate::application::user_content_restrictions::UserContentRestrictionsError as PolicyError;

    match error {
        PolicyError::InvalidPolicy => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "内容限制策略无效",
        )
        .into_response(),
        PolicyError::VersionConflict => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "内容限制策略已变化，请重新读取后再保存",
        )
        .into_response(),
        PolicyError::NotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "用户不存在或不可用",
        )
        .into_response(),
        PolicyError::Storage(StorageError::Conflict(_)) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "内容限制策略无效",
        )
        .into_response(),
        PolicyError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "内容限制策略暂时不可用",
        )
        .into_response(),
    }
}

pub(crate) async fn admin_list_user_library_access(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?
        .to_string();
    let database = state.database();
    let mode = database
        .user_library_access_mode(&user_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or_else(|| ApiError::not_found(&headers, "用户不存在"))?;
    let library_ids = if mode == "SELECTED" {
        database
            .list_selected_library_ids(&user_id)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    } else {
        Vec::new()
    };
    Ok(Json(json!({
        "libraryAccessMode": mode,
        "libraryIds": library_ids,
    })))
}

pub(crate) async fn admin_replace_user_library_access(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<ReplaceLibraryAccessRequest>,
) -> JsonResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?
        .to_string();
    let mut library_ids = Vec::with_capacity(request.library_ids.len());
    for library_id in request.library_ids {
        let id = library_id
            .parse::<crate::domain::ids::LibraryId>()
            .map_err(|_| ApiError::bad_request(&headers, "媒体库 ID 无效"))?;
        library_ids.push(id.to_string());
    }
    let (mode, library_ids) = crate::application::admin_user_access::replace_library_access(
        state.database(),
        Some(state.home()),
        &user_id,
        &request.library_access_mode,
        &library_ids,
    )
    .await
    .map_err(|error| {
        use crate::application::admin_user_access::ReplaceLibraryAccessError;
        match error {
            ReplaceLibraryAccessError::UserNotFound => ApiError::not_found(&headers, "用户不存在"),
            ReplaceLibraryAccessError::LibraryNotFound => {
                ApiError::not_found(&headers, "媒体库不存在或未启用")
            }
            ReplaceLibraryAccessError::InvalidMode
            | ReplaceLibraryAccessError::DuplicateLibrary => {
                ApiError::bad_request(&headers, "媒体库权限模式或选择无效")
            }
            ReplaceLibraryAccessError::Storage => {
                ApiError::service_unavailable(&headers, "数据库暂时不可用")
            }
        }
    })?;
    let metadata = json!({
        "libraryAccessMode": mode,
        "libraryIds": library_ids,
    })
    .to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_ACCESS_MODE_UPDATED",
        Some("user_library_access"),
        Some(&user_id),
        &metadata,
    )
    .await;
    Ok(Json(json!({
        "userId": user_id,
        "libraryAccessMode": mode,
        "libraryIds": library_ids,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateUserRequest {
    pub(crate) username: String,
    #[serde(default)]
    pub(crate) display_name: String,
    pub(crate) password: String,
    #[serde(default)]
    pub(crate) email: Option<String>,
    #[serde(default)]
    pub(crate) is_admin: bool,
}

pub(crate) async fn admin_create_user(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<CreateUserRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let mut permissions = crate::application::settings::read_new_user_permissions(state.database())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if request.is_admin {
        permissions.library_access_mode = "ALL".to_owned();
        permissions.library_ids.clear();
    }
    let user = state
        .user_store()
        .create_user_with_email_and_permission_snapshot(
            &request.username,
            &request.display_name,
            &request.password,
            request.is_admin,
            request.email.as_deref(),
            permissions.stored_snapshot(),
        )
        .await
        .api_err(&headers)?;
    let target_id = user.id.to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_CREATED",
        Some("user"),
        Some(&target_id),
        "{}",
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "user": user_json(&user) })),
    ))
}

pub(super) fn admin_user_playback_policy_json(policy: crate::storage::UserPlaybackPolicy) -> Value {
    json!({
        "canPlay": policy.can_play,
        "maxSimultaneousPlaybacks": policy.max_simultaneous_playbacks,
        "allowRemux": policy.allow_remux,
        "allowAudioTranscode": policy.allow_audio_transcode,
        "allowVideoTranscode": policy.allow_video_transcode,
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateUserRequest {
    pub(crate) display_name: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) is_disabled: Option<bool>,
    pub(crate) disabled_reason: Option<String>,
    pub(crate) disabled_message: Option<String>,
    pub(crate) is_admin: Option<bool>,
    pub(crate) can_manage_server: Option<bool>,
    pub(crate) can_remote_access: Option<bool>,
    pub(crate) can_download: Option<bool>,
}

pub(crate) async fn admin_update_user(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdateUserRequest>,
) -> JsonResult {
    let (user, hls_session_ids) = state
        .user_store()
        .update_user_with_hls_session_ids(
            &user_id,
            UserUpdate {
                display_name: request.display_name.as_deref(),
                password: request.password.as_deref(),
                is_disabled: request.is_disabled,
                disabled_reason: request.disabled_reason.as_deref(),
                disabled_message: request.disabled_message.as_deref(),
                is_admin: request.is_admin,
                can_manage_server: request.can_manage_server,
                can_remote_access: request.can_remote_access,
                can_download: request.can_download,
            },
        )
        .await
        .api_err(&headers)?
        .ok_or_else(|| ApiError::not_found(&headers, "用户不存在"))?;
    state
        .web_playback()
        .stop_server_hls_sessions(&hls_session_ids)
        .await;
    if let Some(is_disabled) = request.is_disabled
        && let Some(hexgate) = state.hexgate()
    {
        crate::application::hexgate_bridges::sync_lux_user_disabled_state_to_hexgate(
            hexgate,
            &user.id.to_string(),
            &user.username_normalized,
            is_disabled,
        )
        .await;
    }
    let event_type = if request.is_disabled == Some(true) {
        "USER_DISABLED"
    } else {
        "USER_UPDATED"
    };
    record_audit_event_for_actor(
        &state,
        &actor,
        event_type,
        Some("user"),
        Some(&user_id),
        "{}",
    )
    .await;
    Ok(Json(json!({ "user": user_json(&user) })))
}

pub(crate) async fn admin_delete_user(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let users = state.user_store();
    let hls_session_ids = users
        .soft_delete_user(&user_id)
        .await
        .api_err(&headers)?
        .ok_or_else(|| ApiError::not_found(&headers, "用户不存在"))?;
    state
        .web_playback()
        .stop_server_hls_sessions(&hls_session_ids)
        .await;
    crate::application::hexgate_bridges::sync_lux_user_soft_deleted_to_hexgate(
        state.hexgate(),
        &user_id,
    )
    .await;
    let entry = users
        .find_admin_user_by_id(&user_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_DELETED",
        Some("user"),
        Some(&user_id),
        &json!({ "deletionPurgeAt": entry.deletion_purge_at }).to_string(),
    )
    .await;
    Ok(Json(json!({ "user": admin_user_list_entry_json(&entry) })))
}

pub(crate) async fn admin_restore_user(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let users = state.user_store();
    if !users
        .restore_deleted_user(&user_id)
        .await
        .api_err(&headers)?
    {
        return Err(ApiError::not_found(&headers, "已删除用户不存在"));
    }
    let entry = users
        .find_admin_user_by_id(&user_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    crate::application::hexgate_bridges::sync_lux_user_restored_to_hexgate(
        state.hexgate(),
        &entry.user.id.to_string(),
        entry.user.is_disabled,
    )
    .await;
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_RESTORED",
        Some("user"),
        Some(&user_id),
        "{}",
    )
    .await;
    Ok(Json(json!({ "user": admin_user_list_entry_json(&entry) })))
}

pub(crate) async fn admin_purge_user(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let users = state.user_store();
    let profile = users
        .find_admin_profile_by_id(&user_id)
        .await
        .api_err(&headers)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if profile.deleted_at.is_none() {
        return Err(ApiError::conflict(&headers, "只能彻底删除回收站中的用户"));
    }
    if !users.purge_deleted_user(&user_id).await.api_err(&headers)? {
        return Err(ApiError::not_found(&headers, "已删除用户不存在"));
    }
    if let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>()
        && let Err(error) = state.user_avatars().remove(user_id).await
    {
        tracing::warn!(%error, "failed to remove purged user avatar");
    }
    crate::application::hexgate_bridges::purge_lux_user_in_hexgate(state.hexgate(), &user_id).await;
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_PURGED",
        Some("user"),
        Some(&user_id),
        "{}",
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

impl IntoApiError for UserStoreError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(user_store_error(headers, self))
    }
}

pub(crate) fn user_store_error(headers: &HeaderMap, error: UserStoreError) -> Response {
    match error {
        UserStoreError::InvalidUsername
        | UserStoreError::InvalidEmail
        | UserStoreError::InvalidPlaybackPolicy
        | UserStoreError::InvalidDisplayPreferences
        | UserStoreError::Password(_) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户请求无效",
        )
        .into_response(),
        UserStoreError::LastManager => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PermissionDenied,
            "至少需要一个启用的服务器管理账户",
        )
        .into_response(),
        UserStoreError::InvalidUserId(_) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response(),
        UserStoreError::Storage(error) if error.is_unique_violation() => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "用户名或邮箱已存在",
        )
        .into_response(),
        UserStoreError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "用户数据暂时不可用",
        )
        .into_response(),
        UserStoreError::SetupAlreadyCompleted => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "初始化已完成",
        )
        .into_response(),
    }
}

pub(crate) fn user_json(user: &UserRecord) -> Value {
    json!({
        "id": user.id.to_string(),
        "usernameNormalized": user.username_normalized,
        "displayName": user.display_name,
        "isDisabled": user.is_disabled,
        "disabledReason": (!user.disabled_reason.is_empty()).then_some(user.disabled_reason.as_str()),
        "disabledMessage": (!user.disabled_message.is_empty()).then_some(user.disabled_message.as_str()),
        "disabledAt": user.disabled_at,
        "isAdmin": user.is_admin,
        "canManageServer": user.can_manage_server,
        "canRemoteAccess": user.can_remote_access,
        "canDownload": user.can_download
    })
}

pub(crate) async fn admin_set_library_access(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path((user_id, library_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
    Json(request): Json<SetLibraryAccessRequest>,
) -> JsonResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?
        .to_string();
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ApiError::bad_request(&headers, "媒体库 ID 无效"))?
        .to_string();
    crate::application::admin_user_access::set_library_access(
        state.database(),
        Some(state.home()),
        &user_id,
        &library_id,
        request.can_view,
    )
    .await
    .map_err(|error| {
        use crate::application::admin_user_access::SetLibraryAccessError;
        match error {
            SetLibraryAccessError::UserNotFound => ApiError::not_found(&headers, "用户不存在"),
            SetLibraryAccessError::LibraryNotFound => ApiError::not_found(&headers, "媒体库不存在"),
            SetLibraryAccessError::Storage => {
                ApiError::service_unavailable(&headers, "数据库暂时不可用")
            }
        }
    })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_ACCESS_UPDATED",
        Some("user_library_access"),
        Some(&user_id),
        &format!(
            r#"{{"libraryId":"{library_id}","canView":{}}}"#,
            request.can_view
        ),
    )
    .await;
    Ok(Json(json!({
        "userId": user_id,
        "libraryId": library_id,
        "canView": request.can_view,
    })))
}

pub(crate) async fn admin_get_user_avatar(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?;
    let avatar = state
        .user_avatars()
        .load(user_id)
        .await
        .api_err(&headers)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, avatar.content_type)
        .header(CACHE_CONTROL, "private, no-cache")
        .body(Body::from(avatar.bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

pub(crate) async fn admin_update_user_avatar(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> JsonResult {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| ApiError::bad_request(&headers, "用户 ID 无效"))?;
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    state
        .user_avatars()
        .store(user_id, content_type, &body)
        .await
        .api_err(&headers)?;
    Ok(Json(
        json!({ "avatarUrl": format!("/api/v1/admin/users/{user_id}/avatar") }),
    ))
}
