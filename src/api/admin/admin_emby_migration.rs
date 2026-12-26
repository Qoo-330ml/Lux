use super::*;

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/emby-migration/test",
            post(admin_test_emby_migration),
        )
        .route(
            "/api/v1/admin/emby-migration/source-users",
            get(admin_list_emby_migration_source_users),
        )
        .route(
            "/api/v1/admin/emby-migration",
            get(admin_list_emby_migrations).post(admin_create_emby_migration),
        )
        .route(
            "/api/v1/admin/emby-migration/{job_id}",
            get(admin_get_emby_migration),
        )
        .route(
            "/api/v1/admin/emby-migration/{job_id}/cancel",
            post(admin_cancel_emby_migration),
        )
        .route(
            "/api/v1/admin/emby-migration/{job_id}/retry",
            post(admin_retry_emby_migration),
        )
        .route(
            "/api/v1/admin/emby-migration/{job_id}/users",
            get(admin_list_emby_migration_users),
        )
        .route(
            "/api/v1/admin/emby-migration/{job_id}/matches",
            get(admin_list_emby_migration_matches),
        )
        .route(
            "/api/v1/admin/emby-migration/{job_id}/imports",
            get(admin_list_emby_migration_imports),
        )
        .route(
            "/api/v1/admin/emby-migration/{job_id}/person-favorites",
            get(admin_list_emby_migration_person_favorites),
        )
}

pub(crate) async fn admin_test_emby_migration(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let service = state.emby_migration().clone();
    let info = service.test_connection().await.api_err(&headers)?;
    Ok(Json(info).into_response())
}

pub(crate) async fn admin_list_emby_migration_source_users(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let page = state
        .emby_migration()
        .list_source_users_filtered(offset, limit, query.search.as_deref())
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "users": page.users,
        "total": page.total,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_create_emby_migration(
    AdminCsrfUser(actor): AdminCsrfUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    Json(request): Json<CreateMigrationRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor_user_id = actor.user_id_string().ok_or_else(|| {
        ApiError::new(
            &headers,
            StatusCode::UNAUTHORIZED,
            lux::ApiErrorCode::AuthenticationRequired,
            "需要用户身份",
        )
    })?;
    let service = state.emby_migration().clone();
    let job = service
        .create_job(&actor_user_id, request)
        .await
        .api_err(&headers)?;
    let job_id = job.id.clone();
    crate::application::admin_job_workers::dispatch_emby_migration_job(
        service.clone(),
        job_id.clone(),
    );
    record_audit_event_for_actor(
        &state,
        &actor,
        "EMBY_MIGRATION_CREATED",
        Some("emby_migration_job"),
        Some(&job_id),
        "{}",
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": job }))))
}

pub(crate) async fn admin_list_emby_migrations(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let page = state
        .emby_migration()
        .list_job_page(offset, limit)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({
        "jobs": page.jobs,
        "total": page.total,
        "page": offset / limit + 1,
        "pageSize": limit,
    })))
}

pub(crate) async fn admin_get_emby_migration(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let job = state
        .emby_migration()
        .get_job(&job_id)
        .await
        .api_err(&headers)?;
    Ok(Json(json!({ "job": job })))
}

pub(crate) async fn admin_cancel_emby_migration(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    if !state
        .emby_migration()
        .cancel_job(&job_id)
        .await
        .api_err(&headers)?
    {
        return Err(ApiError::conflict(&headers, "迁移任务不存在或已经结束"));
    }
    Ok(Json(json!({ "cancelRequested": true })))
}

pub(crate) async fn admin_retry_emby_migration(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let service = state.emby_migration().clone();
    if !service.resume_job(&job_id).await.api_err(&headers)? {
        return Err(ApiError::conflict(&headers, "迁移任务不能恢复"));
    }
    crate::application::admin_job_workers::dispatch_emby_migration_job(
        service.clone(),
        job_id.clone(),
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "jobId": job_id, "status": "ACCEPTED" })),
    ))
}

pub(crate) fn emby_migration_error(
    headers: &HeaderMap,
    error: EmbyMigrationServiceError,
) -> Response {
    let (status, code, message) = match error {
        EmbyMigrationServiceError::InvalidInput(_) => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "Emby 迁移参数无效",
        ),
        EmbyMigrationServiceError::NotFound => (
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "迁移任务不存在",
        ),
        EmbyMigrationServiceError::InvalidState => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::VersionConflict,
            "迁移任务状态不允许此操作",
        ),
        EmbyMigrationServiceError::AlreadyActive => (
            StatusCode::CONFLICT,
            lux::ApiErrorCode::CatalogBusy,
            "已有 Emby 迁移正在执行或等待执行",
        ),
        EmbyMigrationServiceError::Plugin(
            crate::application::plugins::PluginServiceError::InvalidConfig,
        ) => (
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "Emby 迁移插件配置无效",
        ),
        EmbyMigrationServiceError::Plugin(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::PluginUnavailable,
            "Emby 迁移插件暂时不可用",
        ),
        EmbyMigrationServiceError::Storage(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "Emby 迁移服务暂时不可用",
        ),
        EmbyMigrationServiceError::User(_) | EmbyMigrationServiceError::Io(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::Internal,
            "Emby 迁移服务暂时不可用",
        ),
    };
    api_error(headers, status, code, message).into_response()
}

pub(crate) async fn admin_list_emby_migration_users(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    admin_list_emby_migration_report(
        headers,
        job_id,
        query,
        state,
        EmbyMigrationReportKind::Users,
    )
    .await
}

pub(crate) async fn admin_list_emby_migration_matches(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    admin_list_emby_migration_report(
        headers,
        job_id,
        query,
        state,
        EmbyMigrationReportKind::Matches,
    )
    .await
}

pub(crate) async fn admin_list_emby_migration_imports(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    admin_list_emby_migration_report(
        headers,
        job_id,
        query,
        state,
        EmbyMigrationReportKind::Imports,
    )
    .await
}

pub(crate) async fn admin_list_emby_migration_person_favorites(
    _admin: AdminUser,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(query): Query<AdminJobsQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    admin_list_emby_migration_report(
        headers,
        job_id,
        query,
        state,
        EmbyMigrationReportKind::PersonFavorites,
    )
    .await
}

#[derive(Clone, Copy)]
pub(crate) enum EmbyMigrationReportKind {
    Users,
    Matches,
    Imports,
    PersonFavorites,
}

pub(crate) async fn admin_list_emby_migration_report(
    headers: HeaderMap,
    job_id: String,
    query: AdminJobsQuery,
    state: ReadyAppState,
    kind: EmbyMigrationReportKind,
) -> JsonResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let service = state.emby_migration();
    let mut response = match kind {
        EmbyMigrationReportKind::Users => service
            .list_user_links(&job_id, offset, limit)
            .await
            .map(|items| json!({ "users": items })),
        EmbyMigrationReportKind::Matches => service
            .list_item_matches(&job_id, offset, limit)
            .await
            .map(|items| json!({ "matches": items })),
        EmbyMigrationReportKind::Imports => service
            .list_import_records(&job_id, offset, limit)
            .await
            .map(|items| json!({ "imports": items })),
        EmbyMigrationReportKind::PersonFavorites => service
            .list_person_favorite_records(&job_id, offset, limit)
            .await
            .map(|items| json!({ "personFavorites": items })),
    }
    .api_err(&headers)?;
    response["page"] = json!(offset / limit + 1);
    response["pageSize"] = json!(limit);
    Ok(Json(response))
}
