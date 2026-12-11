use super::*;

pub(in super::super) async fn auth_accept_user_invitation(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    request: Result<Json<AuthInvitationAcceptRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(request) = match request {
        Ok(request) => request,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return api_error(
                &headers,
                StatusCode::PAYLOAD_TOO_LARGE,
                lux::ApiErrorCode::InvalidRequest,
                "邀请请求内容过大",
            )
            .into_response();
        }
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "邀请请求无效",
            )
            .into_response();
        }
    };
    let database = state.database();
    let Some(config_dir) = state.config_dir.as_ref() else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "邀请暂时无法处理",
        )
        .into_response();
    };

    match accept_user_invitation(
        database,
        config_dir,
        AcceptUserInvitationInput {
            token: &request.token,
            username: &request.username,
            display_name: &request.display_name,
            password: &request.password,
        },
        super::playback::current_unix_timestamp(),
    )
    .await
    {
        Ok(()) => (StatusCode::CREATED, Json(json!({ "created": true }))).into_response(),
        Err(UserInvitationAcceptanceError::UsernameTaken)
        | Err(UserInvitationAcceptanceError::EmailAlreadyRegistered) => api_error(
            &headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            "用户名或邮箱不可用",
        )
        .into_response(),
        Err(UserInvitationAcceptanceError::InvalidInput)
        | Err(UserInvitationAcceptanceError::NotAcceptable) => api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "邀请请求无效或已失效",
        )
        .into_response(),
        Err(UserInvitationAcceptanceError::SigningUnavailable)
        | Err(UserInvitationAcceptanceError::PasswordUnavailable) => api_error(
            &headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            lux::ApiErrorCode::Internal,
            "邀请暂时无法处理",
        )
        .into_response(),
        Err(UserInvitationAcceptanceError::Storage(_)) => api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "邀请暂时无法处理",
        )
        .into_response(),
    }
}

pub(super) fn user_registration_error(
    headers: &HeaderMap,
    error: UserRegistrationError,
) -> Response {
    match error {
        UserRegistrationError::InvalidEmail
        | UserRegistrationError::InvalidInput
        | UserRegistrationError::NotAcceptable => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "注册请求无效或已失效",
        )
        .into_response(),
        UserRegistrationError::RegistrationClosed => api_error(
            headers,
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::PermissionDenied,
            "公开注册当前不可用",
        )
        .into_response(),
        UserRegistrationError::RateLimited => api_error(
            headers,
            StatusCode::TOO_MANY_REQUESTS,
            lux::ApiErrorCode::RateLimited,
            "注册请求过于频繁，请稍后重试",
        )
        .into_response(),
        UserRegistrationError::PasswordUnavailable | UserRegistrationError::SigningUnavailable => {
            api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::Internal,
                "注册服务暂时不可用",
            )
            .into_response()
        }
        UserRegistrationError::SettingsUnavailable | UserRegistrationError::StorageUnavailable => {
            api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "注册服务暂时不可用",
            )
            .into_response()
        }
    }
}

pub(super) fn user_email_verification_error(
    headers: &HeaderMap,
    error: UserEmailVerificationError,
) -> Response {
    match error {
        UserEmailVerificationError::InvalidEmail
        | UserEmailVerificationError::InvalidInput
        | UserEmailVerificationError::NotAcceptable => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "邮箱验证请求无效或已失效",
        )
        .into_response(),
        UserEmailVerificationError::RateLimited => api_error(
            headers,
            StatusCode::TOO_MANY_REQUESTS,
            lux::ApiErrorCode::RateLimited,
            "邮箱验证请求过于频繁，请稍后重试",
        )
        .into_response(),
        UserEmailVerificationError::SigningUnavailable => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::Internal,
            "邮箱验证服务暂时不可用",
        )
        .into_response(),
        UserEmailVerificationError::StorageUnavailable => api_error(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "邮箱验证服务暂时不可用",
        )
        .into_response(),
    }
}

pub(super) fn registration_request_body_error(headers: &HeaderMap, too_large: bool) -> Response {
    if too_large {
        api_error(
            headers,
            StatusCode::PAYLOAD_TOO_LARGE,
            lux::ApiErrorCode::InvalidRequest,
            "注册请求内容过大",
        )
        .into_response()
    } else {
        api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "注册请求无效",
        )
        .into_response()
    }
}

pub(super) fn registration_connection_peer(headers: &HeaderMap) -> Option<std::net::IpAddr> {
    header_str(headers, "x-lux-peer-ip")?.parse().ok()
}

pub(in super::super) async fn auth_submit_public_user_registration(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    request: Result<Json<AuthUserRegistrationRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(request) = match request {
        Ok(request) => request,
        Err(rejection) => {
            return registration_request_body_error(
                &headers,
                rejection.status() == StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
    };
    let (Some(database), Some(config_dir), Some(connection_peer)) = (
        Some(state.database()),
        state.config_dir.as_deref(),
        registration_connection_peer(&headers),
    ) else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::Internal,
            "注册服务暂时不可用",
        )
        .into_response();
    };

    match submit_public_user_registration(
        database,
        config_dir,
        &state.keyed_rate_limiter,
        connection_peer,
        SubmitUserRegistrationInput {
            email: &request.email,
            username: &request.username,
            display_name: &request.display_name,
            password: &request.password,
        },
        super::playback::current_unix_timestamp(),
    )
    .await
    {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "accepted": true,
                "message": "若申请符合条件，我们会发送邮件"
            })),
        )
            .into_response(),
        Err(error) => user_registration_error(&headers, error),
    }
}

pub(in super::super) async fn auth_verify_public_user_registration_email(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    request: Result<
        Json<AuthUserRegistrationTokenRequest>,
        axum::extract::rejection::JsonRejection,
    >,
) -> Response {
    let Json(request) = match request {
        Ok(request) => request,
        Err(rejection) => {
            return registration_request_body_error(
                &headers,
                rejection.status() == StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
    };
    let (Some(database), Some(config_dir), Some(connection_peer)) = (
        Some(state.database()),
        state.config_dir.as_deref(),
        registration_connection_peer(&headers),
    ) else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::Internal,
            "邮箱验证暂时无法处理",
        )
        .into_response();
    };
    match verify_public_user_registration_email(
        database,
        config_dir,
        &state.keyed_rate_limiter,
        connection_peer,
        &request.token,
        super::playback::current_unix_timestamp(),
    )
    .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "verified": true, "status": "PENDING_APPROVAL" })),
        )
            .into_response(),
        Err(error) => user_registration_error(&headers, error),
    }
}

pub(in super::super) async fn auth_resend_public_user_registration_email(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
    request: Result<
        Json<AuthUserRegistrationResendRequest>,
        axum::extract::rejection::JsonRejection,
    >,
) -> Response {
    let Json(request) = match request {
        Ok(request) => request,
        Err(rejection) => {
            return registration_request_body_error(
                &headers,
                rejection.status() == StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
    };
    let Some(idempotency_key) = header_str(&headers, "idempotency-key") else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "重发请求缺少幂等键",
        )
        .into_response();
    };
    let (Some(database), Some(connection_peer)) = (
        Some(state.database()),
        registration_connection_peer(&headers),
    ) else {
        return api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::Internal,
            "注册服务暂时不可用",
        )
        .into_response();
    };

    match resend_public_user_registration_email(
        database,
        &state.keyed_rate_limiter,
        connection_peer,
        &request.email,
        idempotency_key,
        super::playback::current_unix_timestamp(),
    )
    .await
    {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "accepted": true,
                "message": "若申请符合条件，我们会发送邮件"
            })),
        )
            .into_response(),
        Err(error) => user_registration_error(&headers, error),
    }
}

pub(in super::super) async fn public_registration_settings(
    State(state): State<ReadyAppState>,
) -> Response {
    let database = state.database();
    match crate::application::settings::read_registration_mode(database).await {
        Ok(settings) => Json(json!({ "registrationMode": settings.mode })).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
