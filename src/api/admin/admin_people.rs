use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/people/index-rebuild",
            get(admin_list_people_index_rebuild),
        )
        .route(
            "/api/v1/admin/people/index-rebuild/{library_id}",
            post(admin_queue_people_index_rebuild),
        )
        .route(
            "/api/v1/admin/people/index-rebuild/{library_id}/cancel",
            post(admin_cancel_people_index_rebuild),
        )
        .route(
            "/api/v1/admin/people/matches",
            get(admin_list_pending_person_matches),
        )
        .route(
            "/api/v1/admin/people/matches/{candidate_id}/confirm",
            post(admin_confirm_person_match),
        )
        .route(
            "/api/v1/admin/people/matches/{candidate_id}/reject",
            post(admin_reject_person_match),
        )
        .route(
            "/api/v1/admin/people/matches/{candidate_id}/undo",
            post(admin_undo_person_match),
        )
        .route(
            "/api/v1/admin/people/{person_id}/split",
            post(admin_split_person_identity),
        )
        .route(
            "/api/v1/admin/people/{person_id}/locks",
            post(admin_set_person_field_locks),
        )
        .route("/api/v1/admin/people/merge", post(admin_merge_people))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonMatchConfirmRequest {
    pub(crate) target_person_id: String,
    #[serde(default)]
    pub(crate) evidence: Value,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonMatchRejectRequest {
    #[serde(default)]
    pub(crate) evidence: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonIdentitySplitRequest {
    pub(crate) provider: String,
    pub(crate) provider_id: String,
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) evidence: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonFieldLocksRequest {
    #[serde(default)]
    pub(crate) fields: Vec<String>,
    #[serde(default)]
    pub(crate) evidence: Value,
}

fn encode_bounded_evidence(
    headers: &HeaderMap,
    evidence: &Value,
    invalid_message: &str,
) -> ApiResult<String> {
    match serde_json::to_string(evidence) {
        Ok(value) if value.len() <= 16 * 1024 => Ok(value),
        Ok(_) | Err(_) => Err(ApiError::bad_request(headers, invalid_message)),
    }
}

pub(crate) async fn admin_list_people_index_rebuild(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let page = crate::application::admin_people::list_person_index_rebuild_jobs(
        state.people(),
        offset,
        limit,
    )
    .await
    .map_err(|_| ApiError::service_unavailable(&headers, "人物索引任务暂时不可用"))?;
    Ok(Json(json!({
        "jobs": page.jobs.iter().map(people_index_rebuild_job_json).collect::<Vec<_>>(),
        "total": page.total,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_queue_people_index_rebuild(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ApiError::not_found(&headers, "媒体库不存在"))?;
    let library_id_string = library_id.to_string();
    let people = state.people();
    let job = crate::application::admin_people::queue_person_index_rebuild(people, library_id)
        .await
        .map_err(|error| match error {
            crate::application::admin_people::PersonIndexRebuildRequestError::AlreadyRunning => {
                ApiError::conflict(&headers, "人物索引重建正在运行")
            }
            crate::application::admin_people::PersonIndexRebuildRequestError::LibraryNotFound => {
                ApiError::not_found(&headers, "媒体库不存在或未启用")
            }
            crate::application::admin_people::PersonIndexRebuildRequestError::Unavailable => {
                ApiError::service_unavailable(&headers, "人物索引任务暂时不可用")
            }
        })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PEOPLE_INDEX_REBUILD_QUEUED",
        Some("library"),
        Some(&library_id_string),
        "{}",
    )
    .await;
    crate::application::admin_people::start_person_index_rebuild(people);
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "job": people_index_rebuild_job_json(&job) })),
    ))
}

pub(crate) async fn admin_cancel_people_index_rebuild(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ApiError::not_found(&headers, "媒体库不存在"))?;
    let library_id_string = library_id.to_string();
    let job =
        crate::application::admin_people::cancel_person_index_rebuild(state.people(), library_id)
            .await
            .map_err(|error| match error {
                crate::application::admin_people::PersonIndexRebuildCancelError::NotCancellable => {
                    ApiError::conflict(&headers, "没有可取消的人物索引重建任务")
                }
                crate::application::admin_people::PersonIndexRebuildCancelError::Unavailable => {
                    ApiError::service_unavailable(&headers, "人物索引任务暂时不可用")
                }
            })?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PEOPLE_INDEX_REBUILD_CANCEL_REQUESTED",
        Some("library"),
        Some(&library_id_string),
        &json!({"status": job.status}).to_string(),
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "job": people_index_rebuild_job_json(&job) })),
    ))
}

pub(crate) fn people_index_rebuild_job_json(
    job: &crate::storage::StoredPersonIndexRebuildJob,
) -> Value {
    json!({
        "libraryId": job.library_id,
        "status": job.status,
        "cursorId": job.cursor_id,
        "processedCount": job.processed_count,
        "totalCount": job.total_count,
        "cancelRequested": job.cancel_requested,
    })
}

pub(crate) async fn admin_list_pending_person_matches(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<MetadataCandidateQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = metadata_page_params(&query).api_err(&headers)?;
    let (items, total) = state
        .people()
        .list_pending_person_match_candidates(offset, limit)
        .await
        .map_err(|error| people_match_error(&headers, error))?;
    Ok(Json(json!({
        "items": items,
        "total": total,
        "offset": offset,
        "limit": limit,
    })))
}

pub(crate) async fn admin_confirm_person_match(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(candidate_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<PersonMatchConfirmRequest>,
) -> JsonResult {
    let evidence_json = match serde_json::to_string(&request.evidence) {
        Ok(value) if value.len() <= 16 * 1024 => value,
        Ok(_) => return Err(ApiError::bad_request(&headers, "匹配证据过大")),
        Err(_) => return Err(ApiError::bad_request(&headers, "匹配证据无效")),
    };
    let move_result = state
        .people()
        .confirm_person_match_candidate(&candidate_id, &request.target_person_id, &evidence_json)
        .await
        .map_err(|error| people_match_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PERSON_MATCH_CONFIRMED",
        Some("person_match_candidate"),
        Some(&candidate_id),
        &json!({
            "targetPersonId": request.target_person_id,
            "previousPersonId": move_result.previous_person_id,
            "evidence": request.evidence,
        })
        .to_string(),
    )
    .await;
    Ok(Json(json!({
        "candidateId": candidate_id,
        "status": "CONFIRMED",
        "targetPersonId": request.target_person_id,
        "previousPersonId": move_result.previous_person_id,
    })))
}

pub(crate) async fn admin_reject_person_match(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(candidate_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<PersonMatchRejectRequest>,
) -> JsonResult {
    let evidence_json = encode_bounded_evidence(&headers, &request.evidence, "匹配证据无效或过大")?;
    state
        .people()
        .reject_person_match_candidate(&candidate_id, &evidence_json)
        .await
        .map_err(|error| people_match_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PERSON_MATCH_REJECTED",
        Some("person_match_candidate"),
        Some(&candidate_id),
        &evidence_json,
    )
    .await;
    Ok(Json(json!({
        "candidateId": candidate_id,
        "status": "REJECTED",
    })))
}

pub(crate) async fn admin_undo_person_match(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(candidate_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<PersonMatchRejectRequest>,
) -> JsonResult {
    let evidence_json = encode_bounded_evidence(&headers, &request.evidence, "撤销证据无效或过大")?;
    let move_result = state
        .people()
        .undo_person_match_candidate(&candidate_id, &evidence_json)
        .await
        .map_err(|error| people_match_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PERSON_MATCH_UNDONE",
        Some("person_match_candidate"),
        Some(&candidate_id),
        &evidence_json,
    )
    .await;
    Ok(Json(json!({
        "candidateId": candidate_id,
        "status": "UNDONE",
        "previousPersonId": move_result.previous_person_id,
    })))
}

pub(crate) async fn admin_split_person_identity(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(person_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<PersonIdentitySplitRequest>,
) -> JsonResult {
    let evidence_json = encode_bounded_evidence(&headers, &request.evidence, "拆分证据无效或过大")?;
    let new_person_id = state
        .people()
        .split_person_identity(
            &person_id,
            &request.provider,
            &request.provider_id,
            &request.display_name,
            &evidence_json,
        )
        .await
        .map_err(|error| people_match_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PERSON_IDENTITY_SPLIT",
        Some("person"),
        Some(&person_id),
        &json!({
            "provider": request.provider,
            "providerId": request.provider_id,
            "newPersonId": new_person_id,
            "displayName": request.display_name,
            "evidence": request.evidence,
        })
        .to_string(),
    )
    .await;
    Ok(Json(json!({
        "sourcePersonId": person_id,
        "newPersonId": new_person_id,
        "status": "SPLIT",
    })))
}

pub(crate) async fn admin_set_person_field_locks(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    Path(person_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<PersonFieldLocksRequest>,
) -> JsonResult {
    let evidence_json =
        encode_bounded_evidence(&headers, &request.evidence, "人物字段锁定证据无效或过大")?;
    let fields = state
        .people()
        .set_person_field_locks(&person_id, &request.fields, &evidence_json)
        .await
        .map_err(|error| people_match_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PERSON_FIELD_LOCKS_UPDATED",
        Some("person"),
        Some(&person_id),
        &json!({"fields": fields, "evidence": request.evidence}).to_string(),
    )
    .await;
    Ok(Json(json!({
        "personId": person_id,
        "lockedFields": fields,
        "status": "UPDATED",
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonMergeRequest {
    source_person_id: String,
    target_person_id: String,
    #[serde(default = "default_person_merge_evidence")]
    evidence: serde_json::Value,
}

fn default_person_merge_evidence() -> serde_json::Value {
    json!({})
}

pub(crate) async fn admin_merge_people(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<PersonMergeRequest>,
) -> JsonResult {
    let evidence_json = encode_bounded_evidence(&headers, &request.evidence, "合并证据无效或过大")?;
    let result = state
        .people()
        .merge_canonical_people(
            &request.source_person_id,
            &request.target_person_id,
            &evidence_json,
        )
        .await
        .map_err(|error| people_match_error(&headers, error))?;
    record_audit_event_for_actor(
        &state,
        &actor,
        "PEOPLE_MERGED",
        Some("person"),
        Some(&result.target_person_id),
        &json!({
            "sourcePersonId": result.source_person_id,
            "targetPersonId": result.target_person_id,
            "movedIdentities": result.moved_identities,
            "evidence": request.evidence,
        })
        .to_string(),
    )
    .await;
    Ok(Json(json!({
        "sourcePersonId": result.source_person_id,
        "targetPersonId": result.target_person_id,
        "movedIdentities": result.moved_identities,
        "status": "MERGED",
    })))
}

pub(crate) fn people_match_error(headers: &HeaderMap, error: PeopleError) -> Response {
    match error {
        PeopleError::InvalidComponent(_) | PeopleError::Serialization(_) => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "人物匹配请求无效",
        )
        .into_response(),
        PeopleError::NotFound(_) => api_error(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "人物不存在",
        )
        .into_response(),
        PeopleError::Conflict(_) => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "人物状态冲突或无法合并",
        )
        .into_response(),
        PeopleError::Storage(message) if message.contains("candidate") => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "人物匹配候选状态已变化或不存在",
        )
        .into_response(),
        PeopleError::Storage(_) => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "人物索引暂时不可用",
        )
        .into_response(),
        _ => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "人物匹配处理失败",
        )
        .into_response(),
    }
}
