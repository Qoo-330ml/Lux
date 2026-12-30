use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/settings/registration",
            get(admin_get_registration_settings)
                .patch(admin_update_registration_settings)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/v1/admin/settings",
            get(admin_settings).patch(admin_update_settings),
        )
        .route(
            "/api/v1/admin/settings/transcoding/probe",
            post(admin_probe_transcoding),
        )
        .route(
            "/api/v1/admin/settings/mail",
            get(admin_get_mail_settings).put(admin_update_mail_settings),
        )
        .route(
            "/api/v1/admin/settings/mail/credentials",
            put(admin_update_mail_credentials).delete(admin_delete_mail_credentials),
        )
        .route(
            "/api/v1/admin/settings/mail/test",
            post(admin_test_mail_connection),
        )
        .route(
            "/api/v1/admin/api-key",
            get(admin_get_api_key).delete(admin_revoke_api_key),
        )
        .route("/api/v1/admin/api-key/rotate", post(admin_rotate_api_key))
        .route(
            "/api/v1/admin/api-tokens",
            get(admin_list_api_tokens).post(admin_create_api_token),
        )
        .route(
            "/api/v1/admin/api-tokens/{id}",
            patch(admin_update_api_token).delete(admin_delete_api_token),
        )
        .route(
            "/api/v1/admin/api-tokens/{id}/rotate",
            post(admin_rotate_api_token),
        )
        .route(
            "/api/v1/admin/settings/network-proxy/test",
            post(admin_test_network_proxy),
        )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RegistrationSettingsPatch {
    registration_mode: Option<String>,
    version: Option<i64>,
}

fn registration_settings_response(settings: crate::storage::StoredRegistrationMode) -> Response {
    Json(json!({ "registrationMode": settings.mode, "version": settings.version })).into_response()
}

async fn admin_get_registration_settings(
    _admin: AdminUser,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let settings = crate::application::settings::read_registration_mode(state.database())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(registration_settings_response(settings))
}

async fn admin_update_registration_settings(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    payload: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> ApiResult {
    let invalid = || ApiError::bad_request(&headers, "注册设置无效");
    let value = match payload {
        Ok(Json(value)) => value,
        Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(StatusCode::PAYLOAD_TOO_LARGE.into());
        }
        Err(_) => return Err(invalid()),
    };
    if value
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid());
    }
    let request =
        serde_json::from_value::<RegistrationSettingsPatch>(value).map_err(|_| invalid())?;
    if request.version.is_some_and(|version| version < 0) {
        return Err(invalid());
    }
    let database = state.database();
    let Some(mode) = request.registration_mode else {
        let settings = crate::application::settings::read_registration_mode(database)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return Ok(registration_settings_response(settings));
    };
    let version = request.version.ok_or_else(invalid)?;
    use crate::application::settings::RegistrationModeError;
    let settings = crate::application::settings::update_registration_mode(database, &mode, version)
        .await
        .map_err(|error| match error {
            RegistrationModeError::InvalidMode => invalid(),
            RegistrationModeError::Conflict => ApiError::new(
                &headers,
                StatusCode::CONFLICT,
                lux::ApiErrorCode::VersionConflict,
                "注册设置已更新，请刷新后重试",
            ),
            RegistrationModeError::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into(),
        })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "SETTINGS_UPDATED",
        Some("registration_settings"),
        None,
        &json!({"registrationMode": settings.mode, "version": settings.version}).to_string(),
    )
    .await;
    Ok(registration_settings_response(settings))
}

pub(crate) async fn admin_get_mail_settings(
    _admin: AdminUser,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let config_dir = state
        .config_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let settings = crate::application::mail::read_mail_settings(config_dir)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let credentials_configured = crate::application::mail::read_smtp_credentials(config_dir)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .is_some();
    Ok(Json(json!({
        "configured": settings.is_some(),
        "credentialsConfigured": credentials_configured,
        "settings": settings,
    })))
}

pub(crate) async fn admin_update_mail_settings(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(settings): Json<crate::application::mail::MailSettings>,
) -> ApiResult<StatusCode> {
    if settings.validate().is_err() {
        return Err(ApiError::bad_request(&headers, "SMTP 设置无效"));
    }
    let config_dir = state
        .config_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    crate::application::mail::write_mail_settings(config_dir, Some(&settings))
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::InvalidInput {
                ApiError::bad_request(&headers, "SMTP 设置无效")
            } else {
                StatusCode::SERVICE_UNAVAILABLE.into()
            }
        })?;
    if let Some(hexgate) = state.hexgate() {
        hexgate.state().sync_host_runtime_config().await;
        hexgate.state().sync_host_tmdb_api_key().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn admin_update_mail_credentials(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(credentials): Json<crate::application::mail::SmtpCredentials>,
) -> ApiResult<StatusCode> {
    if credentials.validate().is_err() {
        return Err(ApiError::bad_request(&headers, "SMTP 凭据无效"));
    }
    let config_dir = state
        .config_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    crate::application::mail::write_smtp_credentials(config_dir, Some(&credentials))
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::InvalidInput {
                ApiError::bad_request(&headers, "SMTP 凭据无效")
            } else {
                StatusCode::SERVICE_UNAVAILABLE.into()
            }
        })?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn admin_delete_mail_credentials(
    _admin: AdminCsrfUser,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let config_dir = state
        .config_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    crate::application::mail::write_smtp_credentials(config_dir, None)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn admin_test_mail_connection(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let config_dir = state
        .config_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    crate::application::mail::test_smtp_connection(config_dir)
        .await
        .map_err(|error| match error {
            crate::application::mail::MailError::SettingsNotConfigured => {
                ApiError::bad_request(&headers, "请先保存 SMTP 设置")
            }
            crate::application::mail::MailError::SettingsRejected => {
                ApiError::bad_request(&headers, "SMTP 设置无效")
            }
            crate::application::mail::MailError::SettingsUnavailable
            | crate::application::mail::MailError::CredentialsUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE.into()
            }
            crate::application::mail::MailError::CredentialsRejected => ApiError::new(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::Internal,
                "SMTP 配置暂时不可用",
            ),
            crate::application::mail::MailError::ConnectionFailed
            | crate::application::mail::MailError::TransportUnavailable => ApiError::new(
                &headers,
                StatusCode::BAD_GATEWAY,
                lux::ApiErrorCode::Internal,
                "SMTP 连接失败",
            ),
        })?;
    Ok(Json(json!({ "reachable": true })))
}

/// Re-runs the hardware encoder self-test on demand.
pub(crate) async fn admin_probe_transcoding(
    _admin: AdminCsrfUser,
    State(state): State<ReadyAppState>,
) -> Response {
    let service = state.web_playback();
    let status = service.refresh_hardware_status().await;
    Json(json!({
        "transcodingStatus": {
            "encoder": status.encoder,
            "available": status.available,
            "checkedAt": status.checked_at_ms,
            "error": status.error,
        }
    }))
    .into_response()
}

pub(crate) async fn admin_settings(
    _admin: AdminUser,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let settings = crate::application::settings::read_admin_settings(
        state.database(),
        Some(state.plugins()),
        state.config_dir.as_deref(),
    )
    .await
    .map_err(|()| StatusCode::SERVICE_UNAVAILABLE)?;
    let status = Some(state.web_playback().hardware_status());
    Ok(Json(admin_settings_json(&settings, status.as_ref())))
}

pub(crate) fn admin_settings_json(
    settings: &crate::application::settings::AdminSettingsSnapshot,
    hardware_status: Option<&crate::application::playback::hls::HardwareEncoderStatus>,
) -> Value {
    json!({
        "serverName": settings.server_name,
        "publicBaseUrl": settings.public_base_url,
        "resumePlayedPercent": settings.resume_played_percent,
        "resumeMinTicks": settings.resume_min_ticks,
        "forceAdminLibraryOrder": settings.force_admin_library_order,
        "userDeletionGraceDays": settings.user_deletion_grace_days,
        "userActivityRetentionDays": settings.user_activity_retention_days,
        "trustPrivateProxies": settings.trust_private_proxies,
        "trustedProxyCidrs": settings.trusted_proxy_cidrs,
        "newUserPermissions": settings.new_user_permissions,
        "loginBackgroundSource": settings.login_background_source,
        "loginBackgroundSourceStatus": settings.login_background_source_status,
        "mediaStrategy": settings.media_strategy,
        "transcoding": settings.transcoding,
        "transcodingStatus": hardware_status.map(|status| json!({
            "encoder": status.encoder,
            "available": status.available,
            "checkedAt": status.checked_at_ms,
            "error": status.error,
        })),
        // Advertised so the admin UI never hard-codes a list the server would reject.
        "transcodingOptions": {
            "hardwareEncoders": crate::application::transcoding::offered_hardware_encoders(
                &settings.transcoding.hardware_encoder,
            ),
            "softwarePresets": crate::application::transcoding::SOFTWARE_PRESETS,
        },
        "networkProxy": settings.network_proxy,
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NetworkProxyTestRequest {
    pub(crate) network_proxy_url: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NetworkProxyDiagnosticsResponse {
    pub(crate) proxy_source: &'static str,
    pub(crate) probes: Vec<NetworkProxyProbeResponse>,
    pub(crate) egress_ip: Option<String>,
    pub(crate) egress_country: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NetworkProxyProbeResponse {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) latency_ms: Option<u64>,
    pub(crate) status: Option<u16>,
    pub(crate) reachable: bool,
    pub(crate) error: Option<&'static str>,
}

pub(crate) async fn admin_test_network_proxy(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<NetworkProxyTestRequest>,
) -> JsonResult<NetworkProxyDiagnosticsResponse> {
    let (proxy_source, diagnostics) = crate::application::settings::test_admin_network_proxy(
        state.config_dir.as_deref(),
        request.network_proxy_url,
    )
    .await
    .map_err(|()| ApiError::bad_request(&headers, "网络代理地址无效"))?;
    Ok(Json(network_proxy_diagnostics_response(
        proxy_source,
        diagnostics,
    )))
}

pub(crate) fn network_proxy_diagnostics_response(
    proxy_source: &'static str,
    diagnostics: NetworkDiagnostics,
) -> NetworkProxyDiagnosticsResponse {
    NetworkProxyDiagnosticsResponse {
        proxy_source,
        probes: diagnostics
            .probes
            .into_iter()
            .map(network_proxy_probe_response)
            .collect(),
        egress_ip: diagnostics.egress_ip,
        egress_country: diagnostics.egress_country,
    }
}

pub(crate) fn network_proxy_probe_response(
    result: NetworkProbeResult,
) -> NetworkProxyProbeResponse {
    NetworkProxyProbeResponse {
        id: result.id,
        label: result.label,
        latency_ms: result.latency_ms,
        status: result.status,
        reachable: result.reachable,
        error: result.error,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdatePlaybackSettingsRequest {
    pub(crate) server_name: Option<String>,
    pub(crate) resume_played_percent: Option<i64>,
    pub(crate) resume_min_ticks: Option<i64>,
    pub(crate) force_admin_library_order: Option<bool>,
    pub(crate) user_deletion_grace_days: Option<i64>,
    pub(crate) user_activity_retention_days: Option<i64>,
    pub(crate) trust_private_proxies: Option<bool>,
    pub(crate) trusted_proxy_cidrs: Option<Vec<String>>,
    pub(crate) new_user_permissions: Option<crate::application::settings::NewUserPermissions>,
    pub(crate) login_background_source: Option<String>,
    pub(crate) media_strategy: Option<MediaStrategySettings>,
    pub(crate) transcoding: Option<crate::application::transcoding::TranscodingSettings>,
    #[serde(flatten)]
    pub(crate) extra: BTreeMap<String, Value>,
}

pub(crate) async fn admin_get_api_key(
    _admin: AdminWebSession,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let api_key = state
        .admin_api_key()
        .current()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "configured": api_key.is_some(),
        "apiKey": api_key,
    })))
}

pub(crate) async fn admin_rotate_api_key(
    AdminWebSessionCsrf(actor): AdminWebSessionCsrf,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let api_key = state
        .admin_api_key()
        .rotate()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "ADMIN_API_KEY_ROTATED",
        Some("admin_api_key"),
        None,
        "{}",
    )
    .await;
    Ok(Json(json!({
        "configured": true,
        "apiKey": api_key,
    })))
}

pub(crate) async fn admin_revoke_api_key(
    AdminWebSessionCsrf(actor): AdminWebSessionCsrf,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    state
        .admin_api_key()
        .revoke()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "ADMIN_API_KEY_REVOKED",
        Some("admin_api_key"),
        None,
        "{}",
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateApiTokenRequest {
    name: String,
    scopes: Vec<crate::auth::admin_api_key::ApiTokenScope>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateApiTokenRequest {
    name: Option<String>,
    scopes: Option<Vec<crate::auth::admin_api_key::ApiTokenScope>>,
}

fn map_api_token_error(
    headers: &HeaderMap,
    error: crate::auth::admin_api_key::AdminApiKeyError,
) -> ApiError {
    match error {
        crate::auth::admin_api_key::AdminApiKeyError::InvalidInput(message) => {
            ApiError::bad_request(headers, &message)
        }
        crate::auth::admin_api_key::AdminApiKeyError::Io(_)
        | crate::auth::admin_api_key::AdminApiKeyError::TokenGeneration(_) => {
            StatusCode::SERVICE_UNAVAILABLE.into()
        }
    }
}

async fn admin_list_api_tokens(
    _admin: AdminWebSession,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let tokens = state
        .admin_api_key()
        .list_tokens()
        .await
        .map_err(|error| map_api_token_error(&headers, error))?;
    Ok(Json(json!({ "tokens": tokens })))
}

async fn admin_create_api_token(
    AdminWebSessionCsrf(actor): AdminWebSessionCsrf,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<CreateApiTokenRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let token = state
        .admin_api_key()
        .create_token(&request.name, request.scopes)
        .await
        .map_err(|error| map_api_token_error(&headers, error))?;
    let metadata = json!({
        "name": token.name,
        "scopes": token.scopes,
    })
    .to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "API_TOKEN_CREATED",
        Some("api_token"),
        Some(&token.id),
        &metadata,
    )
    .await;
    Ok((StatusCode::CREATED, Json(json!({ "token": token }))))
}

async fn admin_update_api_token(
    AdminWebSessionCsrf(actor): AdminWebSessionCsrf,
    headers: HeaderMap,
    Path(id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdateApiTokenRequest>,
) -> JsonResult {
    let updated = state
        .admin_api_key()
        .update_token(&id, request.name.as_deref(), request.scopes)
        .await
        .map_err(|error| map_api_token_error(&headers, error))?;
    let Some(token) = updated else {
        return Err(ApiError::from(api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "未找到指定的 API 令牌",
        )));
    };
    let metadata = json!({
        "name": token.name,
        "scopes": token.scopes,
    })
    .to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "API_TOKEN_UPDATED",
        Some("api_token"),
        Some(&token.id),
        &metadata,
    )
    .await;
    Ok(Json(json!({ "token": token })))
}

async fn admin_rotate_api_token(
    AdminWebSessionCsrf(actor): AdminWebSessionCsrf,
    headers: HeaderMap,
    Path(id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let rotated = state
        .admin_api_key()
        .rotate_token(&id)
        .await
        .map_err(|error| map_api_token_error(&headers, error))?;
    let Some(token) = rotated else {
        return Err(ApiError::from(api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "未找到指定的 API 令牌",
        )));
    };
    let metadata = json!({
        "name": token.name,
        "scopes": token.scopes,
    })
    .to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "API_TOKEN_ROTATED",
        Some("api_token"),
        Some(&token.id),
        &metadata,
    )
    .await;
    Ok(Json(json!({ "token": token })))
}

async fn admin_delete_api_token(
    AdminWebSessionCsrf(actor): AdminWebSessionCsrf,
    headers: HeaderMap,
    Path(id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let deleted = state
        .admin_api_key()
        .delete_token(&id)
        .await
        .map_err(|error| map_api_token_error(&headers, error))?;
    if !deleted {
        return Err(ApiError::from(api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "未找到指定的 API 令牌",
        )));
    }
    record_audit_event_for_actor(
        &state,
        &actor,
        "API_TOKEN_REVOKED",
        Some("api_token"),
        Some(&id),
        "{}",
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn admin_update_settings(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdatePlaybackSettingsRequest>,
) -> JsonResult {
    let database = state.database();
    let network_proxy = match request.extra.get("networkProxyUrl") {
        None => crate::application::settings::NetworkProxyChange::Unchanged,
        Some(Value::Null) => crate::application::settings::NetworkProxyChange::Set(None),
        Some(Value::String(value)) => {
            crate::application::settings::NetworkProxyChange::Set(Some(value.clone()))
        }
        Some(_) => crate::application::settings::NetworkProxyChange::Invalid,
    };
    let public_base_url = match request.extra.get("publicBaseUrl") {
        None => crate::application::settings::PublicBaseUrlChange::Unchanged,
        Some(Value::Null) => crate::application::settings::PublicBaseUrlChange::Set(None),
        Some(Value::String(value)) => {
            crate::application::settings::PublicBaseUrlChange::Set(Some(value.clone()))
        }
        Some(_) => crate::application::settings::PublicBaseUrlChange::Invalid,
    };
    let settings = crate::application::settings::update_admin_settings(
        database,
        Some(state.home()),
        Some(state.plugins()),
        state.config_dir.as_deref(),
        crate::application::settings::AdminSettingsUpdate {
            server_name: request.server_name,
            public_base_url,
            resume_played_percent: request.resume_played_percent,
            resume_min_ticks: request.resume_min_ticks,
            force_admin_library_order: request.force_admin_library_order,
            user_deletion_grace_days: request.user_deletion_grace_days,
            user_activity_retention_days: request.user_activity_retention_days,
            trust_private_proxies: request.trust_private_proxies,
            trusted_proxy_cidrs: request.trusted_proxy_cidrs,
            new_user_permissions: request.new_user_permissions,
            login_background_source: request.login_background_source,
            media_strategy: request.media_strategy,
            transcoding: request.transcoding,
            network_proxy,
        },
    )
    .await
    .map_err(|error| {
        use crate::application::settings::AdminSettingsError;
        match error {
            AdminSettingsError::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into(),
            AdminSettingsError::InvalidLoginBackgroundSource => {
                ApiError::bad_request(&headers, "登录页背景来源无效")
            }
            AdminSettingsError::LoginBackgroundPluginUnavailable => {
                ApiError::bad_request(&headers, "登录页背景插件不可用")
            }
            AdminSettingsError::InvalidServerName => StatusCode::BAD_REQUEST.into(),
            AdminSettingsError::InvalidPublicBaseUrl => {
                ApiError::bad_request(&headers, "站点公网访问地址无效")
            }
            AdminSettingsError::InvalidGlobalSettings => {
                ApiError::bad_request(&headers, "全局媒体策略无效")
            }
            AdminSettingsError::InvalidUserDeletionGraceDays => {
                ApiError::bad_request(&headers, "用户删除保留期限必须在 1 到 3650 天之间")
            }
            AdminSettingsError::InvalidUserActivityRetentionDays => {
                ApiError::bad_request(&headers, "用户活动记录保留期限必须在 1 到 3650 天之间")
            }
            AdminSettingsError::InvalidTrustedProxyCidrs => {
                ApiError::bad_request(&headers, "可信代理网段无效")
            }
            AdminSettingsError::InvalidNewUserPermissions => {
                ApiError::bad_request(&headers, "新用户权限设置无效")
            }
            AdminSettingsError::InvalidTranscodingSettings => {
                ApiError::bad_request(&headers, "服务端转码设置无效")
            }
            AdminSettingsError::InvalidNetworkProxy => {
                ApiError::bad_request(&headers, "网络代理地址无效")
            }
            AdminSettingsError::PluginServiceUnavailable => {
                ApiError::service_unavailable(&headers, "服务尚未就绪")
            }
            AdminSettingsError::Plugin(error) => ApiError::from(plugin_error(&headers, error)),
        }
    })?;
    {
        let variants = state.image_variants();
        variants.apply_settings(settings.media_strategy.images.variant_cache.clone());
    }
    let hardware_status = {
        let web_playback = state.web_playback();
        web_playback.apply_transcoding_settings(&settings.transcoding);
        // Re-run the self-test so the response and the capability flags agree immediately.
        Some(web_playback.refresh_hardware_status().await)
    };
    if let Some(hexgate) = state.hexgate() {
        hexgate.state().sync_host_runtime_config().await;
        hexgate.state().sync_host_tmdb_api_key().await;
    }
    record_audit_event_for_actor(
        &state,
        &actor,
        "SETTINGS_UPDATED",
        Some("settings"),
        None,
        &format!(r#"{{"resumePlayedPercent":{},"resumeMinTicks":{},"forceAdminLibraryOrder":{},"userDeletionGraceDays":{},"userActivityRetentionDays":{},"loginBackgroundSource":"{}","transcodingEnabled":{},"transcodingPreset":"{}"}}"#, settings.resume_played_percent, settings.resume_min_ticks, settings.force_admin_library_order, settings.user_deletion_grace_days, settings.user_activity_retention_days, settings.login_background_source, settings.transcoding.enabled, settings.transcoding.software_preset),
    )
    .await;
    Ok(Json(admin_settings_json(
        &settings,
        hardware_status.as_ref(),
    )))
}
