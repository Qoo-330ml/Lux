//! Full Axum 0.8 REST API router, isolated 302 playback + Emby proxy router, OpenAPI/MCP, and static SPA hosting.
//!
//! Modularized cleanly across cohesive domain routers matching Go `internal/server/router.go`:
//! - `auth_sys`: Auth, session, SSE events, user preferences, dashboard, config, logs, system & shortcuts
//! - `p115_strm`: 302 engine, 115 Cookie/OpenAPI, accounts, direct cache, tasks, STRM & upload queue
//! - `organizer_sub`: Organizer, episode plans, media pipelines, link inspect, subscriptions, sources & downloaders
//! - `files_storage`: Storages, multi-driver file manager, share transfers & delayed pending deletions
//! - `emby_segments`: Emby/Lux monitor, risk events, users/expiry/groups, invites & media segments
//! - `economy_pay`: User portal economy (`/api/my/*`), admin points, public & admin payment
//! - `hexpool_pt_mcp`: HexPool collaborative assist, PT custom adapters & extension sync, OpenAPI & MCP
//! - `plugins`: Multi-cloud storage, source & downloader plugin instance registry

pub(crate) mod auth_sys;
mod economy_pay;
pub(crate) mod emby_segments;
mod files_storage;
pub(crate) mod hexpool_pt_mcp;
pub mod media_requests;
pub(crate) mod organizer_sub;
mod p115_strm;
mod plugins;

use std::path::PathBuf;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS,
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ORIGIN, VARY,
};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::json;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate as _};
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

use crate::emby_proxy;
use crate::redirect302;
use crate::state::AppState;

/// Standard JSON 200 OK helper for domain route handlers.
pub(crate) fn api_ok(data: impl Serialize) -> Response {
    (StatusCode::OK, Json(data)).into_response()
}

pub(crate) fn api_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

/// Verify an external webhook/automation API token in constant time, or accept a valid Admin JWT
/// bearer token.
///
/// When embedded in Lux (`state.host_api_tokens()` is wired), verification delegates exclusively
/// to Lux's unified scoped API token store for `required_scope` (returning 503 if no token with
/// that scope is configured, or 401 on missing/invalid/insufficiently-scoped credentials).
/// In standalone mode, verifies `system.webhook_api_key` in constant time and fails closed (503)
/// when unconfigured.
pub(crate) async fn verify_scoped_token_or_admin(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    query_key: Option<&str>,
    required_scope: hexgate_core::HostApiTokenScope,
) -> Result<(), Response> {
    if let Some(bearer) = crate::auth::extract_bearer_header(headers)
        && let Ok(claims) = crate::auth::decode_token(&state.jwt_secret(), &bearer)
        && claims.role == "admin"
    {
        return Ok(());
    }

    let presented = headers
        .get("x-api-key")
        .or_else(|| headers.get("x-webhook-key"))
        .or_else(|| headers.get("x-lux-api-key"))
        .or_else(|| headers.get("x-emby-token"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| crate::auth::extract_bearer_header(headers))
        .or_else(|| {
            query_key
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });

    if let Some(bridge) = state.host_api_tokens() {
        return match bridge
            .verify_token(presented.as_deref(), required_scope)
            .await
        {
            hexgate_core::HostApiTokenCheck::Authorized => Ok(()),
            hexgate_core::HostApiTokenCheck::NotConfigured => Err(api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "no API token with required scope is configured",
            )),
            hexgate_core::HostApiTokenCheck::Unauthorized => {
                Err(api_err(StatusCode::UNAUTHORIZED, "invalid or missing API key"))
            }
        };
    }

    let expected = state.config.read().system.webhook_api_key.trim().to_owned();
    if expected.is_empty() {
        return Err(api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "webhook_api_key is not configured",
        ));
    }

    match presented {
        Some(k) if crate::auth::constant_time_eq(k.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(api_err(StatusCode::UNAUTHORIZED, "invalid or missing API key")),
    }
}

async fn api_not_found() -> Response {
    api_err(StatusCode::NOT_FOUND, "api route not found")
}

async fn playback_healthz(State(state): State<AppState>) -> Response {
    api_ok(json!({
        "status": "ok",
        "engine": "hexgate-rs",
        "role": "playback",
        "version": env!("CARGO_PKG_VERSION"),
        "pool": state.pool115.stats(),
    }))
}

/// Middleware that enforces Go-compatible `Cache-Control` headers for SPA static assets:
/// - HTML / `index.html` SPA fallback -> always `no-cache` (never long-cached)
/// - Non-2xx responses (e.g. `404` missing `/assets/*` chunk) -> never long-cached (`no-store` for 4xx/5xx)
/// - `2xx` non-HTML `/assets/*` -> `public, max-age=31536000, immutable`
/// - Other `2xx` static assets -> `public, max-age=86400`
async fn spa_cache_control_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let mut resp = next.run(req).await;

    if path.starts_with("/api/")
        || path.starts_with("/d/")
        || path.starts_with("/strm/")
        || path == "/healthz"
    {
        return resp;
    }

    if resp.headers().contains_key(CACHE_CONTROL) {
        return resp;
    }

    let is_html = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));

    let cc = if is_html || path == "/" || path.ends_with("/index.html") {
        Some(HeaderValue::from_static("no-cache"))
    } else if !resp.status().is_success() {
        if resp.status().is_client_error() || resp.status().is_server_error() {
            Some(HeaderValue::from_static("no-store"))
        } else {
            None
        }
    } else if path.starts_with("/assets/") {
        Some(HeaderValue::from_static("public, max-age=31536000, immutable"))
    } else {
        Some(HeaderValue::from_static("public, max-age=86400"))
    };
    if let Some(cc) = cc {
        resp.headers_mut().insert(CACHE_CONTROL, cc);
    }
    resp
}

/// Wave 13 CORS middleware matching Go `internal/server/middleware.go`:
/// - Sandboxed plugin iframe requests (`Origin: null` on `/third-party-tools/plugin/*` or `/api/plugins/*`)
///   receive `Access-Control-Allow-Origin: null`, `Access-Control-Allow-Credentials: true`, `Vary: Origin`,
///   and non-wildcard `Access-Control-Allow-Headers` so browser credential rules are strictly respected.
/// - All other requests receive standard wildcard CORS (`Access-Control-Allow-Origin: *`, never with credentials).
fn is_sandboxed_plugin_iframe_path(path: &str) -> bool {
    path.starts_with("/third-party-tools/plugin/") || path.starts_with("/api/plugins/")
}

async fn cors_middleware(req: Request, next: Next) -> Response {
    let origin_is_null = req
        .headers()
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("null"));
    let path = req.uri().path().to_owned();
    let is_preflight = *req.method() == Method::OPTIONS;
    let requested_headers = req
        .headers()
        .get(ACCESS_CONTROL_REQUEST_HEADERS)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let use_opaque_credentials = origin_is_null && is_sandboxed_plugin_iframe_path(&path);

    let mut resp = if is_preflight {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };

    let hdrs = resp.headers_mut();
    if use_opaque_credentials {
        hdrs.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("null"));
        hdrs.insert(
            ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        let needs_vary_origin = hdrs
            .get_all(VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .all(|v| !v.split(',').any(|p| p.trim().eq_ignore_ascii_case("origin")));
        if needs_vary_origin {
            hdrs.append(VARY, HeaderValue::from_static("Origin"));
        }
        let allow_headers = requested_headers
            .as_deref()
            .and_then(|h| HeaderValue::from_str(h).ok())
            .unwrap_or_else(|| {
                HeaderValue::from_static("Content-Type, Authorization, X-Requested-With")
            });
        hdrs.insert(ACCESS_CONTROL_ALLOW_HEADERS, allow_headers);
    } else {
        hdrs.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
        hdrs.remove(ACCESS_CONTROL_ALLOW_CREDENTIALS);
        let allow_headers = requested_headers
            .as_deref()
            .and_then(|h| HeaderValue::from_str(h).ok())
            .unwrap_or_else(|| HeaderValue::from_static("*"));
        hdrs.insert(ACCESS_CONTROL_ALLOW_HEADERS, allow_headers);
    }
    hdrs.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS"),
    );
    if is_preflight {
        hdrs.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    }

    resp
}

/// Wave 17 P2: Scope `:2083` playback-port CORS strictly to Hexgate playback/resolve routes
/// (`/d/*`, `/strm/*`, `/api/v1/resolve`, `/api/v1/hls/*`) so proxied Emby/Lux upstream requests
/// (including Lux `/api/v1/*` and `OPTIONS` preflights / upstream CORS headers) pass through untouched.
fn is_playback_cors_path(path: &str) -> bool {
    path == "/d"
        || path.starts_with("/d/")
        || path == "/strm"
        || path.starts_with("/strm/")
        || path == "/api/v1/resolve"
        || path == "/api/v1/hls"
        || path.starts_with("/api/v1/hls/")
}

async fn playback_cors_middleware(req: Request, next: Next) -> Response {
    if !is_playback_cors_path(req.uri().path()) {
        return next.run(req).await;
    }
    cors_middleware(req, next).await
}

/// Embedded CORS middleware when hosted under Lux (`/api/hex/*`):
/// only applies CORS on sandboxed plugin iframes (`Origin: null` on `/api/plugins/*`)
/// and PT browser extension sync endpoints (`/api/pt/extension/*`), leaving Lux's
/// same-origin cookie-authenticated management APIs strictly same-origin.
async fn embedded_cors_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let needs_cors = is_sandboxed_plugin_iframe_path(path)
        || path.starts_with("/api/pt/extension/");
    if !needs_cors {
        return next.run(req).await;
    }
    cors_middleware(req, next).await
}

/// P0-08: Wrap `text/event-stream` responses so they terminate immediately when `state.shutdown_tx`
/// broadcasts `true`, preventing `axum::serve(...).with_graceful_shutdown(...)` from deadlocking on
/// open SSE connections, and ensure `X-Accel-Buffering: no` is always set for reverse proxies.
async fn shutdown_aware_sse_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let resp = next.run(req).await;
    let is_sse = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
    if !is_sse {
        return resp;
    }

    let sse_shutdown_rx = state.sse_shutdown_rx();
    let main_shutdown_rx = state.shutdown_rx();
    let (mut parts, body) = resp.into_parts();
    parts.headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    parts
        .headers
        .entry(CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static("no-cache, no-transform"));
    let stream = futures_util::stream::unfold(
        (body.into_data_stream(), sse_shutdown_rx, main_shutdown_rx),
        |(mut inner, mut sse_rx, mut main_rx)| async move {
            if *sse_rx.borrow() || *main_rx.borrow() {
                return None;
            }
            tokio::select! {
                biased;
                changed = sse_rx.changed() => {
                    if changed.is_err() || *sse_rx.borrow() {
                        None
                    } else {
                        inner.next().await.map(|item| (item, (inner, sse_rx, main_rx)))
                    }
                }
                changed = main_rx.changed() => {
                    if changed.is_err() || *main_rx.borrow() {
                        None
                    } else {
                        inner.next().await.map(|item| (item, (inner, sse_rx, main_rx)))
                    }
                }
                item = inner.next() => item.map(|chunk| (chunk, (inner, sse_rx, main_rx))),
            }
        },
    );
    Response::from_parts(parts, Body::from_stream(stream))
}

/// Detect the pre-built frontend SPA directory (env `HEXGATE_WEB_DIST` or standard relative paths).
fn detect_web_dist_dir() -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("HEXGATE_WEB_DIST") {
        let p = PathBuf::from(env_dir);
        if p.join("index.html").is_file() {
            return Some(p);
        }
    }
    let candidates = [
        PathBuf::from("frontend/dist"),
        PathBuf::from("../frontend/dist"),
        PathBuf::from("/app/frontend/dist"),
        PathBuf::from("web/dist"),
        PathBuf::from("../web/dist"),
        PathBuf::from("data/web/dist"),
    ];
    candidates
        .into_iter()
        .find(|c| c.join("index.html").is_file())
}

/// Resolve and ensure the canonical user avatar directory matching Go `internal/server/static.go`
/// (shared with `auth_sys.rs` so uploads and static reads always target the exact same directory):
/// 1. Explicit `HEXGATE_AVATARS_DIR` env override (if non-empty)
/// 2. `<data_dir>/avatars` (Go `filepath.Join(filepath.Dir(configPath), "avatars")`)
pub(crate) fn ensure_avatars_dir(data_dir: &std::path::Path) -> PathBuf {
    if let Ok(env_dir) = std::env::var("HEXGATE_AVATARS_DIR")
        && !env_dir.trim().is_empty()
    {
        let p = PathBuf::from(env_dir.trim());
        let _ = std::fs::create_dir_all(&p);
        return p;
    }
    let base = if data_dir.as_os_str().is_empty() {
        std::path::Path::new("./data")
    } else {
        data_dir
    };
    let dir = base.join("avatars");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn is_safe_single_avatar_filename(raw_uri_path: &str, extracted_path: &str) -> bool {
    let raw_suffix = raw_uri_path
        .strip_prefix("/uploads/avatars/")
        .unwrap_or("");
    if raw_suffix.is_empty()
        || raw_suffix == "."
        || raw_suffix == ".."
        || raw_suffix.contains('/')
        || raw_suffix.contains('\\')
        || raw_suffix.contains("..")
    {
        return false;
    }
    let raw_low = raw_suffix.to_ascii_lowercase();
    if raw_low.contains("%2f") || raw_low.contains("%5c") || raw_low.contains("%00") {
        return false;
    }

    let filename = extracted_path.trim();
    !(filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains("..")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0'))
}

fn avatar_content_type(filename: &str) -> &'static str {
    let low = filename.to_ascii_lowercase();
    if low.ends_with(".png") {
        "image/png"
    } else if low.ends_with(".jpg") || low.ends_with(".jpeg") {
        "image/jpeg"
    } else if low.ends_with(".webp") {
        "image/webp"
    } else if low.ends_with(".gif") {
        "image/gif"
    } else if low.ends_with(".avif") {
        "image/avif"
    } else {
        "application/octet-stream"
    }
}

/// Strictly single-segment avatar file handler matching Go `serveUploadedAvatar` (`GET /uploads/avatars/:filename`).
/// Rejects nested subpaths, encoded slashes, parent traversal (`..`), directories, and escaping symlinks with `404`.
async fn serve_uploaded_avatar(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    AxumPath(path_param): AxumPath<String>,
) -> Response {
    if !is_safe_single_avatar_filename(uri.path(), &path_param) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let filename = path_param.trim();
    let avatars_dir = ensure_avatars_dir(&state.data_dir());
    let Ok(canonical_dir) = tokio::fs::canonicalize(&avatars_dir).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let candidate = canonical_dir.join(filename);
    let Ok(canonical_file) = tokio::fs::canonicalize(&candidate).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if canonical_file.parent() != Some(canonical_dir.as_path()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(meta) = tokio::fs::metadata(&canonical_file).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !meta.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }

    let content_type = avatar_content_type(filename);
    let len_str = meta.len().to_string();
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let Ok(bytes) = tokio::fs::read(&canonical_file).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        Body::from(bytes)
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, len_str)
        .header(CACHE_CONTROL, "public, max-age=86400")
        .header("x-content-type-options", "nosniff")
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Build the strictly isolated `:2083` Playback + Emby Reverse Proxy router (P0-03).
///
/// Mounts ONLY:
/// - `/healthz`
/// - `/hexgate/expired-notice.mp4`
/// - 302 playback & resolution routes (`/d/*`, `/strm/api/302`, `/api/v1/resolve`, `/api/v1/hls/*`)
/// - Native Axum Emby/Jellyfin HTTP + WebSocket reverse proxy
///
/// NEVER mounts `/api/*` management endpoints or the admin SPA.
pub fn build_playback_router(state: AppState) -> Router {
    build_playback_router_for_server(state, None)
}

fn build_playback_core_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/hexgate/expired-notice.mp4",
            get(redirect302::serve_expired_notice).head(redirect302::serve_expired_notice),
        )
        .route(
            "/d/pickcode/{pick_code}",
            get(redirect302::redirect_by_pickcode).head(redirect302::redirect_by_pickcode),
        )
        .route(
            "/d/pickcode/{pick_code}/{*name}",
            get(redirect302::redirect_by_pickcode_with_name)
                .head(redirect302::redirect_by_pickcode_with_name),
        )
        .route(
            "/d/{storage}/{*path}",
            get(redirect302::redirect_by_storage_path).head(redirect302::redirect_by_storage_path),
        )
        .route(
            "/strm/api/302",
            get(redirect302::redirect_legacy_strm_302).head(redirect302::redirect_legacy_strm_302),
        )
        .route(
            "/api/v1/resolve",
            get(redirect302::resolve_json_get).post(redirect302::resolve_json_post),
        )
        .route("/api/v1/hls/{pick_code}", get(redirect302::resolve_cloud_hls))
}

/// Build an isolated Playback + Emby Reverse Proxy router targeting either the primary Emby server
/// (`None`) or an `EmbyConfig.additional_servers[index]` entry (`Some(index)`).
pub fn build_playback_router_for_server(
    state: AppState,
    target_server_index: Option<usize>,
) -> Router {
    build_playback_core_routes()
        .route("/healthz", get(playback_healthz))
        // Management `/api/*` routes are NEVER mounted on the playback router; any non-Hexgate
        // `/api/*` request (such as Lux `/api/v1/*` or Emby/Jellyfin plugin endpoints) falls
        // through transparently to the upstream media server reverse proxy, matching Go Caddy.
        .fallback_service(emby_proxy::emby_proxy_router(target_server_index).with_state(state.clone()))
        .layer(middleware::from_fn(playback_cors_middleware))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Build the pure 302 playback & resolution router for in-process Lux embedding (`:8097`).
///
/// Mounts ONLY Hexgate's 302 playback, expired-notice, resolve, and cloud HLS routes —
/// deliberately omits the standalone Emby reverse proxy fallback (B6 removed in Lux fusion).
pub fn build_embedded_playback_router(state: AppState) -> Router {
    build_playback_core_routes()
        .layer(middleware::from_fn(playback_cors_middleware))
        .with_state(state)
}

/// Build the optional standalone compatibility `:2083` pure 302 playback router in Lux-embedded mode.
///
/// Includes `/healthz` alongside the 302 playback routes, with NO Emby reverse proxy fallback.
pub fn build_embedded_compat_playback_router(state: AppState) -> Router {
    build_playback_core_routes()
        .route("/healthz", get(playback_healthz))
        .layer(middleware::from_fn(playback_cors_middleware))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Build the uploaded-avatar static handler router (`/uploads/avatars/{*path}`).
pub fn build_uploaded_avatars_router(state: AppState) -> Router {
    let _ = ensure_avatars_dir(&state.data_dir());
    Router::new()
        .route(
            "/uploads/avatars/{*path}",
            get(serve_uploaded_avatar).head(serve_uploaded_avatar),
        )
        .with_state(state)
}

fn build_management_routes(state: &AppState) -> Router<AppState> {
    let _ = ensure_avatars_dir(&state.data_dir());
    Router::new()
        .merge(auth_sys::routes())
        .merge(p115_strm::routes())
        .merge(organizer_sub::routes())
        .merge(files_storage::routes())
        .merge(emby_segments::routes())
        .merge(economy_pay::routes())
        .merge(media_requests::routes())
        .merge(hexpool_pt_mcp::routes())
        .merge(plugins::routes())
        // P0 #24: Unified scheduler routes (admin-authed inside handlers via `AdminAuth`)
        .route("/api/tasks/scheduler", get(p115_strm::list_scheduler_tasks))
        .route(
            "/api/tasks/scheduler/{id}/run",
            post(p115_strm::run_scheduler_task),
        )
        .route(
            "/hexgate/expired-notice.mp4",
            get(redirect302::serve_expired_notice).head(redirect302::serve_expired_notice),
        )
        .route(
            "/uploads/avatars/{*path}",
            get(serve_uploaded_avatar).head(serve_uploaded_avatar),
        )
}

/// Build the embedded Hexgate management API router mounted inside Lux under `/api/hex/*`.
///
/// Expects Lux's mount middleware to rewrite `/<rest>` -> `/api/<rest>` (or `/healthz` directly)
/// and attach `EmbeddedAuthPrincipal` for authenticated Lux sessions/API keys.
///
/// Note: Intentionally omits an inner `CompressionLayer` because Lux's outer HTTP router already
/// applies response compression (avoiding double-gzip overhead and broken ETag/Content-Length).
pub fn build_embedded_api_router(state: AppState) -> Router {
    build_management_routes(&state)
        .route("/api/{*rest}", any(api_not_found))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            shutdown_aware_sse_middleware,
        ))
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
        .layer(middleware::from_fn(embedded_cors_middleware))
        .with_state(state)
}

/// Build the full Hexgate Axum management router (`:2084`) with automatic frontend SPA discovery.
pub fn build_router(state: AppState) -> Router {
    build_router_with_spa_dir(state, detect_web_dist_dir())
}

/// Build the full Hexgate Axum management router (`:2084`) with an explicit optional frontend SPA static directory.
///
/// Includes Gzip compression (skipping `text/event-stream`), SPA `Cache-Control` headers,
/// and graceful-shutdown-aware SSE termination.
///
/// Auth note: All management route authentication in `hexgate-server` is extractor-based
/// (`AdminAuth` / `UserAuth`) rather than router-layer middleware.
/// - Public Emby image proxy routes (`/api/emby/fanart`, `/api/emby/user-avatar/{user_id}`,
///   `/api/emby/monitor/poster/{item_id}`) are mounted by `emby_segments::routes()` without
///   `AdminAuth` so `<img>` tags & notification cards never 401.
/// - Unified scheduler routes (`GET /api/tasks/scheduler`, `POST /api/tasks/scheduler/{id}/run`)
///   are registered here statically so they take precedence over `/api/tasks/{task_type}`.
pub fn build_router_with_spa_dir(state: AppState, spa_dir: Option<PathBuf>) -> Router {
    let mut router = build_management_routes(&state);

    if let Some(dir) = spa_dir {
        let index_html = dir.join("index.html");
        if index_html.is_file() {
            // Never let unmatched /api/* endpoints or missing /assets/* chunks silently fall back
            // to SPA 200 index.html (which would poison browser caches with immutable HTML).
            router = router
                .route("/api/{*rest}", any(api_not_found))
                .nest_service("/assets", ServeDir::new(dir.join("assets")))
                .fallback_service(ServeDir::new(&dir).fallback(ServeFile::new(index_html)));
        }
    }

    let compression_predicate = DefaultPredicate::new()
        .and(NotForContentType::new("text/event-stream"))
        .and(NotForContentType::new("video/"))
        .and(NotForContentType::new("audio/"));

    router
        .layer(middleware::from_fn(spa_cache_control_middleware))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            shutdown_aware_sse_middleware,
        ))
        .layer(
            CompressionLayer::new()
                .gzip(true)
                .compress_when(compression_predicate),
        )
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
        .layer(middleware::from_fn(cors_middleware))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_db::Database;
    use tower::ServiceExt;

    #[tokio::test]
    async fn cors_preflight_sets_access_control_max_age_600() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = build_router_with_spa_dir(state, None);

        // PT extension preflight
        let pt_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/pt/extension/ping")
                    .header(ORIGIN, "chrome-extension://abcdefghijklmnop")
                    .header(
                        ACCESS_CONTROL_REQUEST_HEADERS,
                        "Authorization, X-Sync-Token, Content-Type",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pt_resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            pt_resp
                .headers()
                .get(ACCESS_CONTROL_MAX_AGE)
                .and_then(|v| v.to_str().ok()),
            Some("600")
        );
        assert_eq!(
            pt_resp
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );

        // Sandboxed plugin iframe preflight (Origin: null) also caches preflight for 600s
        let iframe_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/plugins/demo/ui-assets/index.html")
                    .header(ORIGIN, "null")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(iframe_resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            iframe_resp
                .headers()
                .get(ACCESS_CONTROL_MAX_AGE)
                .and_then(|v| v.to_str().ok()),
            Some("600")
        );
        assert_eq!(
            iframe_resp
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("null")
        );
    }

    #[tokio::test]
    async fn avatar_dir_priority_and_single_segment_path_guard() {
        let dir = tempfile::tempdir().unwrap();
        let spa_dir = dir.path().join("spa");
        std::fs::create_dir_all(&spa_dir).unwrap();
        std::fs::write(spa_dir.join("index.html"), "<html>spa</html>").unwrap();

        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path.clone(), db).await.unwrap();

        // <config_dir>/avatars MUST take priority over any legacy relative path
        let resolved_dir = ensure_avatars_dir(&state.data_dir());
        assert_eq!(resolved_dir, dir.path().join("avatars"));

        // Write a valid single-segment avatar AND a nested file + sibling secret file
        std::fs::write(resolved_dir.join("user1.png"), b"\x89PNG\r\n\x1a\navatar").unwrap();
        let nested_dir = resolved_dir.join("sub");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(nested_dir.join("nested.png"), b"nested-secret").unwrap();
        std::fs::write(dir.path().join("secret.txt"), b"top-secret").unwrap();

        let app = build_router_with_spa_dir(state, Some(spa_dir));

        // 1. Valid single-segment avatar succeeds (GET + HEAD)
        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/uploads/avatars/user1.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(
            ok_resp.headers().get(CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(
            ok_resp.headers().get(CACHE_CONTROL).unwrap(),
            "public, max-age=86400"
        );
        let body = axum::body::to_bytes(ok_resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), b"\x89PNG\r\n\x1a\navatar");

        let head_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/uploads/avatars/user1.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert!(axum::body::to_bytes(head_resp.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());

        // 2. Nested subpath, parent traversal, encoded slashes, and directory MUST return 404 (not SPA 200!)
        for bad_uri in [
            "/uploads/avatars/sub/nested.png",
            "/uploads/avatars/sub",
            "/uploads/avatars/..%2Fsecret.txt",
            "/uploads/avatars/%2e%2e%2fsecret.txt",
            "/uploads/avatars/sub%5Cnested.png",
            "/uploads/avatars/.",
        ] {
            let r = app
                .clone()
                .oneshot(Request::builder().uri(bad_uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::NOT_FOUND,
                "expected 404 for invalid avatar path {bad_uri}"
            );
        }
    }

    #[tokio::test]
    async fn wave17_p2_playback_port_cors_scoped_to_playback_apis_and_passthroughs_emby() {
        let upstream = Router::new()
            .route(
                "/emby/Users/AuthenticateByName",
                any(|method: Method| async move {
                    let is_opt = method == Method::OPTIONS;
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(ACCESS_CONTROL_ALLOW_ORIGIN, "https://emby.client.example")
                        .header(ACCESS_CONTROL_ALLOW_CREDENTIALS, "true")
                        .header(
                            "x-upstream-preflight",
                            if is_opt { "yes" } else { "no" },
                        )
                        .body(Body::from(if is_opt { "preflight-ok" } else { "post-ok" }))
                        .unwrap()
                }),
            )
            .route(
                "/emby/System/Info/Public",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "application/json")
                        .header(ACCESS_CONTROL_ALLOW_ORIGIN, "https://emby.client.example")
                        .header(ACCESS_CONTROL_ALLOW_CREDENTIALS, "true")
                        .body(Body::from(r#"{"ServerName":"MockEmby"}"#))
                        .unwrap()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let emby_url = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, upstream).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = emby_url;
        }
        let app = build_playback_router(state);

        // 1. /d/*, /strm/*, /api/v1/* preflight requests receive Hexgate CORS 204
        for cors_path in [
            "/d/pickcode/abc123",
            "/strm/api/302",
            "/api/v1/resolve",
            "/api/v1/hls/abc123",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::OPTIONS)
                        .uri(cors_path)
                        .header(ORIGIN, "https://player.example")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::NO_CONTENT,
                "expected 204 CORS preflight for {cors_path}"
            );
            assert_eq!(
                resp.headers()
                    .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some("*")
            );
        }

        // 2. Proxied Emby OPTIONS preflight MUST pass through untouched to upstream Emby
        let emby_opt = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/emby/Users/AuthenticateByName")
                    .header(ORIGIN, "https://emby.client.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(emby_opt.status(), StatusCode::OK);
        assert_eq!(
            emby_opt
                .headers()
                .get("x-upstream-preflight")
                .and_then(|v| v.to_str().ok()),
            Some("yes")
        );
        assert_eq!(
            emby_opt
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://emby.client.example")
        );
        assert_eq!(
            emby_opt
                .headers()
                .get(ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );

        // 3. Proxied Emby GET response preserves upstream CORS headers without being overwritten to "*"
        let emby_get = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/emby/System/Info/Public")
                    .header(ORIGIN, "https://emby.client.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(emby_get.status(), StatusCode::OK);
        assert_eq!(
            emby_get
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://emby.client.example")
        );
        assert_eq!(
            emby_get
                .headers()
                .get(ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );

        srv_handle.abort();
    }

    #[tokio::test]
    async fn wave24_b1_assets_missing_chunk_404_no_immutable_and_spa_no_cache() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();

        let spa_dir = dir.path().join("spa");
        let assets_dir = spa_dir.join("assets");
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(
            spa_dir.join("index.html"),
            "<!doctype html><html><body>SPA</body></html>",
        )
        .unwrap();
        std::fs::write(assets_dir.join("app.js"), "console.log('ok');").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = build_router_with_spa_dir(state, Some(spa_dir));

        // 1. Missing /assets/missing.js MUST return 404 (never SPA 200 index.html) and MUST NOT carry immutable cache header
        let missing_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/missing.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        let missing_cc = missing_resp
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            !missing_cc.contains("immutable") && !missing_cc.contains("31536000"),
            "404 /assets/* response must never receive immutable long cache header, got: {missing_cc:?}"
        );

        // 2. Existing /assets/app.js returns 200 with immutable 1-year Cache-Control
        let asset_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/app.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(asset_resp.status(), StatusCode::OK);
        assert_eq!(
            asset_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );

        // 3. SPA client-side route falls back to index.html (200) with Cache-Control: no-cache
        let spa_resp = app
            .oneshot(
                Request::builder()
                    .uri("/settings/plugins")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spa_resp.status(), StatusCode::OK);
        assert_eq!(
            spa_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        let spa_ct = spa_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            spa_ct.to_ascii_lowercase().contains("text/html"),
            "SPA fallback should serve text/html, got: {spa_ct:?}"
        );
    }

    #[tokio::test]
    async fn playback_port_proxies_upstream_lux_api_v1_and_preserves_cors() {
        let upstream = Router::new()
            .route(
                "/api/v1/auth/settings",
                any(|method: Method| async move {
                    let is_opt = method == Method::OPTIONS;
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "application/json")
                        .header(ACCESS_CONTROL_ALLOW_ORIGIN, "https://lux.client.example")
                        .header(ACCESS_CONTROL_ALLOW_CREDENTIALS, "true")
                        .header("x-upstream-preflight", if is_opt { "yes" } else { "no" })
                        .body(Body::from(if is_opt {
                            ""
                        } else {
                            r#"{"server":"lux","auth":"ok"}"#
                        }))
                        .unwrap()
                }),
            )
            .route(
                "/api/v1/home/carousel",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"items":["carousel-1"]}"#))
                        .unwrap()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lux_url = format!("http://{}", listener.local_addr().unwrap());
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, upstream).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.config.write().emby.url = lux_url;
        let app = build_playback_router(state);

        // 1. Lux GET /api/v1/auth/settings proxies cleanly and preserves upstream CORS headers
        let settings_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/auth/settings")
                    .header(ORIGIN, "https://lux.client.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(settings_resp.status(), StatusCode::OK);
        assert_eq!(
            settings_resp
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://lux.client.example")
        );
        assert_eq!(
            settings_resp
                .headers()
                .get(ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        let body = axum::body::to_bytes(settings_resp.into_body(), 4096)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["server"], "lux");

        // 2. Lux OPTIONS /api/v1/auth/settings reaches upstream untouched (not hijacked with 204/*)
        let opt_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/v1/auth/settings")
                    .header(ORIGIN, "https://lux.client.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(opt_resp.status(), StatusCode::OK);
        assert_eq!(
            opt_resp
                .headers()
                .get("x-upstream-preflight")
                .and_then(|v| v.to_str().ok()),
            Some("yes")
        );
        assert_eq!(
            opt_resp
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://lux.client.example")
        );

        // 3. Lux GET /api/v1/home/carousel proxies through :2083
        let carousel_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/home/carousel")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(carousel_resp.status(), StatusCode::OK);

        // 4. Hexgate management routes (/api/config, /api/login) hit upstream (404), never Hexgate
        for mgmt_path in ["/api/config", "/api/login"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(mgmt_path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }

        srv_handle.abort();
    }

    #[tokio::test]
    async fn host_api_token_bridge_enforces_scopes_and_narrows_playback_auth() {
        use std::sync::Arc;

        use async_trait::async_trait;
        use hexgate_core::{HostApiTokenBridge, HostApiTokenCheck, HostApiTokenScope};

        struct StubHostTokenBridge;

        #[async_trait]
        impl HostApiTokenBridge for StubHostTokenBridge {
            async fn verify_token(
                &self,
                candidate: Option<&str>,
                scope: HostApiTokenScope,
            ) -> HostApiTokenCheck {
                match scope {
                    HostApiTokenScope::Admin => match candidate {
                        Some("tok-admin") => HostApiTokenCheck::Authorized,
                        _ => HostApiTokenCheck::Unauthorized,
                    },
                    HostApiTokenScope::ShareTransfer => match candidate {
                        Some("tok-share") => HostApiTokenCheck::Authorized,
                        _ => HostApiTokenCheck::Unauthorized,
                    },
                    HostApiTokenScope::Webhook => HostApiTokenCheck::NotConfigured,
                }
            }
        }

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let state = AppState::initialize(cfg_path, db).await.unwrap();
        state.config.write().system.webhook_api_key = "legacy-yaml-webhook".into();
        state.set_host_api_tokens(Some(Arc::new(StubHostTokenBridge)));

        let empty_headers = axum::http::HeaderMap::new();

        // 1. ShareTransfer accepts tok-share, rejects tok-admin and legacy yaml key.
        assert!(
            verify_scoped_token_or_admin(
                &state,
                &empty_headers,
                Some("tok-share"),
                HostApiTokenScope::ShareTransfer,
            )
            .await
            .is_ok()
        );
        let err_admin = verify_scoped_token_or_admin(
            &state,
            &empty_headers,
            Some("tok-admin"),
            HostApiTokenScope::ShareTransfer,
        )
        .await
        .unwrap_err();
        assert_eq!(err_admin.status(), StatusCode::UNAUTHORIZED);

        let err_legacy = verify_scoped_token_or_admin(
            &state,
            &empty_headers,
            Some("legacy-yaml-webhook"),
            HostApiTokenScope::ShareTransfer,
        )
        .await
        .unwrap_err();
        assert_eq!(err_legacy.status(), StatusCode::UNAUTHORIZED);

        // 2. Unconfigured Webhook scope fails closed with 503.
        let err_unconfigured = verify_scoped_token_or_admin(
            &state,
            &empty_headers,
            Some("tok-share"),
            HostApiTokenScope::Webhook,
        )
        .await
        .unwrap_err();
        assert_eq!(err_unconfigured.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 3. 302 playback auth accepts ONLY Admin-scoped token via bridge; rejects share & legacy webhook key.
        let ok_uri: axum::http::Uri = "/d/p115/movie.mkv?api_key=tok-admin".parse().unwrap();
        let ok_res = crate::auth::verify_playback_auth(
            &state,
            &empty_headers,
            &ok_uri,
            None,
            "p115",
            "pc1",
            "/movie.mkv",
        )
        .await;
        assert!(ok_res.is_ok());

        for rejected_key in ["tok-share", "legacy-yaml-webhook"] {
            let bad_uri: axum::http::Uri = format!("/d/p115/movie.mkv?api_key={rejected_key}")
                .parse()
                .unwrap();
            let bad_res = crate::auth::verify_playback_auth(
                &state,
                &empty_headers,
                &bad_uri,
                None,
                "p115",
                "pc1",
                "/movie.mkv",
            )
            .await;
            assert!(
                bad_res.is_err(),
                "playback auth must reject non-admin key {rejected_key} when host bridge is active"
            );
        }
    }
}
