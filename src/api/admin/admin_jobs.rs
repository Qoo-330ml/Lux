use super::*;

fn scan_worker_services(
    state: &ReadyAppState,
) -> crate::application::admin_scan_jobs::ScanWorkerServices {
    crate::application::admin_scan_jobs::ScanWorkerServices {
        probe: Some(state.probe().clone()),
        metadata: Some(state.metadata_reidentify().clone()),
        thumbnails: Some(state.thumbnails().clone()),
    }
}

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route("/api/v1/admin/libraries/scan", post(admin_start_all_scans))
        .route(
            "/api/v1/admin/libraries/{library_id}/scan",
            post(admin_start_scan),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/scan-path",
            post(admin_start_library_path_scan),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/reconcile",
            post(admin_start_scan),
        )
        .route(
            "/api/v1/admin/jobs/{job_id}/cancel",
            post(admin_cancel_scan),
        )
        .route("/api/v1/admin/jobs/{job_id}/retry", post(admin_retry_scan))
        .route("/api/v1/admin/jobs/{job_id}", get(admin_get_job))
        .route(
            "/api/v1/admin/strm-probe-jobs",
            get(admin_list_strm_probe_jobs).post(admin_start_strm_probe),
        )
        .route(
            "/api/v1/admin/strm-probe-jobs/{job_id}",
            get(admin_get_strm_probe_job),
        )
        .route(
            "/api/v1/admin/strm-probe-jobs/{job_id}/cancel",
            post(admin_cancel_strm_probe),
        )
        .route(
            "/api/v1/admin/strm-probe-jobs/{job_id}/retry",
            post(admin_retry_strm_probe),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/chapter-detection",
            post(admin_start_chapter_detection),
        )
        .route(
            "/api/v1/admin/chapter-detection-jobs",
            get(admin_list_chapter_detection_jobs),
        )
        .route(
            "/api/v1/admin/chapter-detection-jobs/{job_id}",
            get(admin_get_chapter_detection_job),
        )
        .route(
            "/api/v1/admin/chapter-detection-jobs/{job_id}/cancel",
            post(admin_cancel_chapter_detection),
        )
        .route(
            "/api/v1/admin/chapter-detection-jobs/{job_id}/retry",
            post(admin_retry_chapter_detection),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/danmaku/match",
            post(admin_start_danmaku_match),
        )
        .route(
            "/api/v1/admin/danmaku/match-jobs",
            get(admin_list_danmaku_match_jobs),
        )
        .route(
            "/api/v1/admin/danmaku/match-jobs/{job_id}",
            get(admin_get_danmaku_match_job),
        )
        .route(
            "/api/v1/admin/danmaku/match-jobs/{job_id}/cancel",
            post(admin_cancel_danmaku_match),
        )
        .route(
            "/api/v1/admin/danmaku/match-jobs/{job_id}/retry",
            post(admin_retry_danmaku_match),
        )
        .route(
            "/api/v1/admin/jobs/{job_id}/events",
            get(admin_list_job_events),
        )
        .route("/api/v1/admin/jobs", get(admin_list_jobs))
}

pub(crate) struct QueuedLibraryScan {
    pub(crate) job_json: Value,
    pub(crate) library_id: String,
    pub(crate) job_id: String,
    pub(crate) job_type: String,
    pub(crate) newly_created: bool,
}

/// Queues one library-wide reconciliation job per enabled library, reusing an active job when the
/// library already has one.
pub(crate) async fn queue_all_library_scans(
    state: &ReadyAppState,
) -> Result<Vec<QueuedLibraryScan>, StatusCode> {
    let scan_jobs = state.scan_jobs();
    let library_ids = scan_jobs
        .list_enabled_library_ids()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut queued = Vec::with_capacity(library_ids.len());
    for library_id in library_ids {
        let Ok(library_id) = library_id.parse::<crate::domain::ids::LibraryId>() else {
            continue;
        };
        match crate::application::admin_scan_jobs::start_movie_scan_job(
            scan_jobs,
            library_id,
            scan_worker_services(state),
        )
        .await
        {
            Ok(job) => queued.push(QueuedLibraryScan {
                job_json: scan_job_json(&job),
                library_id: job.library_id.clone(),
                job_id: job.id.clone(),
                job_type: job.job_type.clone(),
                newly_created: true,
            }),
            Err(ScanJobError::AlreadyActive(job_id)) => {
                match scan_jobs.find_scan_job(&job_id).await {
                    Ok(Some(job)) => queued.push(QueuedLibraryScan {
                        job_json: scan_job_json_from_storage(&job),
                        library_id: job.library_id.clone(),
                        job_id: job.id.clone(),
                        job_type: job.job_type.clone(),
                        newly_created: false,
                    }),
                    Ok(None) => {}
                    Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
                }
            }
            Err(ScanJobError::LibraryNotFound) => {}
            Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    }
    Ok(queued)
}

fn parse_job_status_filter(headers: &HeaderMap, status: Option<&str>) -> ApiResult<Option<String>> {
    let status = status.map(str::to_ascii_uppercase);
    if status.as_deref().is_some_and(|value| {
        !matches!(
            value,
            "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED"
        )
    }) {
        return Err(ApiError::bad_request(headers, "任务状态无效"));
    }
    Ok(status)
}

pub(crate) async fn admin_start_all_scans(
    AdminCsrfUser(actor): AdminCsrfUser,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let queued = queue_all_library_scans(&state).await?;
    let audit_entries = queued
        .iter()
        .filter(|entry| entry.newly_created)
        .map(|entry| {
            (
                entry.job_id.as_str(),
                json!({"libraryId": entry.library_id, "jobType": entry.job_type}).to_string(),
            )
        })
        .collect::<Vec<_>>();
    let audit_events = audit_entries
        .iter()
        .map(|(job_id, metadata_json)| PendingAuditEvent {
            event_type: "SCAN_STARTED",
            target_type: Some("scan_job"),
            target_id: Some(job_id),
            metadata_json: metadata_json.as_str(),
        })
        .collect::<Vec<_>>();
    record_audit_events_batch(&state, &actor, &audit_events).await;
    let jobs = queued
        .into_iter()
        .map(|entry| entry.job_json)
        .collect::<Vec<_>>();
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "scope": "ALL",
            "jobs": jobs,
        })),
    ))
}

pub(crate) async fn admin_start_scan(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ApiError::bad_request(&headers, "媒体库 ID 无效"))?;
    let job = crate::application::admin_scan_jobs::start_movie_scan_job(
        state.scan_jobs(),
        library_id,
        scan_worker_services(&state),
    )
    .await
    .map_err(|error| match error {
        ScanJobError::LibraryNotFound => ApiError::not_found(&headers, "媒体库不存在"),
        ScanJobError::AlreadyActive(_) => ApiError::conflict(&headers, "媒体库已有扫描任务运行"),
        _ => StatusCode::SERVICE_UNAVAILABLE.into(),
    })?;
    let target_id = job.id.clone();
    record_audit_event_for_actor(
        &state,
        &actor,
        "SCAN_STARTED",
        Some("scan_job"),
        Some(&target_id),
        &json!({"libraryId": job.library_id, "jobType": job.job_type}).to_string(),
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "job": scan_job_json(&job) })),
    ))
}

pub(crate) async fn admin_start_library_path_scan(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<ScanPathRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if !request.recursive {
        return Err(ApiError::new(
            &headers,
            StatusCode::UNPROCESSABLE_ENTITY,
            lux::ApiErrorCode::InvalidRequest,
            "按路径刷新暂只支持递归扫描",
        ));
    }
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ApiError::bad_request(&headers, "媒体库 ID 无效"))?;
    let job = crate::application::admin_scan_jobs::start_path_scan_job(
        state.scan_jobs(),
        library_id,
        request.root_id.as_deref(),
        &request.path,
        scan_worker_services(&state),
    )
    .await
    .map_err(|error| match error {
        ScanJobError::LibraryNotFound => ApiError::not_found(&headers, "媒体库不存在"),
        ScanJobError::Scanner(
            ScannerError::InvalidRootId(_) | ScannerError::InvalidRelativePath(_),
        ) => ApiError::new(
            &headers,
            StatusCode::UNPROCESSABLE_ENTITY,
            lux::ApiErrorCode::InvalidRequest,
            "扫描根目录或相对路径无效",
        ),
        _ => StatusCode::SERVICE_UNAVAILABLE.into(),
    })?;
    let target_id = job.id.clone();
    record_audit_event_for_actor(
        &state,
        &actor,
        "SCAN_PATH_STARTED",
        Some("scan_job"),
        Some(&target_id),
        &json!({"libraryId": job.library_id, "jobType": job.job_type}).to_string(),
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "scope": "PATH",
            "path": request.path,
            "job": scan_job_json(&job),
        })),
    ))
}

/// Re-indexes NFO and images for exact directories without a scan. Meant for tools that write
/// or repair sidecars next to unchanged videos (a scraper publishing a poster, Immortal).
pub(crate) async fn spawn_library_scan(
    state: &ReadyAppState,
    library_id: crate::domain::ids::LibraryId,
) -> Result<Option<ScanJob>, ScanJobError> {
    let scan_jobs = state.scan_jobs();
    crate::application::admin_scan_jobs::start_library_scan(
        scan_jobs,
        library_id,
        scan_worker_services(state),
    )
    .await
}

pub(crate) async fn admin_cancel_scan(
    AdminCsrfUser(actor): AdminCsrfUser,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let scan_jobs = state.scan_jobs();
    let previous = scan_jobs.find_admin_scan_job(&job_id).await.ok().flatten();
    let cancel_metadata = json!({
        "libraryId": previous.as_ref().map(|found| found.job.library_id.clone()),
        "previousStatus": previous.as_ref().map(|found| found.job.status.clone()),
    })
    .to_string();
    scan_jobs
        .cancel(&job_id)
        .await
        .map_err(|error| match error {
            ScanJobError::JobNotFound => StatusCode::NOT_FOUND,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "SCAN_CANCELLED",
        Some("scan_job"),
        Some(&job_id),
        &cancel_metadata,
    )
    .await;
    Ok(StatusCode::ACCEPTED)
}

pub(crate) async fn admin_start_strm_probe(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let jobs =
        crate::application::admin_job_workers::start_admin_strm_probe_jobs(state.strm_probe())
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

pub(crate) async fn admin_list_strm_probe_jobs(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let status = parse_job_status_filter(&headers, query.status.as_deref())?;
    let jobs = state
        .strm_probe()
        .list(status.as_deref(), offset, limit)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "jobs": jobs,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_get_strm_probe_job(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let job = state.strm_probe().get(&job_id).await.api_err(&headers)?;
    Ok(Json(json!({ "job": job })))
}

pub(crate) async fn admin_cancel_strm_probe(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let service = state.strm_probe();
    let previous = service.get(&job_id).await.ok();
    let cancel_metadata = json!({
        "libraryId": previous.as_ref().map(|job| job.library_id.clone()),
        "previousStatus": previous.as_ref().map(|job| job.status.clone()),
    })
    .to_string();
    service.cancel(&job_id).await.api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "STRM_PROBE_CANCEL_REQUESTED",
        Some("strm_probe_job"),
        Some(&job_id),
        &cancel_metadata,
    )
    .await;
    Ok(StatusCode::ACCEPTED)
}

pub(crate) async fn admin_retry_strm_probe(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let job =
        crate::application::admin_job_workers::retry_strm_probe_job(state.strm_probe(), &job_id)
            .await
            .api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "STRM_PROBE_RETRIED",
        Some("strm_probe_job"),
        Some(&job_id),
        &format!(r#"{{"newJobId":"{}"}}"#, job.id),
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": job }))))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChapterDetectionRequest {
    #[serde(default)]
    pub(crate) plugin_id: Option<String>,
    #[serde(default)]
    pub(crate) concurrency: Option<i64>,
    #[serde(default)]
    pub(crate) intro_window_seconds: Option<i64>,
    #[serde(default)]
    pub(crate) credits_window_seconds: Option<i64>,
    #[serde(default)]
    pub(crate) match_threshold: Option<u32>,
    #[serde(default)]
    pub(crate) force_refresh: bool,
}

pub(crate) async fn admin_start_chapter_detection(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<ChapterDetectionRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ChapterDetectionError::LibraryNotFound)
        .api_err(&headers)?;
    let overrides = crate::application::admin_job_workers::ChapterDetectionOverrides {
        concurrency: request.concurrency,
        intro_window_seconds: request.intro_window_seconds,
        credits_window_seconds: request.credits_window_seconds,
        match_threshold: request.match_threshold,
        force_refresh: request.force_refresh,
    };
    let job = crate::application::admin_job_workers::start_admin_chapter_detection_job(
        Some(state.chapter_detection()),
        Some(state.plugins()),
        library_id,
        request.plugin_id.as_deref(),
        overrides,
    )
    .await
    .map_err(|error| match error {
        crate::application::admin_job_workers::AdminChapterDetectionError::ServiceUnavailable => {
            StatusCode::SERVICE_UNAVAILABLE.into()
        }
        crate::application::admin_job_workers::AdminChapterDetectionError::Detection(error) => {
            error.into_api_error(&headers)
        }
    })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "CHAPTER_DETECTION_STARTED",
        Some("chapter_detection_job"),
        Some(&job.id),
        &format!(
            r#"{{"libraryId":"{}","pluginId":"{}"}}"#,
            job.library_id, job.plugin_id
        ),
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": job }))))
}

pub(crate) async fn admin_list_chapter_detection_jobs(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let status = parse_job_status_filter(&headers, query.status.as_deref())?;
    let jobs = state
        .chapter_detection()
        .list(status.as_deref(), offset, limit)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "jobs": jobs,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_get_chapter_detection_job(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let job = state
        .chapter_detection()
        .get(&job_id)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({ "job": job })))
}

pub(crate) async fn admin_cancel_chapter_detection(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let service = state.chapter_detection();
    let previous = service.get(&job_id).await.ok();
    let cancel_metadata = json!({
        "libraryId": previous.as_ref().map(|job| job.library_id.clone()),
        "previousStatus": previous.as_ref().map(|job| job.status.clone()),
    })
    .to_string();
    service.cancel(&job_id).await.api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "CHAPTER_DETECTION_CANCEL_REQUESTED",
        Some("chapter_detection_job"),
        Some(&job_id),
        &cancel_metadata,
    )
    .await;
    Ok(StatusCode::ACCEPTED)
}

pub(crate) async fn admin_retry_chapter_detection(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let job = crate::application::admin_job_workers::retry_chapter_detection_job(
        state.chapter_detection(),
        &job_id,
    )
    .await
    .api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "CHAPTER_DETECTION_RETRIED",
        Some("chapter_detection_job"),
        Some(&job_id),
        &format!(r#"{{"newJobId":"{}"}}"#, job.id),
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": job }))))
}

impl IntoApiError for ChapterDetectionError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(chapter_detection_error(headers, self))
    }
}

pub(crate) fn chapter_detection_error(
    headers: &HeaderMap,
    error: ChapterDetectionError,
) -> Response {
    let (status, code, message) = match error {
        ChapterDetectionError::InvalidOptions
        | ChapterDetectionError::InvalidPluginResult
        | ChapterDetectionError::SourceChanged
        | ChapterDetectionError::LibraryNotSupported => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "章节检测参数或插件结果无效",
        ),
        ChapterDetectionError::AlreadyActive => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "已有章节检测任务运行中",
        ),
        ChapterDetectionError::LibraryNotFound | ChapterDetectionError::JobNotFound => (
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "章节检测目标不存在",
        ),
        ChapterDetectionError::NotRetryable => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "章节检测任务不可重试",
        ),
        ChapterDetectionError::NotCancellable => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "章节检测任务不可取消",
        ),
        ChapterDetectionError::PluginUnavailable(_) => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "章节检测插件不可用",
        ),
        ChapterDetectionError::WorkerFailed
        | ChapterDetectionError::Plugin(_)
        | ChapterDetectionError::Storage(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "章节检测服务暂时不可用",
        ),
    };
    api_error(headers, status, code, message).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DanmakuMatchRequest {
    #[serde(default = "default_danmaku_concurrency")]
    pub(crate) concurrency: i64,
    #[serde(default)]
    pub(crate) overwrite: bool,
}

const fn default_danmaku_concurrency() -> i64 {
    crate::application::danmaku::DEFAULT_DANMAKU_CONCURRENCY
}

pub(crate) async fn admin_start_danmaku_match(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<DanmakuMatchRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ApiError::bad_request(&headers, "媒体库 ID 无效"))?;
    let job = crate::application::admin_job_workers::start_danmaku_match_job(
        state.danmaku(),
        library_id,
        request.concurrency,
        request.overwrite,
    )
    .await
    .api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "DANMAKU_MATCH_STARTED",
        Some("danmaku_match_job"),
        Some(&job.id),
        "{}",
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": job }))))
}

pub(crate) async fn admin_list_danmaku_match_jobs(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let status = parse_job_status_filter(&headers, query.status.as_deref())?;
    let jobs = state
        .danmaku()
        .list(status.as_deref(), offset, limit)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "jobs": jobs,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_get_danmaku_match_job(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let job = state.danmaku().get(&job_id).await.api_err(&headers)?;
    Ok(Json(json!({ "job": job })))
}

pub(crate) async fn admin_cancel_danmaku_match(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    state.danmaku().cancel(&job_id).await.api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "DANMAKU_MATCH_CANCEL_REQUESTED",
        Some("danmaku_match_job"),
        Some(&job_id),
        "{}",
    )
    .await;
    Ok(StatusCode::ACCEPTED)
}

pub(crate) async fn admin_retry_danmaku_match(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let job =
        crate::application::admin_job_workers::retry_danmaku_match_job(state.danmaku(), &job_id)
            .await
            .api_err(&headers)?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "DANMAKU_MATCH_RETRIED",
        Some("danmaku_match_job"),
        Some(&job_id),
        &format!(r#"{{"newJobId":"{}"}}"#, job.id),
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": job }))))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminJobsQuery {
    pub(crate) page: Option<i64>,
    pub(crate) page_size: Option<i64>,
    pub(crate) status: Option<String>,
    pub(crate) search: Option<String>,
    pub(crate) has_postprocessing_issues: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminJobEventsQuery {
    pub(crate) page: Option<i64>,
    pub(crate) page_size: Option<i64>,
    pub(crate) level: Option<String>,
    pub(crate) event_code: Option<String>,
}

pub(crate) async fn admin_list_jobs(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let status = parse_job_status_filter(&headers, query.status.as_deref())?;
    let jobs = state
        .scan_jobs()
        .list_admin_scan_jobs(
            status.as_deref(),
            query.has_postprocessing_issues,
            offset,
            limit,
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "jobs": jobs.iter().map(admin_scan_job_json).collect::<Vec<_>>(),
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_get_job(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let job = state
        .scan_jobs()
        .find_admin_scan_job(&job_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or_else(|| ApiError::not_found(&headers, "任务不存在"))?;
    Ok(Json(json!({ "job": admin_scan_job_json(&job) })))
}

pub(crate) async fn admin_list_job_events(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(query): Query<AdminJobEventsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let level = query.level.as_deref().map(str::to_ascii_uppercase);
    if level
        .as_deref()
        .is_some_and(|value| !matches!(value, "INFO" | "WARN" | "ERROR"))
    {
        return Err(ApiError::bad_request(&headers, "日志级别无效"));
    }
    let event_code = query
        .event_code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_uppercase);
    if event_code.as_deref().is_some_and(|value| {
        value.chars().count() > 64
            || value.chars().any(|character| {
                !(character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_')
            })
    }) {
        return Err(ApiError::bad_request(&headers, "事件代码无效"));
    }
    let file_events = state
        .scan_jobs()
        .list_admin_scan_job_events(
            state.config_dir.as_deref(),
            &job_id,
            level.as_deref(),
            event_code.as_deref(),
            offset,
            limit,
        )
        .await
        .map_err(|error| match error {
            crate::application::admin_scan_jobs::AdminScanJobEventsError::NotFound => {
                ApiError::not_found(&headers, "任务不存在")
            }
            crate::application::admin_scan_jobs::AdminScanJobEventsError::Unavailable => {
                StatusCode::SERVICE_UNAVAILABLE.into()
            }
        })?;
    Ok(Json(json!({
        "events": file_events.1.iter().map(scan_job_event_json).collect::<Vec<_>>(),
        "total": file_events.0,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_retry_scan(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let job = crate::application::admin_scan_jobs::retry_scan_job(
        state.scan_jobs(),
        &job_id,
        scan_worker_services(&state),
    )
    .await
    .map_err(|error| match error {
        ScanJobError::JobNotFound | ScanJobError::LibraryNotFound => StatusCode::NOT_FOUND.into(),
        ScanJobError::AlreadyActive(_) => ApiError::conflict(&headers, "任务仍在运行或不可重试"),
        _ => StatusCode::SERVICE_UNAVAILABLE.into(),
    })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "SCAN_RETRIED",
        Some("scan_job"),
        Some(&job_id),
        &format!(r#"{{"newJobId":"{}"}}"#, job.id),
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "job": scan_job_json(&job) })),
    ))
}

fn admin_scan_job_json(job: &crate::application::admin_scan_jobs::AdminScanJob) -> Value {
    let mut value = scan_job_json_from_storage(&job.job);
    value["hasPostprocessingIssues"] = json!(job.has_postprocessing_issues);
    value["canRetry"] = json!(job.can_retry);
    value
}

pub(crate) fn scan_job_json_from_storage(job: &crate::storage::StoredScanJob) -> Value {
    json!({
        "id": job.id,
        "libraryId": job.library_id,
        "jobType": job.job_type,
        "status": job.status,
        "generation": job.generation,
        "cursor": job.cursor,
        "processedCount": job.processed_count,
        "totalCount": job.total_count,
        "processedMediaCount": job.processed_media_count,
        "discoveryCompleted": job.discovery_completed,
        "cancelRequested": job.cancel_requested,
        "error": job.error,
        "createdAt": job.created_at,
        "startedAt": job.started_at,
        "finishedAt": job.finished_at,
        "currentItem": job.current_item,
        "scanPhase": job.scan_phase,
    })
}

pub(crate) fn scan_job_event_json(event: &crate::observability::logs::ScanJobLogEvent) -> Value {
    let details = serde_json::from_str::<Value>(&event.details_json)
        .unwrap_or_else(|_| json!({ "invalid": true }));
    json!({
        "id": event.id,
        "jobId": event.job_id,
        "level": event.level,
        "eventCode": event.event_code,
        "message": event.message,
        "details": details,
        "createdAt": event.created_at,
    })
}

pub(crate) fn scan_job_json(job: &crate::application::scanner::ScanJob) -> Value {
    json!({
        "id": job.id,
        "libraryId": job.library_id,
        "jobType": job.job_type,
        "status": job.status,
        "generation": job.generation,
        "cursor": job.cursor,
        "processedCount": job.processed_count,
        "totalCount": job.total_count,
        "processedMediaCount": 0,
        "discoveryCompleted": job.discovery_completed,
        "cancelRequested": job.cancel_requested,
        "error": job.error,
        "createdAt": job.created_at,
        "startedAt": job.started_at,
        "finishedAt": job.finished_at,
        "currentItem": job.current_item,
        "scanPhase": job.scan_phase,
    })
}

impl IntoApiError for DanmakuServiceError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(danmaku_service_error(headers, self))
    }
}

pub(crate) fn danmaku_service_error(headers: &HeaderMap, error: DanmakuServiceError) -> Response {
    match error {
        DanmakuServiceError::InvalidConcurrency | DanmakuServiceError::ProviderNotConfigured => {
            api_error(
                headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "弹幕匹配配置无效或尚未配置",
            )
            .into_response()
        }
        DanmakuServiceError::AlreadyActive => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "已有弹幕匹配任务运行",
        )
        .into_response(),
        DanmakuServiceError::LibraryNotFound
        | DanmakuServiceError::SourceNotFound
        | DanmakuServiceError::JobNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "弹幕匹配对象不存在",
        )
        .into_response(),
        DanmakuServiceError::LibraryNotSelected => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "该媒体库未在弹幕插件配置中启用",
        )
        .into_response(),
        DanmakuServiceError::NotRetryable => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "弹幕匹配任务当前不可重试",
        )
        .into_response(),
        DanmakuServiceError::WorkerFailed | DanmakuServiceError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "弹幕匹配服务暂时不可用",
        )
        .into_response(),
        DanmakuServiceError::InvalidManualSearch | DanmakuServiceError::InvalidManualTarget => {
            api_error(
                headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "弹幕搜索或匹配参数无效",
            )
            .into_response()
        }
        DanmakuServiceError::UnsupportedItemType => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "该条目不是可匹配弹幕的本地视频",
        )
        .into_response(),
        // An enabled danmaku plugin that never declared `danmaku.search`/`danmaku.fetch` keeps
        // automatic matching only; the administrator sees a documented conflict, never a `500`.
        DanmakuServiceError::ManualMatchUnsupported => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            "弹幕插件不支持手动匹配",
        )
        .into_response(),
        DanmakuServiceError::ManualMatchUnavailable => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            "弹幕插件未启用或配置未完成",
        )
        .into_response(),
        DanmakuServiceError::SidecarNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "当前媒体源没有已登记的弹幕旁车",
        )
        .into_response(),
        DanmakuServiceError::UserSidecarConfirmationRequired => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "该弹幕旁车不是 Lux 写入的，需要 confirmUserSidecar=true 才会删除",
        )
        .into_response(),
        DanmakuServiceError::InvalidSidecarPath => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "弹幕旁车路径不在媒体根内或不是普通文件",
        )
        .into_response(),
        DanmakuServiceError::SidecarDeleteFailed => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "弹幕旁车删除失败",
        )
        .into_response(),
        // Plugin text is host-owned (variant names and capability labels only); upstream addresses,
        // tokens and provider responses never reach the response body or the log line.
        DanmakuServiceError::Plugin(error) => danmaku_plugin_error(headers, error),
    }
}

fn danmaku_plugin_error(headers: &HeaderMap, error: PluginServiceError) -> Response {
    match error {
        PluginServiceError::Unsupported(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            "弹幕插件不支持手动匹配",
        )
        .into_response(),
        PluginServiceError::IncompatibleEdition { .. } => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            "该插件不兼容当前 Lux 版本",
        )
        .into_response(),
        PluginServiceError::UnknownPlugin(_)
        | PluginServiceError::Unavailable(_)
        | PluginServiceError::InvalidConfig
        | PluginServiceError::PermissionApprovalRequired(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            "弹幕插件未启用或配置未完成",
        )
        .into_response(),
        PluginServiceError::InvalidRequest(_) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "弹幕搜索参数无效",
        )
        .into_response(),
        PluginServiceError::InvalidResponse
        | PluginServiceError::Runtime(_)
        | PluginServiceError::Store(_)
        | PluginServiceError::NoUpdate
        | PluginServiceError::BuiltinPluginCannotBeUninstalled(_)
        | PluginServiceError::ConfigIo(_)
        | PluginServiceError::ImageAsset(_)
        | PluginServiceError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            "弹幕插件暂时不可用",
        )
        .into_response(),
    }
}

pub(crate) fn strm_probe_error(headers: &HeaderMap, error: StrmProbeError) -> Response {
    match error {
        StrmProbeError::InvalidLibraryCount
        | StrmProbeError::InvalidConcurrency
        | StrmProbeError::InvalidThumbnailPosition => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "STRM 探测参数无效",
        )
        .into_response(),
        StrmProbeError::AlreadyActive => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "已有 STRM 探测任务运行",
        )
        .into_response(),
        StrmProbeError::NotRetryable => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "任务当前不可重试",
        )
        .into_response(),
        StrmProbeError::LibraryNotFound | StrmProbeError::JobNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "STRM 探测对象不存在",
        )
        .into_response(),
        StrmProbeError::WorkerFailed | StrmProbeError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "STRM 探测服务暂时不可用",
        )
        .into_response(),
        StrmProbeError::Plugin(PluginServiceError::InvalidConfig) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "STRM 插件配置无效",
        )
        .into_response(),
        StrmProbeError::Plugin(error) => plugin_error(headers, error),
    }
}
