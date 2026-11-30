use super::*;

pub(super) async fn admin_content_restriction_index_status(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let database = state.database();
    match database.media_content_restriction_index_status().await {
        Ok((total_items, indexed_items)) => Json(json!({
            "totalItems": total_items,
            "indexedItems": indexed_items,
            "pendingItems": total_items.saturating_sub(indexed_items),
        }))
        .into_response(),
        Err(_) => api_error(
            &headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            lux::ApiErrorCode::Internal,
            "无法读取内容分类索引状态",
        )
        .into_response(),
    }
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
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let database = state.database();
    match crate::application::user_presets::list_user_permission_presets(database).await {
        Ok(presets) => Json(json!({ "presets": presets })).into_response(),
        Err(error) => user_permission_preset_error(&headers, error),
    }
}

pub(super) async fn admin_create_user_permission_preset(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<crate::application::user_presets::NewUserPermissionPresetInput>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let database = state.database();
    match crate::application::user_presets::create_user_permission_preset(database, request).await {
        Ok(preset) => {
            record_audit_event(
                &state,
                &headers,
                "USER_PERMISSION_PRESET_CREATED",
                Some("user_permission_preset"),
                Some(&preset.id),
                "{}",
            )
            .await;
            (StatusCode::CREATED, Json(json!({ "preset": preset }))).into_response()
        }
        Err(error) => user_permission_preset_error(&headers, error),
    }
}

pub(super) async fn admin_update_user_permission_preset(
    headers: HeaderMap,
    Path(preset_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdateUserPermissionPresetRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if request.version == 0 {
        return invalid_user_permission_preset_request(&headers);
    }
    let database = state.database();
    match crate::application::user_presets::update_user_permission_preset(
        database,
        &preset_id,
        request.version,
        request.into_input(),
    )
    .await
    {
        Ok(preset) => {
            record_audit_event(
                &state,
                &headers,
                "USER_PERMISSION_PRESET_UPDATED",
                Some("user_permission_preset"),
                Some(&preset.id),
                &json!({ "version": preset.version }).to_string(),
            )
            .await;
            Json(json!({ "preset": preset })).into_response()
        }
        Err(error) => user_permission_preset_error(&headers, error),
    }
}

pub(super) async fn admin_delete_user_permission_preset(
    headers: HeaderMap,
    Path(preset_id): Path<String>,
    Query(query): Query<DeleteUserPermissionPresetQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Some(version) = query.version.filter(|version| *version > 0) else {
        return invalid_user_permission_preset_request(&headers);
    };
    let database = state.database();
    match crate::application::user_presets::delete_user_permission_preset(
        database, &preset_id, version,
    )
    .await
    {
        Ok(()) => {
            record_audit_event(
                &state,
                &headers,
                "USER_PERMISSION_PRESET_DELETED",
                Some("user_permission_preset"),
                Some(&preset_id),
                &json!({ "version": version }).to_string(),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => user_permission_preset_error(&headers, error),
    }
}

pub(super) async fn admin_apply_user_permission_preset(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<ApplyUserPermissionPresetRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return invalid_user_permission_preset_request(&headers);
    };
    let user_id = user_id.to_string();
    let database = state.database();
    match crate::application::user_presets::apply_user_permission_preset(
        database,
        &user_id,
        &request.preset_id,
    )
    .await
    {
        Ok(preset) => {
            record_audit_event(
                &state,
                &headers,
                "USER_PERMISSION_PRESET_APPLIED",
                Some("user"),
                Some(&user_id),
                &json!({ "presetId": preset.id, "version": preset.version }).to_string(),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => user_permission_preset_application_error(&headers, error),
    }
}

pub(super) async fn admin_batch_apply_user_permission_preset(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<BatchApplyUserPermissionPresetRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if request.user_ids.is_empty()
        || request.user_ids.len()
            > crate::application::user_presets::MAX_BATCH_USER_PERMISSION_PRESET_TARGETS
        || has_duplicate_user_ids(&request.user_ids)
    {
        return invalid_user_permission_preset_request(&headers);
    }
    let database = state.database();
    match crate::application::user_presets::apply_user_permission_preset_batch(
        database,
        &request.user_ids,
        &request.preset_id,
    )
    .await
    {
        Ok(result) => {
            for item in result.results.iter().filter(|item| item.success) {
                record_audit_event(
                    &state,
                    &headers,
                    "USER_PERMISSION_PRESET_APPLIED",
                    Some("user"),
                    Some(&item.user_id),
                    &json!({
                        "presetId": result.preset.id,
                        "version": result.preset.version,
                        "batch": true
                    })
                    .to_string(),
                )
                .await;
            }
            Json(result).into_response()
        }
        Err(error) => user_permission_preset_application_error(&headers, error),
    }
}

pub(super) async fn admin_batch_update_user_status(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<BatchUserStatusRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if request.user_ids.is_empty()
        || request.user_ids.len()
            > crate::application::admin_user_lifecycle::MAX_BATCH_USER_STATUS_TARGETS
        || has_duplicate_user_ids(&request.user_ids)
    {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "批量账号状态请求无效",
        )
        .into_response();
    }
    let users = state.user_store();
    let result = crate::application::admin_user_lifecycle::update_users_disabled_status(
        users,
        &request.user_ids,
        request.is_disabled,
    )
    .await;
    for item in result.results.iter().filter(|item| item.success) {
        if request.is_disabled {
            let web_playback = state.web_playback();
            web_playback
                .stop_server_hls_sessions(&item.hls_session_ids)
                .await;
        }
        let event_type = if request.is_disabled {
            "USER_DISABLED"
        } else {
            "USER_ENABLED"
        };
        record_audit_event(
            &state,
            &headers,
            event_type,
            Some("user"),
            Some(&item.user_id),
            &json!({ "batch": true, "isDisabled": request.is_disabled }).to_string(),
        )
        .await;
    }
    Json(result).into_response()
}

pub(super) async fn admin_preview_account_preferences_copy(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(mut request): Json<
        crate::application::user_account_preferences::PreviewAccountPreferencesCopyInput,
    >,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let database = state.database();
    let Some(source_user_id) = canonical_user_id(&request.source_user_id) else {
        return invalid_account_preferences_copy_request(&headers);
    };
    request.source_user_id = source_user_id;
    let Some(target_user_ids) = request
        .target_user_ids
        .iter()
        .map(|user_id| canonical_user_id(user_id))
        .collect::<Option<Vec<_>>>()
    else {
        return invalid_account_preferences_copy_request(&headers);
    };
    request.target_user_ids = target_user_ids;
    match crate::application::user_account_preferences::preview_account_preferences_copy(
        database, request,
    )
    .await
    {
        Ok(preview) => Json(preview).into_response(),
        Err(error) => account_preferences_copy_error(&headers, error),
    }
}

pub(super) async fn admin_copy_account_preferences(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(mut request): Json<
        crate::application::user_account_preferences::CopyAccountPreferencesInput,
    >,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let database = state.database();
    let Some(source_user_id) = canonical_user_id(&request.source_user_id) else {
        return invalid_account_preferences_copy_request(&headers);
    };
    request.source_user_id = source_user_id;
    let Some(target_user_ids) = request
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
    else {
        return invalid_account_preferences_copy_request(&headers);
    };
    request.targets = target_user_ids;
    let groups = request.groups;
    match crate::application::user_account_preferences::copy_account_preferences_batch(
        database, request,
    )
    .await
    {
        Ok(result) => {
            for item in result.results.iter().filter(|item| item.success) {
                // Copied preferences and library order change only the target user's home.
                state.home().invalidate_user(&item.user_id);
                record_audit_event(
                    &state,
                    &headers,
                    "USER_ACCOUNT_PREFERENCES_COPIED",
                    Some("user"),
                    Some(&item.user_id),
                    &json!({
                        "sourceUserId": result.source_user_id,
                        "groups": {
                            "appearance": groups.appearance,
                            "home": groups.home,
                            "playback": groups.playback,
                            "libraryOrder": groups.library_order
                        }
                    })
                    .to_string(),
                )
                .await;
            }
            Json(result).into_response()
        }
        Err(error) => account_preferences_copy_error(&headers, error),
    }
}

pub(super) async fn admin_preview_user_permission_copy(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let request = match parse_user_permission_copy_request::<
        crate::application::user_permission_copy::PreviewUserPermissionCopyInput,
    >(&headers, &body)
    {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let database = state.database();
    match crate::application::user_permission_copy::preview_user_permission_copy(database, request)
        .await
    {
        Ok(preview) => Json(preview).into_response(),
        Err(error) => user_permission_copy_error(&headers, error),
    }
}

pub(super) async fn admin_apply_user_permission_copy(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let request = match parse_user_permission_copy_request::<
        crate::application::user_permission_copy::ApplyUserPermissionCopyInput,
    >(&headers, &body)
    {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let database = state.database();
    let groups = request.groups;
    match crate::application::user_permission_copy::apply_user_permission_copy(database, request)
        .await
    {
        Ok(result) => {
            for item in result.results.iter().filter(|item| item.success) {
                record_audit_event(
                    &state,
                    &headers,
                    "USER_PERMISSION_GROUPS_COPIED",
                    Some("user"),
                    Some(&item.user_id),
                    &json!({
                        "sourceUserId": result.source_user_id,
                        "groups": {
                            "library": groups.library,
                            "content": groups.content,
                            "playback": groups.playback
                        }
                    })
                    .to_string(),
                )
                .await;
            }
            Json(result).into_response()
        }
        Err(error) => user_permission_copy_error(&headers, error),
    }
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
