use super::*;

pub(super) async fn admin_list_user_sessions(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<AdminUserSessionsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let user_id = user_id.to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let auth = state.auth();
    let page = query.page.unwrap_or(1).max(1);
    let page_size = i64::from(query.page_size.unwrap_or(50).clamp(1, 100));
    let offset = i64::from(page.saturating_sub(1)).saturating_mul(page_size);
    let current_session_token = request_cookie(&headers, "lux_session");
    match auth
        .list_user_sessions_for_admin(
            &user_id,
            current_session_token.as_deref(),
            page_size,
            offset,
        )
        .await
    {
        Ok((sessions, total_count)) => Json(json!({
            "sessions": sessions.iter().map(|session| json!({
                "id": session.id,
                "createdAt": session.created_at,
                "updatedAt": session.updated_at,
                "expiresAt": session.expires_at,
                "lastSeenAt": session.last_seen_at,
                "isCurrent": session.is_current,
            })).collect::<Vec<_>>(),
            "page": page,
            "pageSize": page_size,
            "totalCount": total_count,
        }))
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn admin_list_user_devices(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<AdminUserSessionsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let user_id = user_id.to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }

    let page = query.page.unwrap_or(1).max(1);
    let page_size = query.page_size.unwrap_or(20).clamp(1, 100);
    let offset = i64::from(page.saturating_sub(1)).saturating_mul(i64::from(page_size));
    match database
        .list_user_devices_page(crate::storage::UserDevicePageQuery {
            user_id: &user_id,
            offset,
            limit: i64::from(page_size),
        })
        .await
    {
        Ok((devices, total_count)) => Json(json!({
            "devices": devices.iter().map(|device| {
                let last_remote_ip_location = device
                    .last_remote_ip
                    .as_deref()
                    .and_then(|remote_ip| {
                        state.ip_location().cached_or_schedule(remote_ip)
                    })
                    .map(|location| json!({
                        "country": location.country,
                        "province": location.province,
                        "city": location.city,
                        "isp": location.isp,
                    }));
                json!({
                    "deviceId": device.device_id,
                    "hasActiveLogin": device.has_active_login,
                    "deviceName": device.device_name,
                    "deviceType": device.device_type,
                    "clientName": device.client_name,
                    "clientVersion": device.client_version,
                    "firstSeenAt": device.first_seen_at,
                    "lastSeenAt": device.last_seen_at,
                    "lastRemoteIp": device.last_remote_ip,
                    "lastRemoteIpLocation": last_remote_ip_location,
                })
            }).collect::<Vec<_>>(),
            "page": page,
            "pageSize": page_size,
            "totalCount": total_count,
        }))
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn admin_list_global_user_access_blacklist_rules(
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<AdminUserAccessBlacklistRulesQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    list_user_access_blacklist_rules(&headers, &state, None, query).await
}

pub(super) async fn admin_list_scoped_user_access_blacklist_rules(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<AdminUserAccessBlacklistRulesQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    list_user_access_blacklist_rules(&headers, &state, Some(user_id), query).await
}

pub(super) async fn list_user_access_blacklist_rules(
    headers: &HeaderMap,
    state: &ReadyAppState,
    user_id: Option<String>,
    query: AdminUserAccessBlacklistRulesQuery,
) -> Response {
    let user_id = match validate_user_access_blacklist_scope(headers, state, user_id, false).await {
        Ok(user_id) => user_id,
        Err(response) => return *response,
    };
    let database = state.database();
    let page = query.page.unwrap_or(1).max(1);
    let page_size = query.page_size.unwrap_or(20).clamp(1, 100);
    let offset = i64::from(page.saturating_sub(1)).saturating_mul(i64::from(page_size));
    let scope = user_id.as_deref().map_or(
        crate::storage::UserAccessBlacklistRuleScope::Global,
        crate::storage::UserAccessBlacklistRuleScope::User,
    );
    match database
        .list_user_access_blacklist_rules_page(crate::storage::UserAccessBlacklistRulePageQuery {
            scope,
            offset,
            limit: i64::from(page_size),
        })
        .await
    {
        Ok((rules, total_count)) => Json(json!({
            "rules": rules.iter().map(user_access_blacklist_rule_json).collect::<Vec<_>>(),
            "page": page,
            "pageSize": page_size,
            "totalCount": total_count,
        }))
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn admin_create_global_user_access_blacklist_rule(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<CreateUserAccessBlacklistRuleRequest>,
) -> Response {
    create_user_access_blacklist_rule(&headers, &state, None, request).await
}

pub(super) async fn admin_create_scoped_user_access_blacklist_rule(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<CreateUserAccessBlacklistRuleRequest>,
) -> Response {
    create_user_access_blacklist_rule(&headers, &state, Some(user_id), request).await
}

pub(super) async fn create_user_access_blacklist_rule(
    headers: &HeaderMap,
    state: &ReadyAppState,
    user_id: Option<String>,
    request: CreateUserAccessBlacklistRuleRequest,
) -> Response {
    let user_id = match validate_user_access_blacklist_scope(headers, state, user_id, true).await {
        Ok(user_id) => user_id,
        Err(response) => return *response,
    };
    let Some(rule_type) = crate::application::user_access_rules::UserAccessBlacklistRuleType::parse(
        &request.rule_type,
    ) else {
        return api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "黑名单规则类型无效",
        )
        .into_response();
    };
    let match_value =
        match crate::application::user_access_rules::normalize_user_access_blacklist_value(
            rule_type,
            &request.match_value,
        ) {
            Ok(match_value) => match_value,
            Err(_) => {
                return api_error(
                    headers,
                    StatusCode::BAD_REQUEST,
                    lux::ApiErrorCode::InvalidRequest,
                    "黑名单规则值无效",
                )
                .into_response();
            }
        };
    let database = state.database();
    let is_enabled = request.is_enabled.unwrap_or(true);
    if is_enabled
        && let Err(response) = ensure_user_access_rule_does_not_block_admin(
            headers,
            state,
            user_id.as_deref(),
            rule_type,
            &match_value,
        )
        .await
    {
        return *response;
    }
    let rule_id = uuid::Uuid::now_v7().to_string();
    let created_at = time::OffsetDateTime::now_utc().unix_timestamp();
    let created_by = admin_user_access_blacklist_creator(headers, state).await;
    match database
        .insert_user_access_blacklist_rule(crate::storage::NewUserAccessBlacklistRule {
            id: &rule_id,
            user_id: user_id.as_deref(),
            rule_type: rule_type.as_database_value(),
            match_value: &match_value,
            is_enabled,
            created_by: created_by.as_deref(),
            created_at,
        })
        .await
    {
        Ok(()) => (
            StatusCode::CREATED,
            Json(json!({
                "id": rule_id,
                "userId": user_id,
                "ruleType": rule_type.as_database_value(),
                "matchValue": match_value,
                "isEnabled": is_enabled,
                "createdBy": created_by,
                "createdAt": created_at,
                "updatedAt": created_at,
            })),
        )
            .into_response(),
        Err(error) if error.is_unique_violation() => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "该作用范围已存在相同黑名单规则",
        )
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn admin_set_global_user_access_blacklist_rule_enabled(
    headers: HeaderMap,
    Path(rule_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<SetUserAccessBlacklistRuleEnabledRequest>,
) -> Response {
    set_user_access_blacklist_rule_enabled(&headers, &state, None, rule_id, request).await
}

pub(super) async fn admin_set_scoped_user_access_blacklist_rule_enabled(
    headers: HeaderMap,
    Path((user_id, rule_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
    Json(request): Json<SetUserAccessBlacklistRuleEnabledRequest>,
) -> Response {
    set_user_access_blacklist_rule_enabled(&headers, &state, Some(user_id), rule_id, request).await
}

pub(super) async fn set_user_access_blacklist_rule_enabled(
    headers: &HeaderMap,
    state: &ReadyAppState,
    user_id: Option<String>,
    rule_id: String,
    request: SetUserAccessBlacklistRuleEnabledRequest,
) -> Response {
    let user_id = match validate_user_access_blacklist_scope(headers, state, user_id, true).await {
        Ok(user_id) => user_id,
        Err(response) => return *response,
    };
    let database = state.database();
    let scope = user_id.as_deref().map_or(
        crate::storage::UserAccessBlacklistRuleScope::Global,
        crate::storage::UserAccessBlacklistRuleScope::User,
    );
    if request.is_enabled {
        let rule = match database
            .find_user_access_blacklist_rule(scope, &rule_id)
            .await
        {
            Ok(Some(rule)) => rule,
            Ok(None) => {
                return api_error(
                    headers,
                    StatusCode::NOT_FOUND,
                    lux::ApiErrorCode::NotFound,
                    "黑名单规则不存在",
                )
                .into_response();
            }
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        let Some(rule_type) =
            crate::application::user_access_rules::UserAccessBlacklistRuleType::parse(
                &rule.rule_type,
            )
        else {
            return user_access_blacklist_conflict(headers);
        };
        if let Err(response) = ensure_user_access_rule_does_not_block_admin(
            headers,
            state,
            user_id.as_deref(),
            rule_type,
            &rule.match_value,
        )
        .await
        {
            return *response;
        }
    }
    match database
        .set_user_access_blacklist_rule_enabled(scope, &rule_id, request.is_enabled)
        .await
    {
        Ok(true) => Json(json!({ "id": rule_id, "isEnabled": request.is_enabled })).into_response(),
        Ok(false) => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "黑名单规则不存在",
        )
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn ensure_user_access_rule_does_not_block_admin(
    headers: &HeaderMap,
    state: &ReadyAppState,
    scope_user_id: Option<&str>,
    rule_type: crate::application::user_access_rules::UserAccessBlacklistRuleType,
    rule_value: &str,
) -> Result<(), Box<Response>> {
    // Shared API keys have no Web-session device or user identity and retain their
    // independent recovery path, so these rules do not apply to API-key requests.
    if lux_api_key_from_headers(headers).is_some() {
        return Ok(());
    }
    let Some(session_token) = request_cookie(headers, "lux_session") else {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::UNAUTHORIZED,
                lux::ApiErrorCode::AuthenticationRequired,
                "需要登录",
            )
            .into_response(),
        ));
    };
    let auth = state.auth();
    let session = match auth.resolve(&session_token).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return Err(Box::new(
                api_error(
                    headers,
                    StatusCode::UNAUTHORIZED,
                    lux::ApiErrorCode::AuthenticationRequired,
                    "需要登录",
                )
                .into_response(),
            ));
        }
        Err(_) => return Err(Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response())),
    };
    let current_user_id = session.user.id.to_string();
    if scope_user_id.is_some_and(|scope_user_id| scope_user_id != current_user_id) {
        return Ok(());
    }
    let client_ip = if rule_type
        == crate::application::user_access_rules::UserAccessBlacklistRuleType::IpCidr
    {
        match admin_request_access_ip(headers, state).await {
            Ok(client_ip) => Some(client_ip),
            Err(()) => return Err(Box::new(user_access_blacklist_conflict(headers))),
        }
    } else {
        None
    };
    match crate::application::user_access_rules::user_access_blacklist_rule_matches_context(
        rule_type,
        rule_value,
        session.device_id.as_deref(),
        Some("lux web"),
        client_ip,
    ) {
        Ok(true) | Err(_) => Err(Box::new(user_access_blacklist_conflict(headers))),
        Ok(false) => Ok(()),
    }
}

pub(super) async fn admin_request_access_ip(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<std::net::IpAddr, ()> {
    crate::api::legacy::request_access_ip(headers, state)
        .await
        .map_err(|_| ())?
        .ok_or(())
}

pub(super) fn user_access_blacklist_conflict(headers: &HeaderMap) -> Response {
    api_error(
        headers,
        StatusCode::CONFLICT,
        lux::ApiErrorCode::VersionConflict,
        "规则会阻断当前管理员入口，或无法安全确认其影响",
    )
    .into_response()
}

pub(super) async fn admin_delete_global_user_access_blacklist_rule(
    headers: HeaderMap,
    Path(rule_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    delete_user_access_blacklist_rule(&headers, &state, None, rule_id).await
}

pub(super) async fn admin_delete_scoped_user_access_blacklist_rule(
    headers: HeaderMap,
    Path((user_id, rule_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
) -> Response {
    delete_user_access_blacklist_rule(&headers, &state, Some(user_id), rule_id).await
}

pub(super) async fn delete_user_access_blacklist_rule(
    headers: &HeaderMap,
    state: &ReadyAppState,
    user_id: Option<String>,
    rule_id: String,
) -> Response {
    let user_id = match validate_user_access_blacklist_scope(headers, state, user_id, true).await {
        Ok(user_id) => user_id,
        Err(response) => return *response,
    };
    let database = state.database();
    let scope = user_id.as_deref().map_or(
        crate::storage::UserAccessBlacklistRuleScope::Global,
        crate::storage::UserAccessBlacklistRuleScope::User,
    );
    match database
        .delete_user_access_blacklist_rule(scope, &rule_id)
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "黑名单规则不存在",
        )
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn validate_user_access_blacklist_scope(
    headers: &HeaderMap,
    state: &ReadyAppState,
    user_id: Option<String>,
    require_csrf: bool,
) -> Result<Option<String>, Box<Response>> {
    require_admin(headers, state, require_csrf).await?;
    let Some(user_id) = user_id else {
        return Ok(None);
    };
    let user_id = user_id
        .parse::<crate::domain::ids::UserId>()
        .map_err(|_| {
            Box::new(
                api_error(
                    headers,
                    StatusCode::BAD_REQUEST,
                    lux::ApiErrorCode::InvalidRequest,
                    "用户 ID 无效",
                )
                .into_response(),
            )
        })?
        .to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id).await {
        Ok(Some(_)) => Ok(Some(user_id)),
        Ok(None) => Err(Box::new(
            api_error(
                headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response(),
        )),
        Err(_) => Err(Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response())),
    }
}

pub(super) async fn admin_user_access_blacklist_creator(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Option<String> {
    if lux_api_key_from_headers(headers).is_some() {
        return None;
    }
    let session_token = request_cookie(headers, "lux_session")?;
    let auth = state.auth();
    auth.resolve(&session_token)
        .await
        .ok()
        .flatten()
        .map(|session| session.user.id.to_string())
}

pub(super) fn user_access_blacklist_rule_json(
    rule: &crate::storage::StoredUserAccessBlacklistRule,
) -> Value {
    json!({
        "id": rule.id,
        "userId": rule.user_id,
        "ruleType": rule.rule_type,
        "matchValue": rule.match_value,
        "isEnabled": rule.is_enabled,
        "createdBy": rule.created_by,
        "createdAt": rule.created_at,
        "updatedAt": rule.updated_at,
    })
}

pub(super) async fn admin_revoke_user_session(
    headers: HeaderMap,
    Path((user_id, session_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let Ok(session_id) = session_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "会话 ID 无效",
        )
        .into_response();
    };
    let user_id_string = user_id.to_string();
    let session_id_string = session_id.to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id_string).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let auth = state.auth();
    if let Some(current_token) = request_cookie(&headers, "lux_session") {
        match auth
            .is_current_session_for_admin(&user_id_string, &session_id_string, &current_token)
            .await
        {
            Ok(true) => {
                return api_error(
                    &headers,
                    StatusCode::BAD_REQUEST,
                    lux::ApiErrorCode::InvalidRequest,
                    "不能撤销当前会话，请使用退出登录",
                )
                .into_response();
            }
            Ok(false) => {}
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }

    match auth.revoke_session(&user_id, &session_id_string).await {
        Ok(true) => {
            record_audit_event(
                &state,
                &headers,
                "USER_SESSION_REVOKED",
                Some("web_session"),
                Some(&session_id_string),
                &json!({ "userId": user_id_string }).to_string(),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "活动会话不存在",
        )
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn admin_list_user_emby_login_sessions(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<AdminUserSessionsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let user_id = user_id.to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let auth = state.emby_auth();
    let page = query.page.unwrap_or(1).max(1);
    let page_size = i64::from(query.page_size.unwrap_or(50).clamp(1, 100));
    let offset = i64::from(page.saturating_sub(1)).saturating_mul(page_size);
    match auth
        .list_admin_login_sessions(&user_id, page_size, offset)
        .await
    {
        Ok((sessions, total_count)) => Json(json!({
            "sessions": sessions.iter().map(|session| json!({
                "id": session.id,
                "deviceId": session.device_id,
                "deviceName": session.device_name,
                "deviceType": session.device_type,
                "clientName": session.client_name,
                "clientVersion": session.client_version,
                "createdAt": session.created_at,
                "updatedAt": session.updated_at,
                "lastSeenAt": session.last_seen_at,
            })).collect::<Vec<_>>(),
            "page": page,
            "pageSize": page_size,
            "totalCount": total_count,
        }))
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn admin_list_user_activity(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<AdminUserActivityQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let user_id = user_id.to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }

    let event_type = match query.event_type.as_deref() {
        Some(value) => {
            let value = value.trim();
            if value.is_empty()
                || value.chars().count() > 128
                || value.chars().any(char::is_control)
            {
                return api_error(
                    &headers,
                    StatusCode::BAD_REQUEST,
                    lux::ApiErrorCode::InvalidRequest,
                    "用户活动查询参数无效",
                )
                .into_response();
            }
            Some(value.to_owned())
        }
        None => None,
    };
    if query.from_at.is_some_and(|value| value < 0)
        || query.to_at.is_some_and(|value| value < 0)
        || query
            .from_at
            .zip(query.to_at)
            .is_some_and(|(from, to)| from > to)
    {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户活动查询参数无效",
        )
        .into_response();
    }

    let page = query.page.unwrap_or(1).max(1);
    let page_size = query.page_size.unwrap_or(20).clamp(1, 100);
    let offset = page.saturating_sub(1).saturating_mul(page_size);
    match database
        .list_user_activity_events(crate::storage::UserActivityEventQuery {
            user_id: &user_id,
            event_type: event_type.as_deref(),
            from_at: query.from_at,
            to_at: query.to_at,
            offset,
            limit: page_size,
        })
        .await
    {
        Ok((events, total_count)) => Json(json!({
            "events": events.into_iter().map(|event| {
                let metadata = serde_json::from_str(&event.metadata_json)
                    .map(crate::observability::logs::redact_sensitive_log_values)
                    .unwrap_or_else(|_| json!({ "invalid": true }));
                let metadata = match metadata {
                    Value::Object(object) => Value::Object(object),
                    value => json!({ "value": value }),
                };
                json!({
                    "id": event.id,
                    "userId": event.user_id,
                    "actorUserId": event.actor_user_id,
                    "eventType": event.event_type,
                    "targetType": event.target_type,
                    "targetId": event.target_id,
                    "metadata": metadata,
                    "occurredAt": event.occurred_at,
                })
            }).collect::<Vec<_>>(),
            "page": page,
            "pageSize": page_size,
            "totalCount": total_count,
        }))
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn build_admin_playback_sessions_json(
    state: &ReadyAppState,
    sessions: &[crate::storage::StoredPlaybackSession],
    users: &[UserRecord],
    limit: usize,
) -> Result<Vec<Value>, StatusCode> {
    let database = state.database();
    let catalog = state.catalog();
    let playback_data = crate::application::admin_dashboard::dashboard_playback_data(
        database,
        Some(catalog),
        Some(state.ip_location()),
        sessions,
        users,
        limit,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(playback_data
        .iter()
        .map(|playback| {
            let can_stop = playback
                .web_session
                .as_ref()
                .is_some_and(|session| session.plan == "SERVER_HLS" && session.state == "ACTIVE");
            let mut value =
                crate::api::legacy::admin::admin_dashboard::dashboard_playback_item_json(
                    &playback.session,
                    &playback.item,
                    playback.series.as_ref(),
                    &playback.user_name,
                    playback.remote_ip_location.as_ref(),
                    playback.web_session.as_ref(),
                );
            value["canStop"] = json!(can_stop);
            value
        })
        .collect::<Vec<_>>())
}

pub(super) async fn admin_list_playback_sessions(
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<AdminUserSessionsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let database = state.database();
    let users = match state.user_store().list_users().await {
        Ok(users) => users,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let page = query.page.unwrap_or(1).max(1);
    let page_size = i64::from(query.page_size.unwrap_or(20).clamp(1, 100));
    let offset = i64::from(page.saturating_sub(1)).saturating_mul(page_size);
    let (sessions, total_count) = match database
        .list_current_playback_sessions_page(None, page_size, offset)
        .await
    {
        Ok(result) => result,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let sessions =
        match build_admin_playback_sessions_json(&state, &sessions, &users, page_size as usize)
            .await
        {
            Ok(sessions) => sessions,
            Err(status) => return status.into_response(),
        };
    Json(json!({
        "sessions": sessions,
        "page": page,
        "pageSize": page_size,
        "totalCount": total_count,
    }))
    .into_response()
}

pub(super) async fn admin_list_user_playback_sessions(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<AdminUserSessionsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let user_id = user_id.to_string();
    let database = state.database();
    let users = state.user_store();
    let user = match users.find_admin_profile_by_id(&user_id).await {
        Ok(Some(profile)) => profile.user,
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let page = query.page.unwrap_or(1).max(1);
    let page_size = i64::from(query.page_size.unwrap_or(20).clamp(1, 100));
    let offset = i64::from(page.saturating_sub(1)).saturating_mul(page_size);
    let (sessions, total_count) = match database
        .list_current_user_playback_sessions(&user_id, page_size, offset)
        .await
    {
        Ok(result) => result,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let sessions = match build_admin_playback_sessions_json(
        &state,
        &sessions,
        std::slice::from_ref(&user),
        page_size as usize,
    )
    .await
    {
        Ok(sessions) => sessions,
        Err(status) => return status.into_response(),
    };
    Json(json!({
        "sessions": sessions,
        "page": page,
        "pageSize": page_size,
        "totalCount": total_count,
    }))
    .into_response()
}

pub(super) async fn stop_admin_playback_session(
    headers: &HeaderMap,
    state: &ReadyAppState,
    playback_id: &str,
    expected_user_id: Option<&str>,
) -> Response {
    let Ok(playback_id) = playback_id.parse::<uuid::Uuid>() else {
        return api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "播放会话 ID 无效",
        )
        .into_response();
    };
    let playback_id = playback_id.to_string();
    let database = state.database();
    let playback = match database.find_playback_session_by_id(&playback_id).await {
        Ok(Some(playback))
            if expected_user_id.is_none_or(|user_id| playback.user_id == user_id)
                && playback.state != "STOPPED" =>
        {
            playback
        }
        Ok(_) => {
            return api_error(
                headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "当前播放会话不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let target_user_id = playback.user_id.clone();
    let web_sessions = match database
        .find_web_playback_sessions_for_playbacks(std::slice::from_ref(&playback.play_session_id))
        .await
    {
        Ok(sessions) => sessions,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let Some(web_session) = web_sessions.into_iter().find(|session| {
        session.user_id == target_user_id
            && session.item_id == playback.item_id
            && session.plan == "SERVER_HLS"
            && session.state == "ACTIVE"
    }) else {
        return api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "仅能停止 Lux 管理的服务端 HLS；直放或外部播放可能已交给播放器",
        )
        .into_response();
    };
    let web_playback = state.web_playback();
    if web_playback
        .stop(&web_session.id, &target_user_id)
        .await
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    record_audit_event(
        state,
        headers,
        "USER_PLAYBACK_STOPPED",
        Some("playback_session"),
        Some(&playback_id),
        &json!({ "userId": target_user_id }).to_string(),
    )
    .await;
    StatusCode::NO_CONTENT.into_response()
}

pub(super) async fn admin_stop_playback_session(
    headers: HeaderMap,
    Path(playback_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    stop_admin_playback_session(&headers, &state, &playback_id, None).await
}

pub(super) async fn admin_stop_user_playback_session(
    headers: HeaderMap,
    Path((user_id, playback_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let user_id = user_id.to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    stop_admin_playback_session(&headers, &state, &playback_id, Some(&user_id)).await
}

pub(super) async fn admin_revoke_user_emby_login_session(
    headers: HeaderMap,
    Path((user_id, session_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let Ok(session_id) = session_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "登录 ID 无效",
        )
        .into_response();
    };
    let user_id = user_id.to_string();
    let session_id = session_id.to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let auth = state.emby_auth();
    match auth.revoke_admin_login_session(&user_id, &session_id).await {
        Ok(true) => {
            record_audit_event(
                &state,
                &headers,
                "USER_EMBY_LOGIN_SESSION_REVOKED",
                Some("emby_login_session"),
                Some(&session_id),
                &json!({ "userId": user_id }).to_string(),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "Emby 登录凭证不存在或已撤销",
        )
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn admin_revoke_all_user_emby_login_sessions(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(user_id) = user_id.parse::<crate::domain::ids::UserId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户 ID 无效",
        )
        .into_response();
    };
    let user_id = user_id.to_string();
    let database = state.database();
    match database.find_user_by_id(&user_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "用户不存在",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let auth = state.emby_auth();
    match auth.revoke_all_admin_login_sessions(&user_id).await {
        Ok(revoked_count) => {
            if revoked_count > 0 {
                record_audit_event(
                    &state,
                    &headers,
                    "USER_EMBY_LOGIN_SESSIONS_REVOKED",
                    Some("user"),
                    Some(&user_id),
                    &json!({ "userId": user_id, "revokedCount": revoked_count }).to_string(),
                )
                .await;
            }
            Json(json!({ "revokedCount": revoked_count })).into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) fn invalid_user_permission_preset_request(headers: &HeaderMap) -> Response {
    api_error(
        headers,
        StatusCode::BAD_REQUEST,
        lux::ApiErrorCode::InvalidRequest,
        "权限预设请求无效",
    )
    .into_response()
}

pub(super) fn user_permission_preset_error(
    headers: &HeaderMap,
    error: crate::application::user_presets::UserPermissionPresetError,
) -> Response {
    use crate::application::user_presets::UserPermissionPresetError as PresetError;

    match error {
        PresetError::InvalidName
        | PresetError::InvalidDescription
        | PresetError::InvalidRole
        | PresetError::InvalidSnapshot => invalid_user_permission_preset_request(headers),
        PresetError::DuplicateName
        | PresetError::BuiltInPreset
        | PresetError::ConcurrentUpdate
        | PresetError::VersionConflict
        | PresetError::PresetLimitReached => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "权限预设已变化或与现有预设冲突",
        )
        .into_response(),
        PresetError::NotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "权限预设不存在",
        )
        .into_response(),
        PresetError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "权限预设暂时不可用",
        )
        .into_response(),
    }
}

pub(super) fn user_permission_preset_application_error(
    headers: &HeaderMap,
    error: crate::application::user_presets::UserPermissionPresetApplicationError,
) -> Response {
    use crate::application::user_presets::UserPermissionPresetApplicationError as ApplyError;

    match error {
        ApplyError::InvalidUserId | ApplyError::InvalidSnapshot => {
            invalid_user_permission_preset_request(headers)
        }
        ApplyError::NotFound | ApplyError::PresetNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "用户或权限预设不存在",
        )
        .into_response(),
        ApplyError::LastManager => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "不能移除最后一个服务器管理账户",
        )
        .into_response(),
        ApplyError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "权限预设暂时不可用",
        )
        .into_response(),
    }
}
