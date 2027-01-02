use super::*;

/// Authenticated administrator identity captured during request extraction so handlers can record
/// audit events and check access scopes without re-running session/token authentication against the
/// database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AuditActor {
    pub(crate) user_id: Option<crate::domain::ids::UserId>,
    pub(crate) username_normalized: Option<String>,
    pub(crate) is_admin: bool,
    pub(crate) is_shared_admin_api_key: bool,
}

impl AuditActor {
    pub(crate) fn from_user(user: &UserRecord) -> Self {
        Self {
            user_id: Some(user.id),
            username_normalized: Some(user.username_normalized.clone()),
            is_admin: user.is_admin,
            is_shared_admin_api_key: false,
        }
    }

    pub(crate) fn shared_admin_api_key() -> Self {
        Self {
            user_id: None,
            username_normalized: None,
            is_admin: true,
            is_shared_admin_api_key: true,
        }
    }

    pub(crate) fn user_id_string(&self) -> Option<String> {
        self.user_id.map(|id| id.to_string())
    }

    pub(crate) fn access_principal(&self) -> AccessPrincipal {
        if self.is_admin {
            AccessPrincipal::server_admin(None)
        } else {
            match self.user_id {
                Some(user_id) => AccessPrincipal::new(user_id, false),
                None => AccessPrincipal::server_admin(None),
            }
        }
    }
}

pub(crate) async fn require_admin(
    headers: &HeaderMap,
    state: &ReadyAppState,
    require_csrf: bool,
) -> Result<AuditActor, Box<Response>> {
    match users::resolve_web_principal_for_request(headers, state).await? {
        users::ResolvedWebPrincipal::SharedAdminApiKey(principal) => {
            if !principal.can_manage_server() {
                return Err(Box::new(
                    api_error(
                        headers,
                        StatusCode::FORBIDDEN,
                        lux::ApiErrorCode::PermissionDenied,
                        "没有服务器管理权限",
                    )
                    .into_response(),
                ));
            }
            Ok(AuditActor::shared_admin_api_key())
        }
        users::ResolvedWebPrincipal::ClientTokenUser { user, .. } => {
            if !user.can_manage_server {
                return Err(Box::new(
                    api_error(
                        headers,
                        StatusCode::FORBIDDEN,
                        lux::ApiErrorCode::PermissionDenied,
                        "没有服务器管理权限",
                    )
                    .into_response(),
                ));
            }
            Ok(AuditActor::from_user(&user))
        }
        users::ResolvedWebPrincipal::CookieSession { session, .. } => {
            if !session.user.can_manage_server {
                return Err(Box::new(
                    api_error(
                        headers,
                        StatusCode::FORBIDDEN,
                        lux::ApiErrorCode::PermissionDenied,
                        "没有服务器管理权限",
                    )
                    .into_response(),
                ));
            }
            if require_csrf {
                users::verify_web_csrf_header(headers, state.auth(), &session)?;
            }
            Ok(AuditActor::from_user(&session.user))
        }
    }
}

pub(crate) async fn require_admin_web_session(
    headers: &HeaderMap,
    state: &ReadyAppState,
    require_csrf: bool,
) -> Result<AuditActor, Box<Response>> {
    if users::has_client_token(headers) {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::PermissionDenied,
                "客户端令牌不能管理 API Key",
            )
            .into_response(),
        ));
    }
    require_admin(headers, state, require_csrf).await
}

pub(crate) async fn resolve_shared_admin_api_key(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<Option<crate::auth::users::AuthenticationPrincipal>, Box<Response>> {
    let Some(candidate) = lux_api_key_from_headers(headers) else {
        return Ok(None);
    };
    let service = state.admin_api_key();
    service.resolve_principal(&candidate).await.map_err(|_| {
        Box::new(
            api_error(
                headers,
                StatusCode::SERVICE_UNAVAILABLE,
                lux::ApiErrorCode::DatabaseUnavailable,
                "认证暂时不可用",
            )
            .into_response(),
        )
    })
}

pub(crate) fn lux_api_key_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get("X-Lux-Api-Key")
        .or_else(|| headers.get("X-Emby-Token"))
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            headers
                .get("Authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
}

/// Media paths whose clients may be unable to attach an `X-Lux-Api-Key` header.
const QUERY_API_KEY_PATH_SUFFIXES: [&str; 8] = [
    "/stream",
    "/download",
    "/direct",
    "/range",
    "/hls/",
    "/image",
    "/images",
    "/subtitle",
];

/// ASCII case-insensitive substring check without allocating a lowercased path copy.
///
/// Every entry in [`QUERY_API_KEY_PATH_SUFFIXES`] is pure ASCII, and in UTF-8 no multi-byte code
/// point byte ever falls in `0x00..=0x7F`, so matching on raw bytes is exact.
fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// A token in the URL leaks through history, `Referer` and proxy logs, so the query-string
/// fallback is limited to read-only media requests.
fn query_api_key_is_allowed(method: &Method, path: &str) -> bool {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return false;
    }
    if path.starts_with("/api/v1/admin") {
        return false;
    }
    // The Lux API and the Emby surface share one rule: a token may travel in the URL only for
    // read-only media requests. Emby clients address streams, images and downloads on both
    // `/Videos/...` and `/emby/Videos/...`, so the path-prefix check must not be Lux-only.
    if path.starts_with("/api/") && !path.starts_with("/api/v1") {
        return false;
    }
    QUERY_API_KEY_PATH_SUFFIXES
        .iter()
        .any(|suffix| contains_ascii_case_insensitive(path, suffix))
}

pub(crate) async fn normalize_lux_api_key_query(request: Request<Body>, next: Next) -> Response {
    let mut request = request;
    if let Some(query) = request.uri().query()
        && !request.headers().contains_key("X-Lux-Api-Key")
        && !request.headers().contains_key("X-Emby-Token")
        && !request.headers().contains_key("X-MediaBrowser-Token")
        && !request.headers().contains_key("Authorization")
        && query_api_key_is_allowed(request.method(), request.uri().path())
        && let Some(key) =
            url::form_urlencoded::parse(query.as_bytes()).find_map(|(name, value)| {
                name.eq_ignore_ascii_case("api_key")
                    .then_some(value.into_owned())
            })
        && let Ok(value) = HeaderValue::from_str(&key)
    {
        request.headers_mut().insert("X-Lux-Api-Key", value);
    }
    next.run(request).await
}

pub(crate) fn api_error(
    headers: &HeaderMap,
    status: StatusCode,
    code: lux::ApiErrorCode,
    message: &str,
) -> (StatusCode, Json<Value>) {
    let request_id = headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown");
    tracing::Span::current().record("errorCode", code.as_str());
    let body = lux::ApiError::new(code, message, request_id);
    (
        status,
        Json(json!({
            "error": {
                "code": body.code,
                "message": body.message,
                "requestId": body.request_id
            }
        })),
    )
}

pub(crate) fn user_avatar_error(headers: &HeaderMap, error: UserAvatarError) -> Response {
    match error {
        UserAvatarError::UnsupportedContentType | UserAvatarError::InvalidContent => api_error(
            headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "头像格式无效，仅支持 JPEG、PNG 或 WebP",
        )
        .into_response(),
        UserAvatarError::TooLarge { .. } => api_error(
            headers,
            StatusCode::PAYLOAD_TOO_LARGE,
            lux::ApiErrorCode::InvalidRequest,
            "头像不能超过 5 MiB",
        )
        .into_response(),
        UserAvatarError::InvalidPath(_) | UserAvatarError::Io { .. } => api_error(
            headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            lux::ApiErrorCode::Internal,
            "头像暂时无法保存",
        )
        .into_response(),
    }
}

pub(crate) fn request_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value.split(';').find_map(|part| {
                let (cookie_name, cookie_value) = part.trim().split_once('=')?;
                (cookie_name == name).then(|| cookie_value.to_owned())
            })
        })
}

pub(crate) fn secure_cookie_for_request(headers: &HeaderMap, policy: &RemoteAccessPolicy) -> bool {
    policy.is_secure_request(
        header_str(headers, "x-lux-peer-ip"),
        header_str(headers, "x-forwarded-proto"),
    )
}

pub(crate) fn build_cookie(
    name: &str,
    value: &str,
    http_only: bool,
    max_age: Option<i64>,
    secure: bool,
) -> Option<HeaderValue> {
    let mut cookie = format!("{name}={value}; Path=/;");
    if secure {
        cookie.push_str(" Secure;");
    }
    cookie.push_str(" SameSite=Lax");
    if http_only {
        cookie.push_str("; HttpOnly");
    }
    if let Some(max_age) = max_age {
        cookie.push_str(&format!("; Max-Age={max_age}"));
    }
    HeaderValue::from_str(&cookie).ok()
}

#[cfg(test)]
mod query_api_key_tests {
    use super::query_api_key_is_allowed;
    use axum::http::Method;

    #[test]
    fn query_tokens_are_limited_to_read_only_media_requests() {
        for (method, path) in [
            (Method::GET, "/api/v1/items/abc/stream"),
            (Method::HEAD, "/api/v1/items/abc/stream"),
            (Method::GET, "/api/v1/items/abc/hls/index.m3u8"),
            (Method::GET, "/api/v1/items/abc/download"),
            (Method::GET, "/api/v1/items/abc/image"),
            (Method::GET, "/api/v1/items/abc/subtitle/1"),
            (Method::GET, "/Videos/abc/stream"),
            (Method::GET, "/Videos/abc/stream.mkv"),
            (Method::GET, "/emby/Videos/abc/stream"),
            (Method::GET, "/Audio/abc/stream"),
            (Method::GET, "/Items/abc/Images/Primary"),
            (Method::GET, "/Items/abc/IMAGES/Primary"),
            (Method::GET, "/Videos/abc/STREAM.mkv"),
            (Method::HEAD, "/api/v1/items/abc/HLS/index.m3u8"),
            (Method::GET, "/api/v1/items/abc/Subtitle/1"),
            (Method::GET, "/Videos/中文/Direct"),
        ] {
            assert!(query_api_key_is_allowed(&method, path), "{method} {path}");
        }
        for (method, path) in [
            (Method::POST, "/api/v1/items/abc/stream"),
            (Method::DELETE, "/api/v1/items/abc/download"),
            (Method::GET, "/api/v1/admin/users"),
            (Method::GET, "/api/v1/admin/image"),
            (Method::GET, "/api/v2/items/abc/stream"),
            (Method::GET, "/api/v1/items"),
            (Method::GET, "/api/v1/auth/me"),
            (Method::GET, "/Search/Hints"),
            (Method::GET, "/Items/abc"),
            (Method::POST, "/Videos/abc/stream"),
            (Method::GET, "/"),
        ] {
            assert!(!query_api_key_is_allowed(&method, path), "{method} {path}");
        }
    }
}
