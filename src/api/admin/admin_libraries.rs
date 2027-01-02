use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/libraries",
            get(admin_list_libraries).post(admin_create_library),
        )
        .route("/api/v1/admin/directories", get(admin_list_directories))
        .route(
            "/api/v1/admin/libraries/{library_id}",
            patch(admin_update_library).delete(admin_delete_library),
        )
        .route(
            "/api/v1/admin/library-deletion-jobs",
            get(admin_list_library_deletion_jobs),
        )
        .route(
            "/api/v1/admin/library-deletion-jobs/{job_id}/retry",
            post(admin_retry_library_deletion),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/cover",
            put(admin_update_library_cover)
                .layer(DefaultBodyLimit::max(MAX_LIBRARY_COVER_BYTES as usize)),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/cover/auto",
            post(admin_run_auto_library_cover),
        )
        .route(
            "/api/v1/admin/library-cover-jobs",
            get(admin_list_library_cover_jobs),
        )
        .route(
            "/api/v1/admin/library-cover-jobs/{job_id}",
            get(admin_get_library_cover_job),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/roots",
            post(admin_add_library_root),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/roots/{root_id}",
            delete(admin_delete_library_root),
        )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateLibraryRequest {
    pub(crate) name: String,
    pub(crate) kind: String,
    #[serde(default = "default_realtime_watch_enabled")]
    pub(crate) realtime_watch_enabled: bool,
    #[serde(default = "default_realtime_metadata_auto_match_enabled")]
    pub(crate) realtime_metadata_auto_match_enabled: bool,
    pub(crate) scraper_id: Option<String>,
    pub(crate) scrapers: Option<Vec<LibraryScraperRequest>>,
    pub(crate) chapter_source_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LibraryScraperRequest {
    pub(crate) scraper_id: String,
    pub(crate) role: LibraryScraperRole,
}

pub(crate) fn default_realtime_watch_enabled() -> bool {
    true
}

pub(crate) fn default_realtime_metadata_auto_match_enabled() -> bool {
    true
}

#[derive(Deserialize)]
pub(crate) struct AddLibraryRootRequest {
    pub(crate) path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScanPathRequest {
    pub(crate) root_id: Option<String>,
    pub(crate) path: String,
    #[serde(default = "default_recursive_scan")]
    pub(crate) recursive: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RefreshLocalMetadataRequest {
    pub(crate) root_id: Option<String>,
    pub(crate) paths: Vec<String>,
}

fn default_recursive_scan() -> bool {
    true
}

// Unknown fields (such as legacy `incrementalSchedule`) are intentionally accepted and ignored
// because `deny_unknown_fields` is not set.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateLibraryRequest {
    pub(crate) name: Option<String>,
    pub(crate) kind: Option<String>,
    pub(crate) is_enabled: Option<bool>,
    pub(crate) realtime_watch_enabled: Option<bool>,
    pub(crate) realtime_metadata_auto_match_enabled: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_optional")]
    pub(crate) reconciliation_schedule: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_optional")]
    pub(crate) metadata_schedule: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_optional")]
    pub(crate) scraper_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_optional")]
    pub(crate) scrapers: Option<Option<Vec<LibraryScraperRequest>>>,
    #[serde(default, deserialize_with = "deserialize_optional_optional")]
    pub(crate) chapter_source_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_optional")]
    pub(crate) media_strategy: Option<Option<MediaStrategySettings>>,
    pub(crate) scan_concurrency: Option<i64>,
    pub(crate) probe_concurrency: Option<i64>,
}

fn changed_library_fields(request: &UpdateLibraryRequest) -> Vec<&'static str> {
    [
        ("name", request.name.is_some()),
        ("kind", request.kind.is_some()),
        ("isEnabled", request.is_enabled.is_some()),
        (
            "realtimeWatchEnabled",
            request.realtime_watch_enabled.is_some(),
        ),
        (
            "realtimeMetadataAutoMatchEnabled",
            request.realtime_metadata_auto_match_enabled.is_some(),
        ),
        (
            "reconciliationSchedule",
            request.reconciliation_schedule.is_some(),
        ),
        ("metadataSchedule", request.metadata_schedule.is_some()),
        ("scraperId", request.scraper_id.is_some()),
        ("scrapers", request.scrapers.is_some()),
        ("chapterSourceId", request.chapter_source_id.is_some()),
        ("mediaStrategy", request.media_strategy.is_some()),
        ("scanConcurrency", request.scan_concurrency.is_some()),
        ("probeConcurrency", request.probe_concurrency.is_some()),
    ]
    .into_iter()
    .filter_map(|(field, changed)| changed.then_some(field))
    .collect()
}

pub(crate) fn deserialize_optional_optional<'de, D, T>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

pub(crate) async fn admin_list_libraries(
    _admin: AdminUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let views = state.libraries().list_libraries().await.api_err(&headers)?;
    Ok(Json(json!({
        "libraries": views
            .iter()
            .map(|view| library_json(&view.library, &view.roots))
            .collect::<Vec<_>>()
    })))
}

#[derive(Deserialize, Default)]
pub(crate) struct DirectoryBrowseQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(rename = "pageSize", default)]
    page_size: Option<i64>,
}

pub(crate) async fn admin_list_directories(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<DirectoryBrowseQuery>,
) -> JsonResult {
    let (offset, limit) = match page_params(query.page, query.page_size) {
        Ok(params) if params.0 <= 10_000 => params,
        Ok(_) | Err(_) => return Err(ApiError::bad_request(&headers, "分页参数无效")),
    };
    let path = query.path.as_deref().unwrap_or("/");
    let page = query.page.unwrap_or(1);
    let page_size = query.page_size.unwrap_or(50);
    let result = list_directories(FsPath::new(path), offset as usize, limit as usize)
        .await
        .map_err(|error| match error {
            DirectoryBrowserError::InvalidPath | DirectoryBrowserError::NotDirectory => {
                ApiError::bad_request(&headers, "目录路径无效")
            }
            DirectoryBrowserError::Unavailable => ApiError::bad_request(&headers, "目录不可访问"),
        })?;
    Ok(Json(json!({
        "path": result.path,
        "parentPath": result.parent_path,
        "directories": result.directories.iter().map(|entry| json!({
            "name": entry.name,
            "path": entry.path,
        })).collect::<Vec<_>>(),
        "page": page,
        "pageSize": page_size,
        "hasMore": result.has_more,
    })))
}

pub(crate) async fn validate_scraper_selection(
    headers: &HeaderMap,
    state: &ReadyAppState,
    scraper_id: Option<&str>,
) -> Result<(), Box<Response>> {
    let plugins = state.plugins();
    plugins
        .validate_selection(scraper_id)
        .await
        .map_err(|error| Box::new(plugin_error(headers, error).into_response()))
}

pub(crate) fn create_library_scrapers(
    request: &CreateLibraryRequest,
) -> Result<Vec<LibraryScraper>, &'static str> {
    if request.scrapers.is_some() && request.scraper_id.is_some() {
        return Err("scraperId 和 scrapers 不能同时提交");
    }
    if let Some(scrapers) = request.scrapers.as_deref() {
        return Ok(scrapers
            .iter()
            .enumerate()
            .map(|(position, scraper)| LibraryScraper {
                scraper_id: scraper.scraper_id.clone(),
                position: i64::try_from(position).unwrap_or(i64::MAX),
                role: scraper.role,
            })
            .collect());
    }
    Ok(request
        .scraper_id
        .as_deref()
        .map(|scraper_id| LibraryScraper {
            scraper_id: scraper_id.to_owned(),
            position: 0,
            role: LibraryScraperRole::Primary,
        })
        .into_iter()
        .collect())
}

type LibraryScraperUpdate = (Option<Option<String>>, Option<Option<Vec<LibraryScraper>>>);

pub(crate) fn update_library_scrapers(
    request: &UpdateLibraryRequest,
) -> Result<LibraryScraperUpdate, &'static str> {
    if request.scrapers.is_some() && request.scraper_id.is_some() {
        return Err("scraperId 和 scrapers 不能同时提交");
    }
    if let Some(scrapers) = request.scrapers.as_ref() {
        return Ok((
            None,
            Some(scrapers.as_ref().map(|scrapers| {
                scrapers
                    .iter()
                    .enumerate()
                    .map(|(position, scraper)| LibraryScraper {
                        scraper_id: scraper.scraper_id.clone(),
                        position: i64::try_from(position).unwrap_or(i64::MAX),
                        role: scraper.role,
                    })
                    .collect()
            })),
        ));
    }
    Ok((request.scraper_id.clone(), None))
}

pub(crate) async fn validate_scraper_selections(
    headers: &HeaderMap,
    state: &ReadyAppState,
    scrapers: &[LibraryScraper],
) -> Result<(), Box<Response>> {
    for scraper in scrapers {
        validate_scraper_selection(headers, state, Some(&scraper.scraper_id)).await?;
    }
    Ok(())
}

pub(crate) async fn validate_chapter_source_selection(
    headers: &HeaderMap,
    state: &ReadyAppState,
    kind: LibraryKind,
    chapter_source_id: Option<&str>,
) -> Result<(), Box<Response>> {
    let Some(chapter_source_id) = chapter_source_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    if !kind.supports_chapter_source() {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "片头片尾数据源只能用于剧集或混合媒体库",
            )
            .into_response(),
        ));
    }
    let plugins = state.plugins();
    match plugins
        .has_available_chapter_source(chapter_source_id)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(Box::new(plugin_error(
            headers,
            PluginServiceError::Unavailable(chapter_source_id.to_owned()),
        ))),
        Err(error) => Err(Box::new(plugin_error(headers, error))),
    }
}

pub(crate) async fn admin_create_library(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<CreateLibraryRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let libraries = state.libraries();
    let scrapers = create_library_scrapers(&request).api_err(&headers)?;
    validate_scraper_selections(&headers, &state, &scrapers).await?;
    let kind = request
        .kind
        .parse::<LibraryKind>()
        .map_err(|_| ApiError::bad_request(&headers, "媒体库类型无效"))?;
    validate_chapter_source_selection(&headers, &state, kind, request.chapter_source_id.as_deref())
        .await?;
    let library = crate::application::admin_library_settings::create_library(
        libraries,
        Some(state.home()),
        Some(state.plugins()),
        crate::application::admin_library_settings::CreateLibraryInput {
            name: &request.name,
            kind,
            realtime_watch_enabled: request.realtime_watch_enabled,
            scrapers: &scrapers,
            chapter_source_id: request.chapter_source_id.as_deref(),
            realtime_metadata_auto_match_enabled: request.realtime_metadata_auto_match_enabled,
        },
    )
    .await
    .map_err(|error| match error {
        crate::application::admin_library_settings::LibrarySettingsWriteError::Library(error) => {
            error.into_api_error(&headers)
        }
        crate::application::admin_library_settings::LibrarySettingsWriteError::ChapterSchedule(
            error,
        ) => ApiError::from(plugin_error(&headers, error)),
    })?;
    let library_id = library.id.to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_CREATED",
        Some("library"),
        Some(&library_id),
        &json!({"name": request.name, "kind": kind.as_str()}).to_string(),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "library": library_json(&library, &[]),
            "warnings": []
        })),
    ))
}

pub(crate) async fn admin_update_library(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdateLibraryRequest>,
) -> JsonResult {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|error| LibraryServiceError::InvalidLibraryId(error.to_string()))
        .api_err(&headers)?;
    let libraries = state.libraries();
    let kind = request
        .kind
        .as_deref()
        .map(|value| {
            value
                .parse::<LibraryKind>()
                .map_err(|_| ApiError::bad_request(&headers, "媒体库类型无效"))
        })
        .transpose()?;
    let current_library = libraries.get_library(library_id).await.api_err(&headers)?;
    validate_chapter_source_selection(
        &headers,
        &state,
        kind.unwrap_or(current_library.kind),
        request
            .chapter_source_id
            .as_ref()
            .and_then(|value| value.as_deref()),
    )
    .await?;
    let effective_kind = kind.unwrap_or(current_library.kind);
    let chapter_source_id = request.chapter_source_id.clone().or_else(|| {
        (!effective_kind.supports_chapter_source() && current_library.chapter_source_id.is_some())
            .then_some(None)
    });
    let media_strategy_json = match request.media_strategy.as_ref() {
        None => None,
        Some(None) => Some(None),
        Some(Some(strategy)) => {
            if !validate_media_strategy(strategy) {
                return Err(ApiError::bad_request(&headers, "媒体库策略无效"));
            }
            if let Some(scraper_id) = strategy.scraper_id.as_deref() {
                validate_scraper_selection(&headers, &state, Some(scraper_id)).await?;
            }
            let mut normalized = strategy.clone();
            normalized.normalize_metadata_write_target();
            let serialized =
                serde_json::to_string(&normalized).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            Some(Some(serialized))
        }
    };
    let (scraper_id, scrapers) = update_library_scrapers(&request).api_err(&headers)?;
    if let Some(scrapers) = scrapers.as_ref().and_then(|value| value.as_ref()) {
        validate_scraper_selections(&headers, &state, scrapers).await?;
    }
    let changed_fields = changed_library_fields(&request);
    let settings = LibrarySettingsPatch {
        name: request.name,
        kind,
        is_enabled: request.is_enabled,
        realtime_watch_enabled: request.realtime_watch_enabled,
        realtime_metadata_auto_match_enabled: request.realtime_metadata_auto_match_enabled,
        reconciliation_schedule: request.reconciliation_schedule,
        metadata_schedule: request.metadata_schedule,
        scraper_id,
        scrapers: scrapers.map(|value| value.unwrap_or_default()),
        chapter_source_id,
        media_strategy_json,
        scan_concurrency: request.scan_concurrency,
        probe_concurrency: request.probe_concurrency,
    };
    let view = crate::application::admin_library_settings::update_library_settings(
        libraries,
        Some(state.home()),
        Some(state.plugins()),
        library_id,
        settings,
    )
    .await
    .map_err(|error| match error {
        crate::application::admin_library_settings::LibrarySettingsWriteError::Library(error) => {
            error.into_api_error(&headers)
        }
        crate::application::admin_library_settings::LibrarySettingsWriteError::ChapterSchedule(
            error,
        ) => ApiError::from(plugin_error(&headers, error)),
    })?;
    let target_id = library_id.to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_UPDATED",
        Some("library"),
        Some(&target_id),
        &json!({"fields": changed_fields}).to_string(),
    )
    .await;
    Ok(Json(json!({
        "library": library_json(&view.library, &view.roots)
    })))
}

pub(crate) async fn admin_update_library_cover(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> JsonResult {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|error| LibraryServiceError::InvalidLibraryId(error.to_string()))
        .api_err(&headers)?;
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let cover = state
        .library_covers()
        .store(library_id, content_type, &body)
        .await
        .api_err(&headers)?;
    state.libraries().notify_library_changed();
    let target_id = library_id.to_string();
    let cover_url = library_cover_url_for_tag(&target_id, Some(cover.etag.trim_matches('"')));
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_COVER_UPDATED",
        Some("library"),
        Some(&target_id),
        &json!({"contentType": content_type.split(';').next().unwrap_or_default().trim()})
            .to_string(),
    )
    .await;
    Ok(Json(json!({
        "library": {
            "id": target_id,
            "coverImageUrl": cover_url,
            "contentType": cover.content_type,
            "contentLength": cover.content_length,
        }
    })))
}

pub(crate) async fn admin_list_library_cover_jobs(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let status = query.status.as_deref().map(str::to_ascii_uppercase);
    if status.as_deref().is_some_and(|value| {
        !matches!(
            value,
            "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED"
        )
    }) {
        return Err(ApiError::bad_request(&headers, "任务状态无效"));
    }
    let jobs = state
        .library_covers()
        .list(status.as_deref(), offset, limit)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "jobs": jobs,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_get_library_cover_job(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let job = state
        .library_covers()
        .get(&job_id)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({ "job": job })))
}

pub(crate) async fn admin_run_auto_library_cover(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|error| LibraryServiceError::InvalidLibraryId(error.to_string()))
        .api_err(&headers)?;
    let library_id_text = library_id.to_string();
    let job = state
        .library_covers()
        .dispatch_manual_job(library_id)
        .await
        .map_err(|error| {
            use crate::application::library_covers::ManualLibraryCoverDispatchError;
            match error {
                ManualLibraryCoverDispatchError::TaskNotRegistered => {
                    ApiError::not_found(&headers, "自动媒体库封面任务尚未注册")
                }
                ManualLibraryCoverDispatchError::StorageUnavailable => {
                    StatusCode::SERVICE_UNAVAILABLE.into()
                }
                ManualLibraryCoverDispatchError::Job(error) => error.into_api_error(&headers),
            }
        })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_COVER_GENERATION_STARTED",
        Some("library"),
        Some(&library_id_text),
        "{\"mode\":\"manual\"}",
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "QUEUED",
            "taskType": crate::application::library_covers::AUTO_LIBRARY_COVER_TASK_TYPE,
            "job": job,
        })),
    ))
}

pub(crate) async fn admin_delete_library_root(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path((library_id, root_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|error| LibraryServiceError::InvalidLibraryId(error.to_string()))
        .api_err(&headers)?;
    let root_id = root_id
        .parse::<crate::domain::ids::LibraryRootId>()
        .map_err(|error| LibraryServiceError::InvalidRootId(error.to_string()))
        .api_err(&headers)?;
    crate::application::admin_library_settings::delete_library_root(
        state.libraries(),
        Some(state.home()),
        library_id,
        root_id,
    )
    .await
    .api_err(&headers)?;
    let target_id = root_id.to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_ROOT_DELETED",
        Some("library_root"),
        Some(&target_id),
        &json!({"libraryId": library_id.to_string(), "rootId": target_id}).to_string(),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn admin_delete_library(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|error| LibraryServiceError::InvalidLibraryId(error.to_string()))
        .api_err(&headers)?;
    let libraries = state.libraries();
    let job = state
        .library_deletion()
        .request(library_id)
        .await
        .map_err(|error| {
            use crate::application::library_deletion::LibraryDeletionError;
            match error {
                LibraryDeletionError::LibraryNotFound => {
                    ApiError::not_found(&headers, "媒体库不存在")
                }
                LibraryDeletionError::RetryRequired => ApiError::new(
                    &headers,
                    StatusCode::CONFLICT,
                    lux::ApiErrorCode::VersionConflict,
                    "该媒体库的删除任务已停止，请在任务与日志中重试",
                ),
                LibraryDeletionError::Storage(error) => {
                    tracing::error!(library_id = %library_id, %error, "failed to enqueue library deletion");
                    ApiError::service_unavailable(&headers, "媒体库删除任务提交失败")
                }
                error => {
                    tracing::error!(library_id = %library_id, %error, "failed to enqueue library deletion");
                    ApiError::new(
                        &headers,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        lux::ApiErrorCode::Internal,
                        "媒体库删除任务提交失败",
                    )
                }
            }
        })?;
    let target_id = library_id.to_string();
    libraries.notify_library_changed();
    state.home().invalidate_directory();
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_DELETION_REQUESTED",
        Some("library"),
        Some(&target_id),
        &format!(r#"{{"jobId":"{}"}}"#, job.id),
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"job": library_deletion_job_json(&job)})),
    ))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LibraryDeletionJobsQuery {
    page: Option<i64>,
    page_size: Option<i64>,
    status: Option<String>,
}

pub(crate) async fn admin_list_library_deletion_jobs(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<LibraryDeletionJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let status = query.status.map(|value| value.to_ascii_uppercase());
    if status.as_deref().is_some_and(|status| {
        !matches!(
            status,
            "OPEN" | "PENDING" | "RUNNING" | "COMPLETED" | "FAILED" | "CANCELLED"
        )
    }) {
        return Err(ApiError::bad_request(&headers, "删除任务状态筛选无效"));
    }
    let (jobs, total) = state
        .library_deletion()
        .list(offset, limit, status.as_deref())
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to list library deletion jobs");
            ApiError::service_unavailable(&headers, "删除任务暂时不可用")
        })?;
    Ok(Json(json!({
        "jobs": jobs.iter().map(library_deletion_job_json).collect::<Vec<_>>(),
        "page": query.page.unwrap_or(1),
        "pageSize": limit,
        "total": total,
    })))
}

pub(crate) async fn admin_retry_library_deletion(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let job_id = job_id
        .parse::<crate::domain::ids::LibraryDeletionJobId>()
        .map_err(|_| ApiError::bad_request(&headers, "删除任务 ID 无效"))?
        .to_string();
    let job = state
        .library_deletion()
        .retry(&job_id)
        .await
        .map_err(|error| {
            use crate::application::library_deletion::LibraryDeletionError;
            match error {
                LibraryDeletionError::JobNotFound => {
                    ApiError::not_found(&headers, "删除任务不存在")
                }
                LibraryDeletionError::JobNotRetryable => ApiError::new(
                    &headers,
                    StatusCode::CONFLICT,
                    lux::ApiErrorCode::VersionConflict,
                    "该删除任务当前不可重试",
                ),
                error => {
                    tracing::error!(job_id, %error, "failed to retry library deletion");
                    ApiError::service_unavailable(&headers, "删除任务重试失败")
                }
            }
        })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_DELETION_RETRIED",
        Some("library_deletion_job"),
        Some(&job.id),
        "{}",
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"job": library_deletion_job_json(&job)})),
    ))
}

fn library_deletion_job_json(job: &crate::storage::StoredLibraryDeletionJob) -> Value {
    json!({
        "id": job.id,
        "libraryId": job.library_id,
        "libraryName": job.library_name,
        "status": job.status,
        "stage": job.stage,
        "processedCount": job.processed_count,
        "errorCode": job.error_code,
        "createdAt": job.created_at,
        "updatedAt": job.updated_at,
        "startedAt": job.started_at,
        "finishedAt": job.finished_at,
    })
}

pub(crate) async fn admin_add_library_root(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<AddLibraryRootRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|error| LibraryServiceError::InvalidLibraryId(error.to_string()))
        .api_err(&headers)?;
    let result = crate::application::admin_library_settings::add_library_root(
        state.libraries(),
        Some(state.home()),
        library_id,
        &request.path,
    )
    .await
    .api_err(&headers)?;
    let target_id = library_id.to_string();
    record_audit_event_for_actor(
        &state,
        &actor,
        "LIBRARY_ROOT_ADDED",
        Some("library"),
        Some(&target_id),
        &json!({"rootId": result.root.id.to_string(), "warningCount": result.warnings.len()})
            .to_string(),
    )
    .await;
    let scan_job = match spawn_library_scan(&state, library_id).await {
        Ok(job) => job,
        Err(error) => {
            tracing::warn!(library_id = %target_id, %error, "library root added but automatic scan could not be started");
            None
        }
    };
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "root": root_json(&result.root),
            "warnings": result.warnings.iter().map(|warning| warning.as_str()).collect::<Vec<_>>(),
            "scanJob": scan_job.as_ref().map(scan_job_json),
        })),
    ))
}

impl IntoApiError for LibraryCoverError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(library_cover_error(headers, self))
    }
}

pub(crate) fn library_cover_error(headers: &HeaderMap, error: LibraryCoverError) -> Response {
    match error {
        LibraryCoverError::UnsupportedContentType(_) | LibraryCoverError::InvalidContent { .. } => {
            api_error(
                headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "封面图格式无效，仅支持 JPEG、PNG 或 WebP",
            )
            .into_response()
        }
        LibraryCoverError::TooLarge { .. } => api_error(
            headers,
            StatusCode::PAYLOAD_TOO_LARGE,
            lux::ApiErrorCode::InvalidRequest,
            "封面图不能超过 5 MiB",
        )
        .into_response(),
        LibraryCoverError::LibraryNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体库不存在",
        )
        .into_response(),
        LibraryCoverError::TaskNotRegistered | LibraryCoverError::JobNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "自动媒体库封面任务不存在",
        )
        .into_response(),
        LibraryCoverError::AlreadyActive => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "自动媒体库封面任务已有运行中的作业",
        )
        .into_response(),
        LibraryCoverError::InvalidPath => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "媒体库封面路径无效",
        )
        .into_response(),
        LibraryCoverError::Io { .. }
        | LibraryCoverError::ImageWrite(_)
        | LibraryCoverError::Storage(_)
        | LibraryCoverError::FontNotFound
        | LibraryCoverError::Render(_)
        | LibraryCoverError::RenderPanicked
        | LibraryCoverError::GeneratedCoverRace
        | LibraryCoverError::GenerationUnavailable => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "媒体库封面保存失败",
        )
        .into_response(),
    }
}

pub(crate) fn library_error(headers: &HeaderMap, error: LibraryServiceError) -> Response {
    let (status, code, message) = match error {
        LibraryServiceError::InvalidName
        | LibraryServiceError::InvalidSchedule
        | LibraryServiceError::InvalidConcurrency
        | LibraryServiceError::InvalidLibraryId(_)
        | LibraryServiceError::InvalidRootId(_)
        | LibraryServiceError::InvalidKind(_)
        | LibraryServiceError::InvalidScraperId
        | LibraryServiceError::InvalidScraperRole(_)
        | LibraryServiceError::InvalidScraperOrder(_)
        | LibraryServiceError::InvalidChapterSourceId
        | LibraryServiceError::InvalidLibraryOrder(_) => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体库请求无效",
        ),
        LibraryServiceError::LibraryNotFound => (
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体库不存在",
        ),
        LibraryServiceError::RootNotFound => (
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体根路径不存在",
        ),
        LibraryServiceError::DuplicateRoot => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::LibraryRootDuplicate,
            "根路径已存在",
        ),
        LibraryServiceError::OverlappingRoot => (
            StatusCode::UNPROCESSABLE_ENTITY,
            lux::ApiErrorCode::LibraryRootOverlap,
            "根路径与同一媒体库的其他路径重叠",
        ),
        LibraryServiceError::Path(error) => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::LibraryPathUnavailable,
            if error.is_unavailable() {
                "媒体目录不可用"
            } else {
                "媒体目录无效"
            },
        ),
        LibraryServiceError::RootNotFoundAfterInsert => (
            StatusCode::INTERNAL_SERVER_ERROR,
            lux::ApiErrorCode::Internal,
            "媒体根路径保存失败",
        ),
        LibraryServiceError::Storage(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用",
        ),
    };
    api_error(headers, status, code, message).into_response()
}

pub(crate) fn library_json(library: &LibraryRecord, roots: &[LibraryRootRecord]) -> Value {
    json!({
        "id": library.id.to_string(),
        "name": library.name,
        "kind": library.kind.as_str(),
        "scraperId": library.scraper_id,
        "scrapers": library.scrapers.iter().map(|scraper| json!({
            "scraperId": scraper.scraper_id,
            "position": scraper.position,
            "role": scraper.role.as_str(),
        })).collect::<Vec<_>>(),
        "chapterSourceId": library.chapter_source_id,
        "coverImageUrl": library_cover_url(library),
        "isEnabled": library.is_enabled,
        "realtimeWatchEnabled": library.realtime_watch_enabled,
        "realtimeMetadataAutoMatchEnabled": library.realtime_metadata_auto_match_enabled,
        "incrementalSchedule": library.incremental_schedule,
        "reconciliationSchedule": library.reconciliation_schedule,
        "metadataSchedule": library.metadata_schedule,
        "mediaStrategy": library_media_strategy_json(library.media_strategy_json.as_deref()),
        "scanConcurrency": library.scan_concurrency,
        "probeConcurrency": library.probe_concurrency,
        "lastScanAt": library.last_scan_at,
        "roots": roots.iter().map(root_json).collect::<Vec<_>>(),
    })
}

pub(crate) fn library_media_strategy_json(value: Option<&str>) -> Option<Value> {
    let mut strategy = serde_json::from_str::<MediaStrategySettings>(value?).ok()?;
    strategy.normalize_metadata_write_target();
    serde_json::to_value(strategy).ok()
}

pub(crate) fn library_cover_url(library: &LibraryRecord) -> Option<String> {
    library.cover_image_path.as_ref().map(|_| {
        library_cover_url_for_tag(&library.id.to_string(), library.cover_image_tag.as_deref())
    })
}

pub(crate) fn library_cover_url_for_tag(library_id: &str, tag: Option<&str>) -> String {
    let base = format!("/api/v1/libraries/{library_id}/cover");
    tag.map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map_or(base.clone(), |tag| format!("{base}?v={tag}"))
}

pub(crate) fn root_json(root: &LibraryRootRecord) -> Value {
    json!({
        "id": root.id.to_string(),
        "libraryId": root.library_id.to_string(),
        "canonicalPath": root.canonical_path,
        "displayPath": root.display_path,
        "isAvailable": root.is_available,
        "isWritable": root.is_writable,
        "lastCheckedAt": root.last_checked_at,
        "unavailableSince": root.unavailable_since,
        "scanCursor": root.scan_cursor,
    })
}
