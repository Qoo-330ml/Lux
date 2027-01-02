use axum::{extract::FromRequestParts, http::request::Parts};

use super::*;

/// Extractor enforcing administrator access without CSRF (read-only admin routes).
///
/// Accepts an administrator Web session, an administrator client token, or the shared admin API
/// key, returning the exact rejection response produced by `require_admin(&headers, &state, false)`.
pub(crate) struct AdminUser(#[allow(dead_code)] pub(crate) AuditActor);

impl FromRequestParts<ReadyAppState> for AdminUser {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        require_admin(&parts.headers, state, false)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Extractor enforcing administrator access with CSRF for Web sessions (mutating admin routes).
///
/// Shared admin API keys and client tokens remain exempt from CSRF, matching
/// `require_admin(&headers, &state, true)` byte-for-byte.
pub(crate) struct AdminCsrfUser(pub(crate) AuditActor);

impl FromRequestParts<ReadyAppState> for AdminCsrfUser {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        require_admin(&parts.headers, state, true)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Extractor enforcing an administrator Web session without CSRF (rejects client tokens).
pub(crate) struct AdminWebSession(#[allow(dead_code)] pub(crate) AuditActor);

impl FromRequestParts<ReadyAppState> for AdminWebSession {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        require_admin_web_session(&parts.headers, state, false)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Extractor enforcing an administrator Web session with CSRF (rejects client tokens).
pub(crate) struct AdminWebSessionCsrf(pub(crate) AuditActor);

impl FromRequestParts<ReadyAppState> for AdminWebSessionCsrf {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        require_admin_web_session(&parts.headers, state, true)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Extractor resolving an authenticated Lux user (`require_web_user`).
pub(crate) struct WebUser(pub(crate) UserRecord);

impl FromRequestParts<ReadyAppState> for WebUser {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        require_web_user(&parts.headers, state)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Extractor resolving an authenticated Lux user together with its resolved access IP and session
/// metadata without a second `request_access_ip` pass.
pub(crate) struct WebAuth(pub(crate) users::AuthenticatedWebRequest);

impl FromRequestParts<ReadyAppState> for WebAuth {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        users::require_web_request(&parts.headers, state)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Extractor resolving an authenticated Lux user and validating CSRF in a single pass.
pub(crate) struct WebCsrfUser(pub(crate) UserRecord);

impl FromRequestParts<ReadyAppState> for WebCsrfUser {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        users::require_web_user_with_csrf(&parts.headers, state)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Extractor resolving an authenticated Lux user, CSRF check, and session/IP context in a single pass.
pub(crate) struct WebCsrfAuth(pub(crate) users::AuthenticatedWebRequest);

impl FromRequestParts<ReadyAppState> for WebCsrfAuth {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        users::require_web_request_with_csrf(&parts.headers, state)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Extractor resolving any authenticated Web/API principal (`require_web_principal`).
pub(crate) struct WebPrincipal(pub(crate) crate::auth::users::AuthenticationPrincipal);

impl FromRequestParts<ReadyAppState> for WebPrincipal {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ReadyAppState,
    ) -> Result<Self, Self::Rejection> {
        require_web_principal(&parts.headers, state)
            .await
            .map(Self)
            .map_err(|response| *response)
    }
}

/// Wrapper for API error responses enabling `?`-based error propagation in Axum handlers.
pub(crate) struct ApiError(pub(crate) Box<Response>);

pub(crate) type ApiResult<T = Response> = Result<T, ApiError>;
pub(crate) type JsonResult<T = Value> = Result<Json<T>, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl From<Response> for ApiError {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl From<Box<Response>> for ApiError {
    fn from(response: Box<Response>) -> Self {
        Self(response)
    }
}

impl From<StatusCode> for ApiError {
    fn from(status: StatusCode) -> Self {
        Self(Box::new(status.into_response()))
    }
}

impl From<(StatusCode, Json<Value>)> for ApiError {
    fn from(response: (StatusCode, Json<Value>)) -> Self {
        Self(Box::new(response.into_response()))
    }
}

impl ApiError {
    pub(crate) fn new(
        headers: &HeaderMap,
        status: StatusCode,
        code: lux::ApiErrorCode,
        message: &str,
    ) -> Self {
        Self::from(api_error(headers, status, code, message).into_response())
    }

    pub(crate) fn bad_request(headers: &HeaderMap, message: &str) -> Self {
        Self::new(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            message,
        )
    }

    pub(crate) fn not_found(headers: &HeaderMap, message: &str) -> Self {
        Self::new(
            headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            message,
        )
    }

    pub(crate) fn conflict(headers: &HeaderMap, message: &str) -> Self {
        Self::new(
            headers,
            StatusCode::CONFLICT,
            lux::ApiErrorCode::InvalidRequest,
            message,
        )
    }

    pub(crate) fn service_unavailable(headers: &HeaderMap, message: &str) -> Self {
        Self::new(
            headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            message,
        )
    }
}

/// Converts a domain error into a request-correlated [`ApiError`] using the request headers
/// (preserving the exact `x-request-id` and `errorCode` tracing span fields of `api_error`).
pub(crate) trait IntoApiError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError;
}

/// Convenience extension for converting `Result<T, E>` into `ApiResult<T>` with `?`.
pub(crate) trait ApiResultExt<T> {
    fn api_err(self, headers: &HeaderMap) -> ApiResult<T>;
}

impl<T, E: IntoApiError> ApiResultExt<T> for Result<T, E> {
    fn api_err(self, headers: &HeaderMap) -> ApiResult<T> {
        self.map_err(|error| error.into_api_error(headers))
    }
}

impl IntoApiError for &'static str {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::bad_request(headers, self)
    }
}

impl IntoApiError for LibraryServiceError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(library_error(headers, self))
    }
}

impl IntoApiError for EmbyMigrationServiceError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(emby_migration_error(headers, self))
    }
}

impl IntoApiError for StrmProbeError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(strm_probe_error(headers, self))
    }
}

impl IntoApiError for UserAvatarError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(user_avatar_error(headers, self))
    }
}

impl IntoApiError for ImageWriteError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(image_write_error(headers, self))
    }
}

impl IntoApiError for ImageCandidateError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(image_candidate_error(headers, self))
    }
}

impl IntoApiError for NfoWriteError {
    fn into_api_error(self, headers: &HeaderMap) -> ApiError {
        ApiError::from(metadata_write_error(headers, self))
    }
}
