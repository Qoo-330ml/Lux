//! Lux-to-Hexgate HTTP mount, URI rewriting, and same-origin auth bridging.

use super::*;
use axum::http::uri::PathAndQuery;
use axum::response::Redirect;
use hexgate_server::auth::{EmbeddedAuthPrincipal, JwtClaims};
use tower::ServiceExt;

/// Marker extension attached to responses produced by the embedded Hexgate `/api/hex/*` router.
///
/// Lets Lux's outer `reject_unmatched_api_path` middleware distinguish intentional HTML responses
/// returned by Hexgate handlers (e.g. sandboxed plugin UI assets `/api/hex/plugins/{id}/ui-assets/*`
/// and OAuth callback pages) from Lux's top-level SPA `index.html` fallback.
#[derive(Clone, Copy, Debug)]
pub(super) struct EmbeddedHexgateResponse;

/// Builds the `/api/hex/*` router mounted on Lux's ready tree.
///
/// Each request:
/// 1. Attempts to resolve an authenticated Lux session (cookie + CSRF for mutating requests, or
///    `X-Lux-Api-Key` / Lux client token) and attaches [`EmbeddedAuthPrincipal`] as an in-process
///    request extension.
/// 2. Leaves unauthenticated or non-Lux Bearer requests untouched so Hexgate's public endpoints
///    and standalone JWT/API-key auth continue to work while protected routes return `401`.
/// 3. Rewrites the nested path `/<rest>` -> `/api/<rest>` (keeping `/healthz`, `/uploads/avatars/*`,
///    and `/hexgate/expired-notice.mp4` verbatim) and forwards to `hexgate-server`.
pub(super) fn embedded_api_router(state: &ReadyAppState) -> Router {
    let Some(hexgate) = state.hexgate() else {
        return Router::new();
    };
    let inner = hexgate_server::build_embedded_api_router(hexgate.state().clone());
    let lux_state = state.clone();
    Router::new().fallback_service(tower::service_fn(move |mut request: Request<Body>| {
        let inner = inner.clone();
        let lux_state = lux_state.clone();
        async move {
            if let Err(rejection) = attach_lux_auth_principal(&mut request, &lux_state).await {
                return Ok::<Response, std::convert::Infallible>(*rejection);
            }
            rewrite_nested_hex_api_uri(request.uri_mut());
            match inner.oneshot(request).await {
                Ok(mut response) => {
                    response.extensions_mut().insert(EmbeddedHexgateResponse);
                    Ok(response)
                }
                Err(never) => match never {},
            }
        }
    }))
}

/// Builds the pure 302 playback & resolution router merged onto Lux's main listener (`:8097`).
pub(super) fn embedded_playback_router(state: &ReadyAppState) -> Router {
    let Some(hexgate) = state.hexgate() else {
        return Router::new();
    };
    hexgate_server::build_embedded_playback_router(hexgate.state().clone())
}

/// Builds the `/uploads/avatars/{*path}` static router merged onto Lux's main listener.
pub(super) fn embedded_avatars_router(state: &ReadyAppState) -> Router {
    let Some(hexgate) = state.hexgate() else {
        return Router::new();
    };
    hexgate_server::build_uploaded_avatars_router(hexgate.state().clone())
}

/// Serves the unified Lux SPA bundle under `/hex/*` so legacy `/hex/*` bookmarks boot the single
/// SPA and redirect client-side to the unified `/portal` and `/admin/*` routes, while keeping bare
/// `/hex` -> `/hex/` redirection and missing `/hex/assets/*` chunks as 404.
pub(super) fn hex_spa_router() -> Router {
    let root = web_root();
    let assets_dir = root.join("assets");
    let index_html = root.join("index.html");
    Router::new()
        .nest_service("/assets", ServeDir::new(assets_dir))
        .fallback_service(
            ServeDir::new(root)
                .append_index_html_on_directories(true)
                .precompressed_gzip()
                .fallback(ServeFile::new(index_html).precompressed_gzip()),
        )
        .layer(middleware::from_fn(redirect_bare_hex_root))
}

async fn redirect_bare_hex_root(request: Request<Body>, next: Next) -> Response {
    let original_path = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map_or_else(|| request.uri().path(), |original| original.0.path());
    if original_path == "/hex" {
        return Redirect::permanent("/hex/").into_response();
    }
    next.run(request).await
}

async fn attach_lux_auth_principal(
    request: &mut Request<Body>,
    state: &ReadyAppState,
) -> Result<(), Box<Response>> {
    let headers = request.headers();
    let has_lux_cookie = headers
        .get(COOKIE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|cookie| cookie.contains("lux_session="));
    let has_lux_token = users::has_client_token(headers);
    if !has_lux_cookie && !has_lux_token {
        return Ok(());
    }

    let resolved = match users::resolve_web_principal_read_only(headers, state).await {
        Ok(resolved) => resolved,
        Err(_) => {
            // Do not fail early here: the request may carry a Hexgate-issued HS256 JWT (for
            // example `/api/hex/my/*` or PT extension sync) or hit a public Hexgate endpoint.
            // Protected Hexgate routes still enforce `AdminAuth` / `UserAuth` and return 401.
            return Ok(());
        }
    };

    let now_secs = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs()) as usize;
    let exp_secs = now_secs.saturating_add(3600);

    let claims = match resolved {
        users::ResolvedWebPrincipal::SharedAdminApiKey(principal) => {
            if !principal.can_manage_server() {
                return Ok(());
            }
            JwtClaims {
                sub: "lux-api-key".to_owned(),
                user: "lux-api-key".to_owned(),
                role: "admin".to_owned(),
                emby_user_id: String::new(),
                exp: exp_secs,
                iat: now_secs,
            }
        }
        users::ResolvedWebPrincipal::ClientTokenUser { user, .. } => {
            let display_user = if user.display_name.trim().is_empty() {
                user.username_normalized.clone()
            } else {
                user.display_name
            };
            JwtClaims {
                sub: user.username_normalized,
                user: display_user,
                role: if user.can_manage_server {
                    "admin".to_owned()
                } else {
                    "user".to_owned()
                },
                emby_user_id: user.id.to_string(),
                exp: exp_secs,
                iat: now_secs,
            }
        }
        users::ResolvedWebPrincipal::CookieSession { session, .. } => {
            let is_mutating = !matches!(
                *request.method(),
                Method::GET | Method::HEAD | Method::OPTIONS
            );
            if is_mutating {
                if let Err(csrf_rejection) =
                    users::verify_web_csrf_header(headers, state.auth(), &session)
                {
                    // If the caller explicitly sent an `Authorization: Bearer ...` header (e.g.
                    // a standalone Hexgate JWT alongside an unrelated browser cookie), skip cookie
                    // injection and let Hexgate validate the Bearer token instead.
                    if headers.contains_key(axum::http::header::AUTHORIZATION) {
                        return Ok(());
                    }
                    return Err(csrf_rejection);
                }
            }
            let display_user = if session.user.display_name.trim().is_empty() {
                session.user.username_normalized.clone()
            } else {
                session.user.display_name
            };
            JwtClaims {
                sub: session.user.username_normalized,
                user: display_user,
                role: if session.user.can_manage_server {
                    "admin".to_owned()
                } else {
                    "user".to_owned()
                },
                emby_user_id: session.user.id.to_string(),
                exp: exp_secs,
                iat: now_secs,
            }
        }
    };

    request
        .extensions_mut()
        .insert(EmbeddedAuthPrincipal { claims });
    Ok(())
}

pub(super) fn rewrite_nested_hex_api_path(path: &str) -> String {
    if path == "/healthz"
        || path == "/hexgate/expired-notice.mp4"
        || path.starts_with("/uploads/avatars/")
        || path == "/api"
        || path.starts_with("/api/")
    {
        return path.to_owned();
    }
    if path.is_empty() || path == "/" {
        return "/api".to_owned();
    }
    if path.starts_with('/') {
        format!("/api{path}")
    } else {
        format!("/api/{path}")
    }
}

fn rewrite_nested_hex_api_uri(uri: &mut axum::http::Uri) {
    let rewritten_path = rewrite_nested_hex_api_path(uri.path());
    if rewritten_path == uri.path() {
        return;
    }
    let path_and_query = match uri.query() {
        Some(query) => format!("{rewritten_path}?{query}"),
        None => rewritten_path,
    };
    let Ok(parsed) = path_and_query.parse::<PathAndQuery>() else {
        return;
    };
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(parsed);
    if let Ok(next_uri) = axum::http::Uri::from_parts(parts) {
        *uri = next_uri;
    }
}

/// Emby/Jellyfin compatible `GET /MediaSegments/{item_id}` (and `/emby/MediaSegments/{item_id}`)
/// backed by Lux's persisted `media_chapters` with on-demand fallback to embedded Hexgate
/// `media_segments`.
pub(super) async fn emby_media_segments(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_emby_user(&headers, &state, query.api_key.as_deref()).await {
        Ok(user) => user,
        Err(status) => return status.into_response(),
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return Json(json!({
            "Items": [],
            "TotalRecordCount": 0,
        }))
        .into_response();
    }
    let internal_id = emby_internal_id(&item_id);
    match state.access().can_view_item(principal, &internal_id).await {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    match state
        .segments_bridge()
        .resolve_emby_media_segments(&internal_id)
        .await
    {
        Ok(items) => {
            let total = items.len();
            Json(serde_json::json!({
                "Items": items,
                "TotalRecordCount": total,
                "StartIndex": 0,
            }))
            .into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::{EmbeddedHexgateResponse, reject_unmatched_api_path, rewrite_nested_hex_api_path};
    use axum::{
        Router,
        body::Body,
        http::{HeaderValue, Request, StatusCode, header::CONTENT_TYPE},
        middleware,
        response::IntoResponse,
        routing::get,
    };
    use tower::ServiceExt;

    #[test]
    fn rewrites_nested_hex_api_paths_cleanly() {
        assert_eq!(rewrite_nested_hex_api_path("/session"), "/api/session");
        assert_eq!(rewrite_nested_hex_api_path("/config"), "/api/config");
        assert_eq!(rewrite_nested_hex_api_path("/events"), "/api/events");
        assert_eq!(
            rewrite_nested_hex_api_path("/my/profile"),
            "/api/my/profile"
        );
        assert_eq!(rewrite_nested_hex_api_path("/healthz"), "/healthz");
        assert_eq!(
            rewrite_nested_hex_api_path("/uploads/avatars/a.png"),
            "/uploads/avatars/a.png"
        );
        assert_eq!(
            rewrite_nested_hex_api_path("/hexgate/expired-notice.mp4"),
            "/hexgate/expired-notice.mp4"
        );
    }

    #[tokio::test]
    async fn embedded_hexgate_html_responses_bypass_spa_fallback_rejection() {
        let app = Router::new()
            .route(
                "/api/hex/plugins/hdhaven/ui-assets/index.html",
                get(|| async {
                    let mut resp =
                        (StatusCode::OK, "<!DOCTYPE html><h1>HDHaven</h1>").into_response();
                    resp.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_static("text/html; charset=utf-8"),
                    );
                    resp.extensions_mut().insert(EmbeddedHexgateResponse);
                    resp
                }),
            )
            .fallback(get(|| async {
                let mut resp = (StatusCode::OK, "<!DOCTYPE html><div>SPA</div>").into_response();
                resp.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                );
                resp
            }))
            .layer(middleware::from_fn(reject_unmatched_api_path));

        let ui_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/hex/plugins/hdhaven/ui-assets/index.html?ticket=test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ui_resp.status(), StatusCode::OK);
        let ui_body = axum::body::to_bytes(ui_resp.into_body(), 4096)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&ui_body).unwrap().contains("HDHaven"));

        let unmatched_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unmatched_resp.status(), StatusCode::NOT_FOUND);
    }
}
