use super::*;
use crate::application::metadata::NfoError;
use crate::application::scraper::ScraperFailureCause;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/metadata/pending",
            get(admin_list_pending_metadata),
        )
        .route(
            "/api/v1/admin/metadata/reidentify",
            get(admin_list_metadata_reidentify).post(admin_start_metadata_reidentify),
        )
        .route(
            "/api/v1/admin/metadata/confirm",
            post(admin_confirm_metadata),
        )
        .route("/api/v1/admin/items/merge", post(admin_merge_items))
        .route(
            "/api/v1/admin/metadata/reidentify/{job_id}",
            get(admin_get_metadata_reidentify).post(admin_retry_metadata_reidentify),
        )
        .route(
            "/api/v1/admin/metadata/reidentify/{job_id}/cancel",
            post(admin_cancel_metadata_reidentify),
        )
        .route(
            "/api/v1/admin/items/{item_id}/identify/candidates",
            get(admin_list_item_candidates).post(admin_search_item_candidates),
        )
        .route(
            "/api/v1/admin/items/{item_id}/identify/candidates/{candidate_id}/select",
            post(admin_select_candidate),
        )
        .route(
            "/api/v1/admin/items/{item_id}/images",
            get(admin_list_item_images),
        )
        .route(
            "/api/v1/admin/items/{item_id}/images/{image_type}",
            put(admin_upload_item_image)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::application::images::MAX_MANUAL_ITEM_IMAGE_BYTES as usize,
                ))
                .delete(admin_delete_item_image),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/refresh-local-metadata",
            post(admin_refresh_library_local_metadata),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/reidentify",
            post(admin_start_library_reidentify),
        )
        .route(
            "/api/v1/admin/libraries/{library_id}/metadata/refresh",
            post(admin_start_library_metadata_refresh),
        )
        .route(
            "/api/v1/admin/items/{item_id}/metadata/refresh",
            post(admin_start_item_metadata_refresh),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MetadataCandidateQuery {
    pub(crate) page: Option<i64>,
    pub(crate) page_size: Option<i64>,
    #[serde(alias = "q")]
    pub(crate) search: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MetadataCandidateSearchRequest {
    #[serde(default)]
    pub(crate) query: Option<String>,
    pub(crate) year: Option<i32>,
    #[serde(default)]
    pub(crate) provider_ids: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemImageSearchRequest {
    pub(crate) image_type: String,
    pub(crate) language: Option<String>,
    pub(crate) source: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemImageSelectRequest {
    pub(crate) image_type: String,
    pub(crate) url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MetadataReidentifyRequest {
    #[serde(default)]
    pub(crate) item_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MetadataBatchConfirmationRequest {
    pub(crate) item_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemMergeRequest {
    pub(crate) item_ids: Vec<String>,
    pub(crate) primary_item_id: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MetadataReidentifyListQuery {
    pub(crate) page: Option<i64>,
    pub(crate) page_size: Option<i64>,
    pub(crate) status: Option<String>,
    /// Opt-in for the `job_items ⋈ metadata_candidates` pending aggregation (S6). Accepts
    /// `?includePending=1`, `true`, `yes` or `on`; every other value keeps the list cheap.
    pub(crate) include_pending: Option<String>,
}

fn query_flag(value: Option<&str>) -> bool {
    matches!(
        value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum MetadataRefreshRequestMode {
    FillMissing,
    FullRefresh,
}

#[derive(Deserialize)]
pub(crate) struct MetadataRefreshRequest {
    pub(crate) mode: MetadataRefreshRequestMode,
}

impl MetadataRefreshRequestMode {
    pub(super) const fn application_mode(
        &self,
    ) -> crate::application::reidentify::MetadataRefreshMode {
        match self {
            Self::FillMissing => crate::application::reidentify::MetadataRefreshMode::FillMissing,
            Self::FullRefresh => crate::application::reidentify::MetadataRefreshMode::FullRefresh,
        }
    }

    pub(super) const fn as_str(&self) -> &'static str {
        match self {
            Self::FillMissing => "FILL_MISSING",
            Self::FullRefresh => "FULL_REFRESH",
        }
    }
}

fn metadata_dispatch_unavailable(
    headers: &HeaderMap,
    job_id: &str,
    error: crate::application::reidentify::MetadataDispatchError,
) -> Response {
    tracing::warn!(job_id, %error, "administrator metadata job could not be dispatched");
    api_error(
        headers,
        StatusCode::SERVICE_UNAVAILABLE,
        lux::ApiErrorCode::DatabaseUnavailable,
        "元数据任务队列暂不可用，请稍后重试",
    )
    .into_response()
}

pub(crate) async fn admin_refresh_library_local_metadata(
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<RefreshLocalMetadataRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(library_id) = library_id.parse::<crate::domain::ids::LibraryId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体库 ID 无效",
        )
        .into_response();
    };
    let scan_jobs = state.scan_jobs();
    let accepted = match scan_jobs
        .start_local_metadata_refresh(library_id, request.root_id.as_deref(), &request.paths)
        .await
    {
        Ok(accepted) => accepted,
        Err(ScanJobError::LibraryNotFound) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "媒体库不存在",
            )
            .into_response();
        }
        Err(
            ScanJobError::NoChanges
            | ScanJobError::Scanner(
                ScannerError::InvalidRootId(_) | ScannerError::InvalidRelativePath(_),
            ),
        ) => {
            return api_error(
                &headers,
                StatusCode::UNPROCESSABLE_ENTITY,
                lux::ApiErrorCode::InvalidRequest,
                "目录列表为空，或根目录 / 相对路径无效",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    record_audit_event(
        &state,
        &headers,
        "LOCAL_METADATA_REFRESH_STARTED",
        Some("library"),
        Some(&library_id.to_string()),
        "{}",
    )
    .await;
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "scope": "LOCAL_METADATA",
            "directories": accepted.directories,
            "entries": accepted.entries,
        })),
    )
        .into_response()
}

pub(crate) async fn admin_start_library_reidentify(
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(library_id) = library_id.parse::<crate::domain::ids::LibraryId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体库 ID 无效",
        )
        .into_response();
    };
    let reidentify = state.metadata_reidentify().clone();
    let job = match reidentify
        .create_library_refresh_job(
            &library_id.to_string(),
            crate::application::reidentify::MetadataRefreshMode::FillMissing,
        )
        .await
    {
        Ok(job) => job,
        Err(error) => return metadata_reidentify_error(&headers, error),
    };
    if let Err(error) = reidentify.dispatch_job(&job).await {
        return metadata_dispatch_unavailable(&headers, &job.id, error);
    }
    record_audit_event(
        &state,
        &headers,
        "METADATA_REIDENTIFY_STARTED",
        Some("library"),
        Some(&library_id.to_string()),
        &format!(
            r#"{{"itemCount":{},"jobId":"{}"}}"#,
            job.total_count, job.id
        ),
    )
    .await;
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "totalCount": job.total_count,
            "job": metadata_reidentify_job_json(&job),
        })),
    )
        .into_response()
}

pub(crate) async fn admin_start_library_metadata_refresh(
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<MetadataRefreshRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(library_id) = library_id.parse::<crate::domain::ids::LibraryId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体库 ID 无效",
        )
        .into_response();
    };
    let reidentify = state.metadata_reidentify().clone();
    let mode = request.mode.application_mode();
    let job = match reidentify
        .create_library_refresh_job(&library_id.to_string(), mode)
        .await
    {
        Ok(job) => job,
        Err(error) => return metadata_reidentify_error(&headers, error),
    };
    if let Err(error) = reidentify.dispatch_job(&job).await {
        return metadata_dispatch_unavailable(&headers, &job.id, error);
    }
    record_audit_event(
        &state,
        &headers,
        "METADATA_REFRESH_STARTED",
        Some("library"),
        Some(&library_id.to_string()),
        &format!(
            r#"{{"itemCount":{},"jobId":"{}","mode":"{}"}}"#,
            job.total_count,
            job.id,
            request.mode.as_str()
        ),
    )
    .await;
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "totalCount": job.total_count,
            "mode": request.mode.as_str(),
            "job": metadata_reidentify_job_json(&job),
        })),
    )
        .into_response()
}

pub(crate) async fn admin_list_pending_metadata(
    headers: HeaderMap,
    Query(query): Query<MetadataCandidateQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let (offset, limit) = match metadata_page_params(&query) {
        Ok(params) => params,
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
    let candidates = state.metadata_candidates();
    match candidates.list_pending(offset, limit).await {
        Ok(page) => Json(metadata_candidate_page_json(&page)).into_response(),
        Err(error) => metadata_candidate_error(&headers, error),
    }
}

pub(crate) async fn admin_list_metadata_reidentify(
    headers: HeaderMap,
    Query(query): Query<MetadataReidentifyListQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let (offset, limit) = match page_params(query.page, query.page_size) {
        Ok(params) => params,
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
    let status = query.status.as_deref().map(str::to_ascii_uppercase);
    if status.as_deref().is_some_and(|value| {
        !matches!(
            value,
            "QUEUED"
                | "RUNNING"
                | "COMPLETED"
                | "COMPLETED_WITH_ISSUES"
                | "DEFERRED"
                | "CANCELLED"
                | "FAILED"
        )
    }) {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "元数据任务状态无效",
        )
        .into_response();
    }
    let include_pending = query_flag(query.include_pending.as_deref());
    match state
        .metadata_reidentify()
        .list_jobs(status.as_deref(), offset, limit, include_pending)
        .await
    {
        Ok(jobs) => Json(json!({
            "jobs": jobs.iter().map(metadata_reidentify_job_summary_json).collect::<Vec<_>>(),
            "page": offset / limit + 1,
            "pageSize": limit,
        }))
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(crate) async fn admin_start_metadata_reidentify(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<MetadataReidentifyRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if request
        .item_ids
        .iter()
        .any(|item_id| item_id.parse::<crate::domain::ids::ItemId>().is_err())
    {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    let reidentify = state.metadata_reidentify();
    let job = match reidentify.create_job(request.item_ids).await {
        Ok(job) => job,
        Err(error) => return metadata_reidentify_error(&headers, error),
    };
    if let Err(error) = reidentify.dispatch_job(&job).await {
        return metadata_dispatch_unavailable(&headers, &job.id, error);
    }
    record_audit_event(
        &state,
        &headers,
        "METADATA_REIDENTIFY_STARTED",
        Some("metadata_reidentify_job"),
        Some(&job.id),
        "{}",
    )
    .await;
    (
        StatusCode::ACCEPTED,
        Json(json!({ "job": metadata_reidentify_job_json(&job) })),
    )
        .into_response()
}

pub(crate) async fn admin_confirm_metadata(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<MetadataBatchConfirmationRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if request.item_ids.is_empty() || request.item_ids.len() > 100 {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "批量确认条目数量必须在 1 到 100 之间",
        )
        .into_response();
    }
    let requested_item_count = request.item_ids.len();
    let item_ids: Vec<String> = request
        .item_ids
        .into_iter()
        .filter(|item_id| item_id.parse::<crate::domain::ids::ItemId>().is_ok())
        .collect();
    if item_ids.len() != item_ids.iter().collect::<HashSet<_>>().len() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "批量确认条目不能重复",
        )
        .into_response();
    }
    if item_ids.len() != requested_item_count {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    let Some(selection) = state.metadata_selection() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "元数据写回服务尚未就绪",
        )
        .into_response();
    };
    let mut confirmed_count = 0_usize;
    let mut failed_item_ids = Vec::new();
    let mut single_error = None;
    for item_id in &item_ids {
        match selection.confirm_best_pending(item_id).await {
            Ok(_) => confirmed_count += 1,
            Err(error) => {
                let is_writeback_error = matches!(
                    &error,
                    MetadataSelectionError::Nfo(_)
                        | MetadataSelectionError::Image(_)
                        | MetadataSelectionError::People(_)
                        | MetadataSelectionError::Storage(_)
                );
                if item_ids.len() == 1 && is_writeback_error {
                    single_error = Some((item_id.clone(), error));
                } else {
                    log_metadata_selection_failure(&headers, item_id, &error);
                }
                failed_item_ids.push(item_id.clone());
            }
        }
    }
    record_audit_event(
        &state,
        &headers,
        "METADATA_BATCH_CONFIRMED",
        Some("metadata_items"),
        None,
        &json!({
            "requestedCount": item_ids.len(),
            "confirmedCount": confirmed_count,
            "failedCount": failed_item_ids.len(),
        })
        .to_string(),
    )
    .await;
    if let Some((item_id, error)) = single_error {
        return metadata_selection_error(&headers, &item_id, error);
    }
    Json(json!({
        "confirmedCount": confirmed_count,
        "failedCount": failed_item_ids.len(),
        "failedItemIds": failed_item_ids,
    }))
    .into_response()
}

pub(crate) async fn admin_merge_items(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<ItemMergeRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if !(2..=100).contains(&request.item_ids.len()) {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "合并条目数量必须在 2 到 100 之间",
        )
        .into_response();
    }
    if request
        .item_ids
        .iter()
        .any(|item_id| item_id.parse::<crate::domain::ids::ItemId>().is_err())
        || request
            .primary_item_id
            .parse::<crate::domain::ids::ItemId>()
            .is_err()
    {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    if request.item_ids.iter().collect::<HashSet<_>>().len() != request.item_ids.len() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "待合并条目不能重复",
        )
        .into_response();
    }
    let service = state.item_merge();
    let result = match crate::application::admin_media_mutations::merge_media_items(
        service,
        Some(state.home()),
        Some(state.catalog()),
        &request.primary_item_id,
        &request.item_ids,
    )
    .await
    {
        Ok(result) => result,
        Err(StorageError::Conflict(message)) => {
            return api_error(
                &headers,
                StatusCode::CONFLICT,
                lux::ApiErrorCode::InvalidRequest,
                &message,
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    record_audit_event(
        &state,
        &headers,
        "MEDIA_ITEMS_MERGED",
        Some("media_items"),
        Some(&result.primary_item_id),
        &json!({
            "libraryId": result.library_id,
            "itemType": result.item_type,
            "mergedItemIds": result.merged_item_ids,
        })
        .to_string(),
    )
    .await;
    Json(json!({
        "primaryItemId": result.primary_item_id,
        "mergedItemIds": result.merged_item_ids,
    }))
    .into_response()
}

pub(crate) async fn admin_get_metadata_reidentify(
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    let reidentify = state.metadata_reidentify();
    match reidentify.get_job(&job_id).await {
        Ok(job) => Json(json!({ "job": metadata_reidentify_job_json(&job) })).into_response(),
        Err(error) => metadata_reidentify_error(&headers, error),
    }
}

pub(crate) async fn admin_retry_metadata_reidentify(
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let reidentify = state.metadata_reidentify();
    let job = match reidentify.retry_job(&job_id).await {
        Ok(job) => job,
        Err(error) => return metadata_reidentify_error(&headers, error),
    };
    if let Err(error) = reidentify.dispatch_job(&job).await {
        return metadata_dispatch_unavailable(&headers, &job.id, error);
    }
    record_audit_event(
        &state,
        &headers,
        "METADATA_REIDENTIFY_RETRIED",
        Some("metadata_reidentify_job"),
        Some(&job.id),
        "{}",
    )
    .await;
    (
        StatusCode::ACCEPTED,
        Json(json!({ "job": metadata_reidentify_job_json(&job) })),
    )
        .into_response()
}

pub(crate) async fn admin_cancel_metadata_reidentify(
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let reidentify = state.metadata_reidentify();
    let previous = reidentify.get_job(&job_id).await.ok();
    let cancel_metadata = json!({
        "libraryId": previous.as_ref().and_then(|job| job.library_id.clone()),
        "previousStatus": previous.as_ref().map(|job| job.status.clone()),
    })
    .to_string();
    match reidentify.cancel(&job_id).await {
        Ok(()) => {
            record_audit_event(
                &state,
                &headers,
                "METADATA_REIDENTIFY_CANCELLED",
                Some("metadata_reidentify_job"),
                Some(&job_id),
                &cancel_metadata,
            )
            .await;
            StatusCode::ACCEPTED.into_response()
        }
        Err(error) => metadata_reidentify_error(&headers, error),
    }
}

pub(crate) async fn admin_list_item_candidates(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<MetadataCandidateQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    let (offset, limit) = match metadata_page_params(&query) {
        Ok(params) => params,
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
    let candidates = state.metadata_candidates();
    match candidates
        .list_for_item(&item_id, query.search.as_deref(), offset, limit)
        .await
    {
        Ok(page) => Json(metadata_candidate_page_json(&page)).into_response(),
        Err(error) => metadata_candidate_error(&headers, error),
    }
}

pub(crate) async fn admin_search_item_candidates(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<MetadataCandidateSearchRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    let metadata_reidentify = state.metadata_reidentify();
    let provider_ids = (!request.provider_ids.is_empty()).then_some(&request.provider_ids);
    match metadata_reidentify
        .search_item_candidates_with_provider_ids(
            &item_id,
            request.query.as_deref(),
            request.year,
            provider_ids,
        )
        .await
    {
        Ok(page) => {
            record_audit_event(
                &state,
                &headers,
                "METADATA_SEARCHED",
                Some("item"),
                Some(&item_id),
                "{}",
            )
            .await;
            Json(metadata_candidate_page_json(&page)).into_response()
        }
        Err(error) => metadata_candidate_error(&headers, error),
    }
}

pub(crate) async fn admin_list_item_images(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, false).await {
        return *response;
    }
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    match state
        .catalog()
        .list_admin_item_images(state.image_writes(), &item_id)
        .await
    {
        Ok(images) => Json(json!({
            "images": images.iter().map(|image| json!({
                "id": image.id,
                "itemId": image.item_id,
                "imageType": image.image_type,
                "imageIndex": image.image_index,
                "fileSize": image.file_size,
                "contentTag": image.content_tag,
                "source": image.source,
            })).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(crate::application::admin_media_mutations::AdminItemImageListError::Unavailable) => {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(crate::application::admin_media_mutations::AdminItemImageListError::ItemNotFound) => {
            api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "媒体条目不存在",
            )
            .into_response()
        }
        Err(crate::application::admin_media_mutations::AdminItemImageListError::Image(error)) => {
            image_write_error(&headers, error)
        }
    }
}

pub(crate) async fn admin_upload_item_image(
    headers: HeaderMap,
    Path((item_id, image_type)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let images = require_service!(state.image_writes);
    let report = match images
        .upload_item_image(&item_id, &image_type, content_type, &body)
        .await
    {
        Ok(report) => report,
        Err(error) => return image_write_error(&headers, error),
    };
    let image = match images.list_item_images(&item_id).await {
        Ok(images) => images.into_iter().find(|image| image.id == report.id),
        Err(error) => return image_write_error(&headers, error),
    };
    let Some(image) = image else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    record_audit_event(
        &state,
        &headers,
        "IMAGE_UPLOADED",
        Some("item_image"),
        Some(&image.id),
        &json!({ "itemId": item_id, "imageType": image.image_type }).to_string(),
    )
    .await;
    Json(json!({ "image": item_image_json(&item_id, &image) })).into_response()
}

pub(crate) async fn admin_delete_item_image(
    headers: HeaderMap,
    Path((item_id, image_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if item_id.parse::<crate::domain::ids::ItemId>().is_err()
        || image_id.parse::<uuid::Uuid>().is_err()
    {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "图片或媒体条目 ID 无效",
        )
        .into_response();
    }
    let images = require_service!(state.image_writes);
    match images.delete_item_image(&item_id, &image_id).await {
        Ok(()) => {
            record_audit_event(
                &state,
                &headers,
                "IMAGE_DELETED",
                Some("item_image"),
                Some(&image_id),
                "{}",
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => image_write_error(&headers, error),
    }
}

#[derive(Deserialize)]
pub(crate) struct MetadataSelectionRequest {
    pub(crate) mode: MetadataSelectionMode,
}

pub(crate) async fn admin_select_candidate(
    headers: HeaderMap,
    Path((item_id, candidate_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
    Json(request): Json<MetadataSelectionRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    let Some(selection) = state.metadata_selection() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "元数据写回服务尚未就绪",
        )
        .into_response();
    };
    match crate::application::admin_metadata::select_metadata_candidate(
        selection,
        Some(state.metadata_reidentify()),
        &item_id,
        &candidate_id,
        request.mode,
    )
    .await
    {
        Ok(report) => {
            record_audit_event(
                &state,
                &headers,
                "METADATA_SELECTED",
                Some("item"),
                Some(&report.item_id),
                "{}",
            )
            .await;
            Json(json!({
                "itemId": report.item_id,
                "candidateId": report.candidate_id,
                "mode": report.mode.as_str(),
                "status": report.status,
                "imageTypes": report.image_types,
                "actorCount": report.actor_count,
            }))
            .into_response()
        }
        Err(error) => metadata_selection_error(&headers, &item_id, error),
    }
}

fn selection_error_diagnostic(
    error: &MetadataSelectionError,
) -> (&'static str, Option<String>, Option<String>) {
    let path = |path: &std::path::Path| Some(path.to_string_lossy().into_owned());
    let io_kind = |error: &std::io::Error| Some(format!("{:?}", error.kind()));
    match error {
        MetadataSelectionError::ItemNotFound => ("ITEM_NOT_FOUND", None, None),
        MetadataSelectionError::CandidateNotFound => ("CANDIDATE_NOT_FOUND", None, None),
        MetadataSelectionError::CandidateNotPending(_) => ("CANDIDATE_NOT_PENDING", None, None),
        MetadataSelectionError::InvalidCandidate(_) => ("INVALID_CANDIDATE", None, None),
        MetadataSelectionError::Nfo(NfoWriteError::Nfo(NfoError::TooLarge)) => {
            ("NFO_TOO_LARGE", None, None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::TooLarge(target)) => {
            ("NFO_TOO_LARGE", path(target), None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::Nfo(NfoError::TooManyEvents)) => {
            ("NFO_TOO_MANY_EVENTS", None, None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::Nfo(NfoError::FieldTooLarge)) => {
            ("NFO_FIELD_TOO_LARGE", None, None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::Nfo(NfoError::DocTypeNotAllowed)) => {
            ("NFO_DOCTYPE_NOT_ALLOWED", None, None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::Nfo(
            NfoError::Unbalanced | NfoError::Xml(_),
        ))
        | MetadataSelectionError::Nfo(NfoWriteError::InvalidXml(_)) => {
            ("NFO_INVALID_XML", None, None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::Nfo(NfoError::Io(error))) => {
            ("NFO_READ_IO", None, io_kind(error))
        }
        MetadataSelectionError::Nfo(NfoWriteError::Io {
            path: target,
            source,
        }) => ("NFO_IO", path(target), io_kind(source)),
        MetadataSelectionError::Nfo(NfoWriteError::PathOutsideRoot(target)) => {
            ("NFO_PATH_OUTSIDE_ROOT", path(target), None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::SymlinkTarget(target)) => {
            ("NFO_SYMLINK_TARGET", path(target), None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::ConcurrentModification(target)) => {
            ("NFO_CONCURRENT_MODIFICATION", path(target), None)
        }
        MetadataSelectionError::Nfo(NfoWriteError::Storage(_)) => ("NFO_STORAGE", None, None),
        MetadataSelectionError::Nfo(_) => ("NFO_WRITE", None, None),
        MetadataSelectionError::Image(ImageWriteError::Io {
            path: target,
            source,
        }) => ("IMAGE_IO", path(target), io_kind(source)),
        MetadataSelectionError::Image(ImageWriteError::PathOutsideRoot(target)) => {
            ("IMAGE_PATH_OUTSIDE_ROOT", path(target), None)
        }
        MetadataSelectionError::Image(ImageWriteError::SymlinkTarget(target)) => {
            ("IMAGE_SYMLINK_TARGET", path(target), None)
        }
        MetadataSelectionError::Image(ImageWriteError::ConcurrentModification(target)) => {
            ("IMAGE_CONCURRENT_MODIFICATION", path(target), None)
        }
        MetadataSelectionError::Image(ImageWriteError::Storage(_)) => ("IMAGE_STORAGE", None, None),
        MetadataSelectionError::Image(_) => ("IMAGE_WRITE", None, None),
        MetadataSelectionError::People(PeopleError::Io {
            path: target,
            source,
        }) => ("PEOPLE_IO", path(target), io_kind(source)),
        MetadataSelectionError::People(PeopleError::Symlink(target)) => {
            ("PEOPLE_SYMLINK", path(target), None)
        }
        MetadataSelectionError::People(PeopleError::Storage(_)) => ("PEOPLE_STORAGE", None, None),
        MetadataSelectionError::People(_) => ("PEOPLE_WRITE", None, None),
        MetadataSelectionError::Storage(_) => ("STORAGE", None, None),
    }
}

fn log_metadata_selection_failure(
    headers: &HeaderMap,
    item_id: &str,
    error: &MetadataSelectionError,
) {
    if !matches!(
        error,
        MetadataSelectionError::Nfo(_)
            | MetadataSelectionError::Image(_)
            | MetadataSelectionError::People(_)
            | MetadataSelectionError::Storage(_)
    ) {
        return;
    }
    let (error_kind, path, io_kind) = selection_error_diagnostic(error);
    tracing::error!(
        event = "metadata_selection_write_failed",
        request_id = header_str(headers, "x-request-id").unwrap_or("unknown"),
        item_id,
        error_kind,
        path = path.as_deref().unwrap_or(""),
        io_kind = io_kind.as_deref().unwrap_or(""),
        "metadata selection write-back failed"
    );
}

pub(crate) fn metadata_selection_error(
    headers: &HeaderMap,
    item_id: &str,
    error: MetadataSelectionError,
) -> Response {
    log_metadata_selection_failure(headers, item_id, &error);
    match error {
        MetadataSelectionError::ItemNotFound | MetadataSelectionError::CandidateNotFound => {
            api_error(
                headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "媒体条目或候选不存在",
            )
            .into_response()
        }
        MetadataSelectionError::CandidateNotPending(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "候选已处理，不能重复选择",
        )
        .into_response(),
        MetadataSelectionError::InvalidCandidate(_) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "候选数据无效",
        )
        .into_response(),
        MetadataSelectionError::Nfo(error) => metadata_write_error(headers, error),
        MetadataSelectionError::Image(error) => image_write_error(headers, error),
        MetadataSelectionError::People(error) => match error {
            PeopleError::InvalidComponent(_)
            | PeopleError::MetadataPath(_)
            | PeopleError::Serialization(_) => api_error(
                headers,
                StatusCode::UNPROCESSABLE_ENTITY,
                lux::ApiErrorCode::InvalidRequest,
                "演职员元数据无效，请检查配置目录后再试",
            )
            .into_response(),
            PeopleError::Symlink(_) => api_error(
                headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::PermissionDenied,
                "演职员元数据路径不安全，请检查配置目录后再试",
            )
            .into_response(),
            PeopleError::Storage(_) => api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "元数据保存暂时不可用，可重试",
            )
            .into_response(),
            _ => api_error(
                headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                lux::ApiErrorCode::Internal,
                "元数据写回失败，可重试",
            )
            .into_response(),
        },
        MetadataSelectionError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "元数据保存暂时不可用，可重试",
        )
        .into_response(),
    }
}

pub(crate) fn image_write_error(headers: &HeaderMap, error: ImageWriteError) -> Response {
    match error {
        ImageWriteError::ItemNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目或图片不存在",
        )
        .into_response(),
        ImageWriteError::PathOutsideRoot(_) | ImageWriteError::SymlinkTarget(_) => api_error(
            headers,
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::PermissionDenied,
            "图片路径不在媒体根目录内",
        )
        .into_response(),
        ImageWriteError::Storage(_) | ImageWriteError::Io { .. } => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "图片操作暂时失败",
        )
        .into_response(),
        ImageWriteError::ConcurrentModification(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "图片在写入时发生变化，请重试",
        )
        .into_response(),
        ImageWriteError::AttemptInProgress => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::Internal,
            "该图片正在下载，请稍后重试",
        )
        .into_response(),
        ImageWriteError::TooLarge { .. } => api_error(
            headers,
            StatusCode::PAYLOAD_TOO_LARGE,
            lux::ApiErrorCode::InvalidRequest,
            "图片不能超过 5 MiB",
        )
        .into_response(),
        _ => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "图片请求无效",
        )
        .into_response(),
    }
}

pub(crate) fn item_image_json(
    item_id: &str,
    image: &crate::storage::StoredItemImage,
) -> super::super::media::ItemImage {
    let image_type = image.image_type.to_ascii_lowercase();
    let index = if image.image_index > 0 {
        format!("/{}", image.image_index)
    } else {
        String::new()
    };
    super::super::media::ItemImage {
        content_tag: image.content_tag.clone(),
        file_size: image.file_size,
        id: image.id.clone(),
        image_index: image.image_index,
        image_type: image.image_type.clone(),
        item_id: item_id.to_owned(),
        language: None,
        source: image.source.clone(),
        url: format!(
            "/api/v1/items/{}/images/{}{}",
            encode_path_segment(item_id),
            image_type,
            index
        ),
    }
}

pub(crate) fn image_candidate_json(
    image: &crate::application::images::ImageCandidate,
) -> super::super::media::ImageSearchResult {
    super::super::media::ImageSearchResult {
        height: image.height,
        id: image.id.clone(),
        image_index: image.image_index,
        image_type: image.image_type.clone(),
        language: image.language.clone(),
        source: image.source.clone(),
        url: image.url.clone(),
        width: image.width,
    }
}

pub(crate) fn encode_path_segment(value: &str) -> String {
    value
        .bytes()
        .flat_map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                vec![char::from(byte)]
            } else {
                format!("%{byte:02X}").chars().collect()
            }
        })
        .collect()
}

pub(crate) fn image_candidate_error(headers: &HeaderMap, error: ImageCandidateError) -> Response {
    match error {
        ImageCandidateError::ItemNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目不存在",
        )
        .into_response(),
        ImageCandidateError::ItemNotIdentified => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目尚未完成元数据匹配，暂时无法搜索图片",
        )
        .into_response(),
        ImageCandidateError::ItemNotScrapable => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "该条目类型没有在线图片：家庭视频和其他本地条目不支持在线图片搜索",
        )
        .into_response(),
        ImageCandidateError::InvalidItem
        | ImageCandidateError::InvalidImageType(_)
        | ImageCandidateError::InvalidLanguage
        | ImageCandidateError::InvalidSource => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "图片搜索请求无效",
        )
        .into_response(),
        // Image search talks to the same scraper layer as metadata search, so it reports the same
        // concrete cause instead of one generic "scraper unavailable" line.
        ImageCandidateError::Scraper(error) => scraper_failure_response(
            headers,
            ScraperFailureCause::from_error(&error),
            None,
            1,
            ScraperRequestKind::ImageSearch,
        ),
        ImageCandidateError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "图片搜索暂时不可用",
        )
        .into_response(),
    }
}

pub(crate) fn metadata_write_error(headers: &HeaderMap, error: NfoWriteError) -> Response {
    match error {
        NfoWriteError::ItemNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目不存在或没有本地媒体源",
        )
        .into_response(),
        NfoWriteError::InvalidMetadata(_) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "元数据请求无效",
        )
        .into_response(),
        NfoWriteError::PathOutsideRoot(_) | NfoWriteError::SymlinkTarget(_) => api_error(
            headers,
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::PermissionDenied,
            "元数据路径不在媒体根目录内",
        )
        .into_response(),
        NfoWriteError::Nfo(NfoError::TooLarge) | NfoWriteError::TooLarge(_) => api_error(
            headers,
            StatusCode::PAYLOAD_TOO_LARGE,
            lux::ApiErrorCode::InvalidRequest,
            "本地 NFO 文件过大，请先清理或改名后再试",
        )
        .into_response(),
        NfoWriteError::Nfo(NfoError::TooManyEvents | NfoError::FieldTooLarge) => api_error(
            headers,
            StatusCode::UNPROCESSABLE_ENTITY,
            lux::ApiErrorCode::InvalidRequest,
            "本地 NFO 内容超出解析限制，请修复或改名后再试",
        )
        .into_response(),
        NfoWriteError::Nfo(
            NfoError::DocTypeNotAllowed | NfoError::Unbalanced | NfoError::Xml(_),
        )
        | NfoWriteError::InvalidXml(_) => api_error(
            headers,
            StatusCode::UNPROCESSABLE_ENTITY,
            lux::ApiErrorCode::InvalidRequest,
            "本地 NFO 格式无效，请修复或改名后再试",
        )
        .into_response(),
        NfoWriteError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "元数据保存暂时不可用，可重试",
        )
        .into_response(),
        NfoWriteError::ConcurrentModification(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "本地 NFO 在写入时发生变化，请重试",
        )
        .into_response(),
        NfoWriteError::Nfo(NfoError::Io(_)) | NfoWriteError::Io { .. } => api_error(
            headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            lux::ApiErrorCode::Internal,
            "元数据写回失败，可重试",
        )
        .into_response(),
    }
}

pub(crate) fn metadata_candidate_page_json(page: &MetadataCandidatePage) -> Value {
    json!({
        "items": page.items.iter().map(|item| json!({
            "id": item.id,
            "itemId": item.item_id,
            "itemTitle": item.item_title,
            "provider": item.provider,
            "providerId": item.provider_id,
            "candidate": item.candidate,
            "score": item.score,
            "status": item.status,
            "expiresAt": item.expires_at,
            "fieldDiffs": item.field_diffs.iter().map(|diff| json!({
                "field": diff.field,
                "current": diff.current,
                "candidate": diff.candidate,
                "provenance": diff.provenance,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "total": page.total,
        "page": page.offset / page.limit + 1,
        "pageSize": page.limit,
    })
}

pub(crate) fn metadata_reidentify_job_json(
    job: &crate::application::reidentify::MetadataReidentifyJob,
) -> Value {
    json!({
        "id": job.id,
        "status": job.status,
        "mode": job.mode,
        "processedCount": job.processed_count,
        "totalCount": job.total_count,
        "error": job.error,
        "createdAt": job.created_at,
        "updatedAt": job.updated_at,
        "startedAt": job.started_at,
        "finishedAt": job.finished_at,
        "cancelRequested": job.cancel_requested,
        "libraryId": job.library_id,
        "jobScope": job.job_scope,
        "pendingCount": job.pending_count,
        "items": job.items.iter().map(|item| json!({
            "jobId": item.job_id,
            "itemId": item.item_id,
            "status": item.status,
            "candidateCount": item.candidate_count,
            "error": item.error,
            "updatedAt": item.updated_at,
        })).collect::<Vec<_>>(),
    })
}

/// Summary row of a metadata job.
///
/// `pendingCount` is `null` unless the list request opted into the pending aggregation with
/// `includePending=1`; job details always carry the number.
pub(crate) fn metadata_reidentify_job_summary_json(
    job: &crate::storage::StoredMetadataReidentifyJob,
) -> Value {
    json!({
        "id": job.id,
        "status": job.status,
        "mode": job.mode,
        "processedCount": job.processed_count,
        "totalCount": job.total_count,
        "error": job.error,
        "createdAt": job.created_at,
        "updatedAt": job.updated_at,
        "startedAt": job.started_at,
        "finishedAt": job.finished_at,
        "cancelRequested": job.cancel_requested,
        "libraryId": job.library_id,
        "jobScope": job.job_scope,
        "pendingCount": job.pending_count,
    })
}

pub(crate) fn metadata_reidentify_error(
    headers: &HeaderMap,
    error: MetadataReidentifyError,
) -> Response {
    match error {
        MetadataReidentifyError::InvalidItemCount
        | MetadataReidentifyError::InvalidRefreshMode
        | MetadataReidentifyError::InvalidSearch
        | MetadataReidentifyError::Candidate(MetadataCandidateError::InvalidSearch) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "批量元数据匹配请求无效",
        )
        .into_response(),
        MetadataReidentifyError::ItemNotFound(_)
        | MetadataReidentifyError::JobNotFound
        | MetadataReidentifyError::Candidate(MetadataCandidateError::ItemNotFound) => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目或元数据匹配任务不存在",
        )
        .into_response(),
        MetadataReidentifyError::JobNotRetryable => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "该批量元数据匹配任务当前不可重试",
        )
        .into_response(),
        MetadataReidentifyError::JobNotCancelable => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "该批量元数据匹配任务当前不可取消",
        )
        .into_response(),
        MetadataReidentifyError::LibraryJobAlreadyActive(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "已有整库元数据任务正在运行，请等待完成或先取消该任务",
        )
        .into_response(),
        MetadataReidentifyError::Candidate(MetadataCandidateError::InvalidCandidateJson(_)) => {
            api_error(
                headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                lux::ApiErrorCode::Internal,
                "候选数据损坏",
            )
            .into_response()
        }
        MetadataReidentifyError::Candidate(MetadataCandidateError::Scraper(_))
        | MetadataReidentifyError::Candidate(MetadataCandidateError::ScraperFailed(_))
        | MetadataReidentifyError::Candidate(MetadataCandidateError::ScraperNotConfigured)
        | MetadataReidentifyError::Candidate(MetadataCandidateError::VideoItemUnsupported)
        | MetadataReidentifyError::Scraper(_)
        | MetadataReidentifyError::Selection(_)
        | MetadataReidentifyError::SelectionUnavailable
        | MetadataReidentifyError::NoCandidate
        | MetadataReidentifyError::LowConfidence
        | MetadataReidentifyError::Candidate(MetadataCandidateError::Storage(_))
        | MetadataReidentifyError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "批量元数据匹配暂时不可用",
        )
        .into_response(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetadataCandidateFailureKind {
    ItemNotFound,
    InvalidSearch,
    InvalidCandidateJson,
    ScraperUnavailable,
    ScraperNotConfigured,
    StorageUnavailable,
}

impl MetadataCandidateFailureKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ItemNotFound => "ITEM_NOT_FOUND",
            Self::InvalidSearch => "INVALID_SEARCH",
            Self::InvalidCandidateJson => "INVALID_CANDIDATE_JSON",
            Self::ScraperUnavailable => "SCRAPER_UNAVAILABLE",
            Self::ScraperNotConfigured => "SCRAPER_NOT_CONFIGURED",
            Self::StorageUnavailable => "STORAGE_UNAVAILABLE",
        }
    }
}

pub(crate) fn metadata_candidate_failure_kind(
    error: &MetadataCandidateError,
) -> MetadataCandidateFailureKind {
    match error {
        MetadataCandidateError::ItemNotFound => MetadataCandidateFailureKind::ItemNotFound,
        MetadataCandidateError::InvalidSearch => MetadataCandidateFailureKind::InvalidSearch,
        MetadataCandidateError::InvalidCandidateJson(_) => {
            MetadataCandidateFailureKind::InvalidCandidateJson
        }
        MetadataCandidateError::Scraper(_) | MetadataCandidateError::ScraperFailed(_) => {
            MetadataCandidateFailureKind::ScraperUnavailable
        }
        MetadataCandidateError::ScraperNotConfigured
        | MetadataCandidateError::VideoItemUnsupported => {
            MetadataCandidateFailureKind::ScraperNotConfigured
        }
        MetadataCandidateError::Storage(_) => MetadataCandidateFailureKind::StorageUnavailable,
    }
}

/// Shown when the item has no online metadata source: no library scraper, or the host's
/// unconfigured placeholder.
const NO_SCRAPER_CONFIGURED_MESSAGE: &str =
    "该媒体库还没有可用的元数据刮削器，请先在「插件库」安装并启用刮削器，再在媒体库设置里选择它";

/// The stable reason code and scraper id of a failed candidate search.
///
/// The code is host-owned (never a plugin message), so it is safe in a log line; the id names the
/// plugin the administrator has to look at.
struct MetadataCandidateFailureDetail<'a> {
    reason: &'static str,
    scraper_id: &'a str,
}

fn metadata_candidate_failure_detail(
    error: &MetadataCandidateError,
) -> MetadataCandidateFailureDetail<'_> {
    match error {
        MetadataCandidateError::Scraper(error) => MetadataCandidateFailureDetail {
            reason: ScraperFailureCause::from_error(error).as_str(),
            scraper_id: "",
        },
        MetadataCandidateError::ScraperFailed(failures) => {
            let first = failures.first();
            MetadataCandidateFailureDetail {
                reason: first.map_or("SCRAPER_UNAVAILABLE", |failure| failure.cause.as_str()),
                scraper_id: first.map_or("", |failure| failure.scraper_id.as_str()),
            }
        }
        MetadataCandidateError::ScraperNotConfigured => MetadataCandidateFailureDetail {
            reason: "NO_SCRAPER_CONFIGURED",
            scraper_id: "",
        },
        MetadataCandidateError::VideoItemUnsupported => MetadataCandidateFailureDetail {
            reason: "VIDEO_ITEM_UNSUPPORTED",
            scraper_id: "",
        },
        MetadataCandidateError::Storage(_) => MetadataCandidateFailureDetail {
            reason: "STORAGE_ERROR",
            scraper_id: "",
        },
        MetadataCandidateError::ItemNotFound
        | MetadataCandidateError::InvalidSearch
        | MetadataCandidateError::InvalidCandidateJson(_) => MetadataCandidateFailureDetail {
            reason: "",
            scraper_id: "",
        },
    }
}

pub(crate) fn metadata_candidate_error(
    headers: &HeaderMap,
    error: MetadataCandidateError,
) -> Response {
    let failure_kind = metadata_candidate_failure_kind(&error);
    let failure = metadata_candidate_failure_detail(&error);
    let request_id = header_str(headers, "x-request-id").unwrap_or("unknown");
    tracing::warn!(
        event = "metadata_candidate_request_failed",
        error_kind = failure_kind.as_str(),
        failure_reason = failure.reason,
        scraper_id = failure.scraper_id,
        request_id = %request_id,
        "metadata candidate request failed"
    );

    match error {
        MetadataCandidateError::ItemNotFound => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目不存在",
        )
        .into_response(),
        MetadataCandidateError::InvalidSearch => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "候选搜索条件无效",
        )
        .into_response(),
        MetadataCandidateError::InvalidCandidateJson(_) => api_error(
            headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            lux::ApiErrorCode::Internal,
            "候选数据损坏",
        )
        .into_response(),
        MetadataCandidateError::Scraper(error) => scraper_failure_response(
            headers,
            ScraperFailureCause::from_error(&error),
            None,
            1,
            ScraperRequestKind::MetadataSearch,
        ),
        MetadataCandidateError::ScraperFailed(failures) => match failures.first() {
            Some(first) => scraper_failure_response(
                headers,
                first.cause,
                first.label.as_deref(),
                failures.len(),
                ScraperRequestKind::MetadataSearch,
            ),
            None => api_error(
                headers,
                StatusCode::CONFLICT,
                lux::ApiErrorCode::PluginUnavailable,
                NO_SCRAPER_CONFIGURED_MESSAGE,
            )
            .into_response(),
        },
        MetadataCandidateError::ScraperNotConfigured => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            NO_SCRAPER_CONFIGURED_MESSAGE,
        )
        .into_response(),
        MetadataCandidateError::VideoItemUnsupported => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "家庭视频条目不支持在线元数据匹配",
        )
        .into_response(),
        MetadataCandidateError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用",
        )
        .into_response(),
    }
}

/// Whether the failed scraper call was a metadata search or an image search.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ScraperRequestKind {
    MetadataSearch,
    ImageSearch,
}

impl ScraperRequestKind {
    fn unsupported_capability(self) -> &'static str {
        match self {
            Self::MetadataSearch => "不支持元数据搜索",
            Self::ImageSearch => "不支持图片搜索",
        }
    }
}

/// Maps one stable scraper failure cause to the status, error code and message an administrator
/// sees, naming the plugin when the host knows its display name.
fn scraper_failure_response(
    headers: &HeaderMap,
    cause: ScraperFailureCause,
    label: Option<&str>,
    failed_sources: usize,
    kind: ScraperRequestKind,
) -> Response {
    let source = scraper_source_label(label);
    let (status, code, message) = match cause {
        ScraperFailureCause::Storage => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用".to_owned(),
        ),
        ScraperFailureCause::PluginNotInstalled => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}未安装，请到「插件库」安装"),
        ),
        ScraperFailureCause::PluginDisabled => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}已停用或不可用，请到「插件库」检查"),
        ),
        ScraperFailureCause::PluginConfigInvalid => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}配置未完成，请补全插件配置"),
        ),
        ScraperFailureCause::PluginUnsupported | ScraperFailureCause::UnsupportedCapability => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}{}", kind.unsupported_capability()),
        ),
        ScraperFailureCause::UpstreamAuthFailed => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}上游鉴权失败，请在插件配置里检查 API Key"),
        ),
        ScraperFailureCause::UpstreamNotFound => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}没有找到匹配的条目或媒体类型"),
        ),
        ScraperFailureCause::PluginTimeout | ScraperFailureCause::UpstreamTimeout => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}请求超时，请稍后重试"),
        ),
        ScraperFailureCause::PluginExited => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}进程已退出，请稍后重试"),
        ),
        ScraperFailureCause::PluginStartFailed => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}启动失败，请检查插件文件是否可执行"),
        ),
        ScraperFailureCause::PluginProtocolFailed
        | ScraperFailureCause::InvalidResponse
        | ScraperFailureCause::UpstreamInvalidResponse => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}返回了无法解析的数据"),
        ),
        ScraperFailureCause::UpstreamUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}连不上上游，请检查网络或代理"),
        ),
        ScraperFailureCause::UpstreamRateLimited => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}被上游限流，请稍后重试"),
        ),
        ScraperFailureCause::PluginInternal => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}内部错误"),
        ),
        ScraperFailureCause::ProviderFailed => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}请求失败"),
        ),
        ScraperFailureCause::PluginInvalidRequest
        | ScraperFailureCause::PluginNotReady
        | ScraperFailureCause::PluginInvalidResponse
        | ScraperFailureCause::PluginAssetFailed
        | ScraperFailureCause::PluginConfigIoFailed
        | ScraperFailureCause::PluginStoreFailed
        | ScraperFailureCause::PluginReportedUnknown => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            format!("元数据刮削器{source}暂时不可用，请稍后重试"),
        ),
    };
    let message = if failed_sources > 1 {
        format!("{message}（共 {failed_sources} 个刮削器失败）")
    } else {
        message
    };
    api_error(headers, status, code, &message).into_response()
}

/// Renders a plugin display name for a message: trimmed, control characters removed, bounded.
fn scraper_source_label(label: Option<&str>) -> String {
    let Some(label) = label.map(str::trim).filter(|label| !label.is_empty()) else {
        return String::new();
    };
    let label = label
        .chars()
        .filter(|character| !character.is_control())
        .take(48)
        .collect::<String>();
    if label.is_empty() {
        String::new()
    } else {
        format!("「{label}」")
    }
}

pub(crate) async fn admin_start_item_metadata_refresh(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<MetadataRefreshRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let Ok(item_id) = item_id.parse::<crate::domain::ids::ItemId>() else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    };
    let reidentify = state.metadata_reidentify().clone();
    let mode = request.mode.application_mode();
    let job = match reidentify
        .create_item_refresh_job(&item_id.to_string(), mode)
        .await
    {
        Ok(job) => job,
        Err(error) => return metadata_reidentify_error(&headers, error),
    };
    if let Err(error) = reidentify.dispatch_job(&job).await {
        return metadata_dispatch_unavailable(&headers, &job.id, error);
    }
    record_audit_event(
        &state,
        &headers,
        "METADATA_REFRESH_STARTED",
        Some("item"),
        Some(&item_id.to_string()),
        &format!(
            r#"{{"jobId":"{}","mode":"{}"}}"#,
            job.id,
            request.mode.as_str()
        ),
    )
    .await;
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "totalCount": job.total_count,
            "mode": request.mode.as_str(),
            "job": metadata_reidentify_job_json(&job),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod selection_error_tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use super::*;

    async fn response_parts(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("error response body");
        let body = serde_json::from_slice(&bytes).expect("JSON error response");
        (status, body)
    }

    #[tokio::test]
    async fn permanent_nfo_errors_do_not_claim_that_a_retry_will_fix_them() {
        let cases = [
            (
                NfoWriteError::InvalidXml("private candidate text".to_owned()),
                StatusCode::UNPROCESSABLE_ENTITY,
                "本地 NFO 格式无效，请修复或改名后再试",
            ),
            (
                NfoWriteError::TooLarge(PathBuf::from("/media/movie.nfo")),
                StatusCode::PAYLOAD_TOO_LARGE,
                "本地 NFO 文件过大，请先清理或改名后再试",
            ),
            (
                NfoWriteError::PathOutsideRoot(PathBuf::from("/outside/movie.nfo")),
                StatusCode::FORBIDDEN,
                "元数据路径不在媒体根目录内",
            ),
            (
                NfoWriteError::SymlinkTarget(PathBuf::from("/media/movie.nfo")),
                StatusCode::FORBIDDEN,
                "元数据路径不在媒体根目录内",
            ),
            (
                NfoWriteError::Nfo(crate::application::metadata::NfoError::TooLarge),
                StatusCode::PAYLOAD_TOO_LARGE,
                "本地 NFO 文件过大，请先清理或改名后再试",
            ),
            (
                NfoWriteError::Nfo(crate::application::metadata::NfoError::Unbalanced),
                StatusCode::UNPROCESSABLE_ENTITY,
                "本地 NFO 格式无效，请修复或改名后再试",
            ),
        ];

        for (error, expected_status, expected_message) in cases {
            let (status, body) = response_parts(metadata_selection_error(
                &HeaderMap::new(),
                "item-1",
                MetadataSelectionError::Nfo(error),
            ))
            .await;
            assert_eq!(status, expected_status);
            assert_eq!(body["error"]["message"], expected_message);
        }
    }

    #[derive(Clone)]
    struct CapturedLogWriterFactory(Arc<Mutex<Vec<u8>>>);

    struct CapturedLogWriter(Arc<Mutex<Vec<u8>>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogWriterFactory {
        type Writer = CapturedLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            CapturedLogWriter(Arc::clone(&self.0))
        }
    }

    impl Write for CapturedLogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| io::Error::other("captured log buffer is unavailable"))?
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn selection_failures_emit_structured_sanitized_diagnostics() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(CapturedLogWriterFactory(Arc::clone(&captured)))
            .finish();
        let (io_response, invalid_response) = tracing::subscriber::with_default(subscriber, || {
            (
                metadata_selection_error(
                    &HeaderMap::new(),
                    "item-1",
                    MetadataSelectionError::Nfo(NfoWriteError::Io {
                        path: PathBuf::from("/media/movie.nfo"),
                        source: std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "private filesystem detail",
                        ),
                    }),
                ),
                metadata_selection_error(
                    &HeaderMap::new(),
                    "item-1",
                    MetadataSelectionError::Nfo(NfoWriteError::InvalidXml(
                        "private candidate text".to_owned(),
                    )),
                ),
            )
        });
        assert_eq!(io_response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(invalid_response.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let output =
            String::from_utf8(captured.lock().expect("captured logs").clone()).expect("UTF-8 logs");
        assert!(!output.contains("private candidate text"));
        assert!(!output.contains("private filesystem detail"));
        let events = output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<Value>(line).expect("structured log"))
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["fields"]["item_id"], "item-1");
        assert_eq!(events[0]["fields"]["error_kind"], "NFO_IO");
        assert_eq!(events[0]["fields"]["path"], "/media/movie.nfo");
        assert_eq!(events[0]["fields"]["io_kind"], "PermissionDenied");
        assert_eq!(events[1]["fields"]["error_kind"], "NFO_INVALID_XML");
    }
}
