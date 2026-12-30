use super::*;

pub(super) async fn admin_content_restriction_index_status(
    _admin: AdminUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (total_items, indexed_items) = state
        .database()
        .media_content_restriction_index_status()
        .await
        .map_err(|_| {
            ApiError::new(
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                lux::ApiErrorCode::Internal,
                "无法读取内容分类索引状态",
            )
        })?;
    Ok(Json(json!({
        "totalItems": total_items,
        "indexedItems": indexed_items,
        "pendingItems": total_items.saturating_sub(indexed_items),
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetLibraryAccessRequest {
    pub(crate) can_view: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReplaceLibraryAccessRequest {
    pub(crate) library_access_mode: String,
    #[serde(default)]
    pub(crate) library_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct UpdateUserPermissionPresetRequest {
    pub(super) version: u64,
    pub(super) name: String,
    pub(super) description: Option<String>,
    pub(super) is_admin: bool,
    pub(super) can_manage_server: bool,
    pub(super) permissions: crate::application::settings::NewUserPermissions,
}

impl UpdateUserPermissionPresetRequest {
    pub(super) fn into_input(
        self,
    ) -> crate::application::user_presets::NewUserPermissionPresetInput {
        crate::application::user_presets::NewUserPermissionPresetInput {
            name: self.name,
            description: self.description,
            is_admin: self.is_admin,
            can_manage_server: self.can_manage_server,
            permissions: self.permissions,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DeleteUserPermissionPresetQuery {
    pub(super) version: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ApplyUserPermissionPresetRequest {
    pub(super) preset_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct BatchApplyUserPermissionPresetRequest {
    pub(super) user_ids: Vec<String>,
    pub(super) preset_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct BatchUserStatusRequest {
    pub(super) user_ids: Vec<String>,
    pub(super) is_disabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct AdminUserSessionsQuery {
    pub(super) page: Option<u32>,
    pub(super) page_size: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct AdminUserAccessBlacklistRulesQuery {
    pub(super) page: Option<u32>,
    pub(super) page_size: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CreateUserAccessBlacklistRuleRequest {
    pub(super) rule_type: String,
    pub(super) match_value: String,
    pub(super) is_enabled: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SetUserAccessBlacklistRuleEnabledRequest {
    pub(super) is_enabled: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct AdminUserActivityQuery {
    pub(super) page: Option<i64>,
    pub(super) page_size: Option<i64>,
    pub(super) event_type: Option<String>,
    #[serde(rename = "from")]
    pub(super) from_at: Option<i64>,
    #[serde(rename = "to")]
    pub(super) to_at: Option<i64>,
}

pub(super) async fn admin_list_user_permission_presets(
    _admin: AdminUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let presets = crate::application::user_presets::list_user_permission_presets(state.database())
        .await
        .api_err(&headers)?;
    Ok(Json(json!({ "presets": presets })))
}

pub(super) async fn admin_create_user_permission_preset(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<crate::application::user_presets::NewUserPermissionPresetInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let preset =
        crate::application::user_presets::create_user_permission_preset(state.database(), request)
            .await
            .api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_PERMISSION_PRESET_CREATED",
        Some("user_permission_preset"),
        Some(&preset.id),
        "{}",
    )
    .await;
    Ok((StatusCode::CREATED, Json(json!({ "preset": preset }))))
}

pub(super) async fn admin_update_user_permission_preset(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(preset_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdateUserPermissionPresetRequest>,
) -> JsonResult {
    if request.version == 0 {
        return Err(invalid_user_permission_preset_request(&headers).into());
    }
    let preset = crate::application::user_presets::update_user_permission_preset(
        state.database(),
        &preset_id,
        request.version,
        request.into_input(),
    )
    .await
    .api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_PERMISSION_PRESET_UPDATED",
        Some("user_permission_preset"),
        Some(&preset.id),
        &json!({ "version": preset.version }).to_string(),
    )
    .await;
    Ok(Json(json!({ "preset": preset })))
}

pub(super) async fn admin_delete_user_permission_preset(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(preset_id): Path<String>,
    Query(query): Query<DeleteUserPermissionPresetQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let version = query
        .version
        .filter(|version| *version > 0)
        .ok_or_else(|| invalid_user_permission_preset_request(&headers))?;
    crate::application::user_presets::delete_user_permission_preset(
        state.database(),
        &preset_id,
        version,
    )
    .await
    .api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_PERMISSION_PRESET_DELETED",
        Some("user_permission_preset"),
        Some(&preset_id),
        &json!({ "version": version }).to_string(),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn admin_apply_user_permission_preset(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<ApplyUserPermissionPresetRequest>,
) -> ApiResult<StatusCode> {
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| invalid_user_permission_preset_request(&headers))?
        .to_string();
    let preset = crate::application::user_presets::apply_user_permission_preset(
        state.database(),
        &user_id,
        &request.preset_id,
    )
    .await
    .api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "USER_PERMISSION_PRESET_APPLIED",
        Some("user"),
        Some(&user_id),
        &json!({ "presetId": preset.id, "version": preset.version }).to_string(),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn admin_batch_apply_user_permission_preset(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<BatchApplyUserPermissionPresetRequest>,
) -> ApiResult {
    if request.user_ids.is_empty()
        || request.user_ids.len()
            > crate::application::user_presets::MAX_BATCH_USER_PERMISSION_PRESET_TARGETS
        || has_duplicate_user_ids(&request.user_ids)
    {
        return Err(invalid_user_permission_preset_request(&headers).into());
    }
    let result = crate::application::user_presets::apply_user_permission_preset_batch(
        state.database(),
        &request.user_ids,
        &request.preset_id,
    )
    .await
    .api_err(&headers)?;
    let metadata_json = json!({
        "presetId": result.preset.id,
        "version": result.preset.version,
        "batch": true
    })
    .to_string();
    let audit_events = result
        .results
        .iter()
        .filter(|item| item.success)
        .map(|item| PendingAuditEvent {
            event_type: "USER_PERMISSION_PRESET_APPLIED",
            target_type: Some("user"),
            target_id: Some(item.user_id.as_str()),
            metadata_json: metadata_json.as_str(),
        })
        .collect::<Vec<_>>();
    record_audit_events_batch(&state, &actor, &audit_events).await;
    Ok(Json(result).into_response())
}

pub(super) async fn admin_batch_update_user_status(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<BatchUserStatusRequest>,
) -> ApiResult {
    if request.user_ids.is_empty()
        || request.user_ids.len()
            > crate::application::admin_user_lifecycle::MAX_BATCH_USER_STATUS_TARGETS
        || has_duplicate_user_ids(&request.user_ids)
    {
        return Err(ApiError::bad_request(&headers, "批量账号状态请求无效"));
    }
    let result = crate::application::admin_user_lifecycle::update_users_disabled_status(
        state.user_store(),
        &request.user_ids,
        request.is_disabled,
    )
    .await;
    let event_type = if request.is_disabled {
        "USER_DISABLED"
    } else {
        "USER_ENABLED"
    };
    let metadata_json = json!({ "batch": true, "isDisabled": request.is_disabled }).to_string();
    let mut audit_events = Vec::new();
    let hexgate = state.hexgate();
    for item in result.results.iter().filter(|item| item.success) {
        if request.is_disabled {
            state
                .web_playback()
                .stop_server_hls_sessions(&item.hls_session_ids)
                .await;
        }
        if let Some(hexgate) = hexgate {
            crate::application::hexgate_bridges::sync_lux_user_disabled_state_to_hexgate(
                hexgate,
                &item.user_id,
                item.username.as_deref().unwrap_or_default(),
                request.is_disabled,
            )
            .await;
        }
        audit_events.push(PendingAuditEvent {
            event_type,
            target_type: Some("user"),
            target_id: Some(item.user_id.as_str()),
            metadata_json: metadata_json.as_str(),
        });
    }
    record_audit_events_batch(&state, &actor, &audit_events).await;
    Ok(Json(result).into_response())
}

pub(super) async fn admin_preview_account_preferences_copy(
    _admin: AdminUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(mut request): Json<
        crate::application::user_account_preferences::PreviewAccountPreferencesCopyInput,
    >,
) -> ApiResult {
    request.source_user_id = canonical_user_id(&request.source_user_id)
        .ok_or_else(|| invalid_account_preferences_copy_request(&headers))?;
    request.target_user_ids = request
        .target_user_ids
        .iter()
        .map(|user_id| canonical_user_id(user_id))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid_account_preferences_copy_request(&headers))?;
    let preview = crate::application::user_account_preferences::preview_account_preferences_copy(
        state.database(),
        request,
    )
    .await
    .api_err(&headers)?;
    Ok(Json(preview).into_response())
}

pub(super) async fn admin_copy_account_preferences(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(mut request): Json<
        crate::application::user_account_preferences::CopyAccountPreferencesInput,
    >,
) -> ApiResult {
    request.source_user_id = canonical_user_id(&request.source_user_id)
        .ok_or_else(|| invalid_account_preferences_copy_request(&headers))?;
    request.targets = request
        .targets
        .iter()
        .map(|target| {
            canonical_user_id(&target.user_id).map(|user_id| {
                crate::application::user_account_preferences::CopyAccountPreferencesTarget {
                    user_id,
                    expected_version: target.expected_version,
                }
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid_account_preferences_copy_request(&headers))?;
    let groups = request.groups;
    let result = crate::application::user_account_preferences::copy_account_preferences_batch(
        state.database(),
        request,
    )
    .await
    .api_err(&headers)?;
    let metadata_json = json!({
        "sourceUserId": result.source_user_id,
        "groups": {
            "appearance": groups.appearance,
            "home": groups.home,
            "playback": groups.playback,
            "libraryOrder": groups.library_order
        }
    })
    .to_string();
    let mut audit_events = Vec::new();
    for item in result.results.iter().filter(|item| item.success) {
        // Copied preferences and library order change only the target user's home.
        state.home().invalidate_user(&item.user_id);
        audit_events.push(PendingAuditEvent {
            event_type: "USER_ACCOUNT_PREFERENCES_COPIED",
            target_type: Some("user"),
            target_id: Some(item.user_id.as_str()),
            metadata_json: metadata_json.as_str(),
        });
    }
    record_audit_events_batch(&state, &actor, &audit_events).await;
    Ok(Json(result).into_response())
}

pub(super) async fn admin_preview_user_permission_copy(
    _admin: AdminUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> ApiResult {
    let request = parse_user_permission_copy_request::<
        crate::application::user_permission_copy::PreviewUserPermissionCopyInput,
    >(&headers, &body)?;
    let preview = crate::application::user_permission_copy::preview_user_permission_copy(
        state.database(),
        request,
    )
    .await
    .api_err(&headers)?;
    Ok(Json(preview).into_response())
}

pub(super) async fn admin_apply_user_permission_copy(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> ApiResult {
    let request = parse_user_permission_copy_request::<
        crate::application::user_permission_copy::ApplyUserPermissionCopyInput,
    >(&headers, &body)?;
    let groups = request.groups;
    let result = crate::application::user_permission_copy::apply_user_permission_copy(
        state.database(),
        request,
    )
    .await
    .api_err(&headers)?;
    let metadata_json = json!({
        "sourceUserId": result.source_user_id,
        "groups": {
            "library": groups.library,
            "content": groups.content,
            "playback": groups.playback
        }
    })
    .to_string();
    let audit_events = result
        .results
        .iter()
        .filter(|item| item.success)
        .map(|item| PendingAuditEvent {
            event_type: "USER_PERMISSION_GROUPS_COPIED",
            target_type: Some("user"),
            target_id: Some(item.user_id.as_str()),
            metadata_json: metadata_json.as_str(),
        })
        .collect::<Vec<_>>();
    record_audit_events_batch(&state, &actor, &audit_events).await;
    Ok(Json(result).into_response())
}

pub(super) fn parse_user_permission_copy_request<T>(
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<T, Box<Response>>
where
    T: serde::de::DeserializeOwned,
{
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !content_type
        .split(';')
        .next()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(Box::new(invalid_user_permission_copy_request(headers)));
    }
    serde_json::from_slice(body)
        .map_err(|_| Box::new(invalid_user_permission_copy_request(headers)))
}

pub(super) fn invalid_user_permission_copy_request(headers: &HeaderMap) -> Response {
    api_error(
        headers,
        StatusCode::BAD_REQUEST,
        lux::ApiErrorCode::InvalidRequest,
        "权限复制请求无效",
    )
    .into_response()
}

impl IntoApiError for crate::application::user_permission_copy::PermissionCopyApplicationError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(user_permission_copy_error(headers, self))
    }
}

pub(super) fn user_permission_copy_error(
    headers: &HeaderMap,
    error: crate::application::user_permission_copy::PermissionCopyApplicationError,
) -> Response {
    use crate::application::user_permission_copy::PermissionCopyApplicationError as CopyError;

    match error {
        CopyError::InvalidRequest | CopyError::InvalidSnapshot => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "权限复制请求或来源策略无效",
        )
        .into_response(),
        CopyError::SourceUnavailable | CopyError::UserUnavailable => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "源账号或目标账号不存在",
        )
        .into_response(),
        CopyError::SourceVersionConflict => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::VersionConflict,
            "源账号权限已变化，请重新预览",
        )
        .into_response(),
        CopyError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "权限复制暂时不可用",
        )
        .into_response(),
    }
}

pub(super) fn canonical_user_id(value: &str) -> Option<String> {
    value
        .parse::<crate::domain::ids::UserId>()
        .ok()
        .map(|user_id| user_id.to_string())
}

pub(super) fn invalid_account_preferences_copy_request(headers: &HeaderMap) -> Response {
    api_error(
        headers,
        StatusCode::BAD_REQUEST,
        lux::ApiErrorCode::InvalidRequest,
        "账户偏好复制请求无效",
    )
    .into_response()
}

impl IntoApiError for crate::application::user_account_preferences::AccountPreferencesCopyError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(account_preferences_copy_error(headers, self))
    }
}

pub(super) fn account_preferences_copy_error(
    headers: &HeaderMap,
    error: crate::application::user_account_preferences::AccountPreferencesCopyError,
) -> Response {
    use crate::application::user_account_preferences::AccountPreferencesCopyError as CopyError;
    match error {
        CopyError::InvalidRequest | CopyError::InvalidPreferences => {
            invalid_account_preferences_copy_request(headers)
        }
        CopyError::SourceUnavailable | CopyError::UserUnavailable => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "源账号或目标账号不存在",
        )
        .into_response(),
        CopyError::SourceVersionConflict => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::VersionConflict,
            "源账号偏好已变更，请重新预览",
        )
        .into_response(),
        CopyError::VersionConflict => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::VersionConflict,
            "账户偏好版本已变更",
        )
        .into_response(),
        CopyError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) fn has_duplicate_user_ids(user_ids: &[String]) -> bool {
    let mut unique_ids = std::collections::HashSet::with_capacity(user_ids.len());
    user_ids.iter().any(|user_id| {
        let key = user_id
            .parse::<crate::domain::ids::UserId>()
            .map(|user_id| user_id.to_string())
            .unwrap_or_else(|_| user_id.clone());
        !unique_ids.insert(key)
    })
}
