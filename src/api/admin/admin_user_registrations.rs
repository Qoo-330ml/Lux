use super::*;

use crate::application::{
    settings::NewUserPermissions,
    user_registration::{
        UserRegistrationReviewError, approve_pending_user_registration,
        list_pending_user_registrations, reject_pending_user_registration,
    },
};

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AdminUserRegistrationListQuery {
    page: Option<i64>,
    page_size: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApproveUserRegistrationRequest {
    permissions: NewUserPermissions,
}

pub(super) fn api_routes() -> Router<ReadyAppState> {
    Router::new()
        .route(
            "/api/v1/admin/user-registrations",
            get(admin_list_user_registrations),
        )
        .route(
            "/api/v1/admin/user-registrations/{request_id}/approve",
            post(admin_approve_user_registration),
        )
        .route(
            "/api/v1/admin/user-registrations/{request_id}/reject",
            post(admin_reject_user_registration),
        )
}

async fn admin_list_user_registrations(
    _admin: AdminUser,
    headers: HeaderMap,
    Query(query): Query<AdminUserRegistrationListQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let database = state.database();
    let page = list_pending_user_registrations(
        database,
        query.page.unwrap_or(1),
        query.page_size.unwrap_or(20),
        current_unix_time(),
    )
    .await
    .api_err(&headers)?;
    Ok(Json(json!({
        "requests": page.requests.into_iter().map(registration_request_json).collect::<Vec<_>>(),
        "page": page.page,
        "pageSize": page.page_size,
        "totalCount": page.total_count,
    })))
}

async fn admin_approve_user_registration(
    headers: HeaderMap,
    Path(request_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<ApproveUserRegistrationRequest>,
) -> JsonResult {
    let reviewer_user_id = registration_reviewer_user_id(&headers, &state).await?;
    let database = state.database();
    let user_id = approve_pending_user_registration(
        database,
        &request_id,
        &reviewer_user_id,
        request.permissions,
        current_unix_time(),
    )
    .await
    .api_err(&headers)?;
    record_audit_event(
        &state,
        &headers,
        "USER_REGISTRATION_APPROVED",
        Some("user_registration_request"),
        Some(&request_id),
        "{}",
    )
    .await;
    Ok(Json(json!({ "approved": true, "userId": user_id })))
}

async fn admin_reject_user_registration(
    headers: HeaderMap,
    Path(request_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let reviewer_user_id = registration_reviewer_user_id(&headers, &state).await?;
    let database = state.database();
    reject_pending_user_registration(
        database,
        &request_id,
        &reviewer_user_id,
        current_unix_time(),
    )
    .await
    .api_err(&headers)?;
    record_audit_event(
        &state,
        &headers,
        "USER_REGISTRATION_REJECTED",
        Some("user_registration_request"),
        Some(&request_id),
        "{}",
    )
    .await;
    Ok(Json(json!({ "rejected": true })))
}

async fn registration_reviewer_user_id(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<String, Box<Response>> {
    if lux_api_key_from_headers(headers).is_some() {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::PermissionDenied,
                "请使用管理员网页会话审核注册申请",
            )
            .into_response(),
        ));
    }
    require_admin_web_session(headers, state, true).await?;
    let Some(session_token) = request_cookie(headers, "lux_session") else {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::UNAUTHORIZED,
                lux::ApiErrorCode::AuthenticationRequired,
                "需要登录",
            )
            .into_response(),
        ));
    };
    let auth = state.auth();
    match auth.resolve(&session_token).await {
        Ok(Some(session)) if session.user.can_manage_server => Ok(session.user.id.to_string()),
        Ok(Some(_)) => Err(Box::new(
            api_error(
                headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::PermissionDenied,
                "没有服务器管理权限",
            )
            .into_response(),
        )),
        Ok(None) => Err(Box::new(
            api_error(
                headers,
                StatusCode::UNAUTHORIZED,
                lux::ApiErrorCode::AuthenticationRequired,
                "需要登录",
            )
            .into_response(),
        )),
        Err(_) => Err(Box::new(
            api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "认证暂时不可用",
            )
            .into_response(),
        )),
    }
}

fn registration_request_json(
    request: crate::application::user_registration::UserRegistrationReviewItem,
) -> Value {
    json!({
        "id": request.id,
        "recipientEmail": request.recipient_email,
        "status": request.status.as_str(),
        "createdAt": request.created_at,
        "emailVerifiedAt": request.email_verified_at,
        "permissions": request.permissions,
    })
}

impl IntoApiError for UserRegistrationReviewError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(registration_error(headers, self))
    }
}

fn registration_error(headers: &HeaderMap, error: UserRegistrationReviewError) -> Response {
    match error {
        UserRegistrationReviewError::InvalidRequest
        | UserRegistrationReviewError::InvalidPermissions => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "注册申请审核请求无效",
        )
        .into_response(),
        UserRegistrationReviewError::NotReviewable => api_error(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "注册申请不可审核",
        )
        .into_response(),
        UserRegistrationReviewError::StorageUnavailable => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "注册申请审核服务暂时不可用",
        )
        .into_response(),
    }
}

fn current_unix_time() -> i64 {
    crate::clock::unix_timestamp()
}
