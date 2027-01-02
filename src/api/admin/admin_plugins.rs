use axum::{
    body::Bytes,
    http::{HeaderName, HeaderValue, Method, Uri},
    routing::any,
};

use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route("/api/v1/admin/plugins", get(admin_list_plugins))
        .route(
            "/api/v1/admin/notification-providers",
            get(admin_list_notification_providers),
        )
        .route(
            "/api/v1/admin/chapter-sources",
            get(admin_list_chapter_sources),
        )
        .route(
            "/api/v1/admin/plugins/ui-mounts",
            get(admin_list_plugin_ui_mounts),
        )
        .route(
            "/api/v1/admin/plugins/installed",
            get(admin_list_installed_plugins),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/install",
            post(admin_install_plugin),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/update",
            post(admin_update_plugin),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}",
            delete(admin_uninstall_plugin),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/enabled",
            patch(admin_update_plugin_enabled),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/config",
            put(admin_update_plugin_config),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/config/image/{field_key}",
            put(admin_upload_plugin_config_image).layer(DefaultBodyLimit::max(
                crate::application::login_background_assets::MAX_LOGIN_BACKGROUND_ASSET_BYTES,
            )),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/run",
            post(admin_run_plugin),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/logs",
            get(admin_plugin_logs),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/health",
            get(admin_plugin_health),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/icon",
            get(admin_plugin_icon),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/ui",
            any(admin_plugin_ui_proxy_root).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/ui/",
            any(admin_plugin_ui_proxy_root).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/admin/plugins/{plugin_id}/ui/{*path}",
            any(admin_plugin_ui_proxy_path).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/user/plugins/ui-mounts",
            get(user_list_plugin_ui_mounts),
        )
        .route(
            "/api/v1/user/plugins/{plugin_id}/ui",
            any(user_plugin_ui_proxy_root).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/user/plugins/{plugin_id}/ui/",
            any(user_plugin_ui_proxy_root).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/user/plugins/{plugin_id}/ui/{*path}",
            any(user_plugin_ui_proxy_path).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/public/plugins/ui-mounts",
            get(public_list_plugin_ui_mounts),
        )
        .route(
            "/api/v1/public/plugins/{plugin_id}/ui",
            any(public_plugin_ui_proxy_root).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/public/plugins/{plugin_id}/ui/",
            any(public_plugin_ui_proxy_root).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/public/plugins/{plugin_id}/ui/{*path}",
            any(public_plugin_ui_proxy_path).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_UI_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/public/plugins/{plugin_id}/webhook/{*path}",
            any(public_plugin_webhook_proxy_path).layer(DefaultBodyLimit::max(
                crate::application::plugin_protocol::MAX_PLUGIN_WEBHOOK_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/admin/plugin-store",
            get(admin_plugin_store).put(admin_update_plugin_store),
        )
}

pub(crate) async fn admin_list_plugins(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    admin_list_plugins_with_scope(headers, query, state, false).await
}

pub(crate) async fn admin_list_notification_providers(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = lux_page_params(&query).api_err(&headers)?;
    let page = state
        .plugins()
        .list_notification_plugins(offset, limit)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    Ok(Json(plugin_page_json(&page)))
}

pub(crate) async fn admin_list_chapter_sources(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = lux_page_params(&query).api_err(&headers)?;
    let page = state
        .plugins()
        .list_chapter_sources(offset, limit)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    Ok(Json(json!({
        "sources": page.sources.iter().map(|source| json!({
            "id": source.id,
            "name": source.name,
            "description": source.description,
            "version": source.version,
            "capabilities": source.capabilities,
            "lookup": source.lookup,
            "supportedMediaSourceKinds": source.supported_media_source_kinds,
        })).collect::<Vec<_>>(),
        "total": page.total,
        "page": page.offset / page.limit + 1,
        "pageSize": page.limit,
    })))
}

pub(crate) async fn admin_plugin_store(
    _admin: AdminUser,
    State(state): State<ReadyAppState>,
) -> Response {
    let plugins = state.plugins();
    let urls = plugins.plugin_store_sources().await;
    let url = urls.first().cloned();
    Json(json!({
        "urls": urls,
        "url": url,
        "defaultUrl": crate::application::plugin_store::DEFAULT_PLUGIN_STORE_URL,
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginStoreUpdateRequest {
    #[serde(default)]
    pub(crate) urls: Vec<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
}

pub(crate) async fn admin_update_plugin_store(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<PluginStoreUpdateRequest>,
) -> JsonResult {
    let sources = if request.urls.is_empty() {
        request.url.into_iter().collect()
    } else {
        request.urls
    };
    let urls = state
        .plugins()
        .update_plugin_store_sources(&sources)
        .await
        .map_err(|error| match error {
            PluginServiceError::Store(
                crate::application::plugin_store::PluginStoreError::InvalidSource,
            ) => ApiError::bad_request(&headers, "插件商店地址无效"),
            PluginServiceError::Store(
                crate::application::plugin_store::PluginStoreError::TooManySources,
            ) => ApiError::bad_request(&headers, "最多可保存 10 个插件商店地址"),
            error => ApiError::from(plugin_error(&headers, error)),
        })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PLUGIN_STORE_UPDATED",
        Some("plugin_store"),
        None,
        "{}",
    )
    .await;
    let url = urls.first().cloned();
    Ok(Json(json!({
        "urls": urls,
        "url": url,
        "defaultUrl": crate::application::plugin_store::DEFAULT_PLUGIN_STORE_URL,
    })))
}

pub(crate) async fn admin_list_installed_plugins(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    admin_list_plugins_with_scope(headers, query, state, true).await
}

pub(crate) async fn admin_list_plugins_with_scope(
    headers: HeaderMap,
    query: LuxPageQuery,
    state: ReadyAppState,
    installed_only: bool,
) -> JsonResult {
    let (offset, limit) = lux_page_params(&query).api_err(&headers)?;
    let plugins = state.plugins();
    let page = if installed_only {
        plugins.list_installed(offset, limit).await
    } else {
        plugins.list(offset, limit).await
    }
    .map_err(|error| plugin_error(&headers, error))?;
    Ok(Json(plugin_page_json(&page)))
}

pub(crate) async fn admin_install_plugin(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let result = state
        .plugins()
        .install(&plugin_id)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PLUGIN_INSTALLED",
        Some("plugin"),
        Some(&plugin_id),
        "{}",
    )
    .await;
    let status = if result.was_installed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((
        status,
        Json(json!({ "plugin": plugin_json(&result.plugin) })),
    ))
}

pub(crate) async fn admin_update_plugin(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let plugin = state
        .plugins()
        .update(&plugin_id)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PLUGIN_UPDATED",
        Some("plugin"),
        Some(&plugin_id),
        "{}",
    )
    .await;
    Ok(Json(json!({ "plugin": plugin_json(&plugin) })))
}

async fn sync_hexgate_tmdb_if_needed(state: &ReadyAppState, plugin_id: &str) {
    if plugin_id == "org.lux.tmdb"
        && let Some(hexgate) = state.hexgate()
    {
        hexgate.state().sync_host_tmdb_api_key().await;
    }
}

pub(crate) async fn admin_uninstall_plugin(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let plugins = state.plugins();
    if plugins.is_media_probe_plugin(&plugin_id).await
        && !plugins.is_builtin_plugin(&plugin_id).await
        && let Err(error) = state.strm_probe().cancel_active_jobs().await
    {
        tracing::error!(%error, "STRM probe jobs could not be cancelled before plugin uninstall");
    }
    plugins
        .uninstall(&plugin_id)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    sync_hexgate_tmdb_if_needed(&state, &plugin_id).await;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PLUGIN_UNINSTALLED",
        Some("plugin"),
        Some(&plugin_id),
        "{}",
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginEnabledRequest {
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) approve_host_api: Option<Vec<String>>,
}

pub(crate) async fn admin_update_plugin_enabled(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<PluginEnabledRequest>,
) -> JsonResult {
    let plugins = state.plugins();
    let is_media_probe = plugins.is_media_probe_plugin(&plugin_id).await;
    if is_media_probe
        && !request.enabled
        && let Err(error) = state.strm_probe().cancel_active_jobs().await
    {
        tracing::error!(%error, "STRM probe jobs could not be cancelled before plugin disable");
    }
    let plugin = plugins
        .set_enabled_with_approval(
            &plugin_id,
            request.enabled,
            request.approve_host_api.as_deref(),
        )
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    sync_hexgate_tmdb_if_needed(&state, &plugin_id).await;
    if is_media_probe && request.enabled {
        state.strm_probe().schedule_configured_jobs_when_available();
    }
    record_audit_event_for_actor(
        &state,
        &actor,
        if request.enabled {
            "PLUGIN_ENABLED"
        } else {
            "PLUGIN_DISABLED"
        },
        Some("plugin"),
        Some(&plugin_id),
        "{}",
    )
    .await;
    Ok(Json(json!({ "plugin": plugin_json(&plugin) })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginConfigRequest {
    #[serde(flatten)]
    pub(crate) values: serde_json::Map<String, Value>,
}

pub(crate) async fn admin_update_plugin_config(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<PluginConfigRequest>,
) -> JsonResult {
    let plugins = state.plugins();
    let is_strm_media_info = plugins.is_media_probe_plugin(&plugin_id).await;
    let previous_library_ids = if is_strm_media_info {
        configured_media_info_library_ids(plugins).await
    } else {
        None
    };
    let plugin = plugins
        .update_dynamic_config(&plugin_id, request.values)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    let selection_changed = is_strm_media_info
        && previous_library_ids != configured_media_info_library_ids(plugins).await;
    if selection_changed && let Err(error) = state.strm_probe().cancel_active_jobs().await {
        tracing::error!(%error, "STRM probe jobs could not be cancelled after library selection changed");
    }
    plugins.reload_or_restart(&plugin_id).await;
    sync_hexgate_tmdb_if_needed(&state, &plugin_id).await;
    if selection_changed
        && plugins
            .enabled_media_info_settings()
            .await
            .is_ok_and(|settings| settings.is_some())
    {
        state.strm_probe().schedule_configured_jobs_when_available();
    }
    record_audit_event_for_actor(
        &state,
        &actor,
        "PLUGIN_CONFIG_UPDATED",
        Some("plugin"),
        Some(&plugin_id),
        "{}",
    )
    .await;
    Ok(Json(json!({ "plugin": plugin_json(&plugin) })))
}

async fn configured_media_info_library_ids(plugins: &PluginService) -> Option<Vec<String>> {
    let mut library_ids = plugins
        .media_info_settings()
        .await
        .ok()?
        .library_ids
        .into_iter()
        .map(|library_id| library_id.to_string())
        .collect::<Vec<_>>();
    library_ids.sort();
    Some(library_ids)
}

pub(crate) async fn admin_upload_plugin_config_image(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path((plugin_id, field_key)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> JsonResult {
    let asset = state
        .plugins()
        .upload_login_background_image(&plugin_id, &field_key, &body)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PLUGIN_CONFIG_UPDATED",
        Some("plugin"),
        Some(&plugin_id),
        "{\"kind\":\"image_upload\"}",
    )
    .await;
    Ok(Json(json!({
        "assetId": asset.asset_id,
        "contentType": asset.content_type,
        "configured": true
    })))
}

pub(crate) fn plugin_error(headers: &HeaderMap, error: PluginServiceError) -> Response {
    match error {
        PluginServiceError::UnknownPlugin(_) => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "插件不存在",
        )
        .into_response(),
        PluginServiceError::Unavailable(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            "插件尚未安装或配置完成",
        )
        .into_response(),
        PluginServiceError::InvalidConfig => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "插件配置无效",
        )
        .into_response(),
        PluginServiceError::PermissionApprovalRequired(required) => {
            let request_id = headers
                .get("x-request-id")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("unknown");
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": {
                        "code": "PLUGIN_PERMISSION_APPROVAL_REQUIRED",
                        "message": "启用该插件前需管理员明确确认其声明的 Host API 权限清单",
                        "requestId": request_id,
                        "requiredHostApi": required,
                    }
                })),
            )
                .into_response()
        }
        PluginServiceError::Unsupported(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            "插件不支持该能力",
        )
        .into_response(),
        PluginServiceError::InvalidRequest(_) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "插件请求参数无效",
        )
        .into_response(),
        PluginServiceError::ImageAsset(error) => match error {
            crate::application::login_background_assets::LoginBackgroundAssetError::TooLarge => {
                api_error(
                    headers,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    lux::ApiErrorCode::InvalidRequest,
                    "图片超过 5 MiB 大小限制",
                )
                .into_response()
            }
            crate::application::login_background_assets::LoginBackgroundAssetError::InvalidContent
            | crate::application::login_background_assets::LoginBackgroundAssetError::DimensionsTooLarge
            | crate::application::login_background_assets::LoginBackgroundAssetError::InvalidAssetId => {
                api_error(
                    headers,
                    StatusCode::BAD_REQUEST,
                    lux::ApiErrorCode::InvalidRequest,
                    "图片格式或尺寸无效",
                )
                .into_response()
            }
            crate::application::login_background_assets::LoginBackgroundAssetError::InvalidPath
            | crate::application::login_background_assets::LoginBackgroundAssetError::Io(_) => api_error(
                headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                lux::ApiErrorCode::Internal,
                "图片保存失败",
            )
            .into_response(),
        },
        PluginServiceError::BuiltinPluginCannotBeUninstalled(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "内置插件不可卸载",
        )
        .into_response(),
        PluginServiceError::IncompatibleEdition {
            current_edition,
            required_editions,
            ..
        } => {
            let message = if required_editions.iter().any(|e| e == "lux")
                && !required_editions.iter().any(|e| e == "lux-hexgate")
                && current_edition == "lux-hexgate"
            {
                "该插件仅适用于标准版 Lux，与当前融合版不兼容"
            } else if required_editions.iter().any(|e| e == "lux-hexgate")
                && !required_editions.iter().any(|e| e == "lux")
                && current_edition == "lux"
            {
                "该插件仅适用于融合版 Lux，与当前标准版不兼容"
            } else {
                "该插件与当前 Lux 版本不兼容"
            };
            api_error(
                headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                message,
            )
            .into_response()
        }
        PluginServiceError::NoUpdate => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginNoUpdate,
            "插件已经是最新版本",
        )
        .into_response(),
        PluginServiceError::ConfigIo(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "插件配置保存失败",
        )
        .into_response(),
        PluginServiceError::Runtime(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            "插件进程暂时不可用",
        )
        .into_response(),
        PluginServiceError::Store(store_error) => plugin_store_error(headers, store_error),
        PluginServiceError::InvalidResponse => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            "插件返回的数据无效",
        )
        .into_response(),
        PluginServiceError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用",
        )
        .into_response(),
    }
}

pub(crate) fn plugin_page_json(page: &PluginPage) -> Value {
    json!({
        "edition": page.edition,
        "plugins": page.plugins.iter().map(plugin_json).collect::<Vec<_>>(),
        "total": page.total,
        "page": page.offset / page.limit + 1,
        "pageSize": page.limit,
    })
}

pub(crate) async fn admin_run_plugin(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if !state.plugins().is_media_probe_plugin(&plugin_id).await {
        return Err(ApiError::bad_request(&headers, "该插件不支持后台运行"));
    }
    let jobs =
        crate::application::admin_job_workers::start_configured_strm_probe_jobs(state.strm_probe())
            .await
            .api_err(&headers)?;
    let operation_id = jobs
        .first()
        .map(|job| job.operation_id.clone())
        .unwrap_or_default();
    record_audit_event_for_actor(
        &state,
        &actor,
        "STRM_PROBE_STARTED",
        Some("strm_probe_operation"),
        Some(&operation_id),
        &format!(r#"{{"jobCount":{}}}"#, jobs.len()),
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "operationId": operation_id,
            "jobs": jobs,
        })),
    ))
}

#[derive(Deserialize)]
pub(crate) struct PluginLogsQuery {
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

pub(crate) async fn admin_plugin_logs(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    Query(query): Query<PluginLogsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let limit = query.limit.unwrap_or(100).clamp(
        1,
        crate::application::plugin_runtime::MAX_PLUGIN_STDERR_LINES,
    );
    let (canonical_id, logs) = state
        .plugins()
        .recent_logs(&plugin_id, limit)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    Ok(Json(json!({
        "pluginId": canonical_id,
        "logs": logs
            .into_iter()
            .map(|entry| json!({
                "timestamp": entry.timestamp,
                "stream": entry.stream,
                "message": entry.message,
            }))
            .collect::<Vec<_>>(),
    })))
}

pub(crate) async fn admin_plugin_health(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let report = state
        .plugins()
        .plugin_health(&plugin_id)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    Ok((StatusCode::OK, Json(report)).into_response())
}

/// Marker extension attached to responses proxied from a plugin's supervised UI server
/// so API-namespace middleware does not rewrite HTML or non-JSON upstream responses into
/// Lux's generic JSON 404 fallback.
#[derive(Clone, Copy)]
pub(in crate::api) struct PluginUiProxyResponse;

const PLUGIN_UI_PROXY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const PLUGIN_WEBHOOK_PROXY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const PUBLIC_PLUGIN_UI_RATE_LIMIT: u32 = 120;
const PUBLIC_PLUGIN_WEBHOOK_RATE_LIMIT: u32 = 120;

fn is_allowed_plugin_ui_request_header(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-language"
            | "content-type"
            | "if-none-match"
            | "if-modified-since"
            | "range"
            | "user-agent"
            | "x-requested-with"
    )
}

fn is_allowed_plugin_webhook_request_header(name: &str) -> bool {
    if matches!(
        name,
        "accept"
            | "content-type"
            | "user-agent"
            | "x-timestamp"
            | "x-nonce"
            | "x-request-id"
            | "x-idempotency-key"
            | "stripe-signature"
    ) {
        return true;
    }
    name.starts_with("x-signature")
        || name.starts_with("x-webhook-")
        || name.starts_with("x-hub-signature")
        || name.starts_with("alipay-")
        || name.starts_with("wechatpay-")
}

/// One active plugin UI mount returned by the admin, user, and public `ui-mounts` endpoints.
///
/// The Web client builds its dynamic routes from `pluginId` + `mountId` and its same-origin
/// iframe URL from `proxyBasePath` + `entryPath`, so this shape is exported to TypeScript to keep
/// both sides on one contract.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginUiMountView {
    pub(crate) plugin_id: String,
    pub(crate) plugin_name: String,
    pub(crate) mount_id: String,
    pub(crate) placement: String,
    pub(crate) label: String,
    pub(crate) icon: Option<String>,
    pub(crate) order: Option<i32>,
    pub(crate) entry_path: String,
    pub(crate) public_slug: Option<String>,
    /// Scope-specific same-origin proxy base, e.g. `/api/v1/admin/plugins/{pluginId}/ui`.
    pub(crate) proxy_base_path: String,
}

/// Response of `GET /api/v1/{admin,user,public}/plugins/ui-mounts`.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PluginUiMountsResponse {
    pub(crate) mounts: Vec<PluginUiMountView>,
}

fn plugin_ui_mounts_response(
    mounts: &[crate::application::plugins::ActivePluginUiMount],
) -> PluginUiMountsResponse {
    PluginUiMountsResponse {
        mounts: mounts.iter().map(plugin_ui_mount_view).collect(),
    }
}

fn plugin_ui_mount_view(
    entry: &crate::application::plugins::ActivePluginUiMount,
) -> PluginUiMountView {
    PluginUiMountView {
        plugin_id: entry.plugin_id.clone(),
        plugin_name: entry.plugin_name.clone(),
        mount_id: entry.mount.id.clone(),
        placement: entry.mount.placement.clone(),
        label: entry.mount.label.clone(),
        icon: entry.mount.icon.clone(),
        order: entry.mount.order,
        entry_path: entry.mount.entry_path.clone(),
        public_slug: entry.mount.public_slug.clone(),
        proxy_base_path: entry.ui_base_url.clone(),
    }
}

pub(crate) async fn admin_list_plugin_ui_mounts(
    _admin: AdminUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult<PluginUiMountsResponse> {
    let mounts = state
        .plugins()
        .list_active_ui_mounts(crate::application::plugins::PluginUiMountScope::Admin)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    Ok(Json(plugin_ui_mounts_response(&mounts)))
}

pub(crate) async fn user_list_plugin_ui_mounts(
    _user: WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult<PluginUiMountsResponse> {
    let mounts = state
        .plugins()
        .list_active_ui_mounts(crate::application::plugins::PluginUiMountScope::User)
        .await
        .map_err(|error| plugin_error(&headers, error))?;
    Ok(Json(plugin_ui_mounts_response(&mounts)))
}

pub(crate) async fn public_list_plugin_ui_mounts(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let ip_key = request_client_ip(&headers, &state)
        .await
        .unwrap_or_else(|| "unknown".to_owned());
    if !state
        .keyed_rate_limiter
        .try_acquire(
            &format!("public-plugin-mounts:{ip_key}"),
            PUBLIC_PLUGIN_UI_RATE_LIMIT,
        )
        .await
    {
        return api_error(
            &headers,
            StatusCode::TOO_MANY_REQUESTS,
            lux::ApiErrorCode::RateLimited,
            "请求过于频繁，请稍后重试",
        )
        .into_response();
    }
    match state
        .plugins()
        .list_active_ui_mounts(crate::application::plugins::PluginUiMountScope::Public)
        .await
    {
        Ok(mounts) => Json(plugin_ui_mounts_response(&mounts)).into_response(),
        Err(error) => plugin_error(&headers, error),
    }
}

fn is_allowed_plugin_ui_response_header(name: &str) -> bool {
    matches!(
        name,
        "content-type"
            | "cache-control"
            | "etag"
            | "last-modified"
            | "vary"
            | "content-disposition"
            | "accept-ranges"
            | "content-range"
    )
}

fn contains_encoded_path_separator_or_dot(value: &str) -> bool {
    value.as_bytes().windows(3).any(|window| {
        window[0] == b'%'
            && (window[1..].eq_ignore_ascii_case(b"2e")
                || window[1..].eq_ignore_ascii_case(b"2f")
                || window[1..].eq_ignore_ascii_case(b"5c"))
    })
}

fn is_safe_plugin_proxy_sub_path(sub_path: &str) -> bool {
    !sub_path.contains('\\')
        && !sub_path.contains('?')
        && !sub_path.contains('#')
        && !sub_path.chars().any(char::is_control)
        && !contains_encoded_path_separator_or_dot(sub_path)
        && !sub_path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
}

fn is_safe_plugin_id(plugin_id: &str) -> bool {
    !plugin_id.is_empty()
        && plugin_id.len() <= 128
        && plugin_id != "."
        && plugin_id != ".."
        && !plugin_id.chars().any(char::is_control)
        && !plugin_id.contains('/')
        && !plugin_id.contains('\\')
        && !contains_encoded_path_separator_or_dot(plugin_id)
}

fn is_safe_plugin_ui_redirect_location(location: &str, ui_base: &str) -> bool {
    let trimmed = location.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_control)
        || trimmed.contains('\\')
        || trimmed.starts_with("//")
    {
        return false;
    }
    // Reject any URI scheme (`:` before the first `/`, `?`, or `#` per RFC 3986).
    let before_delim = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    if before_delim.contains(':') {
        return false;
    }
    let path_part = trimmed.split(['?', '#']).next().unwrap_or("");
    if contains_encoded_path_separator_or_dot(path_part) {
        return false;
    }
    let ui_base_clean = ui_base.trim_end_matches('/');
    if ui_base_clean.is_empty() || !ui_base_clean.starts_with('/') {
        return false;
    }
    let base_segments: Vec<&str> = ui_base_clean
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if base_segments.is_empty() {
        return false;
    }
    let mut resolved: Vec<&str> = if path_part.starts_with('/') {
        Vec::new()
    } else {
        base_segments.clone()
    };
    for segment in path_part.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return false;
        }
        resolved.push(segment);
    }
    resolved.len() >= base_segments.len() && resolved[..base_segments.len()] == base_segments[..]
}

pub(crate) async fn admin_plugin_ui_proxy_root(
    Path(plugin_id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    admin_plugin_ui_proxy(plugin_id, "/".to_owned(), method, uri, headers, state, body).await
}

pub(crate) async fn admin_plugin_ui_proxy_path(
    Path((plugin_id, raw_path)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let sub_path = format!("/{}", raw_path.trim_start_matches('/'));
    admin_plugin_ui_proxy(plugin_id, sub_path, method, uri, headers, state, body).await
}

async fn admin_plugin_ui_proxy(
    plugin_id: String,
    sub_path: String,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    state: ReadyAppState,
    body: Bytes,
) -> Response {
    if !matches!(
        method,
        Method::GET | Method::HEAD | Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return api_error(
            &headers,
            StatusCode::METHOD_NOT_ALLOWED,
            lux::ApiErrorCode::InvalidRequest,
            "插件工作台不支持该 HTTP 方法",
        )
        .into_response();
    }

    let require_csrf = !matches!(method, Method::GET | Method::HEAD);
    let actor = match require_admin(&headers, &state, require_csrf).await {
        Ok(actor) => actor,
        Err(response) => return *response,
    };

    if !is_safe_plugin_proxy_sub_path(&sub_path) {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "插件工作台路径无效",
        )
        .into_response();
    }

    let Ok(reqwest_method) = reqwest::Method::from_bytes(method.as_str().as_bytes()) else {
        return api_error(
            &headers,
            StatusCode::METHOD_NOT_ALLOWED,
            lux::ApiErrorCode::InvalidRequest,
            "插件工作台不支持该 HTTP 方法",
        )
        .into_response();
    };

    let safe_plugin_id = plugin_id.trim();
    if !is_safe_plugin_id(safe_plugin_id) {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "插件标识无效",
        )
        .into_response();
    }

    let ui_base = format!("/api/v1/admin/plugins/{safe_plugin_id}/ui");
    let actor_label = actor
        .username_normalized
        .as_deref()
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
        .unwrap_or(if actor.is_shared_admin_api_key {
            "admin-api-key"
        } else {
            "admin"
        });

    let mut forwarded_headers = Vec::with_capacity(10);
    for (name, value) in &headers {
        let lower = name.as_str().to_ascii_lowercase();
        if !is_allowed_plugin_ui_request_header(&lower) {
            continue;
        }
        if let Ok(text) = value.to_str()
            && !text.chars().any(char::is_control)
        {
            forwarded_headers.push((lower, text.to_owned()));
        }
    }
    forwarded_headers.push(("x-lux-plugin-ui-base".to_owned(), ui_base.clone()));
    forwarded_headers.push(("x-lux-admin-actor".to_owned(), actor_label.to_owned()));
    forwarded_headers.push(("x-lux-actor-role".to_owned(), "admin".to_owned()));
    if let Some(user_id) = actor.user_id.map(|id| id.to_string()) {
        forwarded_headers.push(("x-lux-actor-id".to_owned(), user_id));
    }

    finish_plugin_ui_proxy(
        crate::application::plugins::PluginUiMountScope::Admin,
        safe_plugin_id,
        &ui_base,
        reqwest_method,
        &sub_path,
        uri.query(),
        &forwarded_headers,
        body.to_vec(),
        &headers,
        &state,
    )
    .await
}

pub(crate) async fn user_plugin_ui_proxy_root(
    Path(plugin_id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    user_plugin_ui_proxy(plugin_id, "/".to_owned(), method, uri, headers, state, body).await
}

pub(crate) async fn user_plugin_ui_proxy_path(
    Path((plugin_id, raw_path)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let sub_path = format!("/{}", raw_path.trim_start_matches('/'));
    user_plugin_ui_proxy(plugin_id, sub_path, method, uri, headers, state, body).await
}

async fn user_plugin_ui_proxy(
    plugin_id: String,
    sub_path: String,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    state: ReadyAppState,
    body: Bytes,
) -> Response {
    if !matches!(
        method,
        Method::GET | Method::HEAD | Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return api_error(
            &headers,
            StatusCode::METHOD_NOT_ALLOWED,
            lux::ApiErrorCode::InvalidRequest,
            "插件页面不支持该 HTTP 方法",
        )
        .into_response();
    }

    let user = if matches!(method, Method::GET | Method::HEAD) {
        match require_web_user(&headers, &state).await {
            Ok(user) => user,
            Err(response) => return *response,
        }
    } else {
        match users::require_web_user_with_csrf(&headers, &state).await {
            Ok(user) => user,
            Err(response) => return *response,
        }
    };

    let Some((safe_plugin_id, reqwest_method)) =
        validate_plugin_proxy_target(&plugin_id, &sub_path, &method)
    else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "插件页面路径或标识无效",
        )
        .into_response();
    };

    let ui_base = format!("/api/v1/user/plugins/{safe_plugin_id}/ui");
    let mut forwarded_headers = collect_allowed_ui_request_headers(&headers);
    forwarded_headers.push(("x-lux-plugin-ui-base".to_owned(), ui_base.clone()));
    forwarded_headers.push(("x-lux-actor-id".to_owned(), user.id.to_string()));
    forwarded_headers.push((
        "x-lux-actor-username".to_owned(),
        user.username_normalized.clone(),
    ));
    forwarded_headers.push((
        "x-lux-actor-role".to_owned(),
        if user.can_manage_server {
            "admin"
        } else {
            "user"
        }
        .to_owned(),
    ));

    finish_plugin_ui_proxy(
        crate::application::plugins::PluginUiMountScope::User,
        safe_plugin_id,
        &ui_base,
        reqwest_method,
        &sub_path,
        uri.query(),
        &forwarded_headers,
        body.to_vec(),
        &headers,
        &state,
    )
    .await
}

pub(crate) async fn public_plugin_ui_proxy_root(
    Path(plugin_id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    public_plugin_ui_proxy(plugin_id, "/".to_owned(), method, uri, headers, state, body).await
}

pub(crate) async fn public_plugin_ui_proxy_path(
    Path((plugin_id, raw_path)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let sub_path = format!("/{}", raw_path.trim_start_matches('/'));
    public_plugin_ui_proxy(plugin_id, sub_path, method, uri, headers, state, body).await
}

async fn public_plugin_ui_proxy(
    plugin_id: String,
    sub_path: String,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    state: ReadyAppState,
    body: Bytes,
) -> Response {
    if !matches!(method, Method::GET | Method::HEAD | Method::POST) {
        return api_error(
            &headers,
            StatusCode::METHOD_NOT_ALLOWED,
            lux::ApiErrorCode::InvalidRequest,
            "公开插件页面不支持该 HTTP 方法",
        )
        .into_response();
    }

    let Some((safe_plugin_id, reqwest_method)) =
        validate_plugin_proxy_target(&plugin_id, &sub_path, &method)
    else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "插件页面路径或标识无效",
        )
        .into_response();
    };

    let ip_key = request_client_ip(&headers, &state)
        .await
        .unwrap_or_else(|| "unknown".to_owned());
    if !state
        .keyed_rate_limiter
        .try_acquire(
            &format!("public-plugin-ui:{safe_plugin_id}:{ip_key}"),
            PUBLIC_PLUGIN_UI_RATE_LIMIT,
        )
        .await
    {
        return api_error(
            &headers,
            StatusCode::TOO_MANY_REQUESTS,
            lux::ApiErrorCode::RateLimited,
            "请求过于频繁，请稍后重试",
        )
        .into_response();
    }

    let ui_base = format!("/api/v1/public/plugins/{safe_plugin_id}/ui");
    let mut forwarded_headers = collect_allowed_ui_request_headers(&headers);
    forwarded_headers.push(("x-lux-plugin-ui-base".to_owned(), ui_base.clone()));

    finish_plugin_ui_proxy(
        crate::application::plugins::PluginUiMountScope::Public,
        safe_plugin_id,
        &ui_base,
        reqwest_method,
        &sub_path,
        uri.query(),
        &forwarded_headers,
        body.to_vec(),
        &headers,
        &state,
    )
    .await
}

pub(crate) async fn public_plugin_webhook_proxy_path(
    Path((plugin_id, raw_path)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    if !matches!(
        method,
        Method::GET | Method::HEAD | Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return api_error(
            &headers,
            StatusCode::METHOD_NOT_ALLOWED,
            lux::ApiErrorCode::InvalidRequest,
            "插件回调网关不支持该 HTTP 方法",
        )
        .into_response();
    }
    let sub_path = format!("/{}", raw_path.trim_start_matches('/'));
    let Some((safe_plugin_id, reqwest_method)) =
        validate_plugin_proxy_target(&plugin_id, &sub_path, &method)
    else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "插件回调路径或标识无效",
        )
        .into_response();
    };

    let ip_key = request_client_ip(&headers, &state)
        .await
        .unwrap_or_else(|| "unknown".to_owned());
    if !state
        .keyed_rate_limiter
        .try_acquire(
            &format!("public-plugin-webhook:{safe_plugin_id}:{ip_key}"),
            PUBLIC_PLUGIN_WEBHOOK_RATE_LIMIT,
        )
        .await
    {
        return api_error(
            &headers,
            StatusCode::TOO_MANY_REQUESTS,
            lux::ApiErrorCode::RateLimited,
            "请求过于频繁，请稍后重试",
        )
        .into_response();
    }

    let mut forwarded_headers = Vec::with_capacity(12);
    for (name, value) in &headers {
        let lower = name.as_str().to_ascii_lowercase();
        if !is_allowed_plugin_webhook_request_header(&lower) {
            continue;
        }
        if let Ok(text) = value.to_str()
            && !text.chars().any(char::is_control)
        {
            forwarded_headers.push((lower, text.to_owned()));
        }
    }

    let upstream = match state
        .plugins()
        .proxy_webhook_http(
            safe_plugin_id,
            reqwest_method,
            &sub_path,
            uri.query(),
            &forwarded_headers,
            body.to_vec(),
            crate::application::plugin_protocol::MAX_PLUGIN_WEBHOOK_RESPONSE_BYTES,
            PLUGIN_WEBHOOK_PROXY_TIMEOUT,
        )
        .await
    {
        Ok(response) => response,
        Err(PluginServiceError::UnknownPlugin(_))
        | Err(PluginServiceError::Unsupported(_))
        | Err(PluginServiceError::InvalidRequest(_)) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "未找到匹配的插件回调入口",
            )
            .into_response();
        }
        Err(PluginServiceError::Unavailable(_)) => {
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::PluginUnavailable,
                "插件未启用或暂时不可用",
            )
            .into_response();
        }
        Err(PluginServiceError::Runtime(
            crate::application::plugin_runtime::PluginRuntimeError::Timeout,
        )) => {
            return api_error(
                &headers,
                StatusCode::GATEWAY_TIMEOUT,
                lux::ApiErrorCode::PluginUnavailable,
                "插件回调响应超时",
            )
            .into_response();
        }
        Err(PluginServiceError::Runtime(_)) => {
            return api_error(
                &headers,
                StatusCode::BAD_GATEWAY,
                lux::ApiErrorCode::PluginUnavailable,
                "插件回调进程响应异常",
            )
            .into_response();
        }
        Err(error) => return plugin_error(&headers, error),
    };

    let status = StatusCode::from_u16(upstream.status).unwrap_or(StatusCode::BAD_GATEWAY);
    tracing::info!(
        plugin_id = %safe_plugin_id,
        method = %method,
        status = status.as_u16(),
        "forwarded public plugin webhook request"
    );

    let mut response_headers = HeaderMap::new();
    for (name, value) in upstream.headers {
        let lower = name.to_ascii_lowercase();
        if !matches!(lower.as_str(), "content-type" | "cache-control") {
            continue;
        }
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(lower.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response_headers.append(header_name, header_value);
        }
    }
    response_headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response_headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );

    let mut response = (status, response_headers, upstream.body).into_response();
    response.extensions_mut().insert(PluginUiProxyResponse);
    response
}

fn validate_plugin_proxy_target<'a>(
    plugin_id: &'a str,
    sub_path: &str,
    method: &Method,
) -> Option<(&'a str, reqwest::Method)> {
    if !is_safe_plugin_proxy_sub_path(sub_path) {
        return None;
    }
    let safe_plugin_id = plugin_id.trim();
    if !is_safe_plugin_id(safe_plugin_id) {
        return None;
    }
    let reqwest_method = reqwest::Method::from_bytes(method.as_str().as_bytes()).ok()?;
    Some((safe_plugin_id, reqwest_method))
}

fn collect_allowed_ui_request_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut forwarded = Vec::with_capacity(10);
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if !is_allowed_plugin_ui_request_header(&lower) {
            continue;
        }
        if let Ok(text) = value.to_str()
            && !text.chars().any(char::is_control)
        {
            forwarded.push((lower, text.to_owned()));
        }
    }
    forwarded
}

#[allow(clippy::too_many_arguments)]
async fn finish_plugin_ui_proxy(
    scope: crate::application::plugins::PluginUiMountScope,
    safe_plugin_id: &str,
    ui_base: &str,
    reqwest_method: reqwest::Method,
    sub_path: &str,
    query: Option<&str>,
    forwarded_headers: &[(String, String)],
    body: Vec<u8>,
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Response {
    let upstream = match state
        .plugins()
        .proxy_ui_http_for_scope(
            scope,
            safe_plugin_id,
            reqwest_method,
            sub_path,
            query,
            forwarded_headers,
            body,
            crate::application::plugin_protocol::MAX_PLUGIN_UI_RESPONSE_BYTES,
            PLUGIN_UI_PROXY_TIMEOUT,
        )
        .await
    {
        Ok(response) => response,
        Err(PluginServiceError::UnknownPlugin(_)) => {
            return api_error(
                headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "未找到指定插件",
            )
            .into_response();
        }
        Err(PluginServiceError::Unsupported(_)) => {
            return api_error(
                headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "该插件未声明工作台界面能力",
            )
            .into_response();
        }
        Err(PluginServiceError::InvalidRequest(_)) => {
            return api_error(
                headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::PermissionDenied,
                "请求路径超出该插件声明的挂载范围",
            )
            .into_response();
        }
        Err(PluginServiceError::Unavailable(_)) => {
            return api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::PluginUnavailable,
                "插件未启用或暂时不可用",
            )
            .into_response();
        }
        Err(PluginServiceError::Runtime(
            crate::application::plugin_runtime::PluginRuntimeError::Timeout,
        )) => {
            return api_error(
                headers,
                StatusCode::GATEWAY_TIMEOUT,
                lux::ApiErrorCode::PluginUnavailable,
                "插件工作台响应超时",
            )
            .into_response();
        }
        Err(PluginServiceError::Runtime(_)) => {
            return api_error(
                headers,
                StatusCode::BAD_GATEWAY,
                lux::ApiErrorCode::PluginUnavailable,
                "插件工作台进程响应异常",
            )
            .into_response();
        }
        Err(error) => return plugin_error(headers, error),
    };

    let status = StatusCode::from_u16(upstream.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response_headers = HeaderMap::new();
    let mut has_cache_control = false;
    for (name, value) in upstream.headers {
        let lower = name.to_ascii_lowercase();
        let allowed = is_allowed_plugin_ui_response_header(&lower)
            || (lower == "location" && is_safe_plugin_ui_redirect_location(&value, ui_base));
        if !allowed {
            continue;
        }
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(lower.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            if lower == "cache-control" {
                has_cache_control = true;
            }
            response_headers.append(header_name, header_value);
        }
    }
    if !has_cache_control {
        response_headers.insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
    }
    response_headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("SAMEORIGIN"),
    );
    response_headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("frame-ancestors 'self'"),
    );
    response_headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response_headers.insert(
        axum::http::header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );

    let mut response = (status, response_headers, upstream.body).into_response();
    response.extensions_mut().insert(PluginUiProxyResponse);
    response
}

pub(crate) async fn admin_plugin_icon(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(plugin_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let icon = match state.plugins().load_plugin_icon(&plugin_id).await {
        Ok(Some(icon)) => icon,
        Ok(None) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "插件未提供图标",
            )
            .into_response();
        }
        Err(error) => return plugin_error(&headers, error),
    };
    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static(icon.content_type),
    );
    response_headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response_headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    response_headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    (StatusCode::OK, response_headers, icon.bytes).into_response()
}

pub(crate) fn plugin_json(plugin: &crate::application::plugins::PluginView) -> Value {
    let secret_field = plugin.secret_field.as_ref().map(|field| {
        json!({
            "key": field.key,
            "label": field.label,
            "type": field.input_type,
            "required": field.required,
            "sensitive": field.sensitive,
            "description": field.description,
        })
    });
    let config_fields: Vec<Value> = plugin
        .config_fields
        .iter()
        .map(|field| {
            let options: Vec<Value> = field
                .options
                .iter()
                .map(|option| {
                    json!({
                        "value": option.value,
                        "label": option.label,
                    })
                })
                .collect();
            json!({
                "key": field.key,
                "label": field.label,
                "type": field.input_type,
                "required": field.required,
                "sensitive": field.sensitive,
                "description": field.description,
                "multiple": field.multiple,
                "optionsSource": field.options_source,
                "defaultValue": field.default_value,
                "minimum": field.minimum,
                "maximum": field.maximum,
                "options": options,
            })
        })
        .collect();
    let ui_panel = plugin.ui_panel.as_ref().map(|panel| {
        json!({
            "title": panel.title,
            "entryPath": panel.entry_path,
        })
    });
    let ui_mounts: Vec<Value> = plugin
        .ui_mounts
        .iter()
        .map(|mount| {
            json!({
                "id": mount.id,
                "placement": mount.placement,
                "label": mount.label,
                "icon": mount.icon,
                "entryPath": mount.entry_path,
                "order": mount.order,
                "publicSlug": mount.public_slug,
            })
        })
        .collect();
    let public_webhooks: Vec<Value> = plugin
        .public_webhooks
        .iter()
        .map(|wh| {
            json!({
                "id": wh.id,
                "pathPrefix": wh.path_prefix,
                "methods": wh.methods,
            })
        })
        .collect();
    json!({
        "id": plugin.id,
        "name": plugin.name,
        "description": plugin.description,
        "iconUrl": plugin.icon_url,
        "category": plugin.category,
        "apiVersion": plugin.api_version,
        "version": plugin.version,
        "runtime": plugin.runtime,
        "providerKey": plugin.provider_key,
        "compatibleEditions": plugin.compatible_editions,
        "compatible": plugin.compatible,
        "capabilities": plugin.capabilities,
        "subscribedEvents": plugin.subscribed_events,
        "permissions": {
            "network": plugin.declared_network_permissions,
            "hostApi": plugin.declared_host_api,
        },
        "grantedHostApi": plugin.granted_host_api,
        "requiresPermissionApproval": plugin.requires_permission_approval,
        "status": plugin.status,
        "running": plugin.running,
        "lastError": plugin.last_error,
        "installed": plugin.installed,
        "enabled": plugin.enabled,
        "configured": plugin.configured,
        "available": plugin.available,
        "unavailableReason": plugin.unavailable_reason,
        "configurable": plugin.configurable,
        "secretField": secret_field,
        "configFields": config_fields,
        "configValues": plugin.config_values,
        "configSource": plugin.config_source,
        "latestVersion": plugin.latest_version,
        "updateAvailable": plugin.update_available,
        "builtin": plugin.builtin,
        "uninstallable": plugin.uninstallable,
        "hasUiPanel": plugin.has_ui_panel,
        "uiPanel": ui_panel,
        "uiMounts": ui_mounts,
        "publicWebhooks": public_webhooks,
    })
}

fn plugin_store_error(
    headers: &HeaderMap,
    error: crate::application::plugin_store::PluginStoreError,
) -> Response {
    use crate::application::plugin_store::PluginStoreError;
    match error {
        PluginStoreError::InvalidSource => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "插件商店地址无效",
        )
        .into_response(),
        PluginStoreError::TooManySources => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "最多可保存 10 个插件商店地址",
        )
        .into_response(),
        PluginStoreError::StoreUnavailable => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            "插件商店客户端未初始化，请检查代理配置（LUX_PROXY_URL）后重试",
        )
        .into_response(),
        PluginStoreError::UnsupportedPlatform => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::PluginUnavailable,
            "当前系统架构暂无可用的插件安装包",
        )
        .into_response(),
        PluginStoreError::InvalidCatalog => api_error(
            headers,
            StatusCode::BAD_GATEWAY,
            lux::ApiErrorCode::PluginUnavailable,
            "插件商店目录格式无效，请检查商店来源地址",
        )
        .into_response(),
        PluginStoreError::PackageIntegrityMismatch => api_error(
            headers,
            StatusCode::BAD_GATEWAY,
            lux::ApiErrorCode::PluginUnavailable,
            "插件安装包 SHA-256 校验失败，可能下载不完整或源站文件已变更",
        )
        .into_response(),
        PluginStoreError::InvalidPackage => api_error(
            headers,
            StatusCode::BAD_GATEWAY,
            lux::ApiErrorCode::PluginUnavailable,
            "插件安装包格式无效或与当前 Lux 插件运行时不兼容（若为网盘/资源源扩展包，请通过右上角「安装扩展包」安装）",
        )
        .into_response(),
        PluginStoreError::Io(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            "插件安装包写入失败，请检查配置目录权限与可用空间",
        )
        .into_response(),
        PluginStoreError::Http(http_error) => {
            if http_error.is_timeout() {
                api_error(
                    headers,
                    StatusCode::GATEWAY_TIMEOUT,
                    lux::ApiErrorCode::PluginUnavailable,
                    "下载插件包或访问插件商店超时，请检查网络连接或配置代理",
                )
                .into_response()
            } else if let Some(status) = http_error.status() {
                let code = status.as_u16();
                let message = if matches!(code, 401 | 403 | 404) {
                    format!(
                        "插件商店返回 HTTP {code}（若为私有仓库，请通过右上角「安装扩展包」并提供访问令牌或上传压缩包）"
                    )
                } else {
                    format!("插件商店请求失败（HTTP {code}），请稍后重试")
                };
                api_error(
                    headers,
                    StatusCode::BAD_GATEWAY,
                    lux::ApiErrorCode::PluginUnavailable,
                    &message,
                )
                .into_response()
            } else {
                api_error(
                    headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::PluginUnavailable,
                    "无法连接到插件商店或下载源，请检查容器网络、DNS 或代理设置",
                )
                .into_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::plugin_store::PluginStoreError;
    use axum::body::to_bytes;

    async fn decode_response(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("response body");
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        (status, body)
    }

    #[tokio::test]
    async fn plugin_store_error_maps_variants_to_specific_messages() {
        let headers = HeaderMap::new();

        let (status, body) = decode_response(plugin_error(
            &headers,
            PluginServiceError::Store(PluginStoreError::StoreUnavailable),
        ))
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "PLUGIN_UNAVAILABLE");
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("LUX_PROXY_URL"))
        );

        let (status, body) = decode_response(plugin_error(
            &headers,
            PluginServiceError::Store(PluginStoreError::PackageIntegrityMismatch),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("SHA-256"))
        );

        let (status, body) = decode_response(plugin_error(
            &headers,
            PluginServiceError::Store(PluginStoreError::InvalidPackage),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("安装扩展包"))
        );

        let (status, body) = decode_response(plugin_error(
            &headers,
            PluginServiceError::Store(PluginStoreError::UnsupportedPlatform),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("架构"))
        );

        let (status, body) = decode_response(plugin_error(
            &headers,
            PluginServiceError::Store(PluginStoreError::Io(std::io::Error::other("disk full"))),
        ))
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("写入失败"))
        );
    }

    #[test]
    fn validate_plugin_proxy_target_rejects_encoded_and_dot_segments() {
        for valid in ["/", "/portal", "/portal/orders/123", "/assets/app.v1.js"] {
            assert!(
                validate_plugin_proxy_target("org.example.demo", valid, &Method::GET).is_some(),
                "expected valid sub_path: {valid}"
            );
        }
        for invalid in [
            "/.",
            "/..",
            "/portal/./orders",
            "/portal/../admin",
            "/%2e%2e/admin",
            "/%2E%2E/admin",
            "/portal/%2e/orders",
            "/portal/%2fadmin",
            "/portal/%2Fadmin",
            "/portal/%5cadmin",
            "/portal/%5Cadmin",
            "/portal\\admin",
            "/portal?a=1",
            "/portal#frag",
        ] {
            assert!(
                validate_plugin_proxy_target("org.example.demo", invalid, &Method::GET).is_none(),
                "expected invalid sub_path to be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn plugin_ui_redirect_location_rejects_open_redirects_and_path_escapes() {
        let ui_base = "/api/v1/user/plugins/org.example.demo/ui";
        for safe in [
            ui_base,
            "/api/v1/user/plugins/org.example.demo/ui/",
            "/api/v1/user/plugins/org.example.demo/ui/portal",
            "/api/v1/user/plugins/org.example.demo/ui/portal/orders?tab=1#top",
            "/api/v1/user/plugins/org.example.demo/ui?tab=1",
            "./portal",
            "./portal/orders?tab=1",
            "portal/orders",
            "?tab=2",
            "#section",
        ] {
            assert!(
                is_safe_plugin_ui_redirect_location(safe, ui_base),
                "expected safe redirect location: {safe}"
            );
        }
        for unsafe_location in [
            "",
            "   ",
            "https://evil.example/phish",
            "http://evil.example",
            "https:evil.example",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "//evil.example/phish",
            "///evil.example/phish",
            "/\\evil.example",
            "\\\\evil.example",
            "/api/v1/user/plugins/org.example.demo/ui\\..\\admin",
            "/api/v1/user/plugins/org.example.demo/ui-other",
            "/api/v1/admin/plugins/org.example.demo/ui",
            "/other",
            "/api/v1/user/plugins/org.example.demo/ui/../other",
            "/api/v1/user/plugins/org.example.demo/ui/portal/../../other",
            "../other",
            "./../other",
            "portal/../../other",
            "/api/v1/user/plugins/org.example.demo/ui/%2e%2e/other",
            "/api/v1/user/plugins/org.example.demo/ui/%2E%2E/other",
            "/api/v1/user/plugins/org.example.demo/ui/%2fother",
            "/api/v1/user/plugins/org.example.demo/ui/%5Cother",
            "%2e%2e/other",
            "foo:bar/baz",
            "/api/v1/user/plugins/org.example.demo/ui\r\nSet-Cookie: a=b",
        ] {
            assert!(
                !is_safe_plugin_ui_redirect_location(unsafe_location, ui_base),
                "expected unsafe redirect location to be rejected: {unsafe_location:?}"
            );
        }
    }
}
