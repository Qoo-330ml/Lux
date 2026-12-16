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

const fn default_enabled() -> bool {
    true
}

pub(crate) async fn admin_list_webhook_destinations(
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let (offset, limit) = match lux_page_params(&query) {
        Ok(value) => value,
        Err(message) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                message,
            )
            .into_response();
        }
    };
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    match service.list_destinations(offset, limit).await {
        Ok(destinations) => Json(json!({
            "destinations": destinations,
            "page": offset / limit + 1,
            "pageSize": limit,
        }))
        .into_response(),
        Err(error) => webhook_error_response(&headers, error),
    }
}

pub(crate) async fn admin_get_webhook_destination(
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    match service.get_destination(&destination_id).await {
        Ok(Some(destination)) => Json(json!({ "destination": destination })).into_response(),
        Ok(None) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "Webhook 目标不存在",
        )
        .into_response(),
        Err(error) => webhook_error_response(&headers, error),
    }
}

pub(crate) async fn admin_create_webhook_destination(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<WebhookDestinationCreateRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    let provider_plugin_id = request
        .provider_plugin_id
        .as_deref()
        .unwrap_or(BUILTIN_WEBHOOK_PROVIDER_ID);
    let provider_config = request
        .provider_config
        .as_ref()
        .cloned()
        .unwrap_or_else(|| json!({}));
    match service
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
    {
        Ok((destination, secret)) => (
            StatusCode::CREATED,
            Json(json!({ "destination": destination, "secret": secret })),
        )
            .into_response(),
        Err(error) => webhook_error_response(&headers, error),
    }
}

pub(crate) async fn admin_update_webhook_destination(
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<WebhookDestinationUpdateRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    match service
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
    {
        Ok(destination) => Json(json!({ "destination": destination })).into_response(),
        Err(error) => webhook_error_response(&headers, error),
    }
}

pub(crate) async fn admin_delete_webhook_destination(
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    match service.delete_destination(&destination_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => webhook_error_response(&headers, error),
    }
}

pub(crate) async fn admin_test_webhook_destination(
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    match service.test_destination(&destination_id).await {
        Ok(status) => Json(json!({ "status": status })).into_response(),
        Err(error) => webhook_error_response(&headers, error),
    }
}

pub(crate) async fn admin_rotate_webhook_secret(
    headers: HeaderMap,
    Path(destination_id): Path<String>,
    State(state): State<ReadyAppState>,
    body: Option<Json<WebhookSecretRotateRequest>>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    let requested = body.and_then(|Json(request)| request.secret);
    match service
        .rotate_secret(&destination_id, requested.as_deref())
        .await
    {
        Ok(secret) => Json(json!({ "secret": secret })).into_response(),
        Err(error) => webhook_error_response(&headers, error),
    }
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
    headers: HeaderMap,
    Query(query): Query<DeliveryListQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let (offset, limit) = match page_params(query.page, query.page_size) {
        Ok(value) => value,
        Err(message) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                message,
            )
            .into_response();
        }
    };
    let status = query.status.as_deref().filter(|value| !value.is_empty());
    if status.is_some_and(|value| !matches!(value, "PENDING" | "RUNNING" | "DELIVERED" | "FAILED"))
    {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "投递状态无效",
        )
        .into_response();
    }
    let destination_id = query
        .destination_id
        .as_deref()
        .filter(|value| !value.is_empty());
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    match service
        .list_deliveries(offset, limit, status, destination_id)
        .await
    {
        Ok((deliveries, total)) => Json(json!({
            "deliveries": deliveries,
            "page": offset / limit + 1,
            "pageSize": limit,
            "total": total,
        }))
        .into_response(),
        Err(error) => webhook_error_response(&headers, error),
    }
}

pub(crate) async fn admin_retry_webhook_delivery(
    headers: HeaderMap,
    Path(delivery_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Some(service) = state.webhooks() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Webhook 通知服务尚未就绪",
        )
        .into_response();
    };
    match service.retry_delivery(&delivery_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => webhook_error_response(&headers, error),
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
