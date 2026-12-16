use super::*;

pub(in super::super) async fn live() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

pub(in super::super) async fn login_background(State(state): State<ReadyAppState>) -> Response {
    let database = state.database();
    let source = match database.login_background_source().await {
        Ok(Some(source)) if is_valid_login_background_source(&source) => source,
        Ok(_) => DEFAULT_LOGIN_BACKGROUND_SOURCE.to_owned(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if let Some(plugin_id) = login_background_plugin_id(&source) {
        let result = match state
            .plugins()
            .cached_login_background_result(plugin_id)
            .await
        {
            Ok(Some(result)) => result,
            Ok(None) | Err(_) => {
                return Json(json!({ "source": DEFAULT_LOGIN_BACKGROUND_SOURCE, "images": [] }))
                    .into_response();
            }
        };
        let mut result = match serde_json::to_value(result) {
            Ok(Value::Object(result)) => result,
            _ => {
                return Json(json!({ "source": DEFAULT_LOGIN_BACKGROUND_SOURCE, "images": [] }))
                    .into_response();
            }
        };
        result.insert("source".to_owned(), Value::String(source));
        return Json(Value::Object(result)).into_response();
    }
    if source != RECENTLY_ADDED_LOGIN_BACKGROUND_SOURCE {
        return Json(json!({ "source": source, "images": [] })).into_response();
    }

    let libraries = state.libraries();
    let enabled_library_ids = match libraries.list_libraries().await {
        Ok(views) => views
            .into_iter()
            .filter(|view| view.library.is_enabled)
            .map(|view| view.library.id.to_string())
            .collect::<Vec<_>>(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let catalog = state.catalog();
    let page = match catalog
        .list_recently_added_movies_and_series_for_library_ids(
            &enabled_library_ids,
            0,
            MAX_LOGIN_BACKGROUND_IMAGES,
        )
        .await
    {
        Ok(page) => page,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let images = page
        .items
        .into_iter()
        .filter_map(|item| {
            let tag = item.poster_image_tag.as_deref()?;
            Some(format!(
                "/emby/Items/{}/Images/Primary?tag={}",
                emby_public_id(&item.id),
                percent_encode_filename(tag),
            ))
        })
        .take(MAX_LOGIN_BACKGROUND_IMAGES as usize)
        .collect::<Vec<_>>();

    Json(json!({ "source": source, "images": images })).into_response()
}

pub(in super::super) async fn login_background_custom_image(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let plugins = state.plugins();
    let asset_id = match plugins.selected_custom_login_background_asset_id().await {
        Ok(Some(asset_id)) => asset_id,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(
            crate::application::plugins::PluginServiceError::InvalidConfig
            | crate::application::plugins::PluginServiceError::UnknownPlugin(_)
            | crate::application::plugins::PluginServiceError::Unavailable(_),
        ) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let expected_etag = format!("\"{asset_id}\"");
    let not_modified = headers
        .get("If-None-Match")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*"
                    || candidate.strip_prefix("W/").unwrap_or(candidate) == expected_etag
            })
        });
    if not_modified {
        return match Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(CACHE_CONTROL, "no-cache, must-revalidate")
            .header("X-Content-Type-Options", "nosniff")
            .header("ETag", &expected_etag)
            .body(Body::empty())
        {
            Ok(response) => response,
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let asset = match plugins.load_custom_login_background_asset(&asset_id).await {
        Ok(Some(asset)) => asset,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(
            crate::application::plugins::PluginServiceError::InvalidConfig
            | crate::application::plugins::PluginServiceError::UnknownPlugin(_)
            | crate::application::plugins::PluginServiceError::Unavailable(_),
        ) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, asset.content_type)
        .header(CACHE_CONTROL, "no-cache, must-revalidate")
        .header("X-Content-Type-Options", "nosniff")
        .header("ETag", &asset.etag)
        .body(Body::from(asset.bytes))
    {
        Ok(response) => response,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(in super::super) async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let Some(database) = state.database() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "reason": "database_unavailable" })),
        );
    };
    let config_available = match state.config_dir.as_deref() {
        Some(path) => fs::metadata(path)
            .await
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false),
        None => false,
    };

    if !config_available {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "reason": "config_unavailable" })),
        );
    }

    let schema_version = match database.schema_version().await {
        Ok(schema_version) => schema_version,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "not_ready", "reason": "database_unavailable" })),
            );
        }
    };
    if database.probe_write().await.is_err() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "reason": "database_write_unavailable",
                "schemaVersion": schema_version,
                "databaseWritable": false,
            })),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "status": "ready",
            "schemaVersion": schema_version,
            "databaseWritable": true,
            "fileLogging": crate::observability::file_logging_available(),
        })),
    )
}

pub(in super::super) async fn version(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let Some(database) = state.database() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "reason": "database_unavailable" })),
        );
    };

    match database.schema_version().await {
        Ok(schema_version) => (
            StatusCode::OK,
            Json(json!({
                "luxVersion": VERSION,
                "commit": COMMIT,
                "schemaVersion": schema_version
            })),
        ),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "reason": "database_unavailable" })),
        ),
    }
}

pub(in super::super) async fn setup_status(
    State(state): State<AppState>,
) -> (StatusCode, Json<Value>) {
    let Some(setup) = state.setup() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "reason": "database_unavailable" })),
        );
    };

    match setup.status().await {
        Ok(initialized) => (StatusCode::OK, Json(json!({ "initialized": initialized }))),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "reason": "database_unavailable" })),
        ),
    }
}

pub(in super::super) async fn setup_database_status(State(state): State<AppState>) -> Response {
    let Some(database_setup) = state.database_setup() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "reason": "database_unavailable" })),
        )
            .into_response();
    };

    match database_setup.status().await {
        Ok(status) => (
            StatusCode::OK,
            Json(json!({
                "configured": status.configured,
                "backend": status.backend,
                "currentBackend": status.current_backend,
                "restartRequired": status.restart_required
            })),
        )
            .into_response(),
        Err(error) => database_setup_error(&HeaderMap::new(), error),
    }
}

#[derive(Deserialize)]
#[serde(tag = "backend", rename_all = "SCREAMING_SNAKE_CASE")]
pub(in super::super) enum SetupDatabaseRequest {
    #[serde(rename = "SQLITE")]
    Sqlite,
    #[serde(rename = "POSTGRESQL")]
    Postgres {
        host: String,
        port: u16,
        database: String,
        username: String,
        password: String,
        #[serde(default = "default_postgres_ssl_mode")]
        ssl_mode: String,
    },
}

pub(super) fn default_postgres_ssl_mode() -> String {
    "prefer".to_owned()
}

impl SetupDatabaseRequest {
    pub(super) fn into_configuration(self) -> DatabaseConfiguration {
        match self {
            Self::Sqlite => DatabaseConfiguration::Sqlite,
            Self::Postgres {
                host,
                port,
                database,
                username,
                password,
                ssl_mode,
            } => DatabaseConfiguration::Postgres(PostgresConnection {
                host,
                port,
                database,
                username,
                password,
                ssl_mode,
            }),
        }
    }
}

/// The pre-setup database probe must not be reachable from the public internet: it lets the
/// caller make the server connect to an arbitrary PostgreSQL endpoint.
pub(super) fn setup_endpoint_allows_peer(headers: &HeaderMap) -> bool {
    header_str(headers, "x-lux-peer-ip")
        .and_then(|value| value.parse::<std::net::IpAddr>().ok())
        .is_some_and(crate::network::is_private_or_loopback)
}

pub(super) fn setup_remote_peer_rejected(headers: &HeaderMap) -> Response {
    api_error(
        headers,
        StatusCode::FORBIDDEN,
        lux::ApiErrorCode::PermissionDenied,
        "只能在局域网内完成数据库初始化",
    )
    .into_response()
}

pub(in super::super) async fn setup_database_test(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(request): Json<SetupDatabaseRequest>,
) -> Response {
    if !setup_endpoint_allows_peer(&headers) {
        return setup_remote_peer_rejected(&headers);
    }
    let Some(setup) = state.setup() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "服务尚未就绪",
        )
        .into_response();
    };
    match setup.status().await {
        Ok(false) => {}
        Ok(true) => {
            return api_error(
                &headers,
                StatusCode::CONFLICT,
                lux::ApiErrorCode::SetupAlreadyCompleted,
                "初始设置已经完成",
            )
            .into_response();
        }
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "数据库不可用",
            )
            .into_response();
        }
    }
    let Some(database_setup) = state.database_setup() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "服务尚未就绪",
        )
        .into_response();
    };
    let configuration = request.into_configuration();
    match database_setup.test(&configuration).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "backend": configuration.backend() })),
        )
            .into_response(),
        Err(error) => database_setup_error(&headers, error),
    }
}

pub(in super::super) async fn setup_database_select(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(request): Json<SetupDatabaseRequest>,
) -> Response {
    if !setup_endpoint_allows_peer(&headers) {
        return setup_remote_peer_rejected(&headers);
    }
    let Some(setup) = state.setup() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "服务尚未就绪",
        )
        .into_response();
    };
    match setup.status().await {
        Ok(true) => {
            return api_error(
                &headers,
                StatusCode::CONFLICT,
                lux::ApiErrorCode::SetupAlreadyCompleted,
                "初始设置已经完成",
            )
            .into_response();
        }
        Ok(false) => {}
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "数据库不可用",
            )
            .into_response();
        }
    }
    let Some(database_setup) = state.database_setup() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "服务尚未就绪",
        )
        .into_response();
    };
    let configuration = request.into_configuration();
    match database_setup.select(&configuration).await {
        Ok(result) => (
            StatusCode::OK,
            Json(json!({
                "selected": true,
                "backend": result.backend,
                "restartRequired": result.restart_required
            })),
        )
            .into_response(),
        Err(error) => database_setup_error(&headers, error),
    }
}

pub(in super::super) async fn setup_database_restart(
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Response {
    if !state.database_selection_required {
        return api_error(
            &headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::SetupAlreadyCompleted,
            "初始设置已经完成",
        )
        .into_response();
    }

    let Some(setup) = state.setup() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "服务尚未就绪",
        )
        .into_response();
    };
    match setup.status().await {
        Ok(false) => {}
        Ok(true) => {
            return api_error(
                &headers,
                StatusCode::CONFLICT,
                lux::ApiErrorCode::SetupAlreadyCompleted,
                "初始设置已经完成",
            )
            .into_response();
        }
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "数据库不可用",
            )
            .into_response();
        }
    }

    let Some(database_setup) = state.database_setup() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "服务尚未就绪",
        )
        .into_response();
    };
    let status = match database_setup.status().await {
        Ok(status) => status,
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "数据库配置不可用",
            )
            .into_response();
        }
    };
    if !status.configured {
        return api_error(
            &headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::DatabaseConfigurationRequired,
            "请先选择数据库",
        )
        .into_response();
    }
    if !status.restart_required {
        return api_error(
            &headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "当前不需要重启 Lux",
        )
        .into_response();
    }

    let Some(restart_handle) = state.restart_handle.as_ref() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "服务不支持在线重启",
        )
        .into_response();
    };
    if !restart_handle.request_restart() {
        return api_error(
            &headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "Lux 已经在准备重启",
        )
        .into_response();
    }
    (StatusCode::ACCEPTED, Json(json!({ "restarting": true }))).into_response()
}

pub(super) fn database_setup_error(headers: &HeaderMap, error: DatabaseSetupError) -> Response {
    let (status, code, message) = match error {
        DatabaseSetupError::Configuration(_) => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "数据库配置无效",
        ),
        DatabaseSetupError::Storage(_) => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::DatabaseConnectionFailed,
            "无法连接数据库，请检查地址、端口、用户名和密码",
        ),
    };
    api_error(headers, status, code, message).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct SetupCompleteRequest {
    pub(super) username: String,
    #[serde(default)]
    pub(super) display_name: String,
    pub(super) password: String,
    #[serde(default)]
    pub(super) first_library: Option<SetupFirstLibraryRequest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SetupFirstLibraryRequest {
    pub(super) name: String,
    #[serde(default = "default_setup_library_kind")]
    pub(super) kind: String,
    #[serde(default = "default_realtime_watch_enabled")]
    pub(super) realtime_watch_enabled: bool,
    #[serde(default)]
    pub(super) root_path: Option<String>,
}

pub(super) fn default_setup_library_kind() -> String {
    "MIXED".to_owned()
}

pub(in super::super) async fn setup_complete(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(request): Json<SetupCompleteRequest>,
) -> Response {
    let Some(setup) = state.setup() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "服务尚未就绪",
        )
        .into_response();
    };

    if state.database_selection_required {
        let Some(database_setup) = state.database_setup() else {
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "服务尚未就绪",
            )
            .into_response();
        };
        match database_setup.status().await {
            Ok(status) if !status.configured => {
                return api_error(
                    &headers,
                    StatusCode::CONFLICT,
                    lux::ApiErrorCode::DatabaseConfigurationRequired,
                    "请先选择数据库",
                )
                .into_response();
            }
            Ok(status) if status.restart_required => {
                return api_error(
                    &headers,
                    StatusCode::CONFLICT,
                    lux::ApiErrorCode::DatabaseRestartRequired,
                    "数据库配置已保存，请重启 Lux 后继续",
                )
                .into_response();
            }
            Ok(_) => {}
            Err(_) => {
                return api_error(
                    &headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::DatabaseUnavailable,
                    "数据库不可用",
                )
                .into_response();
            }
        }
    }

    let setup_kind = match request
        .first_library
        .as_ref()
        .map(|library| library.kind.parse::<LibraryKind>())
        .transpose()
    {
        Ok(kind) => kind,
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "媒体库类型无效",
            )
            .into_response();
        }
    };
    if let Some(first_library) = request.first_library.as_ref() {
        if first_library.name.trim().is_empty() || first_library.name.chars().count() > 128 {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "媒体库名称无效",
            )
            .into_response();
        }
        if let Some(root_path) = first_library.root_path.as_deref() {
            if let Err(error) = crate::library::inspect_root_path(FsPath::new(root_path)).await {
                return library_error(&headers, LibraryServiceError::from(error));
            }
        }
    }

    match setup
        .complete(&request.username, &request.display_name, &request.password)
        .await
    {
        Ok(user) => {
            let library_json_value = match (request.first_library, setup_kind) {
                (Some(first_library), Some(kind)) => {
                    match setup_first_library(&state, &headers, first_library, kind).await {
                        Ok(library) => library,
                        Err(response) => {
                            // The administrator is stored, so setup can never run again: ask for the
                            // restart even though this request answered 4xx. Without it the process
                            // would stay in setup mode and the owner could not create a library.
                            schedule_setup_restart(&state);
                            return *response;
                        }
                    }
                }
                _ => None,
            };
            let mut response = json!({
                "initialized": true,
                "user": user_json(&user),
            });
            if let Some(library) = library_json_value {
                response["library"] = library["library"].clone();
                response["warnings"] = library["warnings"].clone();
                response["scanJob"] = library["scanJob"].clone();
            }
            response["restarting"] = json!(schedule_setup_restart(&state));
            (StatusCode::CREATED, Json(response)).into_response()
        }
        Err(SetupError::AlreadyCompleted) => api_error(
            &headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::SetupAlreadyCompleted,
            "初始化已完成",
        )
        .into_response(),
        Err(SetupError::UserStore(
            UserStoreError::InvalidUsername | UserStoreError::Password(_),
        )) => api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "用户名或密码无效",
        )
        .into_response(),
        Err(SetupError::UserStore(_)) => api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "初始化暂时不可用",
        )
        .into_response(),
    }
}

/// Creates the optional first library of a completed setup, with its root and its first scan.
///
/// The caller has already stored the administrator, so every error here is a partial success: the
/// caller schedules the restart and answers the 4xx as before.
pub(super) async fn setup_first_library(
    state: &AppState,
    headers: &HeaderMap,
    first_library: SetupFirstLibraryRequest,
    kind: LibraryKind,
) -> Result<Option<serde_json::Value>, Box<Response>> {
    let Some(libraries) = state.libraries() else {
        return Ok(None);
    };
    let library = match libraries
        .create_library_with_scraper(
            &first_library.name,
            kind,
            first_library.realtime_watch_enabled,
            None,
            true,
        )
        .await
    {
        Ok(library) => library,
        Err(error) => return Err(Box::new(library_error(headers, error))),
    };
    let mut roots = Vec::new();
    let mut warnings = Vec::new();
    if let Some(root_path) = first_library.root_path {
        match libraries.add_root(library.id, &root_path).await {
            Ok(result) => {
                roots.push(result.root);
                warnings = result
                    .warnings
                    .iter()
                    .map(|warning| warning.as_str())
                    .collect::<Vec<_>>();
            }
            Err(error) => return Err(Box::new(library_error(headers, error))),
        }
    }
    let scan_job = match state.as_ready() {
        Some(ready) => spawn_library_scan(&ready, library.id).await,
        None => Ok(None),
    };
    let scan_job = match scan_job {
        Ok(job) => job,
        Err(error) => {
            tracing::warn!(library_id = %library.id, %error, "initial library scan could not be started");
            None
        }
    };
    Ok(Some(json!({
        "library": library_json(&library, &roots),
        "warnings": warnings,
        "scanJob": scan_job.as_ref().map(scan_job_json),
    })))
}

/// Requests the process restart that leaves the setup mode once the response has been written.
///
/// Returns whether the restart was scheduled, which the `201` body reports as `restarting`. A
/// missing handle is not an error: setup already succeeded, so the request only degrades to "no
/// restart" (embedded states and older test fixtures inject no handle).
pub(super) fn schedule_setup_restart(state: &AppState) -> bool {
    let Some(handle) = state.restart_handle.clone() else {
        tracing::warn!("setup completed without a restart handle");
        return false;
    };
    let delay = state.setup_restart_delay();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        if !handle.request_restart() {
            // The handle is one-shot, so `false` means another path (database switch) already
            // asked for the same restart.
            tracing::info!("restart was already requested before setup completed");
        }
    });
    true
}

#[derive(Deserialize)]
pub(in super::super) struct AuthLoginRequest {
    pub(super) username: String,
    pub(super) password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in super::super) struct AuthInvitationAcceptRequest {
    pub(super) token: String,
    pub(super) username: String,
    #[serde(default)]
    pub(super) display_name: String,
    pub(super) password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in super::super) struct AuthUserRegistrationRequest {
    pub(super) email: String,
    pub(super) username: String,
    #[serde(default)]
    pub(super) display_name: String,
    pub(super) password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct AuthUserRegistrationTokenRequest {
    pub(super) token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct AuthUserRegistrationResendRequest {
    pub(super) email: String,
}

pub(super) fn web_login_device_id(headers: &HeaderMap) -> Option<String> {
    let header_id = header_str(headers, "x-lux-device-id")?;
    let device_id = uuid::Uuid::parse_str(header_id).ok()?;
    (device_id.get_version_num() == 4).then_some(device_id.to_string())
}

pub(super) async fn record_web_device_observation(
    state: &ReadyAppState,
    user_id: &str,
    device_id: Option<&str>,
    remote_ip: Option<std::net::IpAddr>,
) {
    let Some(device_id) = device_id else {
        return;
    };
    if !state
        .auth()
        .device_observation_due(user_id, device_id, remote_ip)
    {
        return;
    }
    record_web_device_observation_now(state, user_id, Some(device_id), remote_ip).await;
}

pub(super) async fn record_web_device_observation_now(
    state: &ReadyAppState,
    user_id: &str,
    device_id: Option<&str>,
    remote_ip: Option<std::net::IpAddr>,
) {
    let Some(device_id) = device_id else {
        return;
    };
    let remote_ip_text = remote_ip.map(|address| address.to_string());
    let database = state.database();
    match database
        .upsert_user_device(NewUserDeviceObservation {
            user_id,
            device_id,
            device_name: None,
            device_type: Some("WEB"),
            client_name: "Lux Web",
            client_version: None,
            last_remote_ip: remote_ip_text.as_deref(),
            seen_at: super::playback::current_unix_timestamp(),
        })
        .await
    {
        Ok(()) => state
            .auth()
            .mark_device_observed(user_id, device_id, remote_ip),
        Err(error) => {
            tracing::warn!(%error, "failed to update web user device inventory");
        }
    }
}

pub(in super::super) async fn auth_login(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AuthLoginRequest>,
) -> Response {
    let auth = state.auth().clone();

    // Resolve the account before spending a rate-limit reservation: an attacker who spells
    // `Ädmin`, `ädmin` or reaches the account through another route must land in one bucket.
    // An unknown or unusable name keeps a normalized name bucket, and a storage fault is answered
    // with 503 before anything is reserved.
    let login_identity = match auth.find_user_id_by_username(&request.username).await {
        Ok(Some(user_id)) => login_attempt_identity_for_user(&user_id),
        Ok(None) => login_attempt_identity_for_unknown_name(&request.username),
        Err(crate::auth::sessions::WebAuthError::UserStore(
            crate::auth::users::UserStoreError::InvalidUsername,
        )) => login_attempt_identity_for_unknown_name(&request.username),
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "登录暂时不可用",
            )
            .into_response();
        }
    };
    let login_key = login_attempt_key(&headers, &login_identity);
    let login_device_id = web_login_device_id(&headers);
    if !state.login_rate_limiter.try_acquire(&login_key).await {
        return api_error(
            &headers,
            StatusCode::UNAUTHORIZED,
            lux::ApiErrorCode::InvalidCredentials,
            "用户名或密码错误",
        )
        .into_response();
    }
    let client_ip = match super::request_access_ip(&headers, &state).await {
        Ok(client_ip) => client_ip,
        Err(_) => {
            // The credentials were never checked, so this attempt must not stay counted.
            state.login_rate_limiter.release_attempt(&login_key).await;
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "登录暂时不可用",
            )
            .into_response();
        }
    };
    let mut session = match auth
        .login_with_device_and_ip(
            &request.username,
            &request.password,
            login_device_id.as_deref(),
            client_ip,
        )
        .await
    {
        Ok(session) => session,
        Err(crate::auth::sessions::WebAuthError::AccessDenied) => {
            // The password matched and a device, client or IP rule then refused the session.
            // That is not a failed credential, so the reservation goes back to the window
            // instead of counting against the account.
            state.login_rate_limiter.release_attempt(&login_key).await;
            return api_error(
                &headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::PermissionDenied,
                "当前设备、客户端或 IP 已被禁止访问",
            )
            .into_response();
        }
        Err(_) => {
            // A storage or rule-evaluation fault is not a failed password either; release the
            // reservation so a broken backend cannot lock the account out.
            state.login_rate_limiter.release_attempt(&login_key).await;
            return api_error(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "登录暂时不可用",
            )
            .into_response();
        }
    };
    let mut migration_auth_failed = false;
    if session.is_none() {
        let migration = state.emby_migration();
        match migration
            .authenticate_pending_user(&request.username, &request.password)
            .await
        {
            Ok(true) => match auth
                .login_with_device_and_ip(
                    &request.username,
                    &request.password,
                    login_device_id.as_deref(),
                    client_ip,
                )
                .await
            {
                Ok(reauthenticated) => session = reauthenticated,
                Err(crate::auth::sessions::WebAuthError::AccessDenied) => {
                    state.login_rate_limiter.release_attempt(&login_key).await;
                    return api_error(
                        &headers,
                        StatusCode::FORBIDDEN,
                        lux::ApiErrorCode::PermissionDenied,
                        "当前设备、客户端或 IP 已被禁止访问",
                    )
                    .into_response();
                }
                Err(_) => {
                    state.login_rate_limiter.release_attempt(&login_key).await;
                    return api_error(
                        &headers,
                        StatusCode::SERVICE_UNAVAILABLE,
                        lux::ApiErrorCode::DatabaseUnavailable,
                        "登录暂时不可用",
                    )
                    .into_response();
                }
            },
            Ok(false) => {}
            Err(_) => migration_auth_failed = true,
        }
    }
    let Some(session) = session else {
        // Credential failure: the reservation taken by `try_acquire` is the failure count, so it
        // is kept and nothing is incremented a second time.
        // §18.3: every failed credential check emits the parseable event, including an unknown
        // username - guessing usernames is exactly what the ban list is for. This also covers a
        // failed migration-backend call: the response below is already 401 INVALID_CREDENTIALS,
        // and a broken migration path must not hide brute-force attempts while it stays broken.
        // Reuse the address the login attempt itself was judged with (the same access-IP resolver
        // result the ACL check used) instead of resolving it a second time, which could fail and
        // leave the one record Fail2Ban parses without its source address.
        let failed_login_remote_ip = client_ip.map(|ip| ip.to_string());
        log_authentication_failure(failed_login_remote_ip.as_deref());
        // The storage side stays gated on the migration outcome: a server-side fault must not be
        // recorded as the user's credential error in the admin activity index.
        if !migration_auth_failed
            && let Ok(Some(user_id)) = auth.find_user_id_by_username(&request.username).await
        {
            record_failed_authentication_event(
                Some(state.database()),
                &state.admin_events,
                &user_id,
                "LUX_WEB",
                failed_login_remote_ip,
            )
            .await;
        }
        return api_error(
            &headers,
            StatusCode::UNAUTHORIZED,
            lux::ApiErrorCode::InvalidCredentials,
            "用户名或密码错误",
        )
        .into_response();
    };
    state.login_rate_limiter.record_success(&login_key).await;
    // The account is checked against the address the login itself was judged with, so the policy
    // decision and the access rules cannot disagree about which client this is.
    if state.remote_access.is_remote_address(client_ip) && !session.user.can_remote_access {
        let _ = auth.logout(&session.session_token).await;
        return api_error(
            &headers,
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::PermissionDenied,
            "当前账户不允许远程访问",
        )
        .into_response();
    }

    let user_id = session.user.id.to_string();
    record_web_device_observation_now(&state, &user_id, login_device_id.as_deref(), client_ip)
        .await;
    record_activity_event(
        Some(state.database()),
        &state.admin_events,
        &user_id,
        "AUTH_LOGIN",
        None,
        json!({
            "remoteIp": client_ip.map(|address| address.to_string()),
        }),
    )
    .await;

    let mut response_headers = HeaderMap::new();
    let secure_cookie = secure_cookie_for_request(&headers, &state.remote_access);
    let Some(session_cookie) = build_cookie(
        "lux_session",
        &session.session_token,
        true,
        None,
        secure_cookie,
    ) else {
        return api_error(
            &headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            lux::ApiErrorCode::Internal,
            "无法创建会话",
        )
        .into_response();
    };
    let Some(csrf_cookie) =
        build_cookie("lux_csrf", &session.csrf_token, false, None, secure_cookie)
    else {
        return api_error(
            &headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            lux::ApiErrorCode::Internal,
            "无法创建会话",
        )
        .into_response();
    };
    response_headers.append(SET_COOKIE, session_cookie);
    response_headers.append(SET_COOKIE, csrf_cookie);
    (
        StatusCode::OK,
        response_headers,
        Json(json!({ "user": user_json(&session.user), "csrfToken": session.csrf_token })),
    )
        .into_response()
}
