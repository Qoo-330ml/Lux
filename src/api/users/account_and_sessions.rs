use super::*;

pub(in super::super) async fn auth_me(
    WebPrincipal(principal): WebPrincipal,
    State(state): State<ReadyAppState>,
) -> Json<Value> {
    let server_name = current_emby_server_name(&state).await;
    match principal {
        crate::auth::users::AuthenticationPrincipal::SharedAdminApiKey => Json(json!({
            "principal": {
                "type": "shared_admin_api_key",
                "permissions": {
                    "canManageServer": principal.can_manage_server(),
                    "canRemoteAccess": principal.can_remote_access(),
                },
            },
            "serverName": server_name,
            "imageVariantsEnabled": false,
        })),
        crate::auth::users::AuthenticationPrincipal::User(user) => {
            let image_variants_available = state.image_variants().enabled();
            Json(json!({
                "user": user_json(&user),
                "serverName": server_name,
                "imageVariantsEnabled": image_variants_available,
            }))
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct AuthProfilePatch {
    pub(super) display_name: Option<String>,
    pub(super) email: Option<String>,
}

pub(super) fn account_profile_json(
    profile: &crate::auth::users::AdminUserProfile,
    pending_email: Option<&str>,
) -> Value {
    let mut user = user_json(&profile.user);
    user["email"] = json!(profile.email);
    user["emailVerifiedAt"] = json!(profile.email_verified_at);
    user["pendingEmail"] = json!(pending_email);
    json!({ "user": user })
}

pub(in super::super) async fn auth_account_profile(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let database = state.database();
    let users = state.user_store();
    let user_id = user.id.to_string();
    let now = super::playback::current_unix_timestamp();
    let (profile, pending_email) = tokio::try_join!(
        async {
            users
                .find_admin_profile_by_id(&user_id)
                .await
                .map_err(|_| ApiError::from(StatusCode::SERVICE_UNAVAILABLE))?
                .ok_or_else(|| ApiError::from(StatusCode::NOT_FOUND))
        },
        async {
            pending_user_email_change(database, &user_id, now)
                .await
                .api_err(&headers)
                .map(|pending| pending.map(|pending| pending.pending_email))
        },
    )?;
    Ok((
        [("Cache-Control", "no-store")],
        Json(account_profile_json(&profile, pending_email.as_deref())),
    )
        .into_response())
}

pub(in super::super) async fn auth_update_account_profile(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthProfilePatch>,
) -> ApiResult {
    let database = state.database();
    let users = state.user_store();
    let user_id = user.id.to_string();
    let current_profile = users
        .find_admin_profile_by_id(&user_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if let Some(email) = request.email.as_deref().map(str::trim) {
        if email.is_empty() {
            clear_user_email_change(
                database,
                &user_id,
                super::playback::current_unix_timestamp(),
            )
            .await
            .api_err(&headers)?;
        } else {
            let is_unchanged_verified_email =
                current_profile.email.as_deref().is_some_and(|current| {
                    current_profile.email_verified_at.is_some()
                        && current.eq_ignore_ascii_case(email)
                });
            if !is_unchanged_verified_email {
                let config_dir = state
                    .config_dir
                    .as_deref()
                    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
                request_user_email_change(
                    database,
                    config_dir,
                    &state.keyed_rate_limiter,
                    &user_id,
                    email,
                    super::playback::current_unix_timestamp(),
                )
                .await
                .api_err(&headers)?;
            }
        }
    }
    let now = super::playback::current_unix_timestamp();
    let (profile, pending_email) = tokio::try_join!(
        async {
            if let Some(display_name) = request.display_name.as_deref() {
                users
                    .update_profile(&user_id, Some(display_name), None)
                    .await
                    .map_err(|_| ApiError::service_unavailable(&headers, "账户资料暂时无法保存"))?
                    .ok_or_else(|| ApiError::from(StatusCode::NOT_FOUND))
            } else {
                users
                    .find_admin_profile_by_id(&user_id)
                    .await
                    .map_err(|_| ApiError::from(StatusCode::SERVICE_UNAVAILABLE))?
                    .ok_or_else(|| ApiError::from(StatusCode::NOT_FOUND))
            }
        },
        async {
            pending_user_email_change(database, &user_id, now)
                .await
                .api_err(&headers)
                .map(|pending| pending.map(|pending| pending.pending_email))
        },
    )?;
    Ok((
        [("Cache-Control", "no-store")],
        Json(account_profile_json(&profile, pending_email.as_deref())),
    )
        .into_response())
}

pub(in super::super) async fn auth_resend_account_email_change(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let database = state.database();
    let user_id = user.id.to_string();
    let pending = pending_user_email_change(
        database,
        &user_id,
        super::playback::current_unix_timestamp(),
    )
    .await
    .api_err(&headers)?;
    let Some(pending) = pending else {
        return Ok((
            StatusCode::ACCEPTED,
            [("Cache-Control", "no-store")],
            Json(json!({ "accepted": true })),
        )
            .into_response());
    };
    let config_dir = state
        .config_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    resend_user_email_change(
        database,
        config_dir,
        &state.keyed_rate_limiter,
        &user_id,
        &pending,
        super::playback::current_unix_timestamp(),
    )
    .await
    .api_err(&headers)?;
    Ok((
        StatusCode::ACCEPTED,
        [("Cache-Control", "no-store")],
        Json(json!({ "accepted": true })),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct AuthAccountEmailVerificationRequest {
    pub(super) token: String,
}

pub(in super::super) async fn auth_verify_account_email_change(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthAccountEmailVerificationRequest>,
) -> ApiResult {
    let database = state.database();
    let config_dir = state
        .config_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    verify_user_email_change(
        database,
        config_dir,
        &user.id.to_string(),
        &request.token,
        super::playback::current_unix_timestamp(),
    )
    .await
    .api_err(&headers)?;
    Ok((
        StatusCode::OK,
        [("Cache-Control", "no-store")],
        Json(json!({ "verified": true })),
    )
        .into_response())
}

pub(in super::super) async fn auth_settings(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let database = state.database();
    let libraries = state.libraries();
    let user_id = user.id.to_string();
    let (preferences, (use_admin_library_order, library_order_forced)) = tokio::try_join!(
        async {
            get_account_preferences(database, &user_id)
                .await
                .api_err(&headers)
        },
        async {
            libraries
                .uses_admin_library_order(&user_id, user.is_admin)
                .await
                .map_err(|_| ApiError::from(StatusCode::SERVICE_UNAVAILABLE))
        },
    )?;
    Ok(Json(json!({
        "playedPercent": preferences.played_percent,
        "preferencesVersion": preferences.version,
        "useAdminLibraryOrder": use_admin_library_order,
        "libraryOrderForced": library_order_forced,
    })))
}

pub(in super::super) async fn auth_account_preferences(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let database = state.database();
    let user_id = user.id.to_string();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let (mut preferences, accessible_library_ids) = tokio::try_join!(
        async {
            get_account_preferences(database, &user_id)
                .await
                .api_err(&headers)
        },
        async {
            library_order_access_scope(&state, principal)
                .await
                .map_err(ApiError::from)
        },
    )?;
    preferences
        .library_order
        .retain(|library_id| accessible_library_ids.contains(library_id));
    Ok(Json(preferences).into_response())
}

pub(in super::super) async fn auth_update_account_preferences(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(mut request): Json<UpdateAccountPreferences>,
) -> ApiResult {
    let database = state.database();
    let accessible_library_ids =
        library_order_access_scope(&state, AccessPrincipal::new(user.id, user.is_admin)).await?;
    if let Some(requested_order) = request.library_order.as_deref() {
        let order = state
            .libraries()
            .normalize_library_order(requested_order, &accessible_library_ids)
            .await
            .map_err(|error| match error {
                LibraryServiceError::InvalidLibraryOrder(message) => {
                    ApiError::bad_request(&headers, &message)
                }
                _ => StatusCode::SERVICE_UNAVAILABLE.into(),
            })?;
        request.library_order = Some(order);
    }
    let mut preferences = update_account_preferences(database, &user.id.to_string(), request)
        .await
        .api_err(&headers)?;
    preferences
        .library_order
        .retain(|library_id| accessible_library_ids.contains(library_id));
    state.home().invalidate_user(&user.id.to_string());
    state
        .user_events
        .publish_home_coalesced_for(&user.id.to_string())
        .await;
    Ok(Json(preferences).into_response())
}

impl IntoApiError for AccountPreferencesError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(account_preferences_error(headers, self))
    }
}

impl IntoApiError for UserEmailVerificationError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(user_email_verification_error(headers, self))
    }
}

pub(super) fn account_preferences_error(
    headers: &HeaderMap,
    error: AccountPreferencesError,
) -> Response {
    let (status, code, message) = match error {
        AccountPreferencesError::InvalidPreferences => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "账户偏好设置无效",
        ),
        AccountPreferencesError::VersionConflict => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::VersionConflict,
            "账户偏好已在其他页面更新，请重新加载后重试",
        ),
        AccountPreferencesError::UserUnavailable => (
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "账户不可用",
        ),
        AccountPreferencesError::Storage(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "账户偏好暂时不可用",
        ),
    };
    api_error(headers, status, code, message).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct AuthSettingsPatch {
    pub(super) played_percent: Option<i64>,
    pub(super) use_admin_library_order: Option<bool>,
    pub(super) expected_version: Option<i64>,
}

pub(in super::super) async fn auth_update_settings(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthSettingsPatch>,
) -> JsonResult {
    if request
        .played_percent
        .is_some_and(|played_percent| !(1..=100).contains(&played_percent))
    {
        return Err(ApiError::bad_request(
            &headers,
            "自动标记已看百分比必须在 1 到 100 之间",
        ));
    }
    let database = state.database();
    let mut preferences = get_account_preferences(database, &user.id.to_string())
        .await
        .api_err(&headers)?;
    if request
        .expected_version
        .is_some_and(|expected| expected != preferences.version)
    {
        return Err(AccountPreferencesError::VersionConflict.into_api_error(&headers));
    }
    if let Some(played_percent) = request.played_percent {
        preferences = update_account_preferences(
            database,
            &user.id.to_string(),
            UpdateAccountPreferences {
                expected_version: request.expected_version.unwrap_or(preferences.version),
                theme: preferences.theme.clone(),
                accent_color: preferences.accent_color.clone(),
                show_media_libraries: preferences.show_media_libraries,
                show_continue_watching: preferences.show_continue_watching,
                audio_language: preferences.audio_language.clone(),
                subtitle_language: preferences.subtitle_language.clone(),
                auto_play_next_episode: preferences.auto_play_next_episode,
                library_order: None,
                played_percent: Some(played_percent),
            },
        )
        .await
        .api_err(&headers)?;
        // The auto-played threshold decides which items continue watching keeps.
        state.home().invalidate_user(&user.id.to_string());
    }
    if let Some(use_admin_library_order) = request.use_admin_library_order {
        database
            .set_user_uses_admin_library_order(&user.id.to_string(), use_admin_library_order)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        state.home().invalidate_user(&user.id.to_string());
        state
            .user_events
            .publish_home_coalesced_for(&user.id.to_string())
            .await;
    }
    let (use_admin_library_order, library_order_forced) = state
        .libraries()
        .uses_admin_library_order(&user.id.to_string(), user.is_admin)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "playedPercent": preferences.played_percent,
        "preferencesVersion": preferences.version,
        "useAdminLibraryOrder": use_admin_library_order,
        "libraryOrderForced": library_order_forced,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct AuthPasswordPatch {
    pub(super) current_password: String,
    pub(super) new_password: String,
}

pub(in super::super) async fn auth_update_password(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthPasswordPatch>,
) -> ApiResult<StatusCode> {
    if request.current_password.is_empty() || request.new_password.is_empty() {
        return Err(ApiError::bad_request(&headers, "当前密码和新密码不能为空"));
    }
    let auth = state.auth();
    // Keep the caller's own session or client token usable after the change; every other credential is revoked.
    let (keep_session_token_hash, keep_access_token_hash) =
        if let Some(token) = lux_user_token_from_headers(&headers) {
            (None, Some(EmbyAuthService::token_hash(&token)))
        } else {
            (
                request_cookie(&headers, "lux_session")
                    .map(|token| crate::auth::sessions::WebAuthService::session_token_hash(&token)),
                None,
            )
        };
    let changed = auth
        .change_password(
            &user.id,
            &request.current_password,
            &request.new_password,
            keep_session_token_hash.as_deref(),
            keep_access_token_hash.as_deref(),
        )
        .await
        .map_err(|_| ApiError::service_unavailable(&headers, "密码修改暂时不可用"))?;
    if !changed {
        return Err(ApiError::new(
            &headers,
            StatusCode::UNAUTHORIZED,
            lux::ApiErrorCode::InvalidCredentials,
            "当前密码错误",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn user_library_order_response(
    library_order: Vec<String>,
    preferences_version: i64,
) -> Response {
    Json(json!({
        "libraryOrder": library_order,
        "preferencesVersion": preferences_version,
    }))
    .into_response()
}

pub(super) async fn effective_library_order(
    libraries: &crate::application::libraries::LibraryService,
    user_id: &str,
    is_admin: bool,
    accessible_library_ids: &[String],
) -> Result<Vec<String>, LibraryServiceError> {
    libraries
        .saved_library_order_for_user(user_id, is_admin, accessible_library_ids)
        .await
}

pub(super) async fn library_order_access_scope(
    state: &ReadyAppState,
    principal: AccessPrincipal,
) -> Result<Vec<String>, StatusCode> {
    let access = state.access();
    let catalog = state.catalog();
    let (mut library_ids, collection_count) = tokio::try_join!(
        async {
            access
                .accessible_library_ids(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            catalog
                .count_global_collection_cards(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    )?;
    if collection_count > 0 {
        library_ids.push(crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned());
    }
    Ok(library_ids)
}

pub(in super::super) async fn auth_library_order(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let libraries = state.libraries();
    let database = state.database();
    let user_id = user.id.to_string();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let (preferences, accessible_library_ids) = tokio::try_join!(
        async {
            get_account_preferences(database, &user_id)
                .await
                .api_err(&headers)
        },
        async {
            library_order_access_scope(&state, principal)
                .await
                .map_err(ApiError::from)
        },
    )?;
    let library_order =
        effective_library_order(libraries, &user_id, user.is_admin, &accessible_library_ids)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(user_library_order_response(
        library_order,
        preferences.version,
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LibraryOrderPatch {
    pub(super) library_order: Vec<String>,
    pub(super) expected_version: Option<i64>,
}

pub(in super::super) async fn auth_update_library_order(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<LibraryOrderPatch>,
) -> ApiResult {
    if request.library_order.len() > 1024 {
        return Err(ApiError::bad_request(&headers, "媒体库排序数量超出上限"));
    }
    let libraries = state.libraries();
    let database = state.database();
    let user_id = user.id.to_string();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let (preferences, accessible_library_ids, (use_admin_library_order, _)) = tokio::try_join!(
        async {
            get_account_preferences(database, &user_id)
                .await
                .api_err(&headers)
        },
        async {
            library_order_access_scope(&state, principal)
                .await
                .map_err(ApiError::from)
        },
        async {
            libraries
                .uses_admin_library_order(&user_id, user.is_admin)
                .await
                .map_err(|_| ApiError::from(StatusCode::SERVICE_UNAVAILABLE))
        },
    )?;
    if request
        .expected_version
        .is_some_and(|expected| expected != preferences.version)
    {
        return Err(AccountPreferencesError::VersionConflict.into_api_error(&headers));
    }
    if use_admin_library_order && !user.is_admin {
        let library_order =
            effective_library_order(libraries, &user_id, user.is_admin, &accessible_library_ids)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return Ok(user_library_order_response(
            library_order,
            preferences.version,
        ));
    }
    let library_order = libraries
        .normalize_library_order(&request.library_order, &accessible_library_ids)
        .await
        .map_err(|error| match error {
            LibraryServiceError::InvalidLibraryOrder(message) => {
                ApiError::bad_request(&headers, &message)
            }
            _ => StatusCode::SERVICE_UNAVAILABLE.into(),
        })?;
    let updated = update_account_preferences(
        database,
        &user.id.to_string(),
        UpdateAccountPreferences {
            expected_version: request.expected_version.unwrap_or(preferences.version),
            theme: preferences.theme,
            accent_color: preferences.accent_color,
            show_media_libraries: preferences.show_media_libraries,
            show_continue_watching: preferences.show_continue_watching,
            audio_language: preferences.audio_language,
            subtitle_language: preferences.subtitle_language,
            auto_play_next_episode: preferences.auto_play_next_episode,
            library_order: Some(library_order),
            played_percent: None,
        },
    )
    .await
    .api_err(&headers)?;
    state.home().invalidate_user(&user.id.to_string());
    state
        .user_events
        .publish_home_coalesced_for(&user.id.to_string())
        .await;
    Ok(user_library_order_response(
        updated.library_order,
        updated.version,
    ))
}

pub(in super::super) async fn auth_avatar(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let avatar = state.user_avatars().load(user.id).await.api_err(&headers)?;
    let response = match avatar {
        Some(avatar) => Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, avatar.content_type)
            .header(CACHE_CONTROL, "private, no-cache")
            .body(Body::from(avatar.bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(CACHE_CONTROL, "private, no-cache")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    };
    Ok(response)
}

pub(in super::super) async fn auth_update_avatar(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> JsonResult {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    state
        .user_avatars()
        .store(user.id, content_type, &body)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "avatarUrl": "/api/v1/auth/avatar",
    })))
}

pub(in super::super) async fn auth_sessions(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let auth = state.auth();
    let emby_auth = state.emby_auth();
    let client_token = lux_user_token_from_headers(&headers);
    let current_web_token = if client_token.is_some() {
        String::new()
    } else {
        request_cookie(&headers, "lux_session").unwrap_or_default()
    };
    let user_id = user.id.to_string();
    let (web_sessions, current_client_session_id, (client_sessions, _)) = tokio::try_join!(
        async {
            auth.list_sessions(&user.id, &current_web_token)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            match client_token.as_deref() {
                Some(token) => emby_auth
                    .current_login_session_id(&user.id, token)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
                None => Ok(None),
            }
        },
        async {
            emby_auth
                .list_admin_login_sessions(&user_id, 100, 0)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    )?;
    let mut sessions = web_sessions
        .into_iter()
        .map(|session| {
            json!({
                "id": session.id,
                "sessionKind": "WEB",
                "deviceId": Value::Null,
                "deviceName": Value::Null,
                "deviceType": Value::Null,
                "clientName": Value::Null,
                "clientVersion": Value::Null,
                "createdAt": session.created_at,
                "updatedAt": session.updated_at,
                "expiresAt": session.expires_at,
                "lastSeenAt": session.last_seen_at,
                "isCurrent": session.is_current,
            })
        })
        .collect::<Vec<_>>();
    sessions.extend(client_sessions.into_iter().map(|session| {
        let is_current = current_client_session_id.as_deref() == Some(session.id.as_str());
        json!({
            "id": session.id,
            "sessionKind": "CLIENT_TOKEN",
            "deviceId": session.device_id,
            "deviceName": session.device_name,
            "deviceType": session.device_type,
            "clientName": session.client_name,
            "clientVersion": session.client_version,
            "createdAt": session.created_at,
            "updatedAt": session.updated_at,
            "expiresAt": Value::Null,
            "lastSeenAt": session.last_seen_at,
            "isCurrent": is_current,
        })
    }));
    Ok(Json(json!({ "sessions": sessions })))
}

pub(in super::super) async fn auth_revoke_session(
    WebCsrfUser(user): WebCsrfUser,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let auth = state.auth();
    let emby_auth = state.emby_auth();
    if let Some(token) = lux_user_token_from_headers(&headers) {
        let current_id = emby_auth
            .current_login_session_id(&user.id, &token)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if current_id.as_deref() == Some(session_id.as_str()) {
            return Err(ApiError::bad_request(
                &headers,
                "不能撤销当前会话，请使用退出登录",
            ));
        }
    } else if let Some(session_token) = request_cookie(&headers, "lux_session") {
        let sessions = auth
            .list_sessions(&user.id, &session_token)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if sessions
            .iter()
            .any(|entry| entry.id == session_id && entry.is_current)
        {
            return Err(ApiError::bad_request(
                &headers,
                "不能撤销当前会话，请使用退出登录",
            ));
        }
    }
    if auth
        .revoke_session(&user.id, &session_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Ok(StatusCode::NO_CONTENT);
    }
    if emby_auth
        .revoke_admin_login_session(&user.id.to_string(), &session_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Ok(StatusCode::NO_CONTENT);
    }
    Err(ApiError::not_found(&headers, "会话不存在"))
}

pub(in super::super) async fn auth_logout(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let auth = state.auth();
    let session_token = request_cookie(&headers, "lux_session").ok_or_else(|| {
        ApiError::new(
            &headers,
            StatusCode::UNAUTHORIZED,
            lux::ApiErrorCode::AuthenticationRequired,
            "需要登录",
        )
    })?;
    let session = resolve_web_session_for_request(&headers, &state, auth, &session_token)
        .await
        .map_err(|_| ApiError::service_unavailable(&headers, "认证暂时不可用"))?
        .ok_or_else(|| {
            ApiError::new(
                &headers,
                StatusCode::UNAUTHORIZED,
                lux::ApiErrorCode::AuthenticationRequired,
                "需要登录",
            )
        })?;
    verify_web_csrf_header(&headers, auth, &session)?;
    auth.logout(&session_token)
        .await
        .map_err(|_| ApiError::service_unavailable(&headers, "退出登录暂时不可用"))?;

    let mut response_headers = HeaderMap::new();
    let secure_cookie = secure_cookie_for_request(&headers, &state.remote_access);
    if let Some(cookie) = build_cookie("lux_session", "", true, Some(0), secure_cookie) {
        response_headers.append(SET_COOKIE, cookie);
    }
    if let Some(cookie) = build_cookie("lux_csrf", "", false, Some(0), secure_cookie) {
        response_headers.append(SET_COOKIE, cookie);
    }
    Ok((StatusCode::NO_CONTENT, response_headers).into_response())
}

pub(in super::super) async fn require_web_user(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<UserRecord, Box<Response>> {
    require_web_user_observing_device(headers, state, true).await
}

/// Revalidates an already-authenticated request without recording a device observation.
///
/// The cookie branch of [`require_web_principal`] upserts `user_devices` (the login-time device
/// inventory); a long-lived connection that revalidates every 45 s must not turn that inventory
/// into a heartbeat, so the WS revalidation uses this variant. Every lookup and every permission
/// check is the same, only the observation write is skipped.
pub(in super::super) async fn require_web_user_read_only(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<UserRecord, Box<Response>> {
    require_web_user_observing_device(headers, state, false).await
}

pub(in super::super) enum ResolvedWebPrincipal {
    SharedAdminApiKey(crate::auth::users::AuthenticationPrincipal),
    ClientTokenUser {
        user: UserRecord,
        client_ip: Option<std::net::IpAddr>,
    },
    CookieSession {
        session: AuthenticatedSession,
        client_ip: Option<std::net::IpAddr>,
    },
}

pub(crate) struct AuthenticatedWebRequest {
    pub(crate) user: UserRecord,
    pub(crate) session_device_id: Option<String>,
    pub(crate) client_ip: Option<std::net::IpAddr>,
    pub(crate) is_client_token: bool,
}

pub(in super::super) fn verify_web_csrf_header(
    headers: &HeaderMap,
    auth: &crate::auth::sessions::WebAuthService,
    session: &AuthenticatedSession,
) -> Result<(), Box<Response>> {
    let Some(csrf_token) = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
    else {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::CsrfFailed,
                "CSRF 校验失败",
            )
            .into_response(),
        ));
    };
    if !auth.verify_csrf(session, csrf_token) {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::CsrfFailed,
                "CSRF 校验失败",
            )
            .into_response(),
        ));
    }
    Ok(())
}

pub(super) async fn require_web_user_observing_device(
    headers: &HeaderMap,
    state: &ReadyAppState,
    record_device: bool,
) -> Result<UserRecord, Box<Response>> {
    match resolve_web_principal_observing_device(headers, state, record_device).await? {
        ResolvedWebPrincipal::ClientTokenUser { user, .. } => Ok(user),
        ResolvedWebPrincipal::CookieSession { session, .. } => Ok(session.user),
        ResolvedWebPrincipal::SharedAdminApiKey(_) => Err(Box::new(
            api_error(
                headers,
                StatusCode::UNAUTHORIZED,
                lux::ApiErrorCode::AuthenticationRequired,
                "需要用户身份",
            )
            .into_response(),
        )),
    }
}

pub(in super::super) async fn require_web_request(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<AuthenticatedWebRequest, Box<Response>> {
    match resolve_web_principal_observing_device(headers, state, true).await? {
        ResolvedWebPrincipal::SharedAdminApiKey(_) => Err(Box::new(
            api_error(
                headers,
                StatusCode::UNAUTHORIZED,
                lux::ApiErrorCode::AuthenticationRequired,
                "需要用户身份",
            )
            .into_response(),
        )),
        ResolvedWebPrincipal::ClientTokenUser { user, client_ip } => Ok(AuthenticatedWebRequest {
            user,
            session_device_id: None,
            client_ip,
            is_client_token: true,
        }),
        ResolvedWebPrincipal::CookieSession { session, client_ip } => Ok(AuthenticatedWebRequest {
            user: session.user,
            session_device_id: session.device_id,
            client_ip,
            is_client_token: false,
        }),
    }
}

pub(in super::super) async fn require_web_request_with_csrf(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<AuthenticatedWebRequest, Box<Response>> {
    match resolve_web_principal_observing_device(headers, state, true).await? {
        ResolvedWebPrincipal::SharedAdminApiKey(_) => Err(Box::new(
            api_error(
                headers,
                StatusCode::UNAUTHORIZED,
                lux::ApiErrorCode::AuthenticationRequired,
                "需要用户身份",
            )
            .into_response(),
        )),
        ResolvedWebPrincipal::ClientTokenUser { user, client_ip } => Ok(AuthenticatedWebRequest {
            user,
            session_device_id: None,
            client_ip,
            is_client_token: true,
        }),
        ResolvedWebPrincipal::CookieSession { session, client_ip } => {
            verify_web_csrf_header(headers, state.auth(), &session)?;
            Ok(AuthenticatedWebRequest {
                user: session.user,
                session_device_id: session.device_id,
                client_ip,
                is_client_token: false,
            })
        }
    }
}

pub(in super::super) async fn require_web_user_with_csrf(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<UserRecord, Box<Response>> {
    require_web_request_with_csrf(headers, state)
        .await
        .map(|authenticated| authenticated.user)
}

pub(in super::super) async fn resolve_web_principal_for_request(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<ResolvedWebPrincipal, Box<Response>> {
    resolve_web_principal_observing_device(headers, state, true).await
}

pub(in super::super) async fn resolve_web_principal_read_only(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<ResolvedWebPrincipal, Box<Response>> {
    resolve_web_principal_observing_device(headers, state, false).await
}

pub(super) async fn resolve_web_session_for_request(
    headers: &HeaderMap,
    state: &ReadyAppState,
    auth: &crate::auth::sessions::WebAuthService,
    session_token: &str,
) -> Result<Option<AuthenticatedSession>, crate::auth::sessions::WebAuthError> {
    Ok(
        resolve_web_session_with_ip(headers, state, auth, session_token)
            .await?
            .0,
    )
}

pub(super) async fn resolve_web_session_with_ip(
    headers: &HeaderMap,
    state: &ReadyAppState,
    auth: &crate::auth::sessions::WebAuthService,
    session_token: &str,
) -> Result<
    (Option<AuthenticatedSession>, Option<std::net::IpAddr>),
    crate::auth::sessions::WebAuthError,
> {
    let client_ip = super::request_access_ip(headers, state)
        .await
        .map_err(|_| crate::auth::sessions::WebAuthError::AccessRulesUnavailable)?;
    let session = auth.resolve_with_ip(session_token, client_ip).await?;
    Ok((session, client_ip))
}

pub(in super::super) async fn require_web_principal(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<crate::auth::users::AuthenticationPrincipal, Box<Response>> {
    match resolve_web_principal_observing_device(headers, state, true).await? {
        ResolvedWebPrincipal::SharedAdminApiKey(principal) => Ok(principal),
        ResolvedWebPrincipal::ClientTokenUser { user, .. } => {
            Ok(crate::auth::users::AuthenticationPrincipal::User(user))
        }
        ResolvedWebPrincipal::CookieSession { session, .. } => Ok(
            crate::auth::users::AuthenticationPrincipal::User(session.user),
        ),
    }
}

/// The shared body of [`require_web_principal`]; `record_device` only controls whether the cookie
/// branch upserts `user_devices`.
pub(super) async fn resolve_web_principal_observing_device(
    headers: &HeaderMap,
    state: &ReadyAppState,
    record_device: bool,
) -> Result<ResolvedWebPrincipal, Box<Response>> {
    if has_client_token(headers) {
        if let Some(principal) = resolve_shared_admin_api_key(headers, state).await? {
            let remote = match super::request_is_remote(headers, state).await {
                Ok(remote) => remote,
                Err(_) => {
                    return Err(Box::new(
                        api_error(
                            headers,
                            StatusCode::SERVICE_UNAVAILABLE,
                            lux::ApiErrorCode::DatabaseUnavailable,
                            "认证暂时不可用",
                        )
                        .into_response(),
                    ));
                }
            };
            if remote && !principal.can_remote_access() {
                return Err(Box::new(
                    api_error(
                        headers,
                        StatusCode::FORBIDDEN,
                        lux::ApiErrorCode::PermissionDenied,
                        "当前主体不允许远程访问",
                    )
                    .into_response(),
                ));
            }
            return Ok(ResolvedWebPrincipal::SharedAdminApiKey(principal));
        }
        let Some(token) = lux_user_token_from_headers(headers) else {
            return Err(Box::new(
                api_error(
                    headers,
                    StatusCode::UNAUTHORIZED,
                    lux::ApiErrorCode::AuthenticationRequired,
                    "需要有效的客户端令牌",
                )
                .into_response(),
            ));
        };
        let auth = state.emby_auth();
        let client_ip = match super::request_access_ip(headers, state).await {
            Ok(client_ip) => client_ip,
            Err(_) => {
                return Err(Box::new(
                    api_error(
                        headers,
                        StatusCode::SERVICE_UNAVAILABLE,
                        lux::ApiErrorCode::DatabaseUnavailable,
                        "认证暂时不可用",
                    )
                    .into_response(),
                ));
            }
        };
        return match auth.resolve_token_with_ip(&token, client_ip).await {
            Ok(Some(user)) => {
                if state.remote_access.is_remote_address(client_ip) && !user.can_remote_access {
                    Err(Box::new(
                        api_error(
                            headers,
                            StatusCode::FORBIDDEN,
                            lux::ApiErrorCode::PermissionDenied,
                            "当前管理员不允许远程访问",
                        )
                        .into_response(),
                    ))
                } else {
                    Ok(ResolvedWebPrincipal::ClientTokenUser { user, client_ip })
                }
            }
            Ok(None) => Err(Box::new(
                api_error(
                    headers,
                    StatusCode::UNAUTHORIZED,
                    lux::ApiErrorCode::AuthenticationRequired,
                    "需要有效的客户端令牌",
                )
                .into_response(),
            )),
            Err(crate::auth::emby::EmbyAuthError::AccessRulesUnavailable) => Err(Box::new(
                api_error(
                    headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::DatabaseUnavailable,
                    "认证暂时不可用",
                )
                .into_response(),
            )),
            Err(_) => Err(Box::new(
                api_error(
                    headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::DatabaseUnavailable,
                    "认证暂时不可用",
                )
                .into_response(),
            )),
        };
    }
    let auth = state.auth();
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
    // One rules query covers the IP, device and client checks the request would otherwise run
    // as two separate statements.
    let client_ip = match super::request_access_ip(headers, state).await {
        Ok(client_ip) => client_ip,
        Err(_) => {
            return Err(Box::new(
                api_error(
                    headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::DatabaseUnavailable,
                    "访问规则暂时无法读取",
                )
                .into_response(),
            ));
        }
    };
    match auth.resolve_principal(&session_token, client_ip).await {
        Ok(crate::auth::sessions::PrincipalResolution::Session(session)) => {
            if state.remote_access.is_remote_address(client_ip) && !session.user.can_remote_access {
                return Err(Box::new(
                    api_error(
                        headers,
                        StatusCode::FORBIDDEN,
                        lux::ApiErrorCode::PermissionDenied,
                        "当前账户不允许远程访问",
                    )
                    .into_response(),
                ));
            }
            let user_id = session.user.id.to_string();
            if record_device {
                let device_id = session
                    .device_id
                    .clone()
                    .or_else(|| web_login_device_id(headers));
                record_web_device_observation(state, &user_id, device_id.as_deref(), client_ip)
                    .await;
            }
            Ok(ResolvedWebPrincipal::CookieSession {
                session: *session,
                client_ip,
            })
        }
        Ok(crate::auth::sessions::PrincipalResolution::AccessDenied) => {
            if auth.logout(&session_token).await.is_err() {
                return Err(Box::new(
                    api_error(
                        headers,
                        StatusCode::SERVICE_UNAVAILABLE,
                        lux::ApiErrorCode::DatabaseUnavailable,
                        "登录状态暂时无法更新",
                    )
                    .into_response(),
                ));
            }
            Err(Box::new(
                api_error(
                    headers,
                    StatusCode::FORBIDDEN,
                    lux::ApiErrorCode::PermissionDenied,
                    "当前设备或客户端已被禁止访问",
                )
                .into_response(),
            ))
        }
        Ok(crate::auth::sessions::PrincipalResolution::Unauthenticated) => Err(Box::new(
            api_error(
                headers,
                StatusCode::UNAUTHORIZED,
                lux::ApiErrorCode::AuthenticationRequired,
                "需要登录",
            )
            .into_response(),
        )),
        Err(_) => Err(Box::new(
            api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "认证暂时不可用",
            )
            .into_response(),
        )),
    }
}

#[allow(dead_code)]
pub(in super::super) async fn require_web_csrf(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<(), Box<Response>> {
    require_web_user_with_csrf(headers, state).await.map(|_| ())
}

pub(in super::super) fn has_client_token(headers: &HeaderMap) -> bool {
    lux_api_key_from_headers(headers).is_some() || lux_user_token_from_headers(headers).is_some()
}

pub(in super::super) fn lux_user_token_from_headers(headers: &HeaderMap) -> Option<String> {
    ["X-Lux-Token", "X-Emby-Token", "X-MediaBrowser-Token"]
        .into_iter()
        .find_map(|name| headers.get(name).and_then(|value| value.to_str().ok()))
        .and_then(parse_lux_user_token)
        .or_else(|| {
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
}

pub(super) fn parse_lux_user_token(value: &str) -> Option<String> {
    let value = value.trim();
    let value = value.strip_prefix("Bearer ").unwrap_or(value).trim();
    (!value.is_empty()).then(|| value.to_owned())
}
