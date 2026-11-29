use super::*;

pub(in super::super) async fn auth_me(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Some(candidate) = lux_api_key_from_headers(&headers) {
        let service = state.admin_api_key();
        match service.resolve_principal(&candidate).await {
            Ok(Some(principal)) => {
                let remote = match super::request_is_remote(&headers, &state).await {
                    Ok(remote) => remote,
                    Err(_) => {
                        return api_error(
                            &headers,
                            StatusCode::SERVICE_UNAVAILABLE,
                            lux::ApiErrorCode::DatabaseUnavailable,
                            "认证暂时不可用",
                        )
                        .into_response();
                    }
                };
                if remote && !principal.can_remote_access() {
                    return api_error(
                        &headers,
                        StatusCode::FORBIDDEN,
                        lux::ApiErrorCode::PermissionDenied,
                        "当前主体不允许远程访问",
                    )
                    .into_response();
                }
                let server_name = current_emby_server_name(&state).await;
                return Json(json!({
                    "principal": {
                        "type": "shared_admin_api_key",
                        "permissions": {
                            "canManageServer": principal.can_manage_server(),
                            "canRemoteAccess": principal.can_remote_access(),
                        },
                    },
                    "serverName": server_name,
                    "imageVariantsEnabled": false,
                }))
                .into_response();
            }
            Ok(None) => {}
            Err(_) => {
                return api_error(
                    &headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::DatabaseUnavailable,
                    "认证暂时不可用",
                )
                .into_response();
            }
        }
    }
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let server_name = current_emby_server_name(&state).await;
    let image_variants_available = state.image_variants().enabled();
    Json(json!({
        "user": user_json(&user),
        "serverName": server_name,
        "imageVariantsEnabled": image_variants_available,
    }))
    .into_response()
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
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let database = state.database();
    let users = state.user_store();
    match users.find_admin_profile_by_id(&user.id.to_string()).await {
        Ok(Some(profile)) => {
            let pending_email = match pending_user_email_change(
                database,
                &user.id.to_string(),
                super::playback::current_unix_timestamp(),
            )
            .await
            {
                Ok(pending) => pending.map(|pending| pending.pending_email),
                Err(error) => return user_email_verification_error(&headers, error),
            };
            (
                [("Cache-Control", "no-store")],
                Json(account_profile_json(&profile, pending_email.as_deref())),
            )
                .into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn auth_update_account_profile(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthProfilePatch>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let database = state.database();
    let users = state.user_store();
    let user_id = user.id.to_string();
    let current_profile = match users.find_admin_profile_by_id(&user_id).await {
        Ok(Some(profile)) => profile,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if let Some(email) = request.email.as_deref().map(str::trim) {
        if email.is_empty() {
            if let Err(error) = clear_user_email_change(
                database,
                &user_id,
                super::playback::current_unix_timestamp(),
            )
            .await
            {
                return user_email_verification_error(&headers, error);
            }
        } else {
            let is_unchanged_verified_email =
                current_profile.email.as_deref().is_some_and(|current| {
                    current_profile.email_verified_at.is_some()
                        && current.eq_ignore_ascii_case(email)
                });
            if !is_unchanged_verified_email {
                let Some(config_dir) = state.config_dir.as_deref() else {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                };
                if let Err(error) = request_user_email_change(
                    database,
                    config_dir,
                    &state.keyed_rate_limiter,
                    &user_id,
                    email,
                    super::playback::current_unix_timestamp(),
                )
                .await
                {
                    return user_email_verification_error(&headers, error);
                }
            }
        }
    }
    let profile = if let Some(display_name) = request.display_name.as_deref() {
        match users
            .update_profile(&user_id, Some(display_name), None)
            .await
        {
            Ok(Some(profile)) => profile,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => {
                return api_error(
                    &headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::DatabaseUnavailable,
                    "账户资料暂时无法保存",
                )
                .into_response();
            }
        }
    } else {
        match users.find_admin_profile_by_id(&user_id).await {
            Ok(Some(profile)) => profile,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    };
    let pending_email = match pending_user_email_change(
        database,
        &user_id,
        super::playback::current_unix_timestamp(),
    )
    .await
    {
        Ok(pending) => pending.map(|pending| pending.pending_email),
        Err(error) => return user_email_verification_error(&headers, error),
    };
    (
        [("Cache-Control", "no-store")],
        Json(account_profile_json(&profile, pending_email.as_deref())),
    )
        .into_response()
}

pub(in super::super) async fn auth_resend_account_email_change(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let database = state.database();
    let user_id = user.id.to_string();
    let pending = match pending_user_email_change(
        database,
        &user_id,
        super::playback::current_unix_timestamp(),
    )
    .await
    {
        Ok(pending) => pending,
        Err(error) => return user_email_verification_error(&headers, error),
    };
    let Some(pending) = pending else {
        return (
            StatusCode::ACCEPTED,
            [("Cache-Control", "no-store")],
            Json(json!({ "accepted": true })),
        )
            .into_response();
    };
    let Some(config_dir) = state.config_dir.as_deref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match resend_user_email_change(
        database,
        config_dir,
        &state.keyed_rate_limiter,
        &user_id,
        &pending,
        super::playback::current_unix_timestamp(),
    )
    .await
    {
        Ok(_) => (
            StatusCode::ACCEPTED,
            [("Cache-Control", "no-store")],
            Json(json!({ "accepted": true })),
        )
            .into_response(),
        Err(error) => user_email_verification_error(&headers, error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct AuthAccountEmailVerificationRequest {
    pub(super) token: String,
}

pub(in super::super) async fn auth_verify_account_email_change(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthAccountEmailVerificationRequest>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let database = state.database();
    let Some(config_dir) = state.config_dir.as_deref() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match verify_user_email_change(
        database,
        config_dir,
        &user.id.to_string(),
        &request.token,
        super::playback::current_unix_timestamp(),
    )
    .await
    {
        Ok(()) => (
            StatusCode::OK,
            [("Cache-Control", "no-store")],
            Json(json!({ "verified": true })),
        )
            .into_response(),
        Err(error) => user_email_verification_error(&headers, error),
    }
}

pub(in super::super) async fn auth_settings(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let database = state.database();
    let libraries = state.libraries();
    let preferences = match get_account_preferences(database, &user.id.to_string()).await {
        Ok(preferences) => preferences,
        Err(error) => return account_preferences_error(&headers, error),
    };
    let (use_admin_library_order, library_order_forced) = match libraries
        .uses_admin_library_order(&user.id.to_string(), user.is_admin)
        .await
    {
        Ok(settings) => settings,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    Json(json!({
        "playedPercent": preferences.played_percent,
        "preferencesVersion": preferences.version,
        "useAdminLibraryOrder": use_admin_library_order,
        "libraryOrderForced": library_order_forced,
    }))
    .into_response()
}

pub(in super::super) async fn auth_account_preferences(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let database = state.database();
    let mut preferences = match get_account_preferences(database, &user.id.to_string()).await {
        Ok(preferences) => preferences,
        Err(error) => return account_preferences_error(&headers, error),
    };
    let accessible_library_ids = match library_order_access_scope(
        &state,
        AccessPrincipal::new(user.id, user.is_admin),
    )
    .await
    {
        Ok(ids) => ids,
        Err(status) => return status.into_response(),
    };
    preferences
        .library_order
        .retain(|library_id| accessible_library_ids.contains(library_id));
    Json(preferences).into_response()
}

pub(in super::super) async fn auth_update_account_preferences(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(mut request): Json<UpdateAccountPreferences>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let database = state.database();
    let accessible_library_ids = match library_order_access_scope(
        &state,
        AccessPrincipal::new(user.id, user.is_admin),
    )
    .await
    {
        Ok(ids) => ids,
        Err(status) => return status.into_response(),
    };
    if let Some(requested_order) = request.library_order.as_deref() {
        let libraries = state.libraries();
        match libraries
            .normalize_library_order(requested_order, &accessible_library_ids)
            .await
        {
            Ok(order) => request.library_order = Some(order),
            Err(LibraryServiceError::InvalidLibraryOrder(message)) => {
                return api_error(
                    &headers,
                    StatusCode::BAD_REQUEST,
                    lux::ApiErrorCode::InvalidRequest,
                    &message,
                )
                .into_response();
            }
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    match update_account_preferences(database, &user.id.to_string(), request).await {
        Ok(mut preferences) => {
            preferences
                .library_order
                .retain(|library_id| accessible_library_ids.contains(library_id));
            {
                let home = state.home();
                home.invalidate_user(&user.id.to_string());
            }
            state
                .user_events
                .publish_home_coalesced_for(&user.id.to_string())
                .await;
            Json(preferences).into_response()
        }
        Err(error) => account_preferences_error(&headers, error),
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
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthSettingsPatch>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    if request
        .played_percent
        .is_some_and(|played_percent| !(1..=100).contains(&played_percent))
    {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "自动标记已看百分比必须在 1 到 100 之间",
        )
        .into_response();
    }
    let database = state.database();
    let mut preferences = match get_account_preferences(database, &user.id.to_string()).await {
        Ok(preferences) => preferences,
        Err(error) => return account_preferences_error(&headers, error),
    };
    if request
        .expected_version
        .is_some_and(|expected| expected != preferences.version)
    {
        return account_preferences_error(&headers, AccountPreferencesError::VersionConflict);
    }
    if let Some(played_percent) = request.played_percent {
        match update_account_preferences(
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
        {
            Ok(updated) => {
                preferences = updated;
                // The auto-played threshold decides which items continue watching keeps.
                state.home().invalidate_user(&user.id.to_string());
            }
            Err(error) => return account_preferences_error(&headers, error),
        }
    }
    if let Some(use_admin_library_order) = request.use_admin_library_order {
        if database
            .set_user_uses_admin_library_order(&user.id.to_string(), use_admin_library_order)
            .await
            .is_err()
        {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        {
            let home = state.home();
            home.invalidate_user(&user.id.to_string());
        }
        state
            .user_events
            .publish_home_coalesced_for(&user.id.to_string())
            .await;
    }
    let libraries = state.libraries();
    let (use_admin_library_order, library_order_forced) = match libraries
        .uses_admin_library_order(&user.id.to_string(), user.is_admin)
        .await
    {
        Ok(settings) => settings,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    Json(json!({
        "playedPercent": preferences.played_percent,
        "preferencesVersion": preferences.version,
        "useAdminLibraryOrder": use_admin_library_order,
        "libraryOrderForced": library_order_forced,
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct AuthPasswordPatch {
    pub(super) current_password: String,
    pub(super) new_password: String,
}

pub(in super::super) async fn auth_update_password(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthPasswordPatch>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    if request.current_password.is_empty() || request.new_password.is_empty() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "当前密码和新密码不能为空",
        )
        .into_response();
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
    match auth
        .change_password(
            &user.id,
            &request.current_password,
            &request.new_password,
            keep_session_token_hash.as_deref(),
            keep_access_token_hash.as_deref(),
        )
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error(
            &headers,
            StatusCode::UNAUTHORIZED,
            lux::ApiErrorCode::InvalidCredentials,
            "当前密码错误",
        )
        .into_response(),
        Err(_) => api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "密码修改暂时不可用",
        )
        .into_response(),
    }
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
    let mut library_ids = access
        .accessible_library_ids(principal)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let catalog = state.catalog();
    let collections = catalog
        .list_global_collection_cards(principal, 0, 1)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if collections.total > 0 {
        library_ids.push(crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned());
    }
    Ok(library_ids)
}

pub(in super::super) async fn auth_library_order(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let libraries = state.libraries();
    let database = state.database();
    let preferences = match get_account_preferences(database, &user.id.to_string()).await {
        Ok(preferences) => preferences,
        Err(error) => return account_preferences_error(&headers, error),
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let accessible_library_ids = match library_order_access_scope(&state, principal).await {
        Ok(ids) => ids,
        Err(status) => return status.into_response(),
    };
    match effective_library_order(
        libraries,
        &user.id.to_string(),
        user.is_admin,
        &accessible_library_ids,
    )
    .await
    {
        Ok(library_order) => user_library_order_response(library_order, preferences.version),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LibraryOrderPatch {
    pub(super) library_order: Vec<String>,
    pub(super) expected_version: Option<i64>,
}

pub(in super::super) async fn auth_update_library_order(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<LibraryOrderPatch>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    if request.library_order.len() > 1024 {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体库排序数量超出上限",
        )
        .into_response();
    }
    let libraries = state.libraries();
    let database = state.database();
    let preferences = match get_account_preferences(database, &user.id.to_string()).await {
        Ok(preferences) => preferences,
        Err(error) => return account_preferences_error(&headers, error),
    };
    if request
        .expected_version
        .is_some_and(|expected| expected != preferences.version)
    {
        return account_preferences_error(&headers, AccountPreferencesError::VersionConflict);
    }
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let accessible_library_ids = match library_order_access_scope(&state, principal).await {
        Ok(ids) => ids,
        Err(status) => return status.into_response(),
    };
    let (use_admin_library_order, _) = match libraries
        .uses_admin_library_order(&user.id.to_string(), user.is_admin)
        .await
    {
        Ok(settings) => settings,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if use_admin_library_order && !user.is_admin {
        return match effective_library_order(
            libraries,
            &user.id.to_string(),
            user.is_admin,
            &accessible_library_ids,
        )
        .await
        {
            Ok(library_order) => user_library_order_response(library_order, preferences.version),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    }
    let library_order = match libraries
        .normalize_library_order(&request.library_order, &accessible_library_ids)
        .await
    {
        Ok(order) => order,
        Err(LibraryServiceError::InvalidLibraryOrder(message)) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                &message,
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match update_account_preferences(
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
    {
        Ok(updated) => {
            let library_order = updated.library_order;
            let preferences_version = updated.version;
            {
                let home = state.home();
                home.invalidate_user(&user.id.to_string());
            }
            state
                .user_events
                .publish_home_coalesced_for(&user.id.to_string())
                .await;
            user_library_order_response(library_order, preferences_version)
        }
        Err(error) => account_preferences_error(&headers, error),
    }
}

pub(in super::super) async fn auth_avatar(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let avatars = state.user_avatars();
    match avatars.load(user.id).await {
        Ok(Some(avatar)) => match Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, avatar.content_type)
            .header(CACHE_CONTROL, "private, no-cache")
            .body(Body::from(avatar.bytes))
        {
            Ok(response) => response,
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Ok(None) => match Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(CACHE_CONTROL, "private, no-cache")
            .body(Body::empty())
        {
            Ok(response) => response,
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(error) => user_avatar_error(&headers, error),
    }
}

pub(in super::super) async fn auth_update_avatar(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let avatars = state.user_avatars();
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match avatars.store(user.id, content_type, &body).await {
        Ok(()) => Json(json!({
            "avatarUrl": "/api/v1/auth/avatar",
        }))
        .into_response(),
        Err(error) => user_avatar_error(&headers, error),
    }
}

pub(in super::super) async fn auth_sessions(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let auth = state.auth();
    let emby_auth = state.emby_auth();
    let client_token = lux_user_token_from_headers(&headers);
    let current_web_token = if client_token.is_some() {
        String::new()
    } else {
        request_cookie(&headers, "lux_session").unwrap_or_default()
    };
    let web_sessions = match auth.list_sessions(&user.id, &current_web_token).await {
        Ok(sessions) => sessions,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let current_client_session_id = match client_token.as_deref() {
        Some(token) => match emby_auth.current_login_session_id(&user.id, token).await {
            Ok(id) => id,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        None => None,
    };
    let (client_sessions, _) = match emby_auth
        .list_admin_login_sessions(&user.id.to_string(), 100, 0)
        .await
    {
        Ok(result) => result,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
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
    Json(json!({ "sessions": sessions })).into_response()
}

pub(in super::super) async fn auth_revoke_session(
    headers: HeaderMap,
    Path(session_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let auth = state.auth();
    let emby_auth = state.emby_auth();
    if let Some(token) = lux_user_token_from_headers(&headers) {
        let current_id = match emby_auth.current_login_session_id(&user.id, &token).await {
            Ok(id) => id,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        if current_id.as_deref() == Some(session_id.as_str()) {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "不能撤销当前会话，请使用退出登录",
            )
            .into_response();
        }
    } else if let Some(session_token) = request_cookie(&headers, "lux_session") {
        let sessions = match auth.list_sessions(&user.id, &session_token).await {
            Ok(sessions) => sessions,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        if sessions
            .iter()
            .any(|entry| entry.id == session_id && entry.is_current)
        {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "不能撤销当前会话，请使用退出登录",
            )
            .into_response();
        }
    }
    match auth.revoke_session(&user.id, &session_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => match emby_auth
            .revoke_admin_login_session(&user.id.to_string(), &session_id)
            .await
        {
            Ok(true) => StatusCode::NO_CONTENT.into_response(),
            Ok(false) => api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "会话不存在",
            )
            .into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn auth_logout(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth = state.auth();
    let Some(session_token) = request_cookie(&headers, "lux_session") else {
        return api_error(
            &headers,
            StatusCode::UNAUTHORIZED,
            lux::ApiErrorCode::AuthenticationRequired,
            "需要登录",
        )
        .into_response();
    };
    let session =
        match resolve_web_session_for_request(&headers, &state, auth, &session_token).await {
            Ok(Some(session)) => session,
            Ok(None) => {
                return api_error(
                    &headers,
                    StatusCode::UNAUTHORIZED,
                    lux::ApiErrorCode::AuthenticationRequired,
                    "需要登录",
                )
                .into_response();
            }
            Err(_) => {
                return api_error(
                    &headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::DatabaseUnavailable,
                    "认证暂时不可用",
                )
                .into_response();
            }
        };
    let Some(csrf_token) = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
    else {
        return api_error(
            &headers,
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::CsrfFailed,
            "CSRF 校验失败",
        )
        .into_response();
    };
    if !auth.verify_csrf(&session, csrf_token) {
        return api_error(
            &headers,
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::CsrfFailed,
            "CSRF 校验失败",
        )
        .into_response();
    }
    if auth.logout(&session_token).await.is_err() {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "退出登录暂时不可用",
        )
        .into_response();
    }

    let mut response_headers = HeaderMap::new();
    let secure_cookie = secure_cookie_for_request(&headers, &state.remote_access);
    if let Some(cookie) = build_cookie("lux_session", "", true, Some(0), secure_cookie) {
        response_headers.append(SET_COOKIE, cookie);
    }
    if let Some(cookie) = build_cookie("lux_csrf", "", false, Some(0), secure_cookie) {
        response_headers.append(SET_COOKIE, cookie);
    }
    (StatusCode::NO_CONTENT, response_headers).into_response()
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

pub(super) async fn require_web_user_observing_device(
    headers: &HeaderMap,
    state: &ReadyAppState,
    record_device: bool,
) -> Result<UserRecord, Box<Response>> {
    match require_web_principal_observing_device(headers, state, record_device).await? {
        crate::auth::users::AuthenticationPrincipal::User(user) => Ok(user),
        crate::auth::users::AuthenticationPrincipal::SharedAdminApiKey => Err(Box::new(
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
    require_web_principal_observing_device(headers, state, true).await
}

/// The shared body of [`require_web_principal`]; `record_device` only controls whether the cookie
/// branch upserts `user_devices`.
pub(super) async fn require_web_principal_observing_device(
    headers: &HeaderMap,
    state: &ReadyAppState,
    record_device: bool,
) -> Result<crate::auth::users::AuthenticationPrincipal, Box<Response>> {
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
            return Ok(principal);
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
                    Ok(crate::auth::users::AuthenticationPrincipal::User(user))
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
            Ok(crate::auth::users::AuthenticationPrincipal::User(
                session.user,
            ))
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

pub(in super::super) async fn require_web_csrf(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<(), Box<Response>> {
    if has_client_token(headers) {
        require_web_user(headers, state).await.map(|_| ())?;
        return Ok(());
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
    let session = match resolve_web_session_for_request(headers, state, auth, &session_token).await
    {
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
    if !auth.verify_csrf(&session, csrf_token) {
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
