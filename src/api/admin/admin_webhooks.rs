use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/notification-destinations",
            get(admin_list_webhook_destinations).post(admin_create_webhook_destination),
        )
        .route(
            "/api/v1/admin/notification-destinations/{destination_id}",
            get(admin_get_webhook_destination)
                .patch(admin_update_webhook_destination)
                .delete(admin_delete_webhook_destination),
        )
        .route(
            "/api/v1/admin/notification-destinations/{destination_id}/test",
            post(admin_test_webhook_destination),
        )
        .route(
            "/api/v1/admin/notification-destinations/{destination_id}/rotate-secret",
            post(admin_rotate_webhook_secret),
        )
        .route(
            "/api/v1/admin/notification-destinations/{destination_id}/wecom-callback",
            get(admin_get_wecom_callback).put(admin_update_wecom_callback),
        )
        .route(
            "/api/v1/admin/notification-destinations/{destination_id}/wecom-callback/sync-menu",
            post(admin_sync_wecom_menu),
        )
        .route(
            "/api/v1/admin/notification-deliveries",
            get(admin_list_webhook_deliveries),
        )
        .route(
            "/api/v1/admin/notification-deliveries/{delivery_id}/retry",
            post(admin_retry_webhook_delivery),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebhookDestinationCreateRequest {
    pub(crate) name: String,
    pub(crate) url: String,
    #[serde(default = "default_enabled")]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) allow_private_network: bool,
    #[serde(default)]
    pub(crate) event_types: Vec<String>,
    pub(crate) payload_format: Option<String>,
    pub(crate) secret: Option<String>,
    pub(crate) provider_plugin_id: Option<String>,
    pub(crate) provider_config: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebhookDestinationUpdateRequest {
    pub(crate) name: Option<String>,
    pub(crate) url: Option<String>,
    pub(crate) enabled: Option<bool>,
    pub(crate) allow_private_network: Option<bool>,
    pub(crate) event_types: Option<Vec<String>>,
    pub(crate) payload_format: Option<String>,
    pub(crate) provider_plugin_id: Option<String>,
    pub(crate) provider_config: Option<Value>,
    /// A new credential for a notification provider that declares a secret field. Empty or absent
    /// leaves the stored credential untouched.
    pub(crate) secret: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebhookSecretRotateRequest {
    /// Required for providers that declare a secret field; ignored for the built-in webhook.
    pub(crate) secret: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WecomCallbackUpdateRequest {
    #[serde(default)]
    pub(crate) enabled: bool,
    pub(crate) token: Option<String>,
    pub(crate) encoding_aes_key: Option<String>,
    pub(crate) admin_users: Option<String>,
    #[serde(default)]
    pub(crate) clear_secrets: bool,
}

const fn default_enabled() -> bool {
    true
}

fn webhook_service_unavailable(headers: &HeaderMap) -> ApiError {
    ApiError::service_unavailable(headers, "Webhook 通知服务尚未就绪")
}

pub(crate) async fn admin_list_webhook_destinations(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = lux_page_params(&query).api_err(&headers)?;
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let destinations = service
        .list_destinations(offset, limit)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "destinations": destinations,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_get_webhook_destination(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let destination = service
        .get_destination(&destination_id)
        .await
        .api_err(&headers)?
        .ok_or_else(|| ApiError::not_found(&headers, "Webhook 目标不存在"))?;
    Ok(Json(json!({ "destination": destination })))
}

pub(crate) async fn admin_create_webhook_destination(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<WebhookDestinationCreateRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let provider_plugin_id = request
        .provider_plugin_id
        .as_deref()
        .unwrap_or(BUILTIN_WEBHOOK_PROVIDER_ID);
    let provider_config = request
        .provider_config
        .as_ref()
        .cloned()
        .unwrap_or_else(|| json!({}));
    let (destination, secret) = service
        .create_destination_with_provider(
            &request.name,
            &request.url,
            request.enabled,
            request.allow_private_network,
            &request.event_types,
            request.secret.as_deref(),
            request.payload_format.as_deref().unwrap_or("LUX"),
            provider_plugin_id,
            &provider_config,
        )
        .await
        .api_err(&headers)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "destination": destination, "secret": secret })),
    ))
}

pub(crate) async fn admin_update_webhook_destination(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<WebhookDestinationUpdateRequest>,
) -> JsonResult {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let destination = service
        .update_destination_with_provider(
            &destination_id,
            request.name.as_deref(),
            request.url.as_deref(),
            request.enabled,
            request.allow_private_network,
            request.event_types.as_deref(),
            request.payload_format.as_deref(),
            request.provider_plugin_id.as_deref(),
            request.provider_config.as_ref(),
            request.secret.as_deref(),
        )
        .await
        .api_err(&headers)?;
    if destination.provider_plugin_id == crate::application::webhooks::WECOM_APP_PROVIDER_ID
        && destination.enabled
        && let Some(hexgate) = state.hexgate()
        && let Ok(Some(app)) = service.resolve_wecom_app_for_bridge(&destination.id).await
        && app.enabled
        && !app.corp_id.is_empty()
        && !app.agent_id.is_empty()
        && !app.secret.is_empty()
    {
        let hexgate_state = hexgate.state().clone();
        tokio::spawn(async move {
            if let Err(error) = hexgate_state.sync_wecom_menu_for_host_app(app).await {
                tracing::debug!(%error, "background WeCom custom menu sync skipped/failed");
            }
        });
    }
    Ok(Json(json!({ "destination": destination })))
}

pub(crate) async fn admin_delete_webhook_destination(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    service
        .delete_destination(&destination_id)
        .await
        .api_err(&headers)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn admin_test_webhook_destination(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let status = service
        .test_destination(&destination_id)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({ "status": status })))
}

pub(crate) async fn admin_rotate_webhook_secret(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
    body: Option<Json<WebhookSecretRotateRequest>>,
) -> JsonResult {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let requested = body.and_then(|Json(request)| request.secret);
    let secret = service
        .rotate_secret(&destination_id, requested.as_deref())
        .await
        .api_err(&headers)?;
    Ok(Json(json!({ "secret": secret })))
}

pub(crate) async fn admin_get_wecom_callback(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let webhook_key = state
        .admin_api_key()
        .first_token_for_scope(crate::auth::admin_api_key::ApiTokenScope::Webhook)
        .await
        .ok()
        .flatten();
    let view = service
        .get_wecom_callback_config(&destination_id, webhook_key.as_deref())
        .await
        .api_err(&headers)?;
    Ok(Json(json!({ "wecomCallback": view })))
}

pub(crate) async fn admin_update_wecom_callback(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<WecomCallbackUpdateRequest>,
) -> JsonResult {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let webhook_key = state
        .admin_api_key()
        .first_token_for_scope(crate::auth::admin_api_key::ApiTokenScope::Webhook)
        .await
        .ok()
        .flatten();
    let view = service
        .update_wecom_callback_config(
            &destination_id,
            request.enabled,
            request.token.as_deref(),
            request.encoding_aes_key.as_deref(),
            request.admin_users.as_deref(),
            request.clear_secrets,
            webhook_key.as_deref(),
        )
        .await
        .api_err(&headers)?;

    let mut menu_synced = false;
    let mut menu_sync_error: Option<String> = None;
    if view.enabled
        && let Some(hexgate) = state.hexgate()
        && let Ok(Some(app)) = service.resolve_wecom_app_for_bridge(&destination_id).await
        && app.enabled
        && !app.corp_id.is_empty()
        && !app.agent_id.is_empty()
        && !app.secret.is_empty()
    {
        match hexgate.state().sync_wecom_menu_for_host_app(app).await {
            Ok(()) => {
                menu_synced = true;
            }
            Err(error) => {
                menu_sync_error = Some(error);
            }
        }
    }

    Ok(Json(json!({
        "wecomCallback": view,
        "menuSynced": menu_synced,
        "menuSyncError": menu_sync_error,
    })))
}

pub(crate) async fn admin_sync_wecom_menu(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let Some(hexgate) = state.hexgate() else {
        return Err(ApiError::service_unavailable(
            &headers,
            "云盘与订阅引擎尚未就绪，暂时无法同步企业微信菜单",
        ));
    };
    let Some(app) = service
        .resolve_wecom_app_for_bridge(&destination_id)
        .await
        .api_err(&headers)?
    else {
        return Err(ApiError::not_found(&headers, "企业微信应用通知目标不存在"));
    };
    if app.corp_id.is_empty() || app.agent_id.is_empty() || app.secret.is_empty() {
        return Err(ApiError::bad_request(
            &headers,
            "企业微信应用的 CorpID、AgentId 或 Secret 配置不完整",
        ));
    }
    hexgate
        .state()
        .sync_wecom_menu_for_host_app(app)
        .await
        .map_err(|error| {
            ApiError::from(api_error(
                &headers,
                StatusCode::BAD_GATEWAY,
                lux::ApiErrorCode::PluginUnavailable,
                &format!("同步企业微信自定义菜单失败：{error}"),
            ))
        })?;
    Ok(Json(json!({
        "ok": true,
        "message": "企业微信自定义菜单已同步",
    })))
}

#[derive(Deserialize, Default)]
pub(crate) struct DeliveryListQuery {
    #[serde(default)]
    page: Option<i64>,
    #[serde(rename = "pageSize", default)]
    page_size: Option<i64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(rename = "destinationId", default)]
    destination_id: Option<String>,
}

pub(crate) async fn admin_list_webhook_deliveries(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<DeliveryListQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let status = query.status.as_deref().filter(|value| !value.is_empty());
    if status.is_some_and(|value| !matches!(value, "PENDING" | "RUNNING" | "DELIVERED" | "FAILED"))
    {
        return Err(ApiError::bad_request(&headers, "投递状态无效"));
    }
    let destination_id = query
        .destination_id
        .as_deref()
        .filter(|value| !value.is_empty());
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    let (deliveries, total) = service
        .list_deliveries(offset, limit, status, destination_id)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "deliveries": deliveries,
        "page": offset / limit + 1,
        "pageSize": limit,
        "total": total,
    })))
}

pub(crate) async fn admin_retry_webhook_delivery(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(delivery_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let service = state
        .webhooks()
        .ok_or_else(|| webhook_service_unavailable(&headers))?;
    service
        .retry_delivery(&delivery_id)
        .await
        .api_err(&headers)?;
    Ok(StatusCode::NO_CONTENT)
}

impl IntoApiError for WebhookError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(webhook_error_response(headers, self))
    }
}

pub(crate) fn webhook_error_response(headers: &HeaderMap, error: WebhookError) -> Response {
    match error {
        WebhookError::Invalid(message) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            &message,
        )
        .into_response(),
        WebhookError::NotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "Webhook 目标或投递记录不存在",
        )
        .into_response(),
        WebhookError::PluginFailed(code) => {
            tracing::warn!(%code, "webhook notification rejected by provider plugin");
            api_error(
                headers,
                StatusCode::BAD_GATEWAY,
                lux::ApiErrorCode::PluginUnavailable,
                &format!("通知渠道拒绝了该请求（{code}）"),
            )
            .into_response()
        }
        WebhookError::PluginRetryable { message, .. } => {
            tracing::warn!(%message, "webhook notification temporarily failed in provider plugin");
            api_error(
                headers,
                StatusCode::BAD_GATEWAY,
                lux::ApiErrorCode::PluginUnavailable,
                &format!("通知渠道暂时不可用（{message}）"),
            )
            .into_response()
        }
        WebhookError::HttpResponse { status, .. } => {
            tracing::warn!(
                status = status.as_u16(),
                "webhook target returned non-2xx HTTP status"
            );
            api_error(
                headers,
                StatusCode::BAD_GATEWAY,
                lux::ApiErrorCode::PluginUnavailable,
                &format!("通知目标返回 HTTP {}", status.as_u16()),
            )
            .into_response()
        }
        WebhookError::Plugin(message) => {
            tracing::warn!(%message, "webhook provider plugin unavailable");
            api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::PluginUnavailable,
                "通知插件暂时不可用",
            )
            .into_response()
        }
        WebhookError::Storage(_)
        | WebhookError::Io(_)
        | WebhookError::Serialization(_)
        | WebhookError::SecretUnavailable
        | WebhookError::RequestSetup(_) => {
            tracing::warn!(%error, "webhook operation failed");
            api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "Webhook 通知服务暂时不可用",
            )
            .into_response()
        }
    }
}
