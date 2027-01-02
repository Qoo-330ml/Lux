use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/scheduled-tasks",
            get(admin_list_scheduled_tasks).put(admin_upsert_scheduled_task),
        )
        .route(
            "/api/v1/admin/scheduled-tasks/run",
            post(admin_run_scheduled_task),
        )
        .route(
            "/api/v1/admin/scheduled-tasks/hexgate",
            get(admin_list_hexgate_scheduled_tasks),
        )
        .route(
            "/api/v1/admin/scheduled-task-plans",
            get(admin_list_scheduled_task_plans).post(admin_create_scheduled_task_plan),
        )
        .route(
            "/api/v1/admin/scheduled-task-plans/{plan_id}",
            patch(admin_update_scheduled_task_plan).delete(admin_delete_scheduled_task_plan),
        )
        .route(
            "/api/v1/admin/scheduled-task-plans/{plan_id}/run",
            post(admin_run_scheduled_task_plan),
        )
        .route("/api/v1/admin/task-activity", get(admin_list_task_activity))
        .route(
            "/api/v1/admin/library-pipeline-activity",
            get(admin_list_library_pipeline_activity),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminScheduledTasksQuery {
    pub(crate) page: Option<i64>,
    pub(crate) page_size: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminLibraryPipelineActivityQuery {
    pub(crate) page: Option<i64>,
    pub(crate) page_size: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminScheduledTaskPlansQuery {
    pub(crate) page: Option<i64>,
    pub(crate) page_size: Option<i64>,
    pub(crate) task_type: Option<String>,
    pub(crate) search: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminScheduledTaskRequest {
    pub(crate) owner_type: String,
    pub(crate) owner_id: String,
    pub(crate) task_type: String,
    pub(crate) schedule: Option<String>,
    pub(crate) is_enabled: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminScheduledTaskRunRequest {
    pub(crate) owner_type: String,
    pub(crate) owner_id: String,
    pub(crate) task_type: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminScheduledTaskPlanCreateRequest {
    pub(crate) task_type: String,
    pub(crate) name: String,
    pub(crate) schedule: Option<String>,
    pub(crate) is_enabled: Option<bool>,
    pub(crate) library_ids: Vec<String>,
    pub(crate) resource_limit: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminScheduledTaskPlanUpdateRequest {
    pub(crate) name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_optional")]
    pub(crate) schedule: Option<Option<String>>,
    pub(crate) is_enabled: Option<bool>,
    pub(crate) library_ids: Option<Vec<String>>,
    pub(crate) resource_limit: Option<Value>,
}

const SCHEDULE_TASK_TYPES: [&str; 4] = [
    "RECONCILIATION_SCAN",
    "METADATA_PARSE",
    "CHAPTER_DETECTION",
    "AUTO_LIBRARY_COVER",
];

pub(crate) async fn admin_run_scheduled_task(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AdminScheduledTaskRunRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let run = state
        .scheduled_tasks()
        .run_task(
            request.owner_type.trim(),
            request.owner_id.trim(),
            request.task_type.trim(),
        )
        .await
        .api_err(&headers)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "ACCEPTED",
            "taskType": run.task_type(),
            "run": scheduled_task_run_json(&run),
        })),
    ))
}

pub(crate) fn scheduled_task_run_json(run: &ScheduledTaskRun) -> Value {
    match run {
        ScheduledTaskRun::Reconciliation { job } => json!({ "jobId": job.id }),
        ScheduledTaskRun::Metadata { job } => json!({ "jobId": job.id }),
        ScheduledTaskRun::StrmMediaInfo {
            operation_id, jobs, ..
        } => json!({
            "operationId": operation_id,
            "jobIds": jobs.iter().map(|job| job.id.clone()).collect::<Vec<_>>(),
        }),
        ScheduledTaskRun::ChapterDetection { job } => json!({ "jobId": job.id }),
        ScheduledTaskRun::AutoLibraryCover { job } => {
            json!({ "jobId": job.id, "libraryId": job.library_id })
        }
        ScheduledTaskRun::DanmakuMatch { jobs } => {
            json!({ "jobIds": jobs.iter().map(|job| job.id.clone()).collect::<Vec<_>>() })
        }
        ScheduledTaskRun::RatingsSync { run_id, library_id } => {
            json!({ "runId": run_id, "libraryId": library_id })
        }
        ScheduledTaskRun::PluginTask {
            run_id,
            plugin_id,
            task_type,
            owner_id,
        } => {
            json!({
                "runId": run_id,
                "pluginId": plugin_id,
                "taskType": task_type,
                "ownerId": owner_id,
            })
        }
    }
}

pub(crate) fn scheduled_task_error(headers: &HeaderMap, error: ScheduledTaskError) -> Response {
    let (status, code, message) = match error {
        ScheduledTaskError::InvalidOwner
        | ScheduledTaskError::UnsupportedTask
        | ScheduledTaskError::NotRegistered => (
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "注册任务不存在",
        ),
        ScheduledTaskError::Disabled => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "任务当前不可执行",
        ),
        ScheduledTaskError::Scan(ScanJobError::AlreadyActive(_))
        | ScheduledTaskError::Strm(StrmProbeError::AlreadyActive)
        | ScheduledTaskError::Chapter(ChapterDetectionError::AlreadyActive)
        | ScheduledTaskError::Cover(LibraryCoverError::AlreadyActive)
        | ScheduledTaskError::Danmaku(DanmakuServiceError::AlreadyActive)
        | ScheduledTaskError::RatingsSync(
            crate::application::ratings_sync::RatingsSyncError::AlreadyActive,
        )
        | ScheduledTaskError::PluginTask(
            crate::application::plugins::PluginTaskStartError::AlreadyActive,
        ) => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "同类任务已有运行中的作业",
        ),
        ScheduledTaskError::ServiceUnavailable
        | ScheduledTaskError::Scan(_)
        | ScheduledTaskError::Metadata(_)
        | ScheduledTaskError::MetadataDispatch(_)
        | ScheduledTaskError::Strm(_)
        | ScheduledTaskError::Chapter(_)
        | ScheduledTaskError::Cover(_)
        | ScheduledTaskError::Danmaku(_)
        | ScheduledTaskError::RatingsSync(_)
        | ScheduledTaskError::PluginTask(_)
        | ScheduledTaskError::Storage(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "注册任务暂时无法执行",
        ),
    };
    api_error(headers, status, code, message).into_response()
}

impl IntoApiError for ScheduledTaskError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(scheduled_task_error(headers, self))
    }
}

pub(crate) async fn admin_list_task_activity(
    _admin: AdminUser,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let activities = state
        .scheduled_tasks()
        .list_admin_task_activity()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut response = Json(json!({
        "activities": activities.iter().map(admin_task_activity_json).collect::<Vec<_>>()
    }))
    .into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub(crate) async fn admin_list_library_pipeline_activity(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminLibraryPipelineActivityQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let page = query.page.unwrap_or(1);
    let page_size = query.page_size.unwrap_or(20);
    if !(1..=50).contains(&page_size) {
        return Err(ApiError::bad_request(&headers, "分页参数无效"));
    }
    let (offset, page_size) = page_params(Some(page), Some(page_size)).api_err(&headers)?;
    let page = offset / page_size + 1;
    let activity = state
        .scheduled_tasks()
        .list_admin_library_pipeline_activity(page, page_size)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut response = Json(admin_library_pipeline_activity_json(&activity)).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn admin_library_pipeline_activity_json(
    activity: &crate::application::admin_task_activity::AdminLibraryPipelineActivityPage,
) -> Value {
    use crate::application::admin_task_activity::{
        AdminLibraryPipelineActivity, AdminLibraryPipelineStageActivity,
    };

    fn library_json(library: &AdminLibraryPipelineActivity) -> Value {
        json!({
            "libraryId": library.id,
            "libraryName": library.name,
            "stages": library.stages.iter().map(stage_json).collect::<Vec<_>>(),
        })
    }

    fn stage_json(stage: &AdminLibraryPipelineStageActivity) -> Value {
        use crate::application::admin_task_activity::AdminLibraryPipelineStageKind;

        let stage_name = match stage.kind {
            AdminLibraryPipelineStageKind::Index => "INDEX",
            AdminLibraryPipelineStageKind::LocalMetadata => "LOCAL_METADATA",
            AdminLibraryPipelineStageKind::Probe => "PROBE",
            AdminLibraryPipelineStageKind::Thumbnail => "THUMBNAIL",
            AdminLibraryPipelineStageKind::AutomaticMetadata => "AUTOMATIC_METADATA",
        };
        json!({
            "stage": stage_name,
            "planned": stage.planned,
            "statusCounts": {
                "queued": stage.counts.queued,
                "running": stage.counts.running,
                "completed": stage.counts.completed,
                "failed": stage.counts.failed,
                "cancelled": stage.counts.cancelled,
            },
            "recentActivityAt": stage.recent_activity_at,
        })
    }

    json!({
        "page": activity.page,
        "pageSize": activity.page_size,
        "totalLibraries": activity.total_libraries,
        "libraries": activity.libraries.iter().map(library_json).collect::<Vec<_>>(),
    })
}

fn admin_task_activity_json(
    activity: &crate::application::admin_task_activity::AdminTaskActivity,
) -> Value {
    use crate::application::admin_task_activity::AdminTaskActivity;

    match activity {
        AdminTaskActivity::Scan {
            id,
            task_type,
            library_id,
            status,
            processed_count,
            total_count,
            processed_media_count,
            discovery_completed,
            cancel_requested,
            current_item,
            scan_phase,
        } => json!({
            "id": id,
            "kind": "scan",
            "taskType": task_type,
            "libraryId": library_id,
            "status": status,
            "processedCount": processed_count,
            "totalCount": total_count,
            "processedMediaCount": processed_media_count,
            "discoveryCompleted": discovery_completed,
            "cancelRequested": cancel_requested,
            "currentItem": current_item,
            "scanPhase": scan_phase,
        }),
        AdminTaskActivity::Metadata {
            id,
            task_type,
            library_id,
            status,
            processed_count,
            total_count,
            cancel_requested,
            current_item,
        } => json!({
            "id": id,
            "kind": "metadata",
            "taskType": task_type,
            "libraryId": library_id,
            "status": status,
            "processedCount": processed_count,
            "totalCount": total_count,
            "cancelRequested": cancel_requested,
            "currentItem": current_item,
        }),
        AdminTaskActivity::Strm {
            id,
            library_id,
            status,
            processed_count,
            total_count,
            cancel_requested,
        } => json!({
            "id": id,
            "kind": "strm",
            "taskType": "STRM_MEDIA_INFO",
            "libraryId": library_id,
            "status": status,
            "processedCount": processed_count,
            "totalCount": total_count,
            "cancelRequested": cancel_requested,
        }),
        AdminTaskActivity::Chapter {
            id,
            library_id,
            status,
            processed_count,
            total_count,
            cancel_requested,
            current_item,
        } => json!({
            "id": id,
            "kind": "chapter",
            "taskType": "CHAPTER_DETECTION",
            "libraryId": library_id,
            "status": status,
            "processedCount": processed_count,
            "totalCount": total_count,
            "cancelRequested": cancel_requested,
            "currentItem": current_item,
        }),
        AdminTaskActivity::Danmaku {
            id,
            library_id,
            status,
            processed_count,
            total_count,
            cancel_requested,
            current_item,
        } => json!({
            "id": id,
            "kind": "danmaku",
            "taskType": "DANMAKU_MATCH",
            "libraryId": library_id,
            "status": status,
            "processedCount": processed_count,
            "totalCount": total_count,
            "cancelRequested": cancel_requested,
            "currentItem": current_item,
        }),
        AdminTaskActivity::Cover {
            id,
            library_id,
            status,
            processed_count,
            total_count,
        } => json!({
            "id": id,
            "kind": "cover",
            "taskType": "AUTO_LIBRARY_COVER",
            "libraryId": library_id,
            "status": status,
            "processedCount": processed_count,
            "totalCount": total_count,
        }),
    }
}

pub(crate) async fn admin_list_scheduled_tasks(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminScheduledTasksQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let (tasks, total) = state
        .scheduled_tasks()
        .list_scheduled_task_configs(offset, limit)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "scheduledTasks": tasks.iter().map(scheduled_task_json).collect::<Vec<_>>(),
        "hexgateTasks": crate::application::hexgate_bridges::hexgate_scheduler_summary(state.hexgate()),
        "total": total,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_list_hexgate_scheduled_tasks(
    _admin: AdminUser,
    State(state): State<ReadyAppState>,
) -> Response {
    let mut response =
        Json(crate::application::hexgate_bridges::hexgate_scheduler_summary(state.hexgate()))
            .into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) async fn admin_list_scheduled_task_plans(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminScheduledTaskPlansQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let task_type = query
        .task_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_uppercase);
    let (plans, total) = state
        .scheduled_tasks()
        .list_scheduled_task_plans(offset, limit, task_type.as_deref(), query.search.as_deref())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "plans": plans.iter().map(scheduled_task_plan_json).collect::<Vec<_>>(),
        "total": total,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_create_scheduled_task_plan(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AdminScheduledTaskPlanCreateRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let task_type = request.task_type.trim().to_ascii_uppercase();
    if !SCHEDULE_TASK_TYPES.contains(&task_type.as_str()) {
        return Err(ApiError::bad_request(&headers, "任务类型无效"));
    }
    let name = request.name.trim();
    if name.is_empty() || name.chars().count() > 128 || request.library_ids.is_empty() {
        return Err(ApiError::bad_request(&headers, "计划名称和媒体库不能为空"));
    }
    let schedule = match request
        .schedule
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) if validate_cron(value).is_err() => {
            return Err(ApiError::bad_request(&headers, "Cron 执行计划无效"));
        }
        Some(value) => Some(value.to_owned()),
        None => None,
    };
    let is_enabled = request.is_enabled.unwrap_or(schedule.is_some());
    let plan_request = crate::application::admin_scheduled_tasks::ScheduledTaskPlanCreate {
        task_type,
        name: name.to_owned(),
        schedule,
        is_enabled,
        resource_limit: request.resource_limit,
        library_ids: request.library_ids,
    };
    let plan = state
        .scheduled_tasks()
        .create_scheduled_task_plan(plan_request)
        .await
        .map_err(|error| {
            use crate::application::admin_scheduled_tasks::ScheduledTaskPlanCreateError;
            match error {
                ScheduledTaskPlanCreateError::TaskNotRegistered => {
                    ApiError::conflict(&headers, "选中的媒体库尚未注册该任务")
                }
                ScheduledTaskPlanCreateError::InvalidLibraries => {
                    ApiError::bad_request(&headers, "计划名称和媒体库不能为空")
                }
                ScheduledTaskPlanCreateError::InvalidResourceLimit => {
                    ApiError::bad_request(&headers, "资源限制必须是 JSON 对象")
                }
                ScheduledTaskPlanCreateError::ResourceLimitSerialization => {
                    StatusCode::BAD_REQUEST.into()
                }
                ScheduledTaskPlanCreateError::Storage(StorageError::Conflict(message)) => {
                    ApiError::conflict(&headers, &message)
                }
                ScheduledTaskPlanCreateError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE.into(),
            }
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "plan": scheduled_task_plan_json(&plan) })),
    ))
}

pub(crate) async fn admin_update_scheduled_task_plan(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(plan_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<AdminScheduledTaskPlanUpdateRequest>,
) -> JsonResult {
    let update = crate::application::admin_scheduled_tasks::ScheduledTaskPlanUpdate {
        name: request.name,
        schedule: request.schedule,
        is_enabled: request.is_enabled,
        library_ids: request.library_ids,
        resource_limit: request.resource_limit,
    };
    let plan = state
        .scheduled_tasks()
        .update_scheduled_task_plan(&plan_id, update)
        .await
        .map_err(|error| {
            use crate::application::admin_scheduled_tasks::ScheduledTaskPlanUpdateError;
            match error {
                ScheduledTaskPlanUpdateError::NotFound => {
                    ApiError::not_found(&headers, "执行计划不存在")
                }
                ScheduledTaskPlanUpdateError::InvalidNameOrLibraries => {
                    ApiError::bad_request(&headers, "计划名称和媒体库不能为空")
                }
                ScheduledTaskPlanUpdateError::InvalidSchedule => {
                    ApiError::bad_request(&headers, "Cron 执行计划无效")
                }
                ScheduledTaskPlanUpdateError::InvalidResourceLimit => {
                    ApiError::bad_request(&headers, "资源限制必须是 JSON 对象")
                }
                ScheduledTaskPlanUpdateError::ResourceLimitSerialization => {
                    StatusCode::BAD_REQUEST.into()
                }
                ScheduledTaskPlanUpdateError::Storage(StorageError::Conflict(message)) => {
                    ApiError::conflict(&headers, &message)
                }
                ScheduledTaskPlanUpdateError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE.into(),
            }
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(json!({ "plan": scheduled_task_plan_json(&plan) })))
}

pub(crate) async fn admin_delete_scheduled_task_plan(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(plan_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<StatusCode> {
    let deleted = state
        .scheduled_tasks()
        .delete_scheduled_task_plan(&plan_id)
        .await
        .map_err(|error| match error {
            StorageError::Conflict(message) => ApiError::conflict(&headers, &message),
            _ => StatusCode::SERVICE_UNAVAILABLE.into(),
        })?;
    if !deleted {
        return Err(ApiError::not_found(&headers, "执行计划不存在"));
    }
    record_audit_event_for_actor(
        &state,
        &actor,
        "SCHEDULE_PLAN_DELETED",
        Some("scheduled_task_plan"),
        Some(&plan_id),
        "{}",
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn admin_run_scheduled_task_plan(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(plan_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let result = state
        .scheduled_tasks()
        .run_scheduled_task_plan(&plan_id)
        .await
        .map_err(|error| {
            use crate::application::admin_scheduled_tasks::ScheduledTaskPlanRunError;
            match error {
                ScheduledTaskPlanRunError::NotFound => {
                    ApiError::not_found(&headers, "执行计划不存在")
                }
                ScheduledTaskPlanRunError::GlobalPlan => {
                    ApiError::conflict(&headers, "全局插件计划不能通过媒体库计划接口执行")
                }
                ScheduledTaskPlanRunError::ServiceUnavailable => {
                    StatusCode::SERVICE_UNAVAILABLE.into()
                }
            }
        })?;
    let runs = result
        .runs
        .iter()
        .map(|(library_id, run)| {
            json!({
                "libraryId": library_id,
                "run": scheduled_task_run_json(run),
            })
        })
        .collect::<Vec<_>>();
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "ACCEPTED",
            "planId": result.plan_id,
            "taskType": result.task_type,
            "runs": runs,
            "skippedLibraryIds": result.skipped_library_ids,
        })),
    ))
}

pub(crate) async fn admin_upsert_scheduled_task(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<AdminScheduledTaskRequest>,
) -> JsonResult {
    let owner_type = request.owner_type.trim().to_ascii_uppercase();
    if owner_type != "GLOBAL" && owner_type != "LIBRARY" {
        return Err(ApiError::bad_request(
            &headers,
            "计划归属必须是全局或媒体库",
        ));
    }
    let task_type = request.task_type.trim().to_ascii_uppercase();
    let is_global_strm = owner_type == "GLOBAL"
        && task_type == crate::application::schedule::STRM_MEDIA_INFO_TASK_TYPE;
    let is_global_danmaku = owner_type == "GLOBAL"
        && task_type == crate::application::schedule::DANMAKU_MATCH_TASK_TYPE;
    // The ratings task is registered by a plugin for each selected library and keeps its schedule
    // in that plugin's configuration, so it is editable here without joining the plan types.
    let is_library_ratings = owner_type == "LIBRARY"
        && task_type == crate::application::schedule::RATINGS_SYNC_TASK_TYPE;
    if !SCHEDULE_TASK_TYPES.contains(&task_type.as_str())
        && !is_global_strm
        && !is_global_danmaku
        && !is_library_ratings
    {
        return Err(ApiError::bad_request(&headers, "任务类型无效"));
    }
    let (owner, target_owner) = if owner_type == "GLOBAL" {
        if !request.owner_id.trim().eq_ignore_ascii_case("global") {
            return Err(ApiError::bad_request(
                &headers,
                "全局计划的 ownerId 必须是 global",
            ));
        }
        (
            crate::application::admin_scheduled_tasks::ScheduledTaskOwner::Global,
            "global".to_owned(),
        )
    } else {
        let library_id = request
            .owner_id
            .trim()
            .parse::<crate::domain::ids::LibraryId>()
            .map_err(|error| LibraryServiceError::InvalidLibraryId(error.to_string()))
            .api_err(&headers)?;
        (
            crate::application::admin_scheduled_tasks::ScheduledTaskOwner::Library(library_id),
            library_id.to_string(),
        )
    };
    let update = crate::application::admin_scheduled_tasks::ScheduledTaskConfigUpdate {
        owner,
        task_type: task_type.clone(),
        schedule: request.schedule,
        is_enabled: request.is_enabled,
    };
    let task = state
        .scheduled_tasks()
        .update_scheduled_task_config(state.libraries(), state.plugins(), update)
        .await
        .map_err(|error| {
            use crate::application::admin_scheduled_tasks::{
                RequiredScheduledTaskSchedule, ScheduledTaskConfigUpdateError,
            };
            match error {
                ScheduledTaskConfigUpdateError::TaskNotRegistered => {
                    ApiError::not_found(&headers, "任务尚未注册")
                }
                ScheduledTaskConfigUpdateError::ChapterPluginNotRegistered => {
                    ApiError::not_found(&headers, "片头片尾检测任务插件未注册")
                }
                ScheduledTaskConfigUpdateError::RatingsPluginNotRegistered => {
                    ApiError::not_found(&headers, "评分同步任务插件未注册")
                }
                ScheduledTaskConfigUpdateError::RequiredSchedule(required) => {
                    let message = match required {
                        RequiredScheduledTaskSchedule::StrmMediaInfo => {
                            "STRM 媒体信息任务必须保留 Cron 执行计划"
                        }
                        RequiredScheduledTaskSchedule::DanmakuMatch => {
                            "弹幕匹配任务必须保留 Cron 执行计划"
                        }
                        RequiredScheduledTaskSchedule::ChapterDetection => {
                            "片头片尾检测任务必须保留 Cron 执行计划"
                        }
                        RequiredScheduledTaskSchedule::RatingsSync => {
                            "评分同步任务必须保留 Cron 执行计划"
                        }
                    };
                    ApiError::bad_request(&headers, message)
                }
                ScheduledTaskConfigUpdateError::InvalidSchedule => {
                    ApiError::bad_request(&headers, "Cron 执行计划无效")
                }
                ScheduledTaskConfigUpdateError::ServiceUnavailable
                | ScheduledTaskConfigUpdateError::StorageUnavailable => {
                    StatusCode::SERVICE_UNAVAILABLE.into()
                }
                ScheduledTaskConfigUpdateError::Library(error) => error.into_api_error(&headers),
                ScheduledTaskConfigUpdateError::Plugin(error) => {
                    ApiError::from(plugin_error(&headers, error))
                }
            }
        })?;
    let target_id = format!("{target_owner}:{task_type}");
    record_audit_event_for_actor(
        &state,
        &actor,
        "SCHEDULE_UPDATED",
        Some("scheduled_task"),
        Some(&target_id),
        "{}",
    )
    .await;
    Ok(Json(json!({ "scheduledTask": scheduled_task_json(&task) })))
}

pub(crate) fn scheduled_task_json(task: &crate::storage::StoredScheduledTaskConfig) -> Value {
    let resource_limit =
        serde_json::from_str::<Value>(&task.resource_limit_json).unwrap_or_else(|_| json!({}));
    let owner_name = task
        .library_name
        .clone()
        .or_else(|| (task.owner_type == "GLOBAL").then(|| "全局".to_owned()));
    json!({
        "id": format!("{}:{}:{}", task.owner_type, task.owner_id, task.task_type),
        "ownerType": task.owner_type,
        "ownerId": task.owner_id,
        "ownerName": owner_name,
        "taskType": task.task_type,
        "name": task.task_name,
        "description": task.task_description,
        "sourceType": task.source_type,
        "pluginId": task.plugin_id,
        "schedule": task.cron_or_interval,
        "isEnabled": task.is_enabled,
        "resourceLimit": resource_limit,
        "createdAt": task.created_at,
        "updatedAt": task.updated_at,
    })
}

pub(crate) fn scheduled_task_plan_json(plan: &crate::storage::StoredScheduledTaskPlan) -> Value {
    let resource_limit =
        serde_json::from_str::<Value>(&plan.resource_limit_json).unwrap_or_else(|_| json!({}));
    json!({
        "id": plan.id,
        "taskType": plan.task_type,
        "name": plan.plan_name,
        "taskName": plan.task_name,
        "description": plan.task_description,
        "sourceType": plan.source_type,
        "pluginId": plan.plugin_id,
        "schedule": plan.cron_or_interval,
        "isEnabled": plan.is_enabled,
        "resourceLimit": resource_limit,
        "scopeType": plan.scope_type,
        "isDefault": plan.is_default,
        "libraries": plan.libraries.iter().map(|library| json!({
            "id": library.id,
            "name": library.name,
        })).collect::<Vec<_>>(),
        "libraryCount": plan.libraries.len(),
        "createdAt": plan.created_at,
        "updatedAt": plan.updated_at,
    })
}
