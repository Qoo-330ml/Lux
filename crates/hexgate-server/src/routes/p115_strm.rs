//! Native 302 redirect engine, 115 Cookie & OpenAPI routes (multi-account sign-in, recycle bin,
//! offline downloads, binding generations), precision direct cache, STRM tasks/life-events,
//! unified non-blocking async task runtime (`/api/tasks/*`), and Upload queue.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header as http_header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use dashmap::{DashMap, DashSet};
use hexgate_core::config::{
    DEFAULT_TRANSFER_INBOX_DIR, OpenPlatformAccount, extract_cookie_field,
    normalize_rapid_cooldown_minutes, parse_user_id_from_uid,
};
use hexgate_core::{
    HexError, StorageDriver, StrmConfig, StrmTaskConfig, VfsKind, normalize_cloud_path,
};
use hexgate_db::{UploadRecordQuery, binding_scope_for_account, binding_scope_for_strm_task};
use hexgate_organizer::{
    LocalOrganizer, LocalOrganizerOptions, OrganizeRunOptions, OrganizerEngine, TmdbClient,
};
use hexgate_p115::{AccountInfo, Driver115, Open115Client, Pan115Client, QRCodeSession};
use hexgate_services::{HexPoolStmCandidate, normalize_storage_id};
use hexgate_sources::extract_magnet_info_hash;
use hexgate_strm::{
    AccountSyncTarget, StrmRunOptions, StrmRunReport, resolve_effective_task_for_driver,
    scoped_baseline_task_key_for_task,
};
use hexgate_upload::{
    TaskKind, TaskStatus, UploadRetryOptions, UploadRunOptions, is_retryable_upload_record,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::AdminAuth;
use crate::redirect302;
use crate::routes::api_err;
use crate::state::{AppState, CachedP115Avatar, ManualOfflineTrackEntry};

/// Short-lived OAuth state cache for `/api/115/open/authorize_url` -> `/api/115/open/callback`.
#[derive(Clone)]
struct PendingOpenOAuthState {
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    account_name: String,
    expires_at: Instant,
}

static OPEN115_OAUTH_STATES: OnceLock<DashMap<String, PendingOpenOAuthState>> = OnceLock::new();
static OPEN115_ACCOUNT_LOCKS: OnceLock<DashMap<String, Arc<tokio::sync::Mutex<()>>>> =
    OnceLock::new();
static RETRYING_UPLOAD_RECORDS: OnceLock<DashSet<(usize, i64)>> = OnceLock::new();

fn oauth_states() -> &'static DashMap<String, PendingOpenOAuthState> {
    OPEN115_OAUTH_STATES.get_or_init(DashMap::new)
}

fn open115_account_locks() -> &'static DashMap<String, Arc<tokio::sync::Mutex<()>>> {
    OPEN115_ACCOUNT_LOCKS.get_or_init(DashMap::new)
}

/// Derive a process-wide per-account serialization key for Open115 account info / token
/// refresh requests (matching Go `lockOpen115Account`).
fn open115_account_lock_key(account_name: &str, refresh_token: &str) -> String {
    let trimmed_acct = account_name.trim();
    if !trimmed_acct.is_empty() {
        return format!("acct:{}", trimmed_acct.to_ascii_lowercase());
    }
    let trimmed_rt = refresh_token.trim();
    if !trimmed_rt.is_empty() && !trimmed_rt.contains("***") {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        trimmed_rt.hash(&mut h);
        return format!("rt:{:016x}", h.finish());
    }
    "__default__".to_owned()
}

/// Return a cloneable per-account async mutex without holding the `DashMap` shard lock
/// across any `.await` point.
fn open115_account_lock(account_name: &str, refresh_token: &str) -> Arc<tokio::sync::Mutex<()>> {
    let key = open115_account_lock_key(account_name, refresh_token);
    open115_account_locks()
        .entry(key)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn retrying_upload_records() -> &'static DashSet<(usize, i64)> {
    RETRYING_UPLOAD_RECORDS.get_or_init(DashSet::new)
}

struct UploadRetryInflightGuard {
    key: (usize, i64),
}

impl UploadRetryInflightGuard {
    fn try_acquire(state: &AppState, record_id: i64) -> Option<Self> {
        let key = (Arc::as_ptr(&state.config) as usize, record_id);
        retrying_upload_records()
            .insert(key)
            .then_some(Self { key })
    }
}

impl Drop for UploadRetryInflightGuard {
    fn drop(&mut self) {
        retrying_upload_records().remove(&self.key);
    }
}

fn is_generic_115_ref(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    low.is_empty() || matches!(low.as_str(), "115" | "p115" | "dual115" | "115open")
}

pub fn routes() -> Router<AppState> {
    Router::new()
        // Native 302 Redirect Engine (replaces Caddy)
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
        .route(
            "/api/v1/hls/{pick_code}",
            get(redirect302::resolve_cloud_hls).head(redirect302::resolve_cloud_hls),
        )
        // 115 Cookie QR, Account Info, Sign-in, Folders, Binding Generations & OpenAPI
        .route("/api/115/qrcode/start", post(qr_start))
        .route("/api/115/qrcode/poll", post(qr_poll))
        .route("/api/115/qrcode/token", get(qr_token_get))
        .route("/api/115/qrcode/status", get(qr_status_get))
        .route(
            "/api/115/qrcode/result",
            get(qr_result_get).post(qr_result_post),
        )
        .route(
            "/api/115/cookie/account/info",
            get(p115_account_info_get).post(p115_account_info_post),
        )
        .route("/api/115/avatar/{uid}", get(p115_account_avatar))
        .route("/api/115/signin", post(p115_signin))
        .route("/api/115/folders", get(p115_folders))
        .route(
            "/api/115/binding-generations",
            get(p115_binding_generations),
        )
        // 115 Recycle Bin & Offline Downloads (Stage 2A Driver115)
        .route("/api/115/recycle/list", get(p115_recycle_list))
        .route("/api/115/recycle/clean", post(p115_recycle_clean))
        .route("/api/115/recycle/revert", post(p115_recycle_revert))
        .route("/api/115/offline/list", get(p115_offline_list))
        .route("/api/115/offline/add", post(p115_offline_add))
        .route("/api/115/offline/delete", post(p115_offline_delete))
        .route("/api/115/offline/clear", post(p115_offline_clear))
        // 115 Open Platform OAuth & QR
        .route("/api/115/open/qrcode/token", get(open115_qr_token))
        .route("/api/115/open/qrcode/status", post(open115_qr_status))
        .route("/api/115/open/qrcode/result", post(open115_qr_result))
        .route("/api/115/open/account/info", post(open115_account_info))
        .route("/api/115/open/authorize_url", get(open115_authorize_url))
        .route("/api/115/open/callback", get(open115_oauth_callback))
        .route("/api/accounts", get(list_accounts))
        // Direct Link Cache (GET list + precision single-key DELETE vs clear-all DELETE)
        .route(
            "/api/playback/direct-cache",
            get(direct_cache_list).delete(direct_cache_delete_query_or_all),
        )
        .route(
            "/api/playback/direct-cache/{*key}",
            delete(direct_cache_delete_by_path),
        )
        // Unified Async Tasks (STRM / Upload / Organize) + legacy /api/tasks/{index}/run
        .route("/api/tasks", get(list_strm_tasks))
        .route("/api/tasks/{task_type}", get(list_tasks_by_type))
        .route("/api/tasks/{task_type}/status", get(get_task_status))
        .route("/api/tasks/{task_type}/check", get(check_task_ready))
        .route("/api/tasks/{task_type}/progress", get(get_task_progress))
        .route("/api/tasks/{task_type}/run", post(run_strm_task_or_type))
        .route("/api/tasks/{task_type}/cancel", post(cancel_task_by_type))
        .route("/api/tasks/{task_type}/{index}/run", post(run_indexed_task))
        .route(
            "/api/tasks/{task_type}/{index}/cancel",
            post(cancel_indexed_task),
        )
        .route(
            "/api/tasks/{task_type}/{index}",
            delete(delete_indexed_task),
        )
        // STRM Records, Readiness Check & Incremental Life Events
        .route("/api/strm/check", get(check_strm_ready_endpoint))
        .route("/api/strm/records", get(list_strm_records))
        .route("/api/strm/life-events/sync", post(sync_life_events))
        .route("/api/strm/life-events/poll", post(sync_life_events))
        .route("/api/strm/life-events/status", get(life_events_status))
        .route("/api/strm/life-events/reset", post(life_events_reset))
        // Upload Queue, Progress, Records & Real-Driver Retry
        .route("/api/upload/progress", get(get_upload_progress))
        .route(
            "/api/upload/records",
            get(list_upload_records).delete(clear_upload_records),
        )
        .route("/api/upload/records/{id}/retry", post(retry_upload_record))
        .route("/api/upload/tasks/{index}/run", post(run_upload_task))
}

// =============================================================================
// 115 Cookie QR Login
// =============================================================================

pub(crate) const QR_SESSION_TTL: Duration = Duration::from_secs(15 * 60);
pub(crate) const MAX_QR_SESSIONS: usize = 256;

static QR_SESSION_CREATED_AT: OnceLock<DashMap<(usize, String), Instant>> = OnceLock::new();

fn qr_session_created_at() -> &'static DashMap<(usize, String), Instant> {
    QR_SESSION_CREATED_AT.get_or_init(DashMap::new)
}

/// Insert a 115 QR login session into `state.qr_sessions` after pruning expired (>15m) sessions
/// and trimming oldest entries beyond `MAX_QR_SESSIONS` (D6-P2-3).
pub(crate) fn insert_qr_session(
    qr_sessions: &DashMap<String, QRCodeSession>,
    sid: String,
    session: QRCodeSession,
) {
    insert_qr_session_with_limits(
        qr_sessions,
        sid,
        session,
        Instant::now(),
        Utc::now().timestamp(),
        QR_SESSION_TTL,
        MAX_QR_SESSIONS,
    );
}

/// Remove a 115 QR login session and its sidecar creation timestamp.
pub(crate) fn remove_qr_session(qr_sessions: &DashMap<String, QRCodeSession>, sid: &str) {
    let map_id = qr_sessions as *const DashMap<String, QRCodeSession> as usize;
    qr_sessions.remove(sid);
    qr_session_created_at().remove(&(map_id, sid.to_owned()));
}

fn insert_qr_session_with_limits(
    qr_sessions: &DashMap<String, QRCodeSession>,
    sid: String,
    session: QRCodeSession,
    now: Instant,
    now_unix: i64,
    ttl: Duration,
    max_entries: usize,
) {
    let map_id = qr_sessions as *const DashMap<String, QRCodeSession> as usize;
    let timestamps = qr_session_created_at();

    qr_sessions.retain(|k, s| {
        if let Some(created) = timestamps.get(&(map_id, k.clone())) {
            now.saturating_duration_since(*created.value()) <= ttl
        } else {
            s.time > 0 && now_unix.saturating_sub(s.time) <= ttl.as_secs() as i64
        }
    });
    timestamps.retain(|(id, k), created| {
        if now.saturating_duration_since(*created) > ttl {
            return false;
        }
        if *id == map_id && !qr_sessions.contains_key(k) {
            return false;
        }
        true
    });

    if max_entries > 0 {
        let target_len = if qr_sessions.contains_key(&sid) {
            max_entries
        } else {
            max_entries.saturating_sub(1)
        };
        if qr_sessions.len() > target_len {
            let mut entries: Vec<(String, u8, i128)> = qr_sessions
                .iter()
                .filter(|e| e.key() != &sid)
                .map(|e| {
                    let k = e.key().clone();
                    if let Some(created) = timestamps.get(&(map_id, k.clone())) {
                        let age_nanos =
                            now.saturating_duration_since(*created.value()).as_nanos() as i128;
                        (k, 1u8, -age_nanos)
                    } else {
                        (k, 0u8, e.value().time as i128)
                    }
                })
                .collect();
            entries.sort_by_key(|(_, bucket, ord)| (*bucket, *ord));
            let to_evict = qr_sessions.len().saturating_sub(target_len);
            for (old_key, _, _) in entries.into_iter().take(to_evict) {
                qr_sessions.remove(&old_key);
                timestamps.remove(&(map_id, old_key));
            }
        }
    }

    timestamps.insert((map_id, sid.clone()), now);
    qr_sessions.insert(sid, session);
}

#[derive(Deserialize, Default)]
struct QrStartReq {
    #[serde(default = "default_app")]
    app: String,
}

fn default_app() -> String {
    "web".into()
}

async fn qr_start(_auth: AdminAuth, State(state): State<AppState>, body: Bytes) -> Response {
    let req: QrStartReq = serde_json::from_slice(&body).unwrap_or_default();
    let app = if req.app.trim().is_empty() {
        default_app()
    } else {
        req.app.trim().to_owned()
    };
    match state.shared_qr_pan_client() {
        Ok(client) => match client.qrcode_start().await {
            Ok(session) => {
                insert_qr_session(&state.qr_sessions, session.uid.clone(), session.clone());
                Json(json!({
                    "state": true,
                    "session": session,
                    "data": session,
                    "app": app,
                }))
                .into_response()
            }
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        },
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn qr_token_get(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.shared_qr_pan_client() {
        Ok(client) => match client.qrcode_start().await {
            Ok(session) => {
                insert_qr_session(&state.qr_sessions, session.uid.clone(), session.clone());
                Json(json!({
                    "state": true,
                    "uid": session.uid,
                    "time": session.time,
                    "sign": session.sign,
                    "qrcode": session.qrcode,
                    "data": session,
                }))
                .into_response()
            }
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        },
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct QrStatusQuery {
    uid: String,
    #[serde(default)]
    time: i64,
    #[serde(default)]
    sign: String,
}

async fn qr_status_get(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<QrStatusQuery>,
) -> Response {
    let session = if q.time > 0 && !q.sign.trim().is_empty() {
        QRCodeSession {
            uid: q.uid,
            time: q.time,
            sign: q.sign,
            qrcode: String::new(),
        }
    } else if let Some(cached) = state.qr_sessions.get(q.uid.trim()) {
        cached.value().clone()
    } else {
        QRCodeSession {
            uid: q.uid,
            time: q.time,
            sign: q.sign,
            qrcode: String::new(),
        }
    };
    match state.shared_qr_pan_client() {
        Ok(client) => match client.qrcode_status(&session).await {
            Ok(status) => Json(json!({
                "state": true,
                "status": status.status,
                "msg": status.msg,
                "version": status.version,
                "data": status,
            }))
            .into_response(),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        },
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct QrPollReq {
    session: QRCodeSession,
    #[serde(default = "default_app")]
    app: String,
}

async fn qr_poll(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<QrPollReq>,
) -> Response {
    let app = if req.app.trim().is_empty() {
        default_app()
    } else {
        req.app.trim().to_owned()
    };
    match state.shared_qr_pan_client() {
        Ok(client) => match client.qrcode_status(&req.session).await {
            Ok(status) => {
                if status.status == 2 {
                    match client
                        .qrcode_login_with_app_detached(&req.session.uid, &app)
                        .await
                    {
                        Ok(cred) => {
                            let cookie_str = cred.to_cookie_header();
                            remove_qr_session(&state.qr_sessions, &req.session.uid);
                            Json(json!({
                                "state": true,
                                "status": status,
                                "cookie": cookie_str,
                                "uid": cred.uid,
                                "data": {
                                    "cookie": cookie_map_from_cred(&cred),
                                    "cookie_str": cookie_str,
                                    "uid": cred.uid,
                                }
                            }))
                            .into_response()
                        }
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                    }
                } else {
                    Json(json!({ "state": true, "status": status })).into_response()
                }
            }
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        },
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct QrResultReq {
    #[serde(default)]
    uid: String,
    #[serde(default = "default_app")]
    app: String,
    #[serde(default)]
    session: Option<QRCodeSession>,
    #[serde(default)]
    time: i64,
    #[serde(default)]
    sign: String,
}

async fn qr_result_get(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<QrResultReq>,
) -> Response {
    qr_result_inner(state, q).await
}

async fn qr_result_post(_auth: AdminAuth, State(state): State<AppState>, body: Bytes) -> Response {
    let req: QrResultReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("invalid qrcode result payload: {e}"),
            );
        }
    };
    qr_result_inner(state, req).await
}

async fn qr_result_inner(state: AppState, req: QrResultReq) -> Response {
    let app = if req.app.trim().is_empty() {
        default_app()
    } else {
        req.app.trim().to_owned()
    };
    let session = if let Some(s) = req.session {
        s
    } else {
        let uid = req.uid.trim();
        if uid.is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "uid or session is required");
        }
        if let Some(cached) = state.qr_sessions.get(uid) {
            cached.value().clone()
        } else {
            QRCodeSession {
                uid: uid.to_owned(),
                time: req.time,
                sign: req.sign,
                qrcode: String::new(),
            }
        }
    };

    let client = match state.shared_qr_pan_client() {
        Ok(c) => c,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    match client
        .qrcode_login_with_app_detached(&session.uid, &app)
        .await
    {
        Ok(cred) => build_qr_result_response(&state, &session.uid, cred).await,
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn build_qr_result_response(
    state: &AppState,
    session_uid: &str,
    cred: hexgate_p115::Credential,
) -> Response {
    let cookie_str = cred.to_cookie_header();
    remove_qr_session(&state.qr_sessions, session_uid);
    // Best-effort account info lookup using a fresh isolated direct client so the shared
    // anonymous QR Pan115Client is never mutated with a user's credential.
    let user_name = match Pan115Client::from_cookie(&cookie_str, None) {
        Ok(c) => {
            if let Ok(shared) = state.shared_qr_pan_client() {
                c.set_api_endpoints(shared.api_endpoints());
            }
            c.get_user()
                .await
                .ok()
                .map(|u| u.user_name)
                .unwrap_or_default()
        }
        Err(_) => String::new(),
    };
    let cookie_map = cookie_map_from_cred(&cred);
    Json(json!({
        "state": true,
        "cookie": cookie_str,
        "uid": cred.uid,
        "user_name": user_name,
        "data": {
            "cookie": cookie_map,
            "cookie_str": cookie_str,
            "uid": cred.uid,
            "user_name": user_name,
            "account_name": user_name,
        },
    }))
    .into_response()
}

fn cookie_map_from_cred(cred: &hexgate_p115::Credential) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("UID".into(), json!(cred.uid));
    m.insert("CID".into(), json!(cred.cid));
    m.insert("SEID".into(), json!(cred.seid));
    if !cred.kid.is_empty() {
        m.insert("KID".into(), json!(cred.kid));
    }
    Value::Object(m)
}

// =============================================================================
// 115 Account Info, Multi-Account Sign-In, Folders & Binding Generations
// =============================================================================

#[derive(Deserialize, Default)]
struct AccountInfoReq {
    #[serde(default)]
    cookie: String,
    #[serde(default, alias = "name")]
    account_name: String,
    #[serde(default)]
    #[allow(dead_code)]
    force: bool,
}

async fn p115_account_info_get(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<AccountInfoReq>,
) -> Response {
    p115_account_info_inner(state, q).await
}

async fn p115_account_info_post(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: AccountInfoReq = if body.is_empty() {
        AccountInfoReq::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid account info request: {e}"),
                );
            }
        }
    };
    p115_account_info_inner(state, req).await
}

async fn p115_account_info_inner(state: AppState, req: AccountInfoReq) -> Response {
    let raw_cookie = req.cookie.trim();
    let is_raw_unmasked = !raw_cookie.is_empty() && !raw_cookie.contains("***");
    let acct_name = req.account_name.trim();

    // 1. Direct raw cookie query (used when testing/inspecting a newly scanned or saved cookie).
    //    If it matches an active pooled driver for the same account, reuse the paced driver so
    //    rate-limiting & daily budget accounting remain authoritative (2 minimal calls).
    if is_raw_unmasked {
        let matched_pool_driver = if !acct_name.is_empty() {
            let cfg = state.config.read();
            find_configured_cookie_by_name(&cfg.cookies, acct_name).and_then(|(label, stored)| {
                if stored.trim() == raw_cookie {
                    state.pool115.driver_by_name(&label)
                } else {
                    None
                }
            })
        } else {
            None
        };

        let (label, info) = if let Some(driver) = matched_pool_driver {
            match driver.get_account_info().await {
                Ok(info) => (driver.account_name().to_owned(), info),
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        } else {
            let client = match Pan115Client::from_cookie(raw_cookie, None) {
                Ok(c) => c,
                Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
            };
            match client.get_account_info().await {
                Ok(info) => {
                    let lbl = if !acct_name.is_empty() {
                        acct_name.to_owned()
                    } else {
                        info.user_name.clone()
                    };
                    (lbl, info)
                }
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        };

        sync_account_vip_expire(&state, &label, acct_name, &info);
        return Json(build_account_info_json(&state, &label, &info)).into_response();
    }

    // 2. Named account lookup in Pool115 or configured cookies (handles masked cookies cleanly)
    if !acct_name.is_empty() {
        let norm_acct = normalize_storage_id(acct_name);
        if let Some(driver) = state.resolve_115_driver_strict(norm_acct) {
            let info = match driver.get_account_info().await {
                Ok(i) => i,
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            };
            sync_account_vip_expire(&state, driver.account_name(), acct_name, &info);
            return Json(build_account_info_json(
                &state,
                driver.account_name(),
                &info,
            ))
            .into_response();
        }
        // Fallback: check configured main/guest cookies matching `account_name` or index label
        let found_cookie = {
            let cfg = state.config.read();
            find_configured_cookie_by_name(&cfg.cookies, acct_name)
        };
        if let Some((label, cookie)) = found_cookie {
            let client = match Pan115Client::from_cookie(&cookie, None) {
                Ok(c) => c,
                Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
            };
            let info = match client.get_account_info().await {
                Ok(i) => i,
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            };
            sync_account_vip_expire(&state, &label, acct_name, &info);
            return Json(build_account_info_json(&state, &label, &info)).into_response();
        }
        if !is_generic_115_ref(norm_acct) {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("115 account not found: {acct_name}"),
            );
        }
    }

    // 3. Fallback to primary 115 driver
    let driver = match state.primary_115_or_err() {
        Ok(d) => d,
        Err(e) => return api_err(StatusCode::NOT_FOUND, e.to_string()),
    };
    let info = match driver.get_account_info().await {
        Ok(i) => i,
        Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    };
    sync_account_vip_expire(&state, driver.account_name(), acct_name, &info);
    Json(build_account_info_json(
        &state,
        driver.account_name(),
        &info,
    ))
    .into_response()
}

fn sync_account_vip_expire(
    state: &AppState,
    label: &str,
    requested_name: &str,
    info: &AccountInfo,
) {
    let vip_exp = info.effective_vip_expire_at();
    if !label.trim().is_empty() {
        let _ = state.pool115.update_account_vip_expire(label, vip_exp);
    }
    if !requested_name.trim().is_empty() && requested_name.trim() != label.trim() {
        let _ = state
            .pool115
            .update_account_vip_expire(requested_name.trim(), vip_exp);
    }
}

fn find_configured_cookie_by_name(
    cookies: &hexgate_core::CookiesConfig,
    target: &str,
) -> Option<(String, String)> {
    let want = target.trim();
    for (idx, acc) in cookies.main_cookies.iter().enumerate() {
        let label = if acc.name.trim().is_empty() {
            format!("主账号 #{}", idx + 1)
        } else {
            acc.name.trim().to_owned()
        };
        if !acc.cookie.trim().is_empty()
            && (label.eq_ignore_ascii_case(want) || acc.name.trim().eq_ignore_ascii_case(want))
        {
            return Some((label, acc.cookie.clone()));
        }
    }
    for (idx, acc) in cookies.guest_cookies.iter().enumerate() {
        let label = if acc.name.trim().is_empty() {
            format!("客号 #{}", idx + 1)
        } else {
            acc.name.trim().to_owned()
        };
        if !acc.cookie.trim().is_empty()
            && (label.eq_ignore_ascii_case(want) || acc.name.trim().eq_ignore_ascii_case(want))
        {
            return Some((label, acc.cookie.clone()));
        }
    }
    None
}

const MAX_P115_AVATAR_BYTES: usize = 1024 * 1024;
const MAX_P115_AVATAR_REDIRECTS: usize = 3;
const P115_AVATAR_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
const P115_AVATAR_NEGATIVE_TTL: Duration = Duration::from_secs(5 * 60);
const P115_AVATAR_BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn is_valid_115_uid(uid: &str) -> bool {
    let clean = uid.trim();
    !clean.is_empty() && clean.len() <= 20 && clean.bytes().all(|b| b.is_ascii_digit())
}

fn normalize_remote_avatar_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_owned()
    };
    if normalized.starts_with("http://") || normalized.starts_with("https://") {
        Some(normalized)
    } else {
        None
    }
}

fn build_p115_avatar_proxy_url(state: &AppState, uid: &str, raw_face_url: &str) -> String {
    let trimmed = raw_face_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("data:image/") {
        return trimmed.to_owned();
    }
    let clean_uid = uid.trim();
    let Some(normalized) = normalize_remote_avatar_url(trimmed) else {
        return String::new();
    };
    if !is_valid_115_uid(clean_uid) {
        return String::new();
    }
    state.remember_p115_avatar_url(clean_uid, &normalized);
    let digest = Sha256::digest(normalized.as_bytes());
    let version = hex::encode(&digest[..6]);
    format!("/api/115/avatar/{clean_uid}?v={version}")
}

fn detect_safe_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 2 && &bytes[0..2] == b"BM" {
        return Some("image/bmp");
    }
    if bytes.len() >= 4 && bytes.starts_with(b"\x00\x00\x01\x00") {
        return Some("image/x-icon");
    }
    if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis")
    {
        return Some("image/avif");
    }
    None
}

fn build_avatar_image_response(bytes: Bytes, content_type: &str) -> Response {
    let ct_val = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("image/jpeg"));
    (
        StatusCode::OK,
        [
            (http_header::CONTENT_TYPE, ct_val),
            (
                http_header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            ),
            (
                http_header::HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            ),
            (
                http_header::HeaderName::from_static("content-security-policy"),
                HeaderValue::from_static("default-src 'none'; sandbox"),
            ),
        ],
        bytes,
    )
        .into_response()
}

fn find_configured_cookie_by_uid(
    cookies: &hexgate_core::CookiesConfig,
    target_uid: &str,
) -> Option<String> {
    for acc in cookies
        .main_cookies
        .iter()
        .chain(cookies.guest_cookies.iter())
    {
        if !acc.cookie.trim().is_empty()
            && extract_115_uid_key(&acc.cookie).as_deref() == Some(target_uid)
        {
            return Some(acc.cookie.clone());
        }
    }
    None
}

enum ResolvedAvatarSource {
    Found(String),
    KnownAccountNoAvatar,
    UnknownAccount,
}

async fn resolve_configured_p115_face_url(state: &AppState, uid: &str) -> ResolvedAvatarSource {
    if let Some(driver) = state.pool115.driver_by_name(&format!("uid:{uid}")) {
        return match driver.get_user_info_cached(false).await {
            Ok(user) => match normalize_remote_avatar_url(&user.face) {
                Some(url) => ResolvedAvatarSource::Found(url),
                None => ResolvedAvatarSource::KnownAccountNoAvatar,
            },
            Err(_) => ResolvedAvatarSource::KnownAccountNoAvatar,
        };
    }

    let cookie_match = {
        let cfg = state.config.read();
        find_configured_cookie_by_uid(&cfg.cookies, uid)
    };
    if let Some(cookie) = cookie_match {
        if let Ok(client) = Pan115Client::from_cookie(&cookie, None)
            && let Ok(user) = client.get_user().await
            && let Some(url) = normalize_remote_avatar_url(&user.face)
        {
            return ResolvedAvatarSource::Found(url);
        }
        return ResolvedAvatarSource::KnownAccountNoAvatar;
    }

    let open_match = {
        let cfg = state.config.read();
        cfg.open_platform
            .accounts
            .iter()
            .find(|acc| {
                acc.user_id.trim() == uid
                    && (!acc.access_token.trim().is_empty() || !acc.refresh_token.trim().is_empty())
            })
            .cloned()
            .map(|acc| (acc, cfg.clone()))
    };
    if let Some((acc, full_cfg)) = open_match {
        if let Ok(client) = state.get_or_build_open115_client(&acc, &full_cfg)
            && let Ok(info) = client.get_user_info().await
            && let Some(url) = normalize_remote_avatar_url(&info.face)
        {
            return ResolvedAvatarSource::Found(url);
        }
        return ResolvedAvatarSource::KnownAccountNoAvatar;
    }

    ResolvedAvatarSource::UnknownAccount
}

async fn fetch_safe_remote_avatar(raw_url: &str) -> Result<(Bytes, &'static str), StatusCode> {
    fetch_safe_remote_avatar_inner(raw_url, false).await
}

async fn fetch_safe_remote_avatar_inner(
    raw_url: &str,
    allow_private_for_test: bool,
) -> Result<(Bytes, &'static str), StatusCode> {
    let initial = normalize_remote_avatar_url(raw_url).ok_or(StatusCode::BAD_GATEWAY)?;
    let mut current_url = url::Url::parse(&initial).map_err(|_| StatusCode::BAD_GATEWAY)?;

    for hop in 0..=MAX_P115_AVATAR_REDIRECTS {
        if !matches!(current_url.scheme(), "http" | "https") {
            return Err(StatusCode::BAD_GATEWAY);
        }
        if !allow_private_for_test && hexgate_core::is_private_or_local_url(current_url.as_str()) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let host = current_url.host_str().ok_or(StatusCode::BAD_GATEWAY)?;
        let port = current_url
            .port_or_known_default()
            .ok_or(StatusCode::BAD_GATEWAY)?;
        let resolved = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let addrs: Vec<std::net::SocketAddr> = resolved.collect();
        if addrs.is_empty() {
            return Err(StatusCode::BAD_GATEWAY);
        }
        if !allow_private_for_test
            && addrs
                .iter()
                .any(|addr| hexgate_core::is_private_or_local_ip(addr.ip()))
        {
            return Err(StatusCode::BAD_GATEWAY);
        }

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .no_proxy()
            .resolve_to_addrs(host, &addrs)
            .build()
            .map_err(|_| StatusCode::BAD_GATEWAY)?;

        let mut resp = send_avatar_get(&client, current_url.as_str(), None).await?;
        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            resp = send_avatar_get(&client, current_url.as_str(), Some("https://115.com/")).await?;
        }

        if resp.status().is_redirection() {
            if hop >= MAX_P115_AVATAR_REDIRECTS {
                return Err(StatusCode::BAD_GATEWAY);
            }
            let location = resp
                .headers()
                .get(http_header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(StatusCode::BAD_GATEWAY)?;
            current_url = current_url
                .join(location)
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            continue;
        }

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(StatusCode::NOT_FOUND);
        }
        if !resp.status().is_success() {
            return Err(StatusCode::BAD_GATEWAY);
        }

        if resp
            .content_length()
            .is_some_and(|len| len > MAX_P115_AVATAR_BYTES as u64)
        {
            return Err(StatusCode::BAD_GATEWAY);
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|_| StatusCode::BAD_GATEWAY)? {
            if buf.len().saturating_add(chunk.len()) > MAX_P115_AVATAR_BYTES {
                return Err(StatusCode::BAD_GATEWAY);
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.is_empty() {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let mime = detect_safe_image_mime(&buf).ok_or(StatusCode::BAD_GATEWAY)?;
        return Ok((Bytes::from(buf), mime));
    }

    Err(StatusCode::BAD_GATEWAY)
}

async fn send_avatar_get(
    client: &reqwest::Client,
    url: &str,
    referer: Option<&str>,
) -> Result<reqwest::Response, StatusCode> {
    let mut req = client
        .get(url)
        .header(http_header::USER_AGENT, P115_AVATAR_BROWSER_UA)
        .header(
            http_header::ACCEPT,
            "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
        );
    if let Some(ref_val) = referer {
        req = req.header(http_header::REFERER, ref_val);
    }
    req.send().await.map_err(|_| StatusCode::BAD_GATEWAY)
}

/// Authenticated same-origin proxy for configured 115 account avatars (`GET /api/115/avatar/{uid}`).
///
/// Prevents browser CSP (`img-src 'self' data: blob:`) and mixed-content / hotlink blocks on
/// external 115 & WeChat avatar CDNs without opening an arbitrary-URL SSRF proxy.
async fn p115_account_avatar(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(uid): Path<String>,
) -> Response {
    let clean_uid = uid.trim();
    if !is_valid_115_uid(clean_uid) {
        return api_err(StatusCode::BAD_REQUEST, "invalid 115 uid");
    }

    let mut cached_url = None;
    if let Some(mut entry) = state.p115_avatar_cache.get_mut(clean_uid) {
        entry.touched_at = Instant::now();
        if let (Some(bytes), Some(ct), Some(fetched_at)) =
            (&entry.bytes, &entry.content_type, entry.fetched_at)
            && fetched_at.elapsed() < P115_AVATAR_CACHE_TTL
        {
            return build_avatar_image_response(bytes.clone(), ct);
        }
        if let Some(failed_at) = entry.failed_at
            && failed_at.elapsed() < P115_AVATAR_NEGATIVE_TTL
        {
            return api_err(StatusCode::NOT_FOUND, "115 avatar temporarily unavailable");
        }
        if !entry.upstream_url.is_empty() {
            cached_url = Some(entry.upstream_url.clone());
        }
    }

    let upstream_url = match cached_url {
        Some(url) => url,
        None => match resolve_configured_p115_face_url(&state, clean_uid).await {
            ResolvedAvatarSource::Found(url) => {
                state.remember_p115_avatar_url(clean_uid, &url);
                url
            }
            ResolvedAvatarSource::KnownAccountNoAvatar => {
                let now = Instant::now();
                state
                    .p115_avatar_cache
                    .entry(clean_uid.to_owned())
                    .and_modify(|e| {
                        e.failed_at = Some(now);
                        e.touched_at = now;
                    })
                    .or_insert_with(|| CachedP115Avatar {
                        upstream_url: String::new(),
                        bytes: None,
                        content_type: None,
                        fetched_at: None,
                        failed_at: Some(now),
                        touched_at: now,
                    });
                return api_err(StatusCode::NOT_FOUND, "115 avatar not available");
            }
            ResolvedAvatarSource::UnknownAccount => {
                return api_err(StatusCode::NOT_FOUND, "115 account not found");
            }
        },
    };

    match fetch_safe_remote_avatar(&upstream_url).await {
        Ok((bytes, mime)) => {
            let now = Instant::now();
            state
                .p115_avatar_cache
                .entry(clean_uid.to_owned())
                .and_modify(|e| {
                    e.bytes = Some(bytes.clone());
                    e.content_type = Some(mime.to_owned());
                    e.fetched_at = Some(now);
                    e.failed_at = None;
                    e.touched_at = now;
                })
                .or_insert_with(|| CachedP115Avatar {
                    upstream_url,
                    bytes: Some(bytes.clone()),
                    content_type: Some(mime.to_owned()),
                    fetched_at: Some(now),
                    failed_at: None,
                    touched_at: now,
                });
            build_avatar_image_response(bytes, mime)
        }
        Err(status) => {
            let now = Instant::now();
            state
                .p115_avatar_cache
                .entry(clean_uid.to_owned())
                .and_modify(|e| {
                    e.failed_at = Some(now);
                    e.touched_at = now;
                });
            api_err(status, "failed to load 115 avatar")
        }
    }
}

fn build_account_info_json(state: &AppState, account_name: &str, info: &AccountInfo) -> Value {
    let face = build_p115_avatar_proxy_url(state, &info.user_id, &info.face);
    json!({
        "account_name": account_name,
        "user_id": info.user_id,
        "user_name": info.user_name,
        "face": face,
        "avatar": face,
        "level_name": info.level_name,
        "is_vip": info.is_vip,
        "forever": info.forever,
        "expire": info.expire,
        "vip_expire": info.expire,
        "total_size": info.total_size,
        "used_size": info.used_size,
        "free_size": info.free_size,
        "all_total": info.total_size,
        "all_use": info.used_size,
        "all_remain": info.free_size,
        "ssoent": info.ssoent,
        "login_devices": info.login_devices,
        "space": {
            "total": info.total_size,
            "used": info.used_size,
            "remain": info.free_size,
            "total_bytes": info.total_size,
            "used_bytes": info.used_size,
            "free_bytes": info.free_size,
        },
    })
}

#[derive(Deserialize, Default)]
struct SignInReq {
    #[serde(default)]
    cookie_type: String,
    #[serde(default, alias = "account_name")]
    name: String,
}

fn extract_115_uid_key(cookie: &str) -> Option<String> {
    let raw = extract_cookie_field(cookie, "UID")?;
    if let Some(num) = parse_user_id_from_uid(&raw) {
        return Some(num.to_string());
    }
    let head = raw.split('_').next().unwrap_or(&raw).trim();
    (!head.is_empty()).then(|| head.to_owned())
}

fn extract_points_from_signin(val: &Value) -> i64 {
    val.pointer("/data/points_num")
        .or_else(|| val.pointer("/data/points"))
        .or_else(|| val.pointer("/data/sign_points"))
        .or_else(|| val.pointer("/points"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(0)
}

async fn p115_signin(_auth: AdminAuth, State(state): State<AppState>, body: Bytes) -> Response {
    let req: SignInReq = if body.is_empty() {
        SignInReq::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };

    let want_type = req.cookie_type.trim().to_ascii_lowercase();
    let want_name = req.name.trim().to_owned();

    let targets = {
        let cfg = state.config.read();
        let mut list: Vec<(String, String, String)> = Vec::new(); // (label, cookie, kind)
        let mut seen_uids: HashSet<String> = HashSet::new();

        let include_main = want_type.is_empty()
            || want_type == "all"
            || want_type == "main_cookies"
            || want_type == "main";
        let include_guest = want_type.is_empty()
            || want_type == "all"
            || want_type == "guest_cookies"
            || want_type == "guest";

        if include_main {
            for (idx, acc) in cfg.cookies.main_cookies.iter().enumerate() {
                if !acc.enabled || acc.cookie.trim().is_empty() {
                    continue;
                }
                let label = if acc.name.trim().is_empty() {
                    format!("主账号 #{}", idx + 1)
                } else {
                    acc.name.trim().to_owned()
                };
                if !want_name.is_empty() && !label.eq_ignore_ascii_case(&want_name) {
                    continue;
                }
                let dedup =
                    extract_115_uid_key(&acc.cookie).unwrap_or_else(|| format!("main:{label}"));
                if seen_uids.insert(dedup) {
                    list.push((label, acc.cookie.clone(), "main".into()));
                }
            }
        }
        if include_guest {
            for (idx, acc) in cfg.cookies.guest_cookies.iter().enumerate() {
                if !acc.enabled || acc.cookie.trim().is_empty() {
                    continue;
                }
                let label = if acc.name.trim().is_empty() {
                    format!("客号 #{}", idx + 1)
                } else {
                    acc.name.trim().to_owned()
                };
                if !want_name.is_empty() && !label.eq_ignore_ascii_case(&want_name) {
                    continue;
                }
                let dedup =
                    extract_115_uid_key(&acc.cookie).unwrap_or_else(|| format!("guest:{label}"));
                if seen_uids.insert(dedup) {
                    list.push((label, acc.cookie.clone(), "guest".into()));
                }
            }
        }
        list
    };

    if targets.is_empty() {
        return api_err(StatusCode::NOT_FOUND, "no enabled 115 account configured");
    }

    let mut results = Vec::with_capacity(targets.len());
    let mut total_points: i64 = 0;
    let mut success_count: usize = 0;

    for (label, cookie, role) in targets {
        let uid = extract_115_uid_key(&cookie).unwrap_or_default();
        let sign_res = if let Some(driver) = state.pool115.driver_by_name(&label) {
            driver.points_sign_in().await
        } else {
            match Pan115Client::from_cookie(&cookie, None) {
                Ok(client) => client.points_sign_in().await,
                Err(e) => Err(e),
            }
        };

        match sign_res {
            Ok(raw) => {
                let pts = extract_points_from_signin(&raw);
                let msg = raw
                    .get("message")
                    .or_else(|| raw.get("msg"))
                    .or_else(|| raw.pointer("/data/msg"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("签到成功")
                    .to_owned();
                total_points += pts;
                success_count += 1;
                results.push(json!({
                    "name": label,
                    "account_name": label,
                    "role": role,
                    "uid": uid,
                    "success": true,
                    "points": pts,
                    "msg": msg,
                    "raw": raw,
                }));
            }
            Err(e) => {
                results.push(json!({
                    "name": label,
                    "account_name": label,
                    "role": role,
                    "uid": uid,
                    "success": false,
                    "points": 0,
                    "msg": e.to_string(),
                    "error": e.to_string(),
                }));
            }
        }
    }

    let all_ok = success_count > 0;
    let summary_msg = if success_count == results.len() {
        format!(
            "已完成 {} 个 115 账号签到，共获得 {} 积分",
            success_count, total_points
        )
    } else {
        format!(
            "签到完成：成功 {}/{} 个账号，共获得 {} 积分",
            success_count,
            results.len(),
            total_points
        )
    };
    state.emit_system_log(
        if all_ok { "info" } else { "warn" },
        "115",
        &summary_msg,
        Some(json!({
            "action": "p115.signin",
            "success_count": success_count,
            "total_accounts": results.len(),
            "total_points": total_points,
        })),
    );

    Json(json!({
        "success": all_ok,
        "signed_in": all_ok,
        "total_points": total_points,
        "points": total_points,
        "msg": summary_msg,
        "results": results,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct FolderQuery {
    #[serde(default)]
    cid: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    storage: String,
    #[serde(default)]
    account_name: String,
    #[serde(default)]
    refresh: String,
}

fn parse_loose_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn driver_kind_label(kind: VfsKind) -> &'static str {
    match kind {
        VfsKind::P115 | VfsKind::P115Open => "115",
        VfsKind::WebDav => "webdav",
        VfsKind::OpenList => "openlist",
        VfsKind::Alipan => "alipan",
        VfsKind::Pan123 => "123pan",
        VfsKind::Cloud189 => "cloud189",
        VfsKind::Guangya => "guangyapan",
        VfsKind::Local => "local",
    }
}

/// Resolve the canonical `(storage_key, driver_label, driver_type)` for `/api/115/folders`,
/// supporting BOTH 115 accounts and all configured non-115 managed storage drivers so every
/// request routes cleanly through `state.services.filemanager.list_with_cache`.
fn resolve_folder_browser_storage(
    state: &AppState,
    requested: &str,
) -> Result<(String, String, String), Response> {
    let norm = normalize_storage_id(requested).trim();
    let cfg = state.config.read();

    if !norm.is_empty() {
        if is_generic_115_ref(norm) {
            if let Some(d115) = state.pool115.primary_driver() {
                let label = d115.account_name().to_owned();
                let key = if label.trim().is_empty() {
                    "115".to_owned()
                } else {
                    label.clone()
                };
                return Ok((key, label, "115".to_owned()));
            }
            if let Some(drv) = state
                .drivers
                .get("115")
                .or_else(|| state.drivers.default_115())
            {
                return Ok((
                    "115".to_owned(),
                    drv.account_name().to_owned(),
                    driver_kind_label(drv.kind()).to_owned(),
                ));
            }
            return Err(api_err(
                StatusCode::NOT_FOUND,
                "no enabled 115 account configured",
            ));
        }

        // Strict 115 pool lookup (supports exact slot name, cookie:uid:<uid>, uid:<uid>,
        // 115:<name>, and terminal-suffix-stripped logical names; NEVER falls back to primary).
        if let Some(d115) = state.resolve_115_driver_strict(norm) {
            let label = d115.account_name().to_owned();
            return Ok((label.clone(), label, "115".to_owned()));
        }

        // Configured non-115 storage plugin instance by id or name
        for inst in &cfg.plugins.instances {
            let ptype = inst.plugin_type.trim().to_ascii_lowercase();
            if ptype == "115" || ptype == "p115" {
                continue;
            }
            if inst.id.eq_ignore_ascii_case(norm) || inst.name.eq_ignore_ascii_case(norm) {
                let lookup_key =
                    if !inst.id.trim().is_empty() && state.drivers.get(&inst.id).is_some() {
                        inst.id.trim().to_owned()
                    } else if state.drivers.get(&inst.name).is_some() {
                        inst.name.trim().to_owned()
                    } else {
                        continue;
                    };
                if let Some(drv) = state.drivers.get(&lookup_key) {
                    let display = if !inst.name.trim().is_empty() {
                        inst.name.trim().to_owned()
                    } else {
                        lookup_key.clone()
                    };
                    let dtype = if !ptype.is_empty() {
                        ptype
                    } else {
                        driver_kind_label(drv.kind()).to_owned()
                    };
                    return Ok((lookup_key, display, dtype));
                }
            }
        }

        // Direct DriverRegistry lookup (e.g. "local" or runtime-registered driver)
        if let Some(drv) = state.drivers.get(norm) {
            let dtype = driver_kind_label(drv.kind()).to_owned();
            return Ok((norm.to_owned(), norm.to_owned(), dtype));
        }

        return Err(api_err(
            StatusCode::NOT_FOUND,
            format!("storage driver not found: {norm}"),
        ));
    }

    // Empty request: prefer 115 primary / default_115, then fall back to first enabled non-115 storage plugin
    if let Some(d115) = state.pool115.primary_driver() {
        let label = d115.account_name().to_owned();
        let key = if label.trim().is_empty() {
            "115".to_owned()
        } else {
            label.clone()
        };
        return Ok((key, label, "115".to_owned()));
    }
    if let Some(drv) = state
        .drivers
        .get("115")
        .or_else(|| state.drivers.default_115())
    {
        return Ok((
            "115".to_owned(),
            drv.account_name().to_owned(),
            driver_kind_label(drv.kind()).to_owned(),
        ));
    }
    for inst in &cfg.plugins.instances {
        if !inst.enabled {
            continue;
        }
        let ptype = inst.plugin_type.trim().to_ascii_lowercase();
        if !matches!(
            ptype.as_str(),
            "webdav"
                | "openlist"
                | "alist"
                | "alipan"
                | "aliyun"
                | "123pan"
                | "pan123"
                | "cloud189"
                | "189"
                | "guangyapan"
                | "guangya"
                | "local"
                | "localfs"
        ) {
            continue;
        }
        let key = if !inst.id.trim().is_empty() && state.drivers.get(&inst.id).is_some() {
            inst.id.trim().to_owned()
        } else if state.drivers.get(&inst.name).is_some() {
            inst.name.trim().to_owned()
        } else {
            continue;
        };
        if let Some(drv) = state.drivers.get(&key) {
            let display = if !inst.name.trim().is_empty() {
                inst.name.trim().to_owned()
            } else {
                key.clone()
            };
            let dtype = driver_kind_label(drv.kind()).to_owned();
            return Ok((key, display, dtype));
        }
    }
    if let Some(drv) = state.drivers.get("local") {
        return Ok((
            "local".to_owned(),
            "local".to_owned(),
            driver_kind_label(drv.kind()).to_owned(),
        ));
    }
    Err(api_err(
        StatusCode::NOT_FOUND,
        "no enabled storage driver configured",
    ))
}

async fn p115_folders(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<FolderQuery>,
) -> Response {
    let refresh = parse_loose_bool(&q.refresh);
    let raw_requested = if !q.driver_name.trim().is_empty() {
        q.driver_name.trim()
    } else if !q.storage.trim().is_empty() {
        q.storage.trim()
    } else {
        q.account_name.trim()
    };
    let (storage_key, driver_label, driver_type) =
        match resolve_folder_browser_storage(&state, raw_requested) {
            Ok(resolved) => resolved,
            Err(resp) => return resp,
        };

    let trimmed_path = q.path.trim().trim_matches('/').to_owned();
    let list_target = if !q.cid.trim().is_empty() {
        q.cid.trim().to_owned()
    } else if trimmed_path.is_empty() {
        "/".to_owned()
    } else {
        normalize_cloud_path(&trimmed_path)
    };

    match state
        .services
        .filemanager
        .list_with_cache(&storage_key, &list_target, refresh)
        .await
    {
        Ok(listing) => {
            let total = listing.entries.len();
            let mut dir_items: Vec<_> = listing.entries.iter().filter(|it| it.is_dir).collect();
            dir_items.sort_by(|a, b| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            });
            let folders: Vec<Value> = dir_items
                .into_iter()
                .map(|it| {
                    let child_path = if trimmed_path.is_empty() {
                        it.name.clone()
                    } else {
                        format!("{trimmed_path}/{}", it.name)
                    };
                    json!({
                        "id": it.id,
                        "name": it.name,
                        "path": child_path,
                        "is_dir": true,
                        "parent_id": it.parent_id,
                        "pick_code": it.pick_code,
                    })
                })
                .collect();

            let dir_id = if listing.dir_id.trim().is_empty()
                && trimmed_path.is_empty()
                && driver_type == "115"
            {
                "0".to_owned()
            } else {
                listing.dir_id
            };

            Json(json!({
                "path": trimmed_path,
                "id": dir_id,
                "driver_name": driver_label,
                "driver_type": driver_type,
                "folders": folders,
                "items": listing.entries,
                "total": total,
                "cached": listing.cached,
                "cache_source": listing.cache_source,
                "updated_at": listing.updated_at,
            }))
            .into_response()
        }
        Err(HexError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, format!("读取目录失败: {e}")),
    }
}

async fn p115_binding_generations(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let high_water = state
        .store
        .get_binding_generation_high_water()
        .await
        .unwrap_or(1);
    match state.store.list_binding_generations().await {
        Ok(items) => Json(json!({
            "high_water": high_water,
            "items": items,
            "pool": state.pool115.stats(),
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// 115 Recycle Bin & Offline Downloads (Stage 2A Driver115)
// =============================================================================

fn resolve_115_driver(state: &AppState, account_name: &str) -> Result<Arc<Driver115>, Response> {
    let clean = normalize_storage_id(account_name).trim();
    if is_generic_115_ref(clean) {
        return state
            .primary_115_or_err()
            .map_err(|e| api_err(StatusCode::NOT_FOUND, e.to_string()));
    }
    state.resolve_115_driver_strict(clean).ok_or_else(|| {
        api_err(
            StatusCode::NOT_FOUND,
            format!("115 account not found: {}", account_name.trim()),
        )
    })
}

#[derive(Deserialize, Default)]
struct RecycleListQuery {
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_recycle_limit")]
    limit: usize,
    #[serde(default, alias = "driver_name")]
    account_name: String,
}

fn default_recycle_limit() -> usize {
    50
}

async fn p115_recycle_list(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<RecycleListQuery>,
) -> Response {
    let driver = match resolve_115_driver(&state, &q.account_name) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let limit = q.limit.clamp(1, 200);
    match driver.rb_list(q.offset, limit).await {
        Ok(items) => Json(json!({
            "account_name": driver.account_name(),
            "offset": q.offset,
            "limit": limit,
            "count": items.len(),
            "items": items,
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct RecycleCleanReq {
    #[serde(default)]
    password: String,
    #[serde(default, alias = "ids", alias = "file_ids")]
    rids: Vec<String>,
    #[serde(default, alias = "driver_name")]
    account_name: String,
}

async fn p115_recycle_clean(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<RecycleCleanReq>,
) -> Response {
    let driver = match resolve_115_driver(&state, &req.account_name) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    match driver.rb_clean(req.password.trim(), &req.rids).await {
        Ok(()) => {
            state.emit_system_log(
                "info",
                "115",
                format!("已清理 115 回收站（{}）", driver.account_name()),
                Some(json!({
                    "action": "p115.recycle.clean",
                    "account": driver.account_name(),
                    "count": req.rids.len(),
                })),
            );
            Json(json!({
                "ok": true,
                "cleaned": true,
                "account_name": driver.account_name(),
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct RecycleRevertReq {
    #[serde(default, alias = "ids", alias = "file_ids")]
    rids: Vec<String>,
    #[serde(default, alias = "driver_name")]
    account_name: String,
}

async fn p115_recycle_revert(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<RecycleRevertReq>,
) -> Response {
    let clean_rids: Vec<String> = req
        .rids
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if clean_rids.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "rids is required");
    }
    let driver = match resolve_115_driver(&state, &req.account_name) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    match driver.rb_revert(&clean_rids).await {
        Ok(()) => {
            let _ = state
                .services
                .filemanager
                .clear_remote_cache(driver.account_name())
                .await;
            state.emit_system_log(
                "info",
                "115",
                format!(
                    "已从 115 回收站还原 {} 项（{}）",
                    clean_rids.len(),
                    driver.account_name()
                ),
                Some(json!({
                    "action": "p115.recycle.revert",
                    "account": driver.account_name(),
                    "count": clean_rids.len(),
                })),
            );
            Json(json!({
                "ok": true,
                "reverted": clean_rids.len(),
                "account_name": driver.account_name(),
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct OfflineListQuery {
    #[serde(default = "default_page_one")]
    page: u64,
    #[serde(default, alias = "driver_name")]
    account_name: String,
}

fn default_page_one() -> u64 {
    1
}

async fn p115_offline_list(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<OfflineListQuery>,
) -> Response {
    let driver = match resolve_115_driver(&state, &q.account_name) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    match driver.offline_list(q.page.max(1)).await {
        Ok(resp) => Json(json!({
            "account_name": driver.account_name(),
            "page": resp.page,
            "page_count": resp.page_count,
            "count": resp.count,
            "quota_total": resp.quota_total,
            "quota_remain": resp.quota_remain,
            "tasks": resp.tasks,
            "items": resp.tasks,
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct OfflineAddReq {
    #[serde(default)]
    url: String,
    #[serde(default)]
    urls: Vec<String>,
    #[serde(default, alias = "wp_path_id", alias = "target_dir_id")]
    save_dir_id: String,
    #[serde(default, alias = "target_dir")]
    save_path: String,
    #[serde(default, alias = "driver_name")]
    account_name: String,
    #[serde(default)]
    auto_organize: Option<bool>,
    #[serde(default)]
    strm_task_index: Option<i64>,
    #[serde(default)]
    hint_json: String,
    #[serde(default)]
    media_hint: Option<Value>,
}

/// Split multiline `url` and `urls` payloads by `\r\n` / `\n`, trimming whitespace,
/// dropping blank lines, and deduplicating while preserving submission order.
fn split_multiline_offline_urls(url: &str, urls: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_chunk = |chunk: &str| {
        for raw_line in chunk.split(['\n', '\r']) {
            let line = raw_line.trim();
            if !line.is_empty() && seen.insert(line.to_owned()) {
                out.push(line.to_owned());
            }
        }
    };
    for u in urls {
        push_chunk(u);
    }
    push_chunk(url);
    out
}

async fn ensure_storage_dir_path(
    driver: &dyn StorageDriver,
    raw_path: &str,
) -> Result<String, HexError> {
    let norm = normalize_cloud_path(raw_path);
    if norm == "/" {
        return Ok(driver
            .get_dir_by_path("/")
            .await
            .map(|d| d.id)
            .unwrap_or_else(|_| "0".to_owned()));
    }
    if let Ok(dir) = driver.get_dir_by_path(&norm).await
        && !dir.id.trim().is_empty()
    {
        return Ok(dir.id);
    }
    let mut cur_id = driver
        .get_dir_by_path("/")
        .await
        .map(|d| d.id)
        .unwrap_or_else(|_| "0".to_owned());
    let mut built = String::new();
    for seg in norm.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
        built.push('/');
        built.push_str(seg);
        if let Ok(existing) = driver.get_dir_by_path(&built).await
            && !existing.id.trim().is_empty()
        {
            cur_id = existing.id;
        } else {
            cur_id = driver.mkdir(&cur_id, seg).await?;
        }
    }
    Ok(cur_id)
}

async fn p115_offline_add(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<OfflineAddReq>,
) -> Response {
    let urls = split_multiline_offline_urls(&req.url, &req.urls);
    if urls.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "url or urls is required");
    }

    let cfg = state.config.read().clone();
    let configured_inbox = {
        let p = cfg.organizer.share_transfer.save_path.trim();
        if p.is_empty() {
            DEFAULT_TRANSFER_INBOX_DIR.to_owned()
        } else {
            normalize_cloud_path(p)
        }
    };

    let explicit_save_path = req.save_path.trim();
    let effective_save_path = if !explicit_save_path.is_empty() {
        normalize_cloud_path(explicit_save_path)
    } else if req.auto_organize == Some(true) && req.save_dir_id.trim().is_empty() {
        configured_inbox.clone()
    } else {
        String::new()
    };

    let matches_configured_inbox_or_org = !effective_save_path.is_empty()
        && (path_is_under_root(&effective_save_path, &configured_inbox)
            || cfg.organizer.tasks.iter().any(|t| {
                t.enabled
                    && !t.task_type.trim().eq_ignore_ascii_case("local")
                    && !t.source_path.trim().is_empty()
                    && path_is_under_root(&effective_save_path, &t.source_path)
            }));

    let effective_auto_organize = match req.auto_organize {
        Some(v) => v,
        None => matches_configured_inbox_or_org,
    };

    let effective_strm_task_index = req.strm_task_index.unwrap_or_else(|| {
        if !effective_save_path.is_empty() {
            cfg.organizer
                .tasks
                .iter()
                .find(|t| {
                    t.enabled
                        && !t.task_type.trim().eq_ignore_ascii_case("local")
                        && !t.source_path.trim().is_empty()
                        && path_is_under_root(&effective_save_path, &t.source_path)
                })
                .map(|t| t.strm_task_index)
                .unwrap_or(-1)
        } else {
            -1
        }
    });

    let effective_hint_json = if !req.hint_json.trim().is_empty() {
        req.hint_json.trim().to_owned()
    } else if let Some(ref mh) = req.media_hint {
        serde_json::to_string(mh).unwrap_or_default()
    } else {
        String::new()
    };

    // Resolve pooled Driver115 first; fall back to registered StorageDriver (e.g. DualDriver115 / test mock)
    let driver_115 = resolve_115_driver(&state, &req.account_name).ok();
    let storage_driver: Arc<dyn StorageDriver> = if let Some(ref d) = driver_115 {
        d.clone() as Arc<dyn StorageDriver>
    } else if let Some(d) = resolve_storage_driver(&state, &req.account_name) {
        d
    } else {
        return api_err(
            StatusCode::NOT_FOUND,
            if req.account_name.trim().is_empty() {
                "no enabled 115 account configured".to_owned()
            } else {
                format!("115 account not found: {}", req.account_name.trim())
            },
        );
    };
    let account_label = storage_driver.account_name().to_owned();

    let target_dir_id = if !req.save_dir_id.trim().is_empty() {
        req.save_dir_id.trim().to_owned()
    } else if !effective_save_path.is_empty() {
        if let Some(ref d115) = driver_115 {
            match d115.ensure_dir_path(&effective_save_path).await {
                Ok(id) => id,
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        } else {
            match ensure_storage_dir_path(storage_driver.as_ref(), &effective_save_path).await {
                Ok(id) => id,
                Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
    } else {
        "0".to_owned()
    };

    let hashes_res = if urls.len() == 1 {
        storage_driver
            .add_offline_download(&urls[0], &target_dir_id)
            .await
            .map(|h| vec![h])
    } else {
        storage_driver
            .add_offline_downloads(&urls, &target_dir_id)
            .await
    };

    match hashes_res {
        Ok(hashes) => {
            let mut tracked_count = 0usize;
            if effective_auto_organize {
                let now_ts = Utc::now().timestamp();
                let count = hashes.len().max(urls.len());
                for idx in 0..count {
                    let raw_hash = hashes.get(idx).map(String::as_str).unwrap_or("").trim();
                    let track_key = if !raw_hash.is_empty() {
                        raw_hash.to_owned()
                    } else if let Some(u) = urls.get(idx)
                        && let Some(ih) = extract_magnet_info_hash(u)
                    {
                        ih
                    } else {
                        format!("offline:{now_ts}:{idx}")
                    };
                    state.manual_offline_tracker.insert(
                        track_key.clone(),
                        ManualOfflineTrackEntry {
                            info_hash: track_key,
                            account_name: account_label.clone(),
                            save_dir_id: target_dir_id.clone(),
                            save_path: if effective_save_path.is_empty() {
                                configured_inbox.clone()
                            } else {
                                effective_save_path.clone()
                            },
                            hint_json: effective_hint_json.clone(),
                            added_at: now_ts,
                            auto_organize: true,
                            strm_task_index: effective_strm_task_index,
                        },
                    );
                    tracked_count += 1;
                }
            }

            if urls.len() == 1 {
                let hash = hashes.first().cloned().unwrap_or_default();
                state.emit_system_log(
                    "info",
                    "115",
                    format!("已添加 115 离线下载任务（{account_label}）"),
                    Some(json!({
                        "action": "p115.offline.add",
                        "account": account_label,
                        "info_hash": hash,
                        "tracked": tracked_count,
                    })),
                );
                Json(json!({
                    "ok": true,
                    "info_hash": hash,
                    "count": hashes.len(),
                    "hashes": hashes,
                    "tracked": tracked_count,
                    "auto_organize": effective_auto_organize,
                    "save_dir_id": target_dir_id,
                    "save_path": effective_save_path,
                    "account_name": account_label,
                }))
                .into_response()
            } else {
                state.emit_system_log(
                    "info",
                    "115",
                    format!(
                        "已批量添加 {} 条 115 离线下载任务（{account_label}）",
                        hashes.len()
                    ),
                    Some(json!({
                        "action": "p115.offline.add_batch",
                        "account": account_label,
                        "count": hashes.len(),
                        "tracked": tracked_count,
                    })),
                );
                Json(json!({
                    "ok": true,
                    "count": hashes.len(),
                    "hashes": hashes,
                    "tracked": tracked_count,
                    "auto_organize": effective_auto_organize,
                    "save_dir_id": target_dir_id,
                    "save_path": effective_save_path,
                    "account_name": account_label,
                }))
                .into_response()
            }
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct OfflineDeleteReq {
    #[serde(default, alias = "info_hashes", alias = "hash")]
    hashes: Vec<String>,
    #[serde(default)]
    info_hash: String,
    #[serde(default)]
    delete_files: bool,
    #[serde(default, alias = "driver_name")]
    account_name: String,
}

async fn p115_offline_delete(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<OfflineDeleteReq>,
) -> Response {
    let mut hashes: Vec<String> = req
        .hashes
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.info_hash.trim().is_empty() {
        hashes.push(req.info_hash.trim().to_owned());
    }
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "hashes is required");
    }
    let driver = match resolve_115_driver(&state, &req.account_name) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    match driver.offline_delete(&hashes, req.delete_files).await {
        Ok(()) => Json(json!({
            "ok": true,
            "deleted": hashes.len(),
            "delete_files": req.delete_files,
            "account_name": driver.account_name(),
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct OfflineClearReq {
    #[serde(default, alias = "clear_flag")]
    flag: i64,
    #[serde(default, alias = "driver_name")]
    account_name: String,
}

async fn p115_offline_clear(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: OfflineClearReq = if body.is_empty() {
        OfflineClearReq::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let driver = match resolve_115_driver(&state, &req.account_name) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    match driver.offline_clear(req.flag).await {
        Ok(()) => Json(json!({
            "ok": true,
            "cleared": true,
            "flag": req.flag,
            "account_name": driver.account_name(),
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

// =============================================================================
// 115 Open Platform OAuth & QR (Go account115open.go contract + strict CSRF + token persistence)
// =============================================================================

/// Build a fully-wired `Open115Client` by delegating to `AppState::build_open115_client_with_override`
/// so proxy, shared QPS pacer, daily budget, `user_id`, custom endpoint overrides, and the strict
/// account-matched token refresh persistence hook are unified in one place (P1-10).
fn build_open115_client_with_hook(
    state: &AppState,
    access_token: &str,
    refresh_token: &str,
    account_name: Option<String>,
    client_id_override: Option<&str>,
) -> Result<Open115Client, HexError> {
    let cfg = state.config.read().clone();
    let matched = account_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|name| {
            cfg.open_platform
                .accounts
                .iter()
                .find(|a| a.name.trim().eq_ignore_ascii_case(name))
                .cloned()
        });
    let mut acc = matched.unwrap_or_else(|| OpenPlatformAccount {
        name: account_name.unwrap_or_default(),
        user_id: String::new(),
        enabled: true,
        ..Default::default()
    });
    acc.access_token = access_token.to_owned();
    acc.refresh_token = refresh_token.to_owned();
    let eff_cid = client_id_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cfg.open_platform
                .client_id
                .trim()
                .is_empty()
                .then_some(hexgate_p115::open_api::DEFAULT_OPEN_CLIENT_ID)
        });
    state.build_open115_client_with_override(&acc, &cfg, eff_cid)
}

fn is_valid_numeric_115_uid(uid: &str) -> bool {
    let t = uid.trim();
    !t.is_empty() && t.parse::<i64>().is_ok_and(|n| n > 0)
}

/// Persist discovered Open115 `user_id` (and optional OAuth token bundle) onto the matching
/// `OpenPlatformAccount` in `config.yaml` and sync runtime drivers (`DualDriver115`), reading
/// fresh config AFTER any `.await` so concurrent edits and rotated tokens are preserved (P1-09).
fn persist_open115_account_user_id(
    state: &AppState,
    account_name: Option<&str>,
    user_id: &str,
    match_access_tokens: &[&str],
    match_refresh_tokens: &[&str],
    oauth_tokens: Option<(&str, &str, i64)>,
) -> bool {
    let uid = user_id.trim();
    if !is_valid_numeric_115_uid(uid) {
        return false;
    }
    let mut next_cfg = state.config.read().clone();
    let req_name = account_name.map(str::trim).filter(|s| !s.is_empty());

    let target_idx = if let Some(name) = req_name {
        next_cfg
            .open_platform
            .accounts
            .iter()
            .position(|a| a.name.trim() == name)
            .or_else(|| {
                next_cfg
                    .open_platform
                    .accounts
                    .iter()
                    .position(|a| a.name.trim().eq_ignore_ascii_case(name))
            })
    } else {
        next_cfg
            .open_platform
            .accounts
            .iter()
            .position(|a| a.effective_user_id() == uid)
            .or_else(|| {
                next_cfg.open_platform.accounts.iter().position(|a| {
                    let rt = a.refresh_token.trim();
                    !rt.is_empty()
                        && match_refresh_tokens
                            .iter()
                            .any(|cand| !cand.trim().is_empty() && cand.trim() == rt)
                })
            })
            .or_else(|| {
                next_cfg.open_platform.accounts.iter().position(|a| {
                    let at = a.access_token.trim();
                    !at.is_empty()
                        && match_access_tokens
                            .iter()
                            .any(|cand| !cand.trim().is_empty() && cand.trim() == at)
                })
            })
            .or_else(|| {
                (next_cfg.open_platform.accounts.len() == 1
                    && next_cfg.open_platform.accounts[0]
                        .effective_user_id()
                        .is_empty())
                .then_some(0)
            })
    };

    let Some(idx) = target_idx else {
        return false;
    };

    let mut changed = false;
    if let Some(acc) = next_cfg.open_platform.accounts.get_mut(idx) {
        if acc.user_id.trim() != uid {
            acc.user_id = uid.to_owned();
            changed = true;
        }
        if let Some((at, rt, expires_in)) = oauth_tokens {
            let should_sync_tokens = req_name.is_some()
                || acc.access_token.trim().is_empty()
                || acc.refresh_token.trim().is_empty();
            if should_sync_tokens {
                if !at.trim().is_empty() && acc.access_token != at {
                    acc.access_token = at.to_owned();
                    changed = true;
                }
                if !rt.trim().is_empty() && acc.refresh_token != rt {
                    acc.refresh_token = rt.to_owned();
                    changed = true;
                }
                if expires_in > 0 {
                    acc.expires_in = expires_in;
                    acc.token_obtained_at = Utc::now().timestamp();
                    changed = true;
                }
            }
        }
    }

    if !changed {
        return false;
    }
    if let Err(e) = state.persist_config(None, next_cfg) {
        tracing::warn!(
            user_id = %uid,
            error = %e,
            "failed to persist Open115 account user_id to config"
        );
        return false;
    }
    true
}

#[derive(Deserialize, Default)]
struct OpenQrQuery {
    #[serde(default)]
    client_id: String,
}

async fn open115_qr_token(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<OpenQrQuery>,
) -> Response {
    let client = match build_open115_client_with_hook(
        &state,
        "",
        "",
        None,
        (!q.client_id.trim().is_empty()).then_some(q.client_id.as_str()),
    ) {
        Ok(c) => c,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    match client.auth_device_code().await {
        Ok(dev) => Json(json!({ "state": true, "device": dev, "data": dev })).into_response(),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct OpenQrStatusReq {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    time: i64,
    #[serde(default)]
    sign: String,
    #[serde(default)]
    code_verifier: String,
    #[serde(default)]
    client_id: String,
}

async fn open115_qr_status(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<OpenQrStatusReq>,
) -> Response {
    let uid = req.uid.trim();
    if uid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "缺少参数 uid");
    }
    let client = match build_open115_client_with_hook(
        &state,
        "",
        "",
        None,
        (!req.client_id.trim().is_empty()).then_some(req.client_id.as_str()),
    ) {
        Ok(c) => c,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    // Go `account115open.go` contract: when `code_verifier` is provided, poll device-code token exchange
    if !req.code_verifier.trim().is_empty() {
        return match client.qrcode_result(uid, req.code_verifier.trim()).await {
            Ok(res) if res.status == "success" && !res.access_token.is_empty() => Json(json!({
                "state": true,
                "status": "success",
                "data": {
                    "access_token": res.access_token,
                    "refresh_token": res.refresh_token,
                    "expires_in": res.expires_in,
                    "expires_at": res.expires_at,
                    "open_id": res.open_id,
                },
            }))
            .into_response(),
            Ok(res) => Json(json!({
                "state": true,
                "status": res.status,
                "message": res.message,
            }))
            .into_response(),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }

    match client
        .poll_qrcode_status(uid, req.time, req.sign.trim())
        .await
    {
        Ok(st) => Json(json!({
            "state": true,
            "status": st.status,
            "status_code": st.status_code,
            "message": st.message,
            "data": st.raw,
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct OpenQrResultReq {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    code_verifier: String,
    #[serde(default)]
    client_id: String,
}

async fn open115_qr_result(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<OpenQrResultReq>,
) -> Response {
    let uid = req.uid.trim();
    if uid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "缺少 uid");
    }
    let client = match build_open115_client_with_hook(
        &state,
        "",
        "",
        None,
        (!req.client_id.trim().is_empty()).then_some(req.client_id.as_str()),
    ) {
        Ok(c) => c,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    match client.qrcode_result(uid, req.code_verifier.trim()).await {
        Ok(res) if res.status == "success" && !res.access_token.is_empty() => {
            state.emit_system_log(
                "success",
                "115",
                if !res.open_id.is_empty() {
                    format!("115 开放平台扫码登录成功（OpenID：{}）", res.open_id)
                } else {
                    "115 开放平台扫码登录成功".to_owned()
                },
                Some(json!({
                    "action": "115open.qr_login_ok",
                    "open_id": res.open_id,
                    "expires_in": res.expires_in,
                })),
            );
            Json(json!({
                "state": true,
                "status": "success",
                "access_token": res.access_token,
                "refresh_token": res.refresh_token,
                "expires_in": res.expires_in,
                "expires_at": res.expires_at,
                "open_id": res.open_id,
                "data": {
                    "access_token": res.access_token,
                    "refresh_token": res.refresh_token,
                    "expires_in": res.expires_in,
                    "expires_at": res.expires_at,
                    "open_id": res.open_id,
                },
            }))
            .into_response()
        }
        Ok(res) => {
            let err_msg = if !res.message.trim().is_empty() {
                res.message
            } else {
                "尚未扫码或扫码未确认".to_owned()
            };
            Json(json!({
                "state": false,
                "status": res.status,
                "error": err_msg,
            }))
            .into_response()
        }
        Err(e) => {
            state.emit_system_log(
                "error",
                "115",
                format!("115 开放平台扫码登录失败: {e}"),
                Some(json!({ "action": "115open.qr_login_failed" })),
            );
            api_err(StatusCode::BAD_GATEWAY, e.to_string())
        }
    }
}

#[derive(Deserialize, Default)]
struct OpenAccountInfoReq {
    #[serde(default)]
    account_name: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: i64,
    #[serde(default)]
    token_obtained_at: i64,
}

async fn open115_account_info(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<OpenAccountInfoReq>,
) -> Response {
    let req_acct_name = req.account_name.trim().to_owned();
    let req_access_token = req.access_token.trim().to_owned();
    let req_refresh_token = req.refresh_token.trim().to_owned();

    // Resolve the canonical account lock key BEFORE acquiring the per-account lock so
    // default/masked calls serialize against the real account name rather than `__default__`.
    let (lock_acct_name, lock_refresh_token) = {
        let cfg = state.config.read();
        let matched = if !req_acct_name.is_empty() {
            cfg.open_platform
                .accounts
                .iter()
                .find(|a| a.name.trim().eq_ignore_ascii_case(&req_acct_name))
        } else if req_access_token.is_empty()
            || req_access_token.contains("***")
            || req_refresh_token.is_empty()
            || req_refresh_token.contains("***")
        {
            cfg.open_platform
                .accounts
                .iter()
                .find(|a| a.enabled)
                .or_else(|| cfg.open_platform.accounts.first())
        } else {
            cfg.open_platform.accounts.iter().find(|a| {
                (!req_refresh_token.is_empty() && a.refresh_token.trim() == req_refresh_token)
                    || (!req_access_token.is_empty() && a.access_token.trim() == req_access_token)
            })
        };
        let acct = if !req_acct_name.is_empty() {
            req_acct_name.clone()
        } else {
            matched
                .map(|a| a.name.trim().to_owned())
                .unwrap_or_default()
        };
        let rt = if req_refresh_token.is_empty() || req_refresh_token.contains("***") {
            matched.map(|a| a.refresh_token.clone()).unwrap_or_default()
        } else {
            req_refresh_token.clone()
        };
        (acct, rt)
    };

    let account_lock = open115_account_lock(&lock_acct_name, &lock_refresh_token);
    let _account_guard = account_lock.lock().await;

    // Re-read config AFTER acquiring the per-account lock so concurrent callers immediately
    // observe any access_token / refresh_token / user_id rotated by the preceding caller.
    let mut acct_name = req_acct_name;
    let mut access_token = req_access_token;
    let mut refresh_token = req_refresh_token;
    let mut expires_in = req.expires_in;
    let mut token_obtained_at = req.token_obtained_at;
    let mut matched_configured: Option<(
        hexgate_core::config::OpenPlatformAccount,
        hexgate_core::config::HexgateConfig,
    )> = None;
    {
        let cfg = state.config.read().clone();
        let matched = if !acct_name.is_empty() {
            cfg.open_platform
                .accounts
                .iter()
                .find(|a| a.name.trim().eq_ignore_ascii_case(&acct_name))
                .cloned()
        } else if !lock_acct_name.is_empty() {
            cfg.open_platform
                .accounts
                .iter()
                .find(|a| a.name.trim().eq_ignore_ascii_case(&lock_acct_name))
                .cloned()
        } else if access_token.is_empty()
            || access_token.contains("***")
            || refresh_token.is_empty()
            || refresh_token.contains("***")
        {
            cfg.open_platform
                .accounts
                .iter()
                .find(|a| a.enabled)
                .or_else(|| cfg.open_platform.accounts.first())
                .cloned()
        } else {
            cfg.open_platform
                .accounts
                .iter()
                .find(|a| {
                    (!refresh_token.is_empty() && a.refresh_token.trim() == refresh_token)
                        || (!access_token.is_empty() && a.access_token.trim() == access_token)
                })
                .cloned()
        };
        if let Some(acc) = matched {
            let uses_stored_access = access_token.is_empty()
                || access_token.contains("***")
                || access_token == acc.access_token.trim();
            let uses_stored_refresh = refresh_token.is_empty()
                || refresh_token.contains("***")
                || refresh_token == acc.refresh_token.trim();
            if acct_name.is_empty() && !acc.name.trim().is_empty() {
                acct_name = acc.name.trim().to_owned();
            }
            if access_token.is_empty() || access_token.contains("***") {
                access_token = acc.access_token.clone();
            }
            if refresh_token.is_empty() || refresh_token.contains("***") {
                refresh_token = acc.refresh_token.clone();
            }
            if expires_in <= 0 {
                expires_in = acc.expires_in;
            }
            if token_obtained_at <= 0 {
                token_obtained_at = acc.token_obtained_at;
            }
            if uses_stored_access && uses_stored_refresh {
                matched_configured = Some((acc, cfg));
            }
        }
    }

    if access_token.is_empty() && refresh_token.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "缺少 access_token 或 refresh_token",
        );
    }

    let client = if let Some((acc, cfg)) = matched_configured {
        match state.get_or_build_open115_client(&acc, &cfg) {
            Ok(c) => c,
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    } else {
        let acct_opt = (!acct_name.is_empty()).then_some(acct_name.clone());
        match build_open115_client_with_hook(&state, &access_token, &refresh_token, acct_opt, None)
        {
            Ok(c) => Arc::new(c.with_expiry(expires_in, token_obtained_at)),
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };

    match client.get_user_info().await {
        Ok(info) => {
            persist_open115_account_user_id(
                &state,
                (!acct_name.is_empty()).then_some(acct_name.as_str()),
                &info.user_id,
                &[info.access_token.as_str(), access_token.as_str()],
                &[info.refresh_token.as_str(), refresh_token.as_str()],
                None,
            );
            let label = if acct_name.is_empty() {
                "默认".to_owned()
            } else {
                acct_name.clone()
            };
            state.emit_system_log(
                "success",
                "115",
                format!(
                    "已验证 115 开放平台账号「{label}」（网盘昵称：{}）",
                    info.user_name
                ),
                Some(json!({
                    "action": "115open.account_info_ok",
                    "account_name": label,
                    "user_name": info.user_name,
                    "token_refreshed": info.token_refreshed,
                })),
            );
            let face = build_p115_avatar_proxy_url(&state, &info.user_id, &info.face);
            Json(json!({
                "account_name": acct_name,
                "user_id": info.user_id,
                "user_name": info.user_name,
                "face": face,
                "level_name": info.level_name,
                "expire": info.expire,
                "total_size": info.total_size,
                "used_size": info.used_size,
                "free_size": info.free_size,
                "token_refreshed": info.token_refreshed,
                "access_token": info.access_token,
                "refresh_token": info.refresh_token,
                "expires_in": info.expires_in,
                "token_obtained_at": info.token_obtained_at,
                "expires_at": info.expires_at,
                "space": {
                    "total_bytes": info.total_size,
                    "used_bytes": info.used_size,
                    "free_bytes": info.free_size,
                },
            }))
            .into_response()
        }
        Err(e) => {
            state.emit_system_log(
                "warn",
                "115",
                format!("查询 115 开放平台账号信息失败: {e}"),
                Some(json!({
                    "action": "115open.account_info_failed",
                    "account_name": acct_name,
                })),
            );
            api_err(StatusCode::BAD_GATEWAY, e.to_string())
        }
    }
}

#[derive(Deserialize, Default)]
struct AuthorizeUrlQuery {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    account_name: String,
    #[serde(default)]
    state: String,
}

fn derive_open115_redirect_uri(headers: &HeaderMap, uri: &Uri, fallback_host: &str) -> String {
    let forwarded_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(',').next())
        .map(str::trim)
        .filter(|s| s.eq_ignore_ascii_case("https") || s.eq_ignore_ascii_case("http"))
        .map(str::to_ascii_lowercase);

    let req_host = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            headers
                .get(http_header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| uri.authority().map(|a| a.as_str().to_owned()));

    let (host, fallback_scheme) = if let Some(h) = req_host {
        (h, None)
    } else {
        let fb = fallback_host.trim().trim_end_matches('/');
        if let Some(rest) = fb.strip_prefix("https://") {
            (
                rest.split('/').next().unwrap_or("").trim().to_owned(),
                Some("https".to_owned()),
            )
        } else if let Some(rest) = fb.strip_prefix("http://") {
            (
                rest.split('/').next().unwrap_or("").trim().to_owned(),
                Some("http".to_owned()),
            )
        } else {
            (fb.to_owned(), None)
        }
    };

    if host.is_empty() {
        return String::new();
    }

    let scheme = forwarded_proto
        .or_else(|| {
            uri.scheme_str()
                .filter(|s| s.eq_ignore_ascii_case("https") || s.eq_ignore_ascii_case("http"))
                .map(str::to_ascii_lowercase)
        })
        .or(fallback_scheme)
        .unwrap_or_else(|| "http".to_owned());

    format!("{scheme}://{host}/api/115/open/callback")
}

async fn open115_authorize_url(
    _auth: AdminAuth,
    State(app_state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<AuthorizeUrlQuery>,
) -> Response {
    let (cfg_cid, cfg_secret, cfg_redirect, cfg_system_host) = {
        let cfg = app_state.config.read();
        (
            cfg.open_platform.client_id.clone(),
            cfg.open_platform.client_secret.clone(),
            cfg.open_platform.redirect_uri.clone(),
            cfg.system.host.clone(),
        )
    };
    let client_id = if q.client_id.trim().is_empty() {
        cfg_cid
    } else {
        q.client_id.trim().to_owned()
    };
    let client_secret = if q.client_secret.trim().is_empty() {
        cfg_secret
    } else {
        q.client_secret.trim().to_owned()
    };
    let redirect_uri = if !q.redirect_uri.trim().is_empty() {
        q.redirect_uri.trim().to_owned()
    } else if !cfg_redirect.trim().is_empty() {
        cfg_redirect.trim().to_owned()
    } else {
        derive_open115_redirect_uri(&headers, &uri, &cfg_system_host)
    };
    if client_id.trim().is_empty() || redirect_uri.trim().is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "client_id and redirect_uri are required",
        );
    }

    let oauth_state = if q.state.trim().is_empty() {
        Uuid::now_v7().simple().to_string()
    } else {
        q.state.trim().to_owned()
    };

    // Prune expired OAuth state tokens and store the new CSRF state for 15 minutes (one-time use).
    let now = Instant::now();
    let map = oauth_states();
    map.retain(|_, v| now < v.expires_at);
    map.insert(
        oauth_state.clone(),
        PendingOpenOAuthState {
            client_id: client_id.clone(),
            client_secret,
            redirect_uri: redirect_uri.clone(),
            account_name: q.account_name.trim().to_owned(),
            expires_at: now + Duration::from_secs(900),
        },
    );

    let client = match build_open115_client_with_hook(&app_state, "", "", None, Some(&client_id)) {
        Ok(c) => c,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let url = client.authorize_url(&redirect_uri, &oauth_state);
    Json(json!({
        "state": true,
        "url": url,
        "authorize_url": url,
        "redirect_uri": redirect_uri,
        "oauth_state": oauth_state,
        "state_param": oauth_state,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct OpenCallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: String,
}

fn escape_html(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn oauth_callback_html_response(status: StatusCode, body: impl Into<String>) -> Response {
    let mut resp = (status, Html(body.into())).into_response();
    resp.headers_mut().insert(
        http_header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp.headers_mut()
        .insert(http_header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

fn escape_inline_script_json(raw_json: &str) -> String {
    raw_json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

async fn open115_oauth_callback(
    State(app_state): State<AppState>,
    Query(q): Query<OpenCallbackQuery>,
) -> Response {
    // Strict CSRF state verification (Audit 3.10): NEVER accept missing, unknown, expired, or replayed state!
    let presented_state = q.state.trim();
    let pending = if !presented_state.is_empty() {
        oauth_states()
            .remove(presented_state)
            .map(|(_, v)| v)
            .filter(|v| Instant::now() < v.expires_at)
    } else {
        None
    };

    let Some(pending) = pending else {
        return oauth_callback_html_response(
            StatusCode::BAD_REQUEST,
            "<!doctype html><html><meta charset='utf-8'><body><h3>115 开放平台授权失败</h3><p>无效或已过期的 state 参数，请重新发起授权</p></body></html>",
        );
    };

    if !q.error.trim().is_empty() {
        let msg = escape_html(if q.error_description.trim().is_empty() {
            q.error.trim()
        } else {
            q.error_description.trim()
        });
        return oauth_callback_html_response(
            StatusCode::BAD_REQUEST,
            format!(
                "<!doctype html><html><meta charset='utf-8'><body><h3>115 开放平台授权失败</h3><p>{msg}</p></body></html>"
            ),
        );
    }
    let code = q.code.trim();
    if code.is_empty() {
        return oauth_callback_html_response(
            StatusCode::BAD_REQUEST,
            "<!doctype html><html><meta charset='utf-8'><body><h3>缺少授权码 code</h3></body></html>",
        );
    }

    let client_id = pending.client_id;
    let client_secret = if !pending.client_secret.trim().is_empty() {
        pending.client_secret
    } else {
        app_state.config.read().open_platform.client_secret.clone()
    };
    let redirect_uri = pending.redirect_uri;

    if client_id.trim().is_empty() || client_secret.trim().is_empty() {
        return oauth_callback_html_response(
            StatusCode::BAD_REQUEST,
            "<!doctype html><html><meta charset='utf-8'><body><h3>未配置 115 开放平台 client_id / client_secret</h3></body></html>",
        );
    }

    let client = match build_open115_client_with_hook(&app_state, "", "", None, Some(&client_id)) {
        Ok(c) => c,
        Err(e) => {
            let msg = escape_html(&e.to_string());
            return oauth_callback_html_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "<!doctype html><html><meta charset='utf-8'><body><h3>初始化 115 客户端失败</h3><p>{msg}</p></body></html>"
                ),
            );
        }
    };

    let bundle = match client
        .exchange_oauth_code(&client_secret, code, &redirect_uri)
        .await
    {
        Ok(b) => b,
        Err(e) => {
            let msg = escape_html(&e.to_string());
            app_state.emit_system_log(
                "error",
                "115",
                format!("115 开放平台 OAuth 换取访问令牌失败: {e}"),
                Some(json!({ "action": "115open.oauth_failed" })),
            );
            return oauth_callback_html_response(
                StatusCode::BAD_GATEWAY,
                format!(
                    "<!doctype html><html><meta charset='utf-8'><body><h3>115 授权换取令牌失败</h3><p>{msg}</p></body></html>"
                ),
            );
        }
    };

    let pending_acct = pending.account_name.trim().to_owned();
    let _oauth_account_guard = if !pending_acct.is_empty() {
        Some(
            open115_account_lock(&pending_acct, &bundle.refresh_token)
                .lock_owned()
                .await,
        )
    } else {
        None
    };
    let (resolved_uid, resolved_user_name) = match build_open115_client_with_hook(
        &app_state,
        &bundle.access_token,
        &bundle.refresh_token,
        (!pending_acct.is_empty()).then_some(pending_acct.clone()),
        Some(&client_id),
    ) {
        Ok(info_client) => {
            match tokio::time::timeout(Duration::from_secs(10), info_client.user_info()).await {
                Ok(Ok(info)) => (info.user_id.trim().to_owned(), info.user_name),
                _ => (String::new(), String::new()),
            }
        }
        Err(_) => (String::new(), String::new()),
    };

    if is_valid_numeric_115_uid(&resolved_uid) {
        persist_open115_account_user_id(
            &app_state,
            (!pending_acct.is_empty()).then_some(pending_acct.as_str()),
            &resolved_uid,
            &[bundle.access_token.as_str()],
            &[bundle.refresh_token.as_str()],
            Some((
                bundle.access_token.as_str(),
                bundle.refresh_token.as_str(),
                bundle.expires_in,
            )),
        );
    }

    app_state.emit_system_log(
        "success",
        "115",
        "115 开放平台 OAuth 授权回调成功",
        Some(json!({
            "action": "115open.oauth_ok",
            "expires_in": bundle.expires_in,
            "user_id": resolved_uid,
        })),
    );

    let payload_json = escape_inline_script_json(
        &serde_json::to_string(&json!({
            "type": "hexgate_115_open_oauth",
            "access_token": bundle.access_token,
            "refresh_token": bundle.refresh_token,
            "expires_in": bundle.expires_in,
            "user_id": resolved_uid,
            "user_name": resolved_user_name,
        }))
        .unwrap_or_else(|_| "{}".into()),
    );

    let escaped_at = escape_html(&bundle.access_token);
    let escaped_rt = escape_html(&bundle.refresh_token);
    let html = format!(
        "<!doctype html><html><meta charset='utf-8'><title>115 授权成功</title><body style='font-family:system-ui;padding:24px'>\
         <h3>115 开放平台授权成功</h3>\
         <p>令牌已回传至管理界面，此窗口可关闭。</p>\
         <div><strong>Refresh Token:</strong><pre style='word-break:break-all'>{escaped_rt}</pre></div>\
         <div><strong>Access Token:</strong><pre style='word-break:break-all'>{escaped_at}</pre></div>\
         <script>try{{if(window.opener){{window.opener.postMessage({payload_json}, window.location.origin);}}}}catch(e){{}}</script>\
         </body></html>"
    );
    oauth_callback_html_response(StatusCode::OK, html)
}

fn is_storage_plugin_instance(inst: &hexgate_core::config::PluginInstanceConfig) -> bool {
    let cat = inst.category.trim().to_ascii_lowercase();
    if cat == "storage" {
        return true;
    }
    if !cat.is_empty() && cat != "other" {
        return false;
    }
    matches!(
        inst.plugin_type.trim().to_ascii_lowercase().as_str(),
        "webdav"
            | "openlist"
            | "alist"
            | "alipan"
            | "aliyun"
            | "123pan"
            | "pan123"
            | "cloud189"
            | "189"
            | "guangyapan"
            | "guangya"
            | "local"
            | "localfs"
    )
}

fn normalize_storage_account_type(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "alist" | "openlist" => "openlist".into(),
        "aliyun" | "alipan" => "alipan".into(),
        "pan123" | "123pan" => "123pan".into(),
        "189" | "cloud189" => "cloud189".into(),
        "guangya" | "guangyapan" => "guangyapan".into(),
        "localfs" | "local" => "local".into(),
        "" => "storage".into(),
        other => other.to_owned(),
    }
}

async fn list_accounts(_auth: AdminAuth, State(state): State<AppState>) -> Json<Value> {
    let cfg = state.config.read();
    let mut accounts: Vec<Value> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for (idx, a) in cfg.cookies.main_cookies.iter().enumerate() {
        if a.cookie.trim().is_empty() {
            continue;
        }
        let name = if a.name.trim().is_empty() {
            format!("主账号 #{}", idx + 1)
        } else {
            a.name.trim().to_owned()
        };
        seen_keys.insert(name.to_ascii_lowercase());
        accounts.push(json!({
            "id": name,
            "name": name,
            "enabled": a.enabled,
            "type": "cookie",
            "role": "main",
            "quota_key": a.quota_key(),
            "daily_budget": a.daily_budget,
        }));
    }

    for (idx, a) in cfg.cookies.guest_cookies.iter().enumerate() {
        if a.cookie.trim().is_empty() {
            continue;
        }
        let name = if a.name.trim().is_empty() {
            format!("客号 #{}", idx + 1)
        } else {
            a.name.trim().to_owned()
        };
        seen_keys.insert(name.to_ascii_lowercase());
        accounts.push(json!({
            "id": name,
            "name": name,
            "enabled": a.enabled,
            "type": "cookie",
            "role": "guest",
            "quota_key": a.quota_key(),
            "daily_budget": a.daily_budget,
        }));
    }

    for inst in &cfg.plugins.instances {
        let raw_type = inst.plugin_type.trim().to_ascii_lowercase();
        if raw_type == "115" || raw_type == "p115" || !is_storage_plugin_instance(inst) {
            continue;
        }
        let name = if !inst.name.trim().is_empty() {
            inst.name.trim().to_owned()
        } else {
            inst.id.trim().to_owned()
        };
        if name.is_empty() {
            continue;
        }
        let id = if !inst.id.trim().is_empty() {
            inst.id.trim().to_owned()
        } else {
            name.clone()
        };
        seen_keys.insert(id.to_ascii_lowercase());
        seen_keys.insert(name.to_ascii_lowercase());
        accounts.push(json!({
            "id": id,
            "name": name,
            "enabled": inst.enabled,
            "type": normalize_storage_account_type(&inst.plugin_type),
            "role": "storage",
        }));
    }

    for drv in state.drivers.list() {
        let dname = drv.name.trim();
        if dname.is_empty()
            || dname.eq_ignore_ascii_case("115")
            || seen_keys.contains(&dname.to_ascii_lowercase())
        {
            continue;
        }
        if matches!(drv.kind, VfsKind::P115 | VfsKind::P115Open) {
            continue;
        }
        seen_keys.insert(dname.to_ascii_lowercase());
        accounts.push(json!({
            "id": dname,
            "name": dname,
            "enabled": true,
            "type": driver_kind_label(drv.kind),
            "role": "storage",
        }));
    }

    Json(json!({
        "accounts": accounts,
        "main_cookies": cfg.cookies.main_cookies.iter().map(|a| json!({
            "name": a.name,
            "enabled": a.enabled,
            "quota_key": a.quota_key(),
            "daily_budget": a.daily_budget,
        })).collect::<Vec<_>>(),
        "guest_cookies": cfg.cookies.guest_cookies.iter().map(|a| json!({
            "name": a.name,
            "enabled": a.enabled,
            "quota_key": a.quota_key(),
            "daily_budget": a.daily_budget,
        })).collect::<Vec<_>>(),
        "open_accounts": cfg.open_platform.accounts.iter().map(|a| json!({
            "name": a.name,
            "enabled": a.enabled,
            "has_token": !a.access_token.trim().is_empty() || !a.refresh_token.trim().is_empty(),
        })).collect::<Vec<_>>(),
        "pool": state.pool115.stats(),
    }))
}

// =============================================================================
// Direct Link Cache (List + Precision Single-Key Delete vs Clear-All)
// =============================================================================

#[derive(Deserialize, Default)]
struct DirectCacheListQuery {
    #[serde(default)]
    q: String,
}

#[derive(Deserialize, Default)]
struct DirectCacheDeleteQuery {
    #[serde(default)]
    key: String,
}

async fn enrich_direct_cache_pickcode_labels(
    state: &AppState,
    pick_codes: &[String],
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut display_by_pc = HashMap::new();
    let mut file_by_pc = HashMap::new();
    if pick_codes.is_empty() {
        return (display_by_pc, file_by_pc);
    }

    for pc in pick_codes {
        let clean = pc.trim();
        if clean.is_empty() {
            continue;
        }
        // 1. Read-only lookup in organizer_records for scraped media title & filename
        if let Ok(Some((title, year, season, episode, target_name, orig_name))) =
            sqlx::query_as::<_, (String, i64, i64, i64, String, String)>(
                "SELECT tmdb_title, tmdb_year, season, episode, target_name, original_name \
                 FROM organizer_records WHERE pick_code = ? ORDER BY updated_at DESC LIMIT 1",
            )
            .bind(clean)
            .fetch_optional(state.store.pool())
            .await
        {
            let t = title.trim();
            if !t.is_empty() {
                let dn = if season > 0 && episode > 0 {
                    format!("{t} S{season:02}E{episode:02}")
                } else if episode > 0 {
                    format!("{t} E{episode:02}")
                } else if season > 0 {
                    format!("{t} S{season:02}")
                } else if year > 0 && !t.contains(&year.to_string()) {
                    format!("{t} ({year})")
                } else {
                    t.to_owned()
                };
                display_by_pc.insert(clean.to_owned(), dn);
            }
            let fn_val = if !target_name.trim().is_empty() {
                target_name.trim().to_owned()
            } else {
                orig_name.trim().to_owned()
            };
            if !fn_val.is_empty() {
                file_by_pc.insert(clean.to_owned(), fn_val);
            }
        }

        // 2. Fallback read-only filename lookup across remote_file_cache -> path_pickcode
        if !file_by_pc.contains_key(clean)
            && let Ok(Some((name, path))) = sqlx::query_as::<_, (String, String)>(
                "SELECT name, path FROM remote_file_cache WHERE pick_code = ? ORDER BY updated_at DESC LIMIT 1",
            )
            .bind(clean)
            .fetch_optional(state.store.pool())
            .await
        {
            let base = if !name.trim().is_empty() {
                name.trim().to_owned()
            } else {
                path.rsplit('/').next().unwrap_or("").trim().to_owned()
            };
            if !base.is_empty() {
                file_by_pc.insert(clean.to_owned(), base);
            }
        }
        if !file_by_pc.contains_key(clean)
            && let Ok(Some((path,))) = sqlx::query_as::<_, (String,)>(
                "SELECT path FROM path_pickcode WHERE pick_code = ? ORDER BY updated_at DESC LIMIT 1",
            )
            .bind(clean)
            .fetch_optional(state.store.pool())
            .await
        {
            let base = path.rsplit('/').next().unwrap_or("").trim().to_owned();
            if !base.is_empty() {
                file_by_pc.insert(clean.to_owned(), base);
            }
        }
    }
    (display_by_pc, file_by_pc)
}

fn non115_cache_basename(raw_path: &str, url: &str) -> String {
    let trimmed = raw_path.trim().replace('\\', "/");
    if let Some(base) = trimmed
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
    {
        return base.to_owned();
    }
    if let Ok(parsed) = reqwest::Url::parse(url)
        && let Some(seg) = parsed
            .path_segments()
            .and_then(|mut s| s.next_back())
            .filter(|s| !s.is_empty())
    {
        return urlencoding::decode(seg)
            .map(|d| d.into_owned())
            .unwrap_or_else(|_| seg.to_owned());
    }
    String::new()
}

async fn direct_cache_list(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DirectCacheListQuery>,
) -> Json<Value> {
    let (cache_ttl, playback_preheat, detail_preheat_enabled, detail_preheat_delay_ms) = {
        let cfg = state.config.read();
        (
            cfg.cookies.cache_ttl,
            cfg.emby.playback_preheat_enabled,
            cfg.emby.detail_preheat_enabled,
            cfg.emby.effective_detail_preheat_debounce_ms(),
        )
    };

    // Read strictly LIVE direct URL cache entries from Pool115 + state.non115_url_cache
    // (NEVER dump historical SQLite `path_pickcode` rows).
    let live_entries = state.pool115.list_direct_cache_entries();
    let missing_pcs: Vec<String> = live_entries
        .iter()
        .filter(|e| !e.pick_code.trim().is_empty())
        .map(|e| e.pick_code.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let (display_by_pc, file_by_pc) =
        enrich_direct_cache_pickcode_labels(&state, &missing_pcs).await;

    let needle = q.q.trim().to_ascii_lowercase();
    let mut sortable_items: Vec<(chrono::DateTime<Utc>, String, Value)> =
        Vec::with_capacity(live_entries.len() + state.non115_url_cache.len());

    for entry in live_entries {
        let file_name = if !entry.file_name.trim().is_empty() {
            entry.file_name.clone()
        } else {
            file_by_pc
                .get(entry.pick_code.trim())
                .cloned()
                .unwrap_or_default()
        };
        let display_name = display_by_pc
            .get(entry.pick_code.trim())
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if !file_name.is_empty() {
                    file_name.clone()
                } else {
                    entry.pick_code.clone()
                }
            });
        let source = if !entry.pick_code.trim().is_empty() {
            format!("pickcode:{}", entry.pick_code)
        } else {
            entry.key.clone()
        };
        let driver_name = if !entry.account_name.trim().is_empty() {
            entry.account_name.clone()
        } else {
            "115".to_owned()
        };
        let driver_type = if !entry.driver_type.trim().is_empty() {
            entry.driver_type.clone()
        } else {
            "115".to_owned()
        };

        if !needle.is_empty()
            && !entry.key.to_ascii_lowercase().contains(&needle)
            && !display_name.to_ascii_lowercase().contains(&needle)
            && !file_name.to_ascii_lowercase().contains(&needle)
            && !entry.pick_code.to_ascii_lowercase().contains(&needle)
            && !entry.account_name.to_ascii_lowercase().contains(&needle)
            && !driver_name.to_ascii_lowercase().contains(&needle)
            && !driver_type.to_ascii_lowercase().contains(&needle)
            && !entry.cdn_host.to_ascii_lowercase().contains(&needle)
            && !entry.user_agent.to_ascii_lowercase().contains(&needle)
            && !entry.ua_hash.to_ascii_lowercase().contains(&needle)
            && !source.to_ascii_lowercase().contains(&needle)
        {
            continue;
        }

        let created_at_dt = entry.created_at;
        let key_sort = entry.key.clone();
        sortable_items.push((
            created_at_dt,
            key_sort,
            json!({
                "key": entry.key,
                "display_name": display_name,
                "file_name": file_name,
                "source": source,
                "pick_code": entry.pick_code,
                "url": entry.url,
                "user_agent": entry.user_agent,
                "ua_hash": entry.ua_hash,
                "driver_name": driver_name,
                "driver_type": driver_type,
                "account_name": entry.account_name,
                "cdn_host": entry.cdn_host,
                "trace": entry.trace,
                "created_at": entry.created_at.to_rfc3339(),
                "expires_at": entry.expires_at.to_rfc3339(),
                "ttl_seconds": entry.ttl_seconds,
                "remaining_seconds": entry.remaining_seconds,
                "ttl_remaining_sec": entry.remaining_seconds,
                "endpoint": "hexgate-rs",
            }),
        ));
    }

    // Collect LIVE non-115 multi-cloud direct URL cache entries and prune expired ones.
    let now_inst = Instant::now();
    let now_utc = Utc::now();
    let mut expired_non115_keys: Vec<String> = Vec::new();
    let mut non115_live_count: usize = 0;

    for entry_ref in state.non115_url_cache.iter() {
        let key = entry_ref.key().clone();
        let cached = entry_ref.value();
        if now_inst >= cached.expires_at {
            expired_non115_keys.push(key);
            continue;
        }
        non115_live_count += 1;

        let mut parts = key.splitn(3, '|');
        let key_storage = parts.next().unwrap_or("").trim();
        let key_path = parts.next().unwrap_or("").trim();
        let key_ua = parts.next().unwrap_or("").trim();
        let res = &cached.resolution;

        let driver_name = if !key_storage.is_empty() {
            key_storage.to_owned()
        } else if !res.account_name.trim().is_empty() {
            res.account_name.clone()
        } else if !res.driver_type.trim().is_empty() {
            res.driver_type.clone()
        } else {
            "storage".to_owned()
        };
        let account_name = if !res.account_name.trim().is_empty() {
            res.account_name.clone()
        } else {
            driver_name.clone()
        };
        let driver_type = if !res.driver_type.trim().is_empty() {
            res.driver_type.clone()
        } else {
            "storage".to_owned()
        };
        let source = if !key_path.is_empty() {
            format!("storage:{driver_name}:{key_path}")
        } else if !res.pick_code.trim().is_empty() {
            format!("pickcode:{}", res.pick_code)
        } else {
            key.clone()
        };
        let file_name = if !res.file_name.trim().is_empty() {
            res.file_name.clone()
        } else {
            non115_cache_basename(key_path, &res.url)
        };
        let display_name = if !file_name.is_empty() {
            file_name.clone()
        } else if !key_path.is_empty() {
            key_path.to_owned()
        } else {
            key.clone()
        };
        let user_agent = if !key_ua.is_empty() {
            key_ua.to_owned()
        } else {
            res.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let cdn_host = reqwest::Url::parse(&res.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        let trace = if !res.trace.trim().is_empty() {
            res.trace.clone()
        } else {
            format!("cache:non115:{driver_name}")
        };

        if !needle.is_empty()
            && !key.to_ascii_lowercase().contains(&needle)
            && !display_name.to_ascii_lowercase().contains(&needle)
            && !file_name.to_ascii_lowercase().contains(&needle)
            && !res.pick_code.to_ascii_lowercase().contains(&needle)
            && !account_name.to_ascii_lowercase().contains(&needle)
            && !driver_name.to_ascii_lowercase().contains(&needle)
            && !driver_type.to_ascii_lowercase().contains(&needle)
            && !cdn_host.to_ascii_lowercase().contains(&needle)
            && !user_agent.to_ascii_lowercase().contains(&needle)
            && !source.to_ascii_lowercase().contains(&needle)
        {
            continue;
        }

        let elapsed = now_inst.saturating_duration_since(cached.created_at);
        let remaining = cached.expires_at.saturating_duration_since(now_inst);
        let total_ttl = cached
            .expires_at
            .saturating_duration_since(cached.created_at);
        let created_at_dt = now_utc - chrono::Duration::from_std(elapsed).unwrap_or_default();
        let expires_at_dt = now_utc + chrono::Duration::from_std(remaining).unwrap_or_default();
        let ttl_seconds = total_ttl.as_secs() as i64;
        let remaining_seconds = remaining.as_secs() as i64;

        let key_sort = key.clone();
        sortable_items.push((
            created_at_dt,
            key_sort,
            json!({
                "key": key,
                "display_name": display_name,
                "file_name": file_name,
                "source": source,
                "pick_code": res.pick_code,
                "url": res.url,
                "user_agent": user_agent,
                "ua_hash": "",
                "driver_name": driver_name,
                "driver_type": driver_type,
                "account_name": account_name,
                "cdn_host": cdn_host,
                "trace": trace,
                "created_at": created_at_dt.to_rfc3339(),
                "expires_at": expires_at_dt.to_rfc3339(),
                "ttl_seconds": ttl_seconds,
                "remaining_seconds": remaining_seconds,
                "ttl_remaining_sec": remaining_seconds,
                "endpoint": "hexgate-rs",
            }),
        ));
    }
    for exp_key in expired_non115_keys {
        state.non115_url_cache.remove(&exp_key);
    }

    // Sort newest first, breaking ties by key ascending (matching Go direct_cache.go).
    sortable_items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let items: Vec<Value> = sortable_items.into_iter().map(|(_, _, v)| v).collect();

    let pool_stats = state.pool115.stats();
    let count = items.len();
    Json(json!({
        "available": true,
        "reachable_endpoints": 1,
        "total_endpoints": 1,
        "count": count,
        "non115_count": non115_live_count,
        "items": items,
        "cache_ttl": cache_ttl,
        "playback_preheat": playback_preheat,
        "detail_preheat_enabled": detail_preheat_enabled,
        "detail_preheat_delay_ms": detail_preheat_delay_ms,
        "pool": pool_stats,
    }))
}

async fn direct_cache_delete_query_or_all(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DirectCacheDeleteQuery>,
) -> Json<Value> {
    let key = q.key.trim();
    if !key.is_empty() {
        return delete_single_direct_cache_key(&state, key).await;
    }

    // Clear ONLY in-memory live direct URL caches (NEVER truncate/delete SQLite `path_pickcode`).
    let removed_115 = state.pool115.clear_direct_cache();
    let removed_non115 = state.clear_non115_url_cache();
    let removed = removed_115 + removed_non115;
    state.emby_source_cache.clear();
    state.emby_item_user_cache.clear();
    state.emit_topic_event(
        "playback",
        json!({ "action": "direct_cache_invalidated", "direct_cache_cleared": true, "removed": removed }),
    );
    Json(json!({
        "status": "ok",
        "available": true,
        "cleared": true,
        "scope": "all",
        "key": "",
        "removed": removed,
    }))
}

async fn direct_cache_delete_by_path(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(raw_key): Path<String>,
) -> Json<Value> {
    let decoded = urlencoding::decode(raw_key.trim())
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| raw_key.trim().to_owned());
    delete_single_direct_cache_key(&state, &decoded).await
}

/// Precision single-key direct cache deletion: evicts ONLY the targeted in-memory direct URL entry
/// (exact key first, then pickcode/non-115 source fallback) and NEVER deletes from SQLite `path_pickcode`.
async fn delete_single_direct_cache_key(state: &AppState, raw_key: &str) -> Json<Value> {
    let key = raw_key.trim();
    let mut removed: usize = 0;

    if state.pool115.evict_direct_cache_key(key) {
        removed += 1;
    } else {
        removed += state.pool115.evict_direct_cache_by_pickcode(key);
    }

    // Evict matching live non-115 URL cache entry (exact key, leading-slash-stripped key, or `storage:<name>:<path>`).
    if state.non115_url_cache.remove(key).is_some() {
        removed += 1;
    } else if let Some(stripped) = key.strip_prefix('/')
        && state.non115_url_cache.remove(stripped).is_some()
    {
        removed += 1;
    } else if let Some(rest) = key.strip_prefix("storage:")
        && let Some((storage_part, path_part)) = rest.split_once(':')
    {
        let exact_no_ua = format!("{storage_part}|{path_part}");
        let with_ua_prefix = format!("{exact_no_ua}|");
        let matching_keys: Vec<String> = state
            .non115_url_cache
            .iter()
            .filter(|e| e.key() == &exact_no_ua || e.key().starts_with(&with_ua_prefix))
            .map(|e| e.key().clone())
            .collect();
        for k in matching_keys {
            if state.non115_url_cache.remove(&k).is_some() {
                removed += 1;
            }
        }
    }

    // Also clear matching ephemeral in-memory Emby source resolution entries (never SQLite path_pickcode).
    if state.emby_source_cache.remove(key).is_some() {
        removed += 1;
    }
    let emby_target = key.strip_prefix("emby:").unwrap_or(key);
    let scoped_matches: Vec<String> = state
        .emby_source_cache
        .iter()
        .filter(|e| crate::emby_proxy::key_matches_emby_item_id(e.key(), emby_target))
        .map(|e| e.key().clone())
        .collect();
    for k in scoped_matches {
        if state.emby_source_cache.remove(&k).is_some() {
            removed += 1;
        }
    }

    state.emit_topic_event(
        "playback",
        json!({ "action": "direct_cache_invalidated", "direct_cache_evicted": key, "removed": removed }),
    );
    Json(json!({
        "status": "ok",
        "available": true,
        "cleared": true,
        "scope": "single",
        "key": key,
        "removed": removed,
    }))
}

// =============================================================================
// Unified Scheduler API (`GET /api/tasks/scheduler`, `POST /api/tasks/scheduler/{id}/run`)
// =============================================================================

pub(crate) async fn list_scheduler_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
) -> Response {
    let jobs = state
        .scheduler_bridge()
        .map(|b| b.list_jobs())
        .unwrap_or_default();
    Json(json!({
        "tasks": jobs,
        "jobs": jobs,
        "data": jobs,
    }))
    .into_response()
}

pub(crate) async fn run_scheduler_task(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "scheduler task id is required");
    }
    let Some(bridge) = state.scheduler_bridge() else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "scheduler is not running");
    };
    match bridge.trigger_job(trimmed).await {
        Ok(res) => Json(json!({
            "ok": true,
            "id": trimmed,
            "result": res,
            "data": res,
        }))
        .into_response(),
        Err(HexError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
        Err(HexError::InvalidInput(msg)) => api_err(StatusCode::BAD_REQUEST, msg),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Unified Non-Blocking Async Tasks (STRM / Upload / Organize) — P0-17
// =============================================================================

fn parse_task_kind(task_type: &str) -> Option<TaskKind> {
    match task_type.trim().to_ascii_lowercase().as_str() {
        "strm" => Some(TaskKind::Strm),
        "upload" => Some(TaskKind::Upload),
        "organize" | "organizer" => Some(TaskKind::Organize),
        _ => None,
    }
}

fn task_runtime_id(kind: TaskKind, index: usize) -> String {
    format!("{}:{index}", kind.as_str())
}

async fn list_strm_tasks(_auth: AdminAuth, State(state): State<AppState>) -> Json<Value> {
    let tasks = state.config.read().strm.tasks.clone();
    let runtime = state.runtime_tasks.list(Some(TaskKind::Strm));
    Json(json!({ "tasks": tasks, "runtime": runtime }))
}

async fn list_tasks_by_type(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(task_type): Path<String>,
) -> Response {
    if task_type.trim().eq_ignore_ascii_case("scheduler") {
        let jobs = state
            .scheduler_bridge()
            .map(|b| b.list_jobs())
            .unwrap_or_default();
        return Json(json!({
            "type": "scheduler",
            "tasks": jobs,
            "jobs": jobs,
            "data": jobs,
        }))
        .into_response();
    }
    let Some(kind) = parse_task_kind(&task_type) else {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported task type: {task_type}"),
        );
    };
    let runtime = state.runtime_tasks.list(Some(kind));
    let cfg = state.config.read();
    match kind {
        TaskKind::Strm => {
            Json(json!({ "type": "strm", "tasks": cfg.strm.tasks, "runtime": runtime }))
                .into_response()
        }
        TaskKind::Upload => {
            let tasks: Vec<Value> = cfg
                .upload
                .tasks
                .iter()
                .enumerate()
                .map(|(index, t)| {
                    let running = state.upload.is_task_running(index);
                    let progress = state.upload.task_progress(index);
                    let driver_name = t.effective_driver_name().to_owned();
                    let cookie_name = t
                        .extra
                        .get("cookie_name")
                        .and_then(serde_yaml_ng::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| driver_name.clone());
                    json!({
                        "index": index,
                        "name": t.name,
                        "enabled": t.enabled,
                        "local_path": t.local_dir,
                        "remote_path": t.remote_dir,
                        "conflict_mode": t.conflict_mode,
                        "driver_name": driver_name,
                        "cookie_name": cookie_name,
                        "watch": t.watch,
                        "rapid_upload": t.rapid_upload,
                        "generate_strm": t.generate_strm,
                        "strm_task_index": t.strm_task_index,
                        "include_exts": t.include_exts,
                        "exclude_exts": t.exclude_exts,
                        "exclude_dirs": t.exclude_dirs,
                        "delete_after_upload": t.delete_after_upload,
                        "rapid_cooldown_mode": t.effective_rapid_cooldown_mode(),
                        "rapid_cooldown_minutes": normalize_rapid_cooldown_minutes(&t.rapid_cooldown_minutes),
                        "running": running,
                        "progress": progress,
                    })
                })
                .collect();
            Json(json!({ "type": "upload", "tasks": tasks, "runtime": runtime })).into_response()
        }
        TaskKind::Organize => {
            let tasks: Vec<Value> = if cfg.organizer.tasks.is_empty() {
                vec![json!({
                    "name": "default",
                    "movie_target_dir": cfg.organizer.movie_target_dir,
                    "tv_target_dir": cfg.organizer.tv_target_dir,
                    "anime_target_dir": cfg.organizer.anime_target_dir,
                })]
            } else {
                cfg.organizer
                    .tasks
                    .iter()
                    .map(|t| serde_json::to_value(t).unwrap_or(Value::Null))
                    .collect()
            };
            Json(json!({ "type": "organizer", "tasks": tasks, "runtime": runtime })).into_response()
        }
    }
}

async fn get_task_status(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(task_type): Path<String>,
) -> Response {
    let Some(kind) = parse_task_kind(&task_type) else {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported task type: {task_type}"),
        );
    };
    let snapshots = state.runtime_tasks.list(Some(kind));
    let running_snap = snapshots
        .iter()
        .find(|s| s.status == TaskStatus::Running)
        .cloned();
    let latest_snap = running_snap.clone().or_else(|| {
        snapshots
            .iter()
            .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
            .cloned()
    });
    let running = running_snap.is_some();
    let task_index: i64 = running_snap
        .as_ref()
        .and_then(|s| s.task_index)
        .map(|i| i as i64)
        .unwrap_or(-1);

    let (
        status_str,
        processed,
        total,
        bytes_done,
        bytes_total,
        current_item,
        message,
        started_at,
        finished_at,
        error,
    ) = match &latest_snap {
        Some(s) => (
            s.status.as_str(),
            s.processed,
            s.total,
            s.bytes_done,
            s.bytes_total,
            s.current_item.clone(),
            s.message.clone(),
            s.started_at.clone(),
            s.finished_at.clone(),
            s.error.clone(),
        ),
        None => (
            "idle",
            0,
            0,
            0,
            0,
            String::new(),
            String::new(),
            None,
            None,
            None,
        ),
    };

    Json(json!({
        "type": task_type,
        "kind": kind.as_str(),
        "running": running,
        "task_index": task_index,
        "status": status_str,
        "active_count": snapshots.iter().filter(|s| s.status == TaskStatus::Running).count(),
        "processed": processed,
        "total": total,
        "bytes_done": bytes_done,
        "bytes_total": bytes_total,
        "current_item": current_item,
        "message": message,
        "started_at": started_at,
        "finished_at": finished_at,
        "error": error,
        "current": latest_snap,
        "tasks": snapshots,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct StrmCheckQuery {
    #[serde(default)]
    task_index: Option<usize>,
}

fn has_active_cloud_driver(state: &AppState) -> bool {
    if state.pool115.primary_driver().is_some() || state.drivers.default_115().is_some() {
        return true;
    }
    state
        .drivers
        .list()
        .iter()
        .any(|d| !d.name.eq_ignore_ascii_case("local"))
}

async fn check_strm_ready_inner(state: &AppState, task_index: Option<usize>) -> Response {
    let cfg = state.config.read().clone();
    if let Some(idx) = task_index {
        let Some(task) = cfg.strm.tasks.get(idx).cloned() else {
            return api_err(StatusCode::NOT_FOUND, format!("strm task #{idx} not found"));
        };
        let storage_key = if !task.storage_name.trim().is_empty() {
            task.storage_name.trim()
        } else if !task.storage_type.trim().is_empty() {
            task.storage_type.trim()
        } else {
            "115"
        };
        let Some(driver) = resolve_storage_driver(state, storage_key) else {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("storage driver not found: {storage_key}"),
            );
        };
        let effective_task = effective_strm_task_for_driver(&task, driver.as_ref());
        return match state
            .strm
            .check_task(driver, &cfg.strm, &effective_task)
            .await
        {
            Ok(report) => Json(json!({
                "type": "strm",
                "ready": report.missing.is_empty(),
                "task_index": idx,
                "task_name": report.task_name,
                "total_remote_media": report.total_remote_media,
                "existing_strm": report.existing_strm,
                "missing": report.missing,
                "orphans": report.orphans,
            }))
            .into_response(),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }

    let has_driver = has_active_cloud_driver(state);
    let readiness =
        hexgate_strm::check_strm_ready_with_mode(&cfg, has_driver, state.is_embedded_in_lux());
    Json(json!({
        "type": "strm",
        "ready": readiness.ready,
        "missing": readiness.missing,
        "task_count": cfg.strm.tasks.len(),
        "running": state.runtime_tasks.is_kind_running(TaskKind::Strm),
    }))
    .into_response()
}

async fn check_strm_ready_endpoint(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<StrmCheckQuery>,
) -> Response {
    check_strm_ready_inner(&state, q.task_index).await
}

async fn check_task_ready(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(task_type): Path<String>,
    Query(q): Query<StrmCheckQuery>,
) -> Response {
    let Some(kind) = parse_task_kind(&task_type) else {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported task type: {task_type}"),
        );
    };
    if kind == TaskKind::Strm {
        return check_strm_ready_inner(&state, q.task_index).await;
    }
    let cfg = state.config.read();
    let has_driver = has_active_cloud_driver(&state) || !state.drivers.list().is_empty();
    let task_count = match kind {
        TaskKind::Strm => cfg.strm.tasks.len(),
        TaskKind::Upload => cfg.upload.tasks.len(),
        TaskKind::Organize => cfg.organizer.tasks.len(),
    };
    let running = state.runtime_tasks.is_kind_running(kind);
    let missing: Vec<String> = if has_driver {
        Vec::new()
    } else {
        vec!["没有可用的存储驱动".to_owned()]
    };
    Json(json!({
        "type": task_type,
        "ready": has_driver,
        "missing": missing,
        "task_count": task_count,
        "running": running,
    }))
    .into_response()
}

async fn get_upload_progress(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    Json(state.upload.task_progress_map()).into_response()
}

async fn get_task_progress(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(task_type): Path<String>,
) -> Response {
    let Some(kind) = parse_task_kind(&task_type) else {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported task type: {task_type}"),
        );
    };
    // Frontend `/api/tasks/upload/progress` expects `Record<number, TaskProgress>` directly.
    if kind == TaskKind::Upload {
        return Json(state.upload.task_progress_map()).into_response();
    }
    let snapshots = state.runtime_tasks.list(Some(kind));
    let running_snap = snapshots
        .iter()
        .find(|s| s.status == TaskStatus::Running)
        .cloned();
    let latest = running_snap.clone().or_else(|| {
        snapshots
            .iter()
            .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
            .cloned()
    });

    let (processed, total, bytes_done, bytes_total, status, current_item, message) = match &latest {
        Some(s) => (
            s.processed,
            s.total,
            s.bytes_done,
            s.bytes_total,
            s.status.as_str(),
            s.current_item.clone(),
            s.message.clone(),
        ),
        None => (0, 0, 0, 0, "idle", String::new(), String::new()),
    };
    let percent = if total > 0 {
        ((processed as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
    } else if bytes_total > 0 {
        ((bytes_done as f64 / bytes_total as f64) * 100.0).clamp(0.0, 100.0)
    } else if status == "completed" {
        100.0
    } else {
        0.0
    };

    Json(json!({
        "type": task_type,
        "running": running_snap.is_some(),
        "status": status,
        "progress": processed,
        "processed": processed,
        "total": total,
        "percent": percent,
        "bytes_done": bytes_done,
        "bytes_total": bytes_total,
        "current_item": current_item,
        "message": message,
        "tasks": snapshots,
    }))
    .into_response()
}

async fn cancel_task_by_type(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(task_type): Path<String>,
) -> Response {
    let Some(kind) = parse_task_kind(&task_type) else {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported task type: {task_type}"),
        );
    };
    let mut organizer_token_cancelled: usize = 0;
    if kind == TaskKind::Organize {
        let active_indices: Vec<usize> = state.organizer_cancels.iter().map(|e| *e.key()).collect();
        for idx in active_indices {
            if state.cancel_organizer_task(idx) {
                organizer_token_cancelled += 1;
            }
        }
    }
    let runtime_cancelled = state.runtime_tasks.cancel_kind(kind);
    let cancelled_count = organizer_token_cancelled.max(runtime_cancelled);
    let cancelled = cancelled_count > 0;
    if !cancelled {
        let err_msg = match kind {
            TaskKind::Strm => "没有 STRM 生成任务正在运行",
            TaskKind::Upload => "没有上传任务正在运行",
            TaskKind::Organize => "没有识别整理任务正在运行",
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": err_msg,
                "type": task_type,
                "cancelled": false,
                "cancelled_count": 0,
                "message": err_msg,
            })),
        )
            .into_response();
    }
    state.emit_system_log(
        "info",
        kind.as_str(),
        format!("已请求取消 {} 个 {} 任务", cancelled_count, kind.as_str()),
        None,
    );
    Json(json!({
        "type": task_type,
        "cancelled": true,
        "cancelled_count": cancelled_count,
        "message": "停止请求已发送",
    }))
    .into_response()
}

async fn cancel_indexed_task(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((task_type, index)): Path<(String, usize)>,
) -> Response {
    let Some(kind) = parse_task_kind(&task_type) else {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported task type: {task_type}"),
        );
    };
    let tid = task_runtime_id(kind, index);
    let mut cancelled = if kind == TaskKind::Organize {
        state.cancel_organizer_task(index)
    } else {
        false
    };
    cancelled |= state.runtime_tasks.cancel(&tid);
    if !cancelled {
        // Also check any running task matching kind + task_index
        for snap in state.runtime_tasks.list(Some(kind)) {
            if snap.task_index == Some(index) && snap.status == TaskStatus::Running {
                cancelled |= state.runtime_tasks.cancel(&snap.task_id);
            }
        }
    }
    if !cancelled {
        let err_msg = match kind {
            TaskKind::Strm => "没有 STRM 生成任务正在运行",
            TaskKind::Upload => "任务未在运行",
            TaskKind::Organize => "没有识别整理任务正在运行",
        };
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": err_msg,
                "type": task_type,
                "index": index,
                "task_id": tid,
                "cancelled": false,
                "message": err_msg,
            })),
        )
            .into_response();
    }
    state.emit_system_log(
        "info",
        kind.as_str(),
        format!("已发送停止信号，正在中止 {} 任务 #{}", kind.as_str(), index),
        None,
    );
    Json(json!({
        "type": task_type,
        "index": index,
        "task_id": tid,
        "cancelled": true,
        "message": "停止请求已发送",
    }))
    .into_response()
}

async fn delete_indexed_task(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((task_type, index)): Path<(String, usize)>,
) -> Response {
    if task_type == "upload" {
        if state.upload.is_task_running(index) {
            return api_err(StatusCode::CONFLICT, "任务正在运行中，无法删除");
        }
        if state.upload.has_running_at_or_after(index) {
            return api_err(
                StatusCode::CONFLICT,
                "后续上传任务正在运行中，为避免索引错位请等待运行完成后再删除",
            );
        }
    } else if let Some(kind) = match task_type.as_str() {
        "strm" => Some(TaskKind::Strm),
        "organizer" | "organize" => Some(TaskKind::Organize),
        _ => None,
    } {
        let snapshots = state.runtime_tasks.list(Some(kind));
        if snapshots
            .iter()
            .any(|s| s.status == TaskStatus::Running && s.task_index == Some(index))
        {
            return api_err(StatusCode::CONFLICT, "任务正在运行中，无法删除");
        }
        if snapshots
            .iter()
            .any(|s| s.status == TaskStatus::Running && s.task_index.is_some_and(|i| i > index))
        {
            return api_err(
                StatusCode::CONFLICT,
                "后续任务正在运行中，为避免索引错位请等待运行完成后再删除",
            );
        }
    }
    let old_cfg = state.config.read().clone();
    let mut next = old_cfg.clone();
    match task_type.as_str() {
        "strm" if index < next.strm.tasks.len() => {
            next.strm.tasks.remove(index);
        }
        "upload" if index < next.upload.tasks.len() => {
            next.upload.tasks.remove(index);
        }
        "organizer" | "organize" if index < next.organizer.tasks.len() => {
            next.organizer.tasks.remove(index);
        }
        _ => return api_err(StatusCode::NOT_FOUND, "task not found"),
    }
    match state.persist_config(None, next.clone()) {
        Ok(_) => {
            if task_type == "upload" {
                state.upload.remove_task_state(index);
            }
            state.after_config_saved(&old_cfg, &next).await;
            Json(json!({ "deleted": true, "message": format!("任务 #{index} 已删除") }))
                .into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn run_strm_task_or_type(
    auth: AdminAuth,
    state: State<AppState>,
    Path(task_type): Path<String>,
) -> Response {
    if let Ok(idx) = task_type.parse::<usize>() {
        return spawn_strm_task_inner(state.0, idx).await;
    }
    run_indexed_task(auth, state, Path((task_type, 0))).await
}

async fn run_indexed_task(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((task_type, index)): Path<(String, usize)>,
) -> Response {
    match task_type.trim().to_ascii_lowercase().as_str() {
        "strm" => spawn_strm_task_inner(state, index).await,
        "upload" => spawn_upload_task_inner(state, index).await,
        "organizer" | "organize" => spawn_organizer_task_inner(state, index).await,
        _ => api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported task type: {task_type}"),
        ),
    }
}

fn effective_strm_task_for_driver(
    task: &StrmTaskConfig,
    driver: &dyn StorageDriver,
) -> StrmTaskConfig {
    let mut effective = resolve_effective_task_for_driver(task, driver);
    if !matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
        let clean_name = normalize_storage_id(&effective.storage_name)
            .trim()
            .to_owned();
        if !clean_name.is_empty() {
            effective.storage_name = clean_name;
        }
    }
    effective
}

fn effective_strm_output_dir(task: &StrmTaskConfig, global_cfg: &StrmConfig) -> String {
    global_cfg.effective_output_dir(task)
}

async fn spawn_strm_task_inner(state: AppState, index: usize) -> Response {
    let cfg = state.config_snapshot();
    let Some(task) = cfg.strm.tasks.get(index).cloned() else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("strm task #{index} not found"),
        );
    };
    if task.path.trim().is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("STRM 任务 #{index} 远端目录路径不能为空"),
        );
    }
    let strm_cfg = cfg.strm.clone();
    let system_host = cfg.system.host.clone();
    let task_redirect_host = task
        .extra
        .get("redirect_host")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !state.is_embedded_in_lux()
        && task_redirect_host.is_empty()
        && strm_cfg.redirect_host.trim().is_empty()
        && system_host.trim().is_empty()
    {
        return api_err(
            StatusCode::BAD_REQUEST,
            "请先在系统设置或 STRM 设置中配置公网访问地址 (redirect_host / system.host)",
        );
    }

    let storage_key = if !task.storage_name.trim().is_empty() {
        task.storage_name.trim()
    } else if !task.storage_type.trim().is_empty() {
        task.storage_type.trim()
    } else {
        "115"
    };
    let Some(driver) = resolve_storage_driver(&state, storage_key) else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("storage driver not found: {storage_key}"),
        );
    };
    let effective_task = effective_strm_task_for_driver(&task, driver.as_ref());

    let task_id = task_runtime_id(TaskKind::Strm, index);
    let task_name = if effective_task.name.trim().is_empty() {
        format!("STRM #{index}")
    } else {
        effective_task.name.clone()
    };
    let handle = match state
        .runtime_tasks
        .start(&task_id, TaskKind::Strm, &task_name, Some(index))
    {
        Ok(h) => h,
        Err(e) => return api_err(StatusCode::CONFLICT, e.to_string()),
    };

    let effective_output_dir = effective_strm_output_dir(&effective_task, &strm_cfg);
    let account_key =
        crate::state::resolve_strm_account_key(&state, &cfg, &effective_task, driver.as_ref());
    let scoped_key = scoped_baseline_task_key_for_task(
        &account_key,
        &effective_task.name,
        &effective_task.path,
        &effective_output_dir,
    );

    let bg_state = state.clone();
    let bg_task_name = task_name.clone();
    let bg_task_id = task_id.clone();
    tokio::spawn(async move {
        handle.set_current_item(&effective_task.path, "正在扫描目录并生成 STRM...");
        let all_output_dirs: Vec<String> = strm_cfg
            .tasks
            .iter()
            .map(|t| effective_strm_output_dir(t, &strm_cfg))
            .collect();
        let opts = StrmRunOptions {
            all_output_dirs,
            cancel: Some(handle.cancel_token().subscribe()),
            account_key: Some(account_key.clone()),
            baseline_task_key: Some(scoped_key),
            system_host,
            redirect_port: 0,
            embedded_protocol: Some(bg_state.is_embedded_in_lux()),
        };
        let scope = binding_scope_for_strm_task(index);
        let scoped_gen = bg_state
            .store
            .get_binding_generation(&scope)
            .await
            .unwrap_or(0);
        let bg_gen = bg_state.strm.resolve_binding_generation(scoped_gen).await;

        match bg_state
            .strm
            .run_task_with_options(driver.clone(), &strm_cfg, &effective_task, bg_gen, opts)
            .await
        {
            Ok(report) => {
                if handle.is_cancelled() {
                    handle.mark_cancelled(format!("STRM 任务「{bg_task_name}」已取消"));
                } else {
                    handle.set_total(report.total_remote_files, 0);
                    handle.advance(
                        report.strm_written + report.strm_unchanged,
                        0,
                        &effective_output_dir,
                    );
                    crate::scheduler::notify_media_servers_if_changed(
                        &bg_state,
                        std::slice::from_ref(&report),
                    )
                    .await;
                    spawn_strm_hexpool_ingest_if_enabled(&bg_state, std::slice::from_ref(&report));
                    let guard_suffix = if report.orphan_guard_triggered {
                        match report.orphan_guard_reason.as_deref() {
                            Some(reason) if !reason.trim().is_empty() => {
                                format!("（注意：{reason}）")
                            }
                            _ => "（注意：已触发孤儿清理安全保护）".to_owned(),
                        }
                    } else {
                        String::new()
                    };
                    let summary = format!(
                        "STRM 任务「{bg_task_name}」完成：新增 {}，未变 {}，清理孤儿 {}{guard_suffix}",
                        report.strm_written, report.strm_unchanged, report.orphans_deleted
                    );
                    handle.complete(&summary);
                    let log_level = if report.orphan_guard_triggered {
                        "warn"
                    } else {
                        "info"
                    };
                    bg_state.emit_system_log(
                        log_level,
                        "strm",
                        &summary,
                        Some(json!({
                            "task_id": bg_task_id,
                            "task_name": bg_task_name,
                            "written": report.strm_written,
                            "unchanged": report.strm_unchanged,
                            "orphans_deleted": report.orphans_deleted,
                            "orphan_guard_triggered": report.orphan_guard_triggered,
                            "orphan_guard_reason": report.orphan_guard_reason,
                        })),
                    );
                }
                bg_state.emit_topic_event("strm", json!({ "task_id": bg_task_id, "done": true }));
            }
            Err(e) => {
                let err_str = e.to_string();
                if handle.is_cancelled() {
                    handle.mark_cancelled(format!("STRM 任务「{bg_task_name}」已取消"));
                } else {
                    handle.fail(format!("STRM 任务失败: {err_str}"));
                }
                bg_state.emit_system_log(
                    "error",
                    "strm",
                    format!("STRM 任务「{bg_task_name}」失败: {err_str}"),
                    Some(json!({ "task_id": bg_task_id, "error": err_str })),
                );
                bg_state
                    .emit_topic_event("strm", json!({ "task_id": bg_task_id, "error": err_str }));
            }
        }
    });

    state.emit_topic_event(
        "strm",
        json!({ "task_id": task_id, "status": "running", "index": index }),
    );
    Json(json!({
        "started": true,
        "accepted": true,
        "running": true,
        "task_id": task_id,
        "task_name": task_name,
        "index": index,
        "status": "running",
        "message": format!("STRM 任务「{task_name}」已在后台启动"),
    }))
    .into_response()
}

async fn spawn_upload_task_inner(state: AppState, index: usize) -> Response {
    let task = {
        let cfg = state.config.read();
        let Some(t) = cfg.upload.tasks.get(index).cloned() else {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("upload task #{index} not found"),
            );
        };
        t
    };

    let target_driver = task.effective_driver_name().to_owned();
    let Some(driver) = resolve_storage_driver(&state, &target_driver) else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!(
                "upload storage driver not found: {}",
                if target_driver.is_empty() {
                    "115"
                } else {
                    target_driver.as_str()
                }
            ),
        );
    };

    let task_id = task_runtime_id(TaskKind::Upload, index);
    let task_name = if task.name.trim().is_empty() {
        format!("Upload #{index}")
    } else {
        task.name.clone()
    };
    let handle =
        match state
            .runtime_tasks
            .start(&task_id, TaskKind::Upload, &task_name, Some(index))
        {
            Ok(h) => h,
            Err(e) => return api_err(StatusCode::CONFLICT, e.to_string()),
        };

    let bg_state = state.clone();
    let bg_task_name = task_name.clone();
    let bg_task_id = task_id.clone();
    tokio::spawn(async move {
        let binding_gen = bg_state
            .store
            .get_binding_generation_high_water()
            .await
            .unwrap_or(1);
        let opts = UploadRunOptions {
            task_index: Some(index),
            task_handle: Some(handle.clone()),
            ..Default::default()
        };
        match bg_state
            .upload
            .run_task_with_options(driver, &task, binding_gen, opts)
            .await
        {
            Ok(summary) => {
                let msg = format!(
                    "上传任务「{bg_task_name}」结束：秒传 {}，直传 {}，跳过 {}，失败 {}",
                    summary.uploaded_rapid,
                    summary.uploaded_oss,
                    summary.skipped_existing,
                    summary.failed
                );
                if summary.cancelled || handle.is_cancelled() {
                    handle.mark_cancelled(&msg);
                } else {
                    handle.complete(&msg);
                }
                bg_state.emit_system_log(
                    if summary.failed > 0 { "warn" } else { "info" },
                    "upload",
                    &msg,
                    Some(json!({
                        "task_id": bg_task_id,
                        "uploaded_rapid": summary.uploaded_rapid,
                        "uploaded_oss": summary.uploaded_oss,
                        "failed": summary.failed,
                    })),
                );
                bg_state
                    .emit_topic_event("downloads", json!({ "task_id": bg_task_id, "done": true }));
            }
            Err(e) => {
                let err_str = e.to_string();
                if handle.is_cancelled() {
                    handle.mark_cancelled(format!("上传任务「{bg_task_name}」已取消"));
                } else {
                    handle.fail(format!("上传任务失败: {err_str}"));
                }
                bg_state.emit_system_log(
                    "error",
                    "upload",
                    format!("上传任务「{bg_task_name}」失败: {err_str}"),
                    Some(json!({ "task_id": bg_task_id, "error": err_str })),
                );
                bg_state.emit_topic_event(
                    "downloads",
                    json!({ "task_id": bg_task_id, "error": err_str }),
                );
            }
        }
    });

    state.emit_topic_event(
        "downloads",
        json!({ "task_id": task_id, "status": "running", "index": index }),
    );
    Json(json!({
        "started": true,
        "accepted": true,
        "running": true,
        "task_id": task_id,
        "task_name": task_name,
        "index": index,
        "status": "running",
        "message": format!("上传任务「{task_name}」已在后台启动"),
    }))
    .into_response()
}

struct OrganizerCancelGuard {
    state: AppState,
    index: usize,
}

impl Drop for OrganizerCancelGuard {
    fn drop(&mut self) {
        self.state.finish_organizer_cancel_token(self.index);
    }
}

fn path_is_under_root(path: &str, root: &str) -> bool {
    let norm_path = normalize_cloud_path(path);
    let norm_root = normalize_cloud_path(root);
    if norm_root == "/" {
        return true;
    }
    norm_path == norm_root || norm_path.starts_with(&format!("{norm_root}/"))
}

fn matching_strm_tasks_for_organizer(
    state: &AppState,
    strm_cfg: &hexgate_core::StrmConfig,
    task: &hexgate_core::OrganizerTaskConfig,
    strm_paths: &[String],
) -> Vec<(usize, hexgate_core::StrmTaskConfig)> {
    if let Some(idx) = task.explicit_strm_task_index() {
        return strm_cfg
            .tasks
            .get(idx)
            .filter(|t| !t.path.trim().is_empty())
            .cloned()
            .map(|t| vec![(idx, t)])
            .unwrap_or_default();
    }

    strm_cfg
        .tasks
        .iter()
        .enumerate()
        .filter(|(_, st)| {
            if !st.enabled || st.path.trim().is_empty() {
                return false;
            }
            if !crate::state::strm_task_matches_organizer_driver(state, st, &task.driver_name) {
                return false;
            }
            (!task.movie_dest_path.trim().is_empty()
                && path_is_under_root(&task.movie_dest_path, &st.path))
                || (!task.tv_dest_path.trim().is_empty()
                    && path_is_under_root(&task.tv_dest_path, &st.path))
                || strm_paths.iter().any(|p| path_is_under_root(p, &st.path))
        })
        .map(|(i, st)| (i, st.clone()))
        .collect()
}

async fn spawn_organizer_task_inner(state: AppState, index: usize) -> Response {
    let (
        task,
        org_cfg,
        movie_policy,
        tv_policy,
        proxy_url,
        strm_cfg,
        system_host,
        _emby_cfg,
        _lux_cfg,
    ) = {
        let cfg = state.config.read();
        let Some(t) = cfg.organizer.tasks.get(index).cloned() else {
            return api_err(
                StatusCode::BAD_REQUEST,
                "use POST /api/organizer/run with an explicit source_dir or configure organizer.tasks first",
            );
        };
        let proxy = (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone());
        (
            t,
            cfg.organizer.clone(),
            cfg.movie.clone(),
            cfg.tv.clone(),
            proxy,
            cfg.strm.clone(),
            cfg.system.host.clone(),
            cfg.emby.clone(),
            cfg.lux.clone(),
        )
    };
    if task.source_path.trim().is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("organizer task #{index} has empty source_path"),
        );
    }

    let is_local = task.task_type.trim().eq_ignore_ascii_case("local")
        || task.driver_name.trim().eq_ignore_ascii_case("local");
    let cloud_driver = if is_local {
        None
    } else {
        let Some(d) = resolve_storage_driver(&state, &task.driver_name) else {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("organizer storage driver not found: {}", task.driver_name),
            );
        };
        Some(d)
    };

    let task_id = task_runtime_id(TaskKind::Organize, index);
    let task_name = if task.name.trim().is_empty() {
        format!("Organizer #{index}")
    } else {
        task.name.clone()
    };
    let handle =
        match state
            .runtime_tasks
            .start(&task_id, TaskKind::Organize, &task_name, Some(index))
        {
            Ok(h) => h,
            Err(e) => return api_err(StatusCode::CONFLICT, e.to_string()),
        };
    let cancel_token = state.start_organizer_cancel_token(index);

    let bg_state = state.clone();
    let bg_task_name = task_name.clone();
    let bg_task_id = task_id.clone();
    tokio::spawn(async move {
        let _cancel_guard = OrganizerCancelGuard {
            state: bg_state.clone(),
            index,
        };
        handle.set_current_item(&task.source_path, "正在执行媒体整理...");
        let tmdb = bg_state.shared_tmdb_client().unwrap_or_else(|| {
            Arc::new(TmdbClient::with_options(
                &org_cfg.tmdb_api_key,
                &org_cfg.tmdb_language,
                &org_cfg.region,
                proxy_url.as_deref(),
            ))
        });
        let douban = bg_state.shared_douban_client();

        let res_outcome: Result<(String, bool), String> = if is_local {
            let local_org = LocalOrganizer::new(
                bg_state.store.clone(),
                bg_state.events.clone(),
                tmdb,
                douban,
            )
            .with_naming_policy(org_cfg.naming.clone());
            let opts = LocalOrganizerOptions {
                cancel: Some(cancel_token.clone()),
                skip_metadata_scrape: bg_state.should_skip_duplicate_metadata_scrape(),
                ..Default::default()
            };
            match local_org
                .run_task(index, &task, &movie_policy, &tv_policy, None, &opts)
                .await
            {
                Ok(rep) => {
                    if !task.dry_run && rep.succeeded > 0 {
                        let local_paths: Vec<String> = rep
                            .items
                            .iter()
                            .filter(|i| {
                                i.status == "success" && !i.target_path.as_os_str().is_empty()
                            })
                            .map(|i| i.target_path.to_string_lossy().into_owned())
                            .collect();
                        bg_state.notify_media_servers_paths(&local_paths, &[]).await;
                    }
                    Ok((
                        format!(
                            "本地整理「{bg_task_name}」完成：成功 {}，失败 {}，跳过 {}",
                            rep.succeeded, rep.failed, rep.skipped
                        ),
                        rep.cancelled,
                    ))
                }
                Err(e) => Err(e.to_string()),
            }
        } else {
            let driver = cloud_driver.expect("checked above");
            let engine = OrganizerEngine::new(
                bg_state.store.clone(),
                bg_state.events.clone(),
                org_cfg.clone(),
            )
            .with_policies(movie_policy.clone(), tv_policy.clone())
            .with_shared_inbox_cache(bg_state.organizer_inbox_cache.clone())
            .with_tmdb_client(tmdb)
            .with_douban_client(douban);
            let opts = OrganizeRunOptions {
                task_index: index as i64,
                task_config: Some(task.clone()),
                movie_policy: Some(movie_policy.clone()),
                tv_policy: Some(tv_policy.clone()),
                min_video_size_mb: task.min_video_size_mb,
                cancel: Some(cancel_token.clone()),
                ..Default::default()
            };
            match engine
                .organize_with_options(
                    driver.clone(),
                    &bg_task_name,
                    &task.source_path,
                    task.dry_run,
                    opts,
                )
                .await
            {
                Ok(rep) => {
                    // Auto-generate incremental STRM with system_host when configured
                    if task.auto_generate_strm
                        && !task.dry_run
                        && !rep.cancelled
                        && !rep.strm_paths.is_empty()
                    {
                        let cfg_snapshot = bg_state.config_snapshot();
                        let matched_strm = matching_strm_tasks_for_organizer(
                            &bg_state,
                            &strm_cfg,
                            &task,
                            &rep.strm_paths,
                        );
                        let mut strm_reports = Vec::new();
                        for (strm_idx, strm_task) in matched_strm {
                            let strm_drv = if !strm_task.storage_name.trim().is_empty() {
                                let strm_drv_key = strm_task.storage_name.trim();
                                let Some(found) = resolve_storage_driver(&bg_state, strm_drv_key)
                                else {
                                    bg_state.emit_system_log(
                                        "error",
                                        "strm",
                                        format!(
                                            "整理任务「{bg_task_name}」联动 STRM「{}」失败: 未找到存储驱动 {}",
                                            strm_task.name, strm_drv_key
                                        ),
                                        None,
                                    );
                                    continue;
                                };
                                found
                            } else {
                                driver.clone()
                            };
                            let effective_strm_task =
                                effective_strm_task_for_driver(&strm_task, strm_drv.as_ref());
                            let scope = binding_scope_for_strm_task(strm_idx);
                            let bg_gen = bg_state
                                .store
                                .get_binding_generation(&scope)
                                .await
                                .unwrap_or(1);
                            let strm_account_key = crate::state::resolve_strm_account_key(
                                &bg_state,
                                &cfg_snapshot,
                                &effective_strm_task,
                                strm_drv.as_ref(),
                            );
                            let strm_effective_out =
                                effective_strm_output_dir(&effective_strm_task, &strm_cfg);
                            let strm_scoped_key = scoped_baseline_task_key_for_task(
                                &strm_account_key,
                                &effective_strm_task.name,
                                &effective_strm_task.path,
                                &strm_effective_out,
                            );
                            let strm_opts = StrmRunOptions {
                                account_key: Some(strm_account_key),
                                baseline_task_key: Some(strm_scoped_key),
                                system_host: system_host.clone(),
                                ..Default::default()
                            };
                            match bg_state
                                .strm
                                .apply_targeted_paths_with_options(
                                    strm_drv,
                                    &strm_cfg,
                                    &effective_strm_task,
                                    &rep.strm_paths,
                                    bg_gen,
                                    strm_opts,
                                )
                                .await
                            {
                                Ok(srep) => strm_reports.push(srep),
                                Err(se) => {
                                    bg_state.emit_system_log(
                                        "error",
                                        "strm",
                                        format!(
                                            "整理任务「{bg_task_name}」联动 STRM「{}」失败: {se}",
                                            strm_task.name
                                        ),
                                        None,
                                    );
                                }
                            }
                        }
                        if !strm_reports.is_empty() {
                            crate::scheduler::notify_media_servers_if_changed(
                                &bg_state,
                                &strm_reports,
                            )
                            .await;
                            spawn_strm_hexpool_ingest_if_enabled(&bg_state, &strm_reports);
                            bg_state.emit_topic_event(
                                "strm",
                                json!({ "origin": "organizer_auto_strm", "task_index": index }),
                            );
                        }
                    }
                    Ok((
                        format!(
                            "云端整理「{bg_task_name}」完成：成功 {}，失败 {}，跳过 {}",
                            rep.succeeded, rep.failed, rep.skipped
                        ),
                        rep.cancelled,
                    ))
                }
                Err(e) => Err(e.to_string()),
            }
        };

        match res_outcome {
            Ok((summary, was_cancelled)) => {
                if was_cancelled || handle.is_cancelled() {
                    handle.mark_cancelled(&summary);
                } else {
                    handle.complete(&summary);
                }
                bg_state.emit_system_log("info", "organizer", &summary, None);
                bg_state.emit_topic_event(
                    "downloads",
                    json!({ "task_id": bg_task_id, "task_index": index, "done": true }),
                );
            }
            Err(err_str) => {
                handle.fail(format!("整理任务失败: {err_str}"));
                bg_state.emit_system_log(
                    "error",
                    "organizer",
                    format!("整理任务「{bg_task_name}」失败: {err_str}"),
                    None,
                );
                bg_state.emit_topic_event(
                    "downloads",
                    json!({ "task_id": bg_task_id, "task_index": index, "error": err_str }),
                );
            }
        }
    });

    Json(json!({
        "started": true,
        "accepted": true,
        "running": true,
        "task_id": task_id,
        "task_name": task_name,
        "index": index,
        "task_index": index,
        "status": "running",
        "message": format!("整理任务「{task_name}」已在后台启动"),
    }))
    .into_response()
}

fn resolve_storage_driver(state: &AppState, name: &str) -> Option<Arc<dyn StorageDriver>> {
    let trimmed = normalize_storage_id(name).trim();
    if is_generic_115_ref(trimmed) {
        return state
            .drivers
            .get("115")
            .or_else(|| state.drivers.default_115())
            .or_else(|| {
                state
                    .pool115
                    .primary_driver()
                    .map(|d| d as Arc<dyn StorageDriver>)
            });
    }
    if let Some(d) = state.drivers.get(trimmed) {
        return Some(d);
    }
    if let Some(d115) = state.resolve_115_driver_strict(trimmed) {
        return Some(d115 as Arc<dyn StorageDriver>);
    }
    let cfg = state.config.read();
    for inst in &cfg.plugins.instances {
        let ptype = inst.plugin_type.trim().to_ascii_lowercase();
        if ptype == "115" || ptype == "p115" {
            continue;
        }
        if inst.id.eq_ignore_ascii_case(trimmed) || inst.name.eq_ignore_ascii_case(trimmed) {
            if !inst.id.trim().is_empty()
                && let Some(d) = state.drivers.get(inst.id.trim())
            {
                return Some(d);
            }
            if !inst.name.trim().is_empty()
                && let Some(d) = state.drivers.get(inst.name.trim())
            {
                return Some(d);
            }
        }
    }
    None
}

// =============================================================================
// STRM Records & Incremental Life Events
// =============================================================================

async fn list_strm_records(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.list_strm_task_records(100).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Non-blocking post-STRM HexPool incremental ingest hook (Audit 7.4):
/// whenever STRM runs or life-events add/remove files and HexPool auto-sync is enabled,
/// enqueue `state.services.hexpool.ingest_strm_changes(...)` asynchronously without blocking callers.
fn spawn_strm_hexpool_ingest_entries(
    state: &AppState,
    entries: &[hexgate_strm::StrmGeneratedEntry],
    removed_paths: &[String],
) {
    let hexpool_auto_sync = {
        let cfg = state.config.read();
        cfg.hexpool.enabled && cfg.hexpool.publish_enabled && cfg.hexpool.auto_sync
    };
    if !hexpool_auto_sync {
        return;
    }

    let mut seen_candidates = std::collections::HashSet::new();
    let mut candidates: Vec<HexPoolStmCandidate> = Vec::new();
    for entry in entries {
        let key = (
            entry.driver_name.trim().to_ascii_lowercase(),
            entry.remote_path.trim().to_owned(),
        );
        if key.1.is_empty() || !seen_candidates.insert(key) {
            continue;
        }
        candidates.push(HexPoolStmCandidate {
            driver_name: entry.driver_name.clone(),
            file_path: entry.remote_path.clone(),
            file_name: entry.file_name.clone(),
            file_size: entry.file_size,
            pick_code: entry.pick_code.clone(),
            sha1: entry.sha1.clone(),
            media_type: entry.media_type.clone(),
            publish_origin: "strm".to_owned(),
            ..Default::default()
        });
    }
    let mut seen_removed = std::collections::HashSet::new();
    let mut removed: Vec<String> = Vec::new();
    for path in removed_paths {
        let trimmed = path.trim();
        if !trimmed.is_empty() && seen_removed.insert(trimmed.to_owned()) {
            removed.push(trimmed.to_owned());
        }
    }
    if candidates.is_empty() && removed.is_empty() {
        return;
    }

    let st = state.clone();
    tokio::spawn(async move {
        match st
            .services
            .hexpool
            .ingest_strm_changes(&candidates, &removed)
            .await
        {
            Ok(hp_rep) => {
                if hp_rep.upserted > 0 || hp_rep.stale_pruned > 0 {
                    st.emit_system_log(
                        "info",
                        "hexpool",
                        format!(
                            "STRM 联动 HexPool 增量同步完成：新增/更新 {}，清理失效 {}",
                            hp_rep.upserted, hp_rep.stale_pruned
                        ),
                        Some(json!({
                            "action": "hexpool.strm_ingest",
                            "upserted": hp_rep.upserted,
                            "stale_pruned": hp_rep.stale_pruned,
                        })),
                    );
                }
            }
            Err(e) => {
                st.emit_system_log(
                    "warn",
                    "hexpool",
                    format!("STRM 联动 HexPool 增量同步失败: {e}"),
                    Some(json!({ "action": "hexpool.strm_ingest_failed" })),
                );
            }
        }
    });
}

fn spawn_strm_hexpool_ingest_if_enabled(state: &AppState, reports: &[StrmRunReport]) {
    let mut entries = Vec::new();
    let mut removed = Vec::new();
    for rep in reports {
        entries.extend(rep.added_entries.iter().cloned());
        removed.extend(rep.removed_paths.iter().cloned());
    }
    spawn_strm_hexpool_ingest_entries(state, &entries, &removed);
}

async fn collect_eligible_115_sync_targets(state: &AppState) -> Vec<AccountSyncTarget> {
    let cfg_snapshot = state.config.read().clone();
    let cookies_cfg = &cfg_snapshot.cookies;
    let high_water = state
        .store
        .get_binding_generation_high_water()
        .await
        .unwrap_or(1);
    let mut targets: Vec<AccountSyncTarget> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for (idx, acct) in cookies_cfg.main_cookies.iter().enumerate() {
        if !acct.enabled || acct.cookie.trim().is_empty() {
            continue;
        }
        let account_key = acct.quota_key();
        if !seen_keys.insert(account_key.clone()) {
            continue;
        }
        let lookup_name = if acct.name.trim().is_empty() {
            format!("主账号 #{}", idx + 1)
        } else {
            acct.name.trim().to_owned()
        };
        let drv = state
            .pool115
            .driver_by_name(&lookup_name)
            .or_else(|| state.pool115.driver_by_name(&account_key))
            .or_else(|| {
                (idx == 0 && acct.uid().is_none())
                    .then(|| state.pool115.primary_driver())
                    .flatten()
            });
        if let Some(driver) = drv {
            let account_name = if acct.name.trim().is_empty() {
                driver.account_name().to_owned()
            } else {
                acct.name.trim().to_owned()
            };
            let bg_gen = state
                .store
                .get_binding_generation(&binding_scope_for_account(&account_name))
                .await
                .ok()
                .unwrap_or(0)
                .max(high_water)
                .max(1);
            let aliases =
                crate::scheduler::collect_same_uid_115_aliases(&cfg_snapshot, &account_key);
            targets.push(AccountSyncTarget {
                account_key,
                account_name,
                aliases,
                driver: driver as Arc<dyn StorageDriver>,
                binding_generation: bg_gen,
                is_default: targets.is_empty(),
            });
        }
    }

    if targets.is_empty() {
        if let Some(primary) = state.pool115.primary_driver() {
            let account_name = primary.account_name().to_owned();
            let account_key = if primary.quota_key().trim().is_empty() {
                "primary".to_owned()
            } else {
                primary.quota_key().to_owned()
            };
            let bg_gen = state
                .store
                .get_binding_generation(&binding_scope_for_account(&account_name))
                .await
                .ok()
                .unwrap_or(0)
                .max(high_water)
                .max(1);
            let aliases =
                crate::scheduler::collect_same_uid_115_aliases(&cfg_snapshot, &account_key);
            targets.push(AccountSyncTarget {
                account_key,
                account_name,
                aliases,
                driver: primary as Arc<dyn StorageDriver>,
                binding_generation: bg_gen,
                is_default: true,
            });
        } else if let Some(drv) = state.drivers.default_115() {
            let account_name = drv.account_name().to_owned();
            let account_key = if account_name.trim().is_empty() {
                "primary".to_owned()
            } else {
                account_name.clone()
            };
            targets.push(AccountSyncTarget {
                account_key,
                account_name,
                aliases: Vec::new(),
                driver: drv,
                binding_generation: high_water,
                is_default: true,
            });
        }
    }

    targets
}

async fn sync_life_events(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let targets = collect_eligible_115_sync_targets(&state).await;
    if targets.is_empty() {
        return api_err(StatusCode::NOT_FOUND, "no enabled 115 account configured");
    }
    let (strm_cfg, tasks) = {
        let cfg = state.config.read();
        (cfg.strm.clone(), cfg.strm.tasks.clone())
    };

    let mut results: Vec<Value> = Vec::with_capacity(targets.len());
    let mut all_strm_reports: Vec<StrmRunReport> = Vec::new();
    let mut all_added_entries: Vec<hexgate_strm::StrmGeneratedEntry> = Vec::new();
    let mut all_removed_paths: Vec<String> = Vec::new();
    let mut total_polled_events = 0usize;
    let mut total_new_events = 0usize;
    let mut total_strm_written = 0usize;
    let mut total_orphans_deleted = 0usize;
    let mut orphan_guard_reasons: Vec<String> = Vec::new();
    let mut failed_accounts = 0usize;
    let mut first_error: Option<String> = None;
    let mut first_report: Option<Value> = None;
    let enabled_tasks_count = tasks.iter().filter(|t| t.enabled).count();

    for target in &targets {
        let acct_lock = state
            .life_events_locks
            .entry(target.account_key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _acct_guard = acct_lock.lock().await;
        let idle_tasks = crate::scheduler::filter_idle_strm_tasks(&state, &tasks);
        match state
            .incremental
            .poll_and_sync_account(target, &strm_cfg, &idle_tasks)
            .await
        {
            Ok(rep) => {
                total_polled_events += rep.polled_events;
                total_new_events += rep.new_events;
                for sr in &rep.strm_reports {
                    total_strm_written += sr.strm_written;
                    total_orphans_deleted += sr.orphans_deleted;
                    if sr.orphan_guard_triggered
                        && let Some(reason) = sr.orphan_guard_reason.as_deref()
                        && !reason.trim().is_empty()
                        && !orphan_guard_reasons.iter().any(|r| r == reason)
                    {
                        orphan_guard_reasons.push(reason.to_owned());
                    }
                }
                all_added_entries.extend(rep.added_entries.iter().cloned());
                all_removed_paths.extend(rep.removed_paths.iter().cloned());
                all_strm_reports.extend(rep.strm_reports.iter().cloned());
                let cursor = state
                    .store
                    .get_life_event_state(&rep.account_key)
                    .await
                    .ok()
                    .flatten()
                    .map(|s| s.cursor)
                    .unwrap_or_default();
                if first_report.is_none() {
                    first_report = serde_json::to_value(&rep).ok();
                }
                results.push(json!({
                    "account_key": rep.account_key,
                    "account_name": target.account_name,
                    "binding_generation": target.binding_generation,
                    "cursor": cursor,
                    "polled_events": rep.polled_events,
                    "new_events": rep.new_events,
                    "incremental_applied": rep.incremental_applied,
                    "triggered_full_fallback": rep.triggered_full_fallback,
                    "strm_reports": rep.strm_reports,
                }));
            }
            Err(e) => {
                failed_accounts += 1;
                let err_str = e.to_string();
                if first_error.is_none() {
                    first_error = Some(format!("{}：{}", target.account_name, err_str));
                }
                results.push(json!({
                    "account_key": target.account_key,
                    "account_name": target.account_name,
                    "binding_generation": target.binding_generation,
                    "polled_events": 0,
                    "new_events": 0,
                    "error": err_str,
                }));
            }
        }
    }

    if !all_strm_reports.is_empty() {
        crate::scheduler::notify_media_servers_if_changed(&state, &all_strm_reports).await;
    }
    if !all_added_entries.is_empty() || !all_removed_paths.is_empty() {
        spawn_strm_hexpool_ingest_entries(&state, &all_added_entries, &all_removed_paths);
    }

    state.emit_topic_event(
        "strm",
        json!({
            "life_events_polled": true,
            "accounts_polled": targets.len(),
            "accounts_failed": failed_accounts,
            "new_events": total_new_events,
        }),
    );

    let orphan_guard_triggered = !orphan_guard_reasons.is_empty()
        || all_strm_reports.iter().any(|r| r.orphan_guard_triggered);
    let message = if failed_accounts == targets.len() {
        format!(
            "115 变动检查失败：{}",
            first_error.as_deref().unwrap_or("请检查 115 账号登录态")
        )
    } else if failed_accounts > 0 {
        format!(
            "115 变动检查部分失败（{} / {} 个账号失败）：{}",
            failed_accounts,
            targets.len(),
            first_error.as_deref().unwrap_or("请查看账号状态")
        )
    } else if enabled_tasks_count == 0 {
        "当前没有已启用的 STRM 任务，已跳过变动同步".to_owned()
    } else if total_new_events > 0 || total_strm_written > 0 || total_orphans_deleted > 0 {
        let mut msg = format!(
            "已完成 115 变动检查：处理 {} 条变动，新增 {}，清理孤儿 {}",
            total_new_events, total_strm_written, total_orphans_deleted
        );
        if orphan_guard_triggered {
            if let Some(reason) = orphan_guard_reasons.first() {
                msg.push_str(&format!("（注意：{reason}）"));
            } else {
                msg.push_str("（注意：已触发孤儿清理安全保护）");
            }
        }
        msg
    } else {
        "已完成 115 变动检查，暂无新增变更".to_owned()
    };

    Json(json!({
        "message": message,
        "accounts_polled": targets.len(),
        "accounts_failed": failed_accounts,
        "enabled_tasks": enabled_tasks_count,
        "first_error": first_error,
        "polled_events": total_polled_events,
        "new_events": total_new_events,
        "strm_written": total_strm_written,
        "orphans_deleted": total_orphans_deleted,
        "orphan_guard_triggered": orphan_guard_triggered,
        "orphan_guard_reasons": orphan_guard_reasons,
        "strm_reports": all_strm_reports,
        "results": results,
        "report": first_report,
    }))
    .into_response()
}

fn is_virtual_binding_scope_key(key: &str) -> bool {
    let k = key.trim();
    k == "115:global" || k.starts_with("115:account:") || k.starts_with("strm:task:")
}

async fn life_events_status(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let (life_cfg, has_enabled_task) = {
        let cfg = state.config.read();
        (
            cfg.strm.life_events.clone(),
            cfg.strm.tasks.iter().any(|t| t.enabled),
        )
    };
    let high_water = state
        .store
        .get_binding_generation_high_water()
        .await
        .unwrap_or(1);
    let raw_states = state
        .store
        .list_life_event_states()
        .await
        .unwrap_or_default();
    let states: Vec<_> = raw_states
        .into_iter()
        .filter(|row| !is_virtual_binding_scope_key(&row.account_key))
        .collect();
    let eligible_targets = collect_eligible_115_sync_targets(&state).await;
    let init_mode = life_cfg.effective_init_mode();
    let accounts: Vec<Value> = states
        .iter()
        .map(|row| {
            json!({
                "account_key": row.account_key,
                "binding_generation": row.binding_generation,
                "cursor": row.cursor,
                "init_mode": init_mode,
                "last_poll_at": row.last_poll_at,
                "last_event_at": row.last_event_at,
                "last_error": row.last_error,
                "consecutive_failures": row.consecutive_failures,
                "events_processed_total": row.events_processed_total,
                "updated_at": row.updated_at,
            })
        })
        .collect();
    let eligible_accounts: Vec<Value> = eligible_targets
        .iter()
        .map(|t| {
            json!({
                "account_key": t.account_key,
                "account_name": t.account_name,
            })
        })
        .collect();
    let primary_cursor = states.first().cloned();
    let running = life_cfg.enabled && has_enabled_task && !eligible_targets.is_empty();
    let not_running_reason: Option<&str> = if !life_cfg.enabled {
        None
    } else if eligible_targets.is_empty() {
        Some("未检测到已启用的 115 Cookie 账号（115 变动接口暂不支持纯 Open115 令牌）")
    } else if !has_enabled_task {
        Some("当前没有已启用的 STRM 任务")
    } else {
        None
    };

    Json(json!({
        "enabled": life_cfg.enabled,
        "running": running,
        "not_running_reason": not_running_reason,
        "poll_interval_seconds": life_cfg.effective_poll_interval_secs(),
        "error_backoff_seconds": life_cfg.effective_error_backoff_secs(),
        "init_mode": init_mode,
        "binding_generation_high_water": high_water,
        "accounts": accounts,
        "eligible_accounts": eligible_accounts,
        "cursor": primary_cursor,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct LifeEventsResetReq {
    #[serde(default)]
    account_key: String,
    #[serde(default)]
    task_key: String,
    #[serde(default)]
    task_name: String,
}

async fn life_events_reset(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: LifeEventsResetReq = if body.is_empty() {
        LifeEventsResetReq::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };

    let target_key = req.account_key.trim();
    let target_task = if !req.task_key.trim().is_empty() {
        req.task_key.trim()
    } else {
        req.task_name.trim()
    };

    let baselines_before = state.store.list_strm_baselines().await.unwrap_or_default();
    let before_count = baselines_before.len() as u64;

    if !target_task.is_empty() {
        let suffix_lower = format!("::{}", target_task.to_ascii_lowercase());
        let mut matched_any = false;
        for row in &baselines_before {
            let key_lower = row.task_key.to_ascii_lowercase();
            let matches_task = row.task_key.eq_ignore_ascii_case(target_task)
                || key_lower.ends_with(&suffix_lower)
                || row
                    .task_key
                    .split("::")
                    .nth(1)
                    .is_some_and(|name| name.eq_ignore_ascii_case(target_task));
            let matches_acct = target_key.is_empty()
                || row.account_key.eq_ignore_ascii_case(target_key)
                || key_lower.starts_with(&format!("{}::", target_key.to_ascii_lowercase()));
            if matches_task && matches_acct {
                matched_any = true;
                let _ = state.store.delete_strm_baseline(&row.task_key).await;
                let scoped_dedup_key = hexgate_strm::incremental::scoped_task_life_event_key(
                    &row.account_key,
                    &row.task_key,
                );
                let _ = state
                    .store
                    .clear_life_event_processed_for_key(&scoped_dedup_key)
                    .await;
            }
        }
        if !matched_any && !target_key.is_empty() {
            let scoped_dedup_key =
                hexgate_strm::incremental::scoped_task_life_event_key(target_key, target_task);
            let _ = state
                .store
                .clear_life_event_processed_for_key(&scoped_dedup_key)
                .await;
        }
    } else if !target_key.is_empty() {
        if let Err(e) = state.store.reset_life_event_state(target_key).await {
            return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        let prefix = format!("{}::", target_key.to_ascii_lowercase());
        for row in &baselines_before {
            if row.account_key.eq_ignore_ascii_case(target_key)
                || row.task_key.to_ascii_lowercase().starts_with(&prefix)
            {
                let _ = state.store.delete_strm_baseline(&row.task_key).await;
                let scoped_dedup_key = hexgate_strm::incremental::scoped_task_life_event_key(
                    &row.account_key,
                    &row.task_key,
                );
                let _ = state
                    .store
                    .clear_life_event_processed_for_key(&scoped_dedup_key)
                    .await;
            }
        }
    } else {
        let keys: Vec<String> = state
            .store
            .list_life_event_states()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.account_key)
            .collect();
        for k in keys {
            if let Err(e) = state.store.reset_life_event_state(&k).await {
                return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
        }
        let _ = state.store.reset_life_event_state("primary").await;
        for row in &baselines_before {
            let _ = state.store.delete_strm_baseline(&row.task_key).await;
            let scoped_dedup_key = hexgate_strm::incremental::scoped_task_life_event_key(
                &row.account_key,
                &row.task_key,
            );
            let _ = state
                .store
                .clear_life_event_processed_for_key(&scoped_dedup_key)
                .await;
        }
    }

    let after_count = state
        .store
        .list_strm_baselines()
        .await
        .map(|v| v.len() as u64)
        .unwrap_or(0);
    let baselines_cleared = before_count.saturating_sub(after_count);

    state.emit_topic_event(
        "strm",
        json!({
            "life_events_reset": true,
            "baselines_cleared": baselines_cleared,
        }),
    );
    Json(json!({
        "reset": true,
        "baselines_cleared": baselines_cleared,
        "message": "已重置 115 变动监听起点并清理对应增量基线",
    }))
    .into_response()
}

// =============================================================================
// Upload Records & Real-Driver Retry
// =============================================================================

#[derive(Deserialize, Default)]
struct UploadRecordsQueryParams {
    #[serde(default)]
    task_name: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    exclude_status: Option<String>,
    #[serde(default = "default_i64_one")]
    page: i64,
    #[serde(default = "default_upload_limit")]
    limit: i64,
}

fn default_i64_one() -> i64 {
    1
}
fn default_upload_limit() -> i64 {
    50
}

async fn list_upload_records(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<UploadRecordsQueryParams>,
) -> Response {
    let page = q.page.max(1);
    let limit = q.limit.clamp(1, 200);
    let status_trimmed = q.status.trim();
    let exclude_status = match q.exclude_status.as_deref() {
        Some(explicit) => {
            let trimmed = explicit.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        None => status_trimmed.is_empty().then(|| "skipped".to_owned()),
    };
    let db_q = UploadRecordQuery {
        task_name: (!q.task_name.trim().is_empty()).then(|| q.task_name.trim().to_owned()),
        driver_name: (!q.driver_name.trim().is_empty()).then(|| q.driver_name.trim().to_owned()),
        status: (!status_trimmed.is_empty()).then(|| status_trimmed.to_owned()),
        exclude_status,
        page: Some(page),
        limit: Some(limit),
    };
    match state.store.query_upload_records(&db_q).await {
        Ok((rows, total)) => {
            let total_pages = if total <= 0 {
                1
            } else {
                (total + limit - 1) / limit
            };
            Json(json!({
                "records": rows,
                "items": rows,
                "total": total,
                "page": page,
                "limit": limit,
                "total_pages": total_pages,
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct ClearUploadQuery {
    #[serde(default)]
    scope: String,
}

async fn clear_upload_records(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ClearUploadQuery>,
) -> Response {
    let deleted = if q.scope.trim().eq_ignore_ascii_case("uploaded") {
        match sqlx::query("DELETE FROM upload_records WHERE status IN ('uploaded', 'completed')")
            .execute(state.store.pool())
            .await
        {
            Ok(res) => res.rows_affected(),
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    } else {
        match state.store.clear_upload_records().await {
            Ok(n) => n,
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    state.emit_topic_event("downloads", json!({ "upload_records_cleared": deleted }));
    Json(json!({ "deleted": deleted })).into_response()
}

/// Retry a single upload record using its ACTUAL recorded `driver_name` (never hardcoded `"115"`),
/// enforcing Go-parity retryability guards and full task policy options (`delete_after_upload`,
/// `local_root`, `generate_strm`, `strm_task_index`, and `PostUploadHook`).
async fn retry_upload_record(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let record = match state.store.get_upload_record(id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("upload record #{id} not found"),
            );
        }
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    if !is_retryable_upload_record(&record.status, &record.message) {
        return api_err(
            StatusCode::BAD_REQUEST,
            "只有失败记录或远程目录不存在的跳过记录可以重试",
        );
    }

    let matched_task = {
        let cfg = state.config.read();
        let rec_task = record.task_name.trim();
        if rec_task.is_empty() {
            None
        } else {
            cfg.upload
                .tasks
                .iter()
                .enumerate()
                .find(|(_, t)| t.name.trim() == rec_task)
                .or_else(|| {
                    cfg.upload
                        .tasks
                        .iter()
                        .enumerate()
                        .find(|(_, t)| t.name.trim().eq_ignore_ascii_case(rec_task))
                })
                .map(|(idx, t)| (idx, t.clone()))
        }
    };

    if let Some((task_idx, ref task_cfg)) = matched_task
        && state.upload.is_task_running(task_idx)
    {
        let task_label = if !task_cfg.name.trim().is_empty() {
            task_cfg.name.trim()
        } else {
            record.task_name.trim()
        };
        return api_err(
            StatusCode::CONFLICT,
            format!("任务 {task_label} 正在运行中，请稍后再重试"),
        );
    }

    let target_driver_name = if !record.driver_name.trim().is_empty() {
        record.driver_name.trim().to_owned()
    } else if let Some((_, ref task)) = matched_task {
        task.effective_driver_name().trim().to_owned()
    } else {
        String::new()
    };

    let Some(driver) = resolve_storage_driver(&state, &target_driver_name) else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!(
                "upload storage driver not found: {}",
                if target_driver_name.is_empty() {
                    "115"
                } else {
                    target_driver_name.as_str()
                }
            ),
        );
    };

    // Pre-flight check local file presence & type before spawning async retry
    match tokio::fs::metadata(&record.file_path).await {
        Ok(meta) if meta.is_dir() => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("本地路径不是文件: {}", record.file_path),
            );
        }
        Ok(_) => {}
        Err(_) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("local file no longer exists: {}", record.file_path),
            );
        }
    }

    let Some(inflight_guard) = UploadRetryInflightGuard::try_acquire(&state, id) else {
        return api_err(StatusCode::CONFLICT, format!("上传记录 #{id} 正在重试中"));
    };

    let retry_opts = match matched_task {
        Some((task_idx, task_cfg)) => {
            let delete_after = task_cfg.delete_after_upload;
            let local_dir = task_cfg.local_dir.trim().to_owned();
            let gen_strm = task_cfg.generate_strm;
            let strm_idx = task_cfg.strm_task_index;
            let mut opts = UploadRetryOptions::from_task(task_idx, task_cfg)
                .with_delete_after_upload(delete_after)
                .with_generate_strm(gen_strm)
                .with_strm_task_index(strm_idx);
            if !local_dir.is_empty() {
                opts = opts.with_local_root(local_dir);
            }
            opts
        }
        None => UploadRetryOptions::default(),
    };

    let label = if !record.file_name.trim().is_empty() {
        record.file_name.clone()
    } else {
        record.file_path.clone()
    };
    state.emit_system_log(
        "info",
        "upload",
        format!("已重新触发上传记录 #{id}：「{label}」"),
        Some(json!({
            "action": "upload.record_retry",
            "record_id": id,
            "task_name": record.task_name,
            "remote_path": record.remote_path,
        })),
    );
    state.emit_topic_event("downloads", json!({ "upload_retrying": id }));

    let bg_state = state.clone();
    let bg_label = label;
    tokio::spawn(async move {
        let _guard = inflight_guard;
        match bg_state
            .upload
            .retry_record_with_options(driver, id, retry_opts)
            .await
        {
            Ok(res) => {
                bg_state.emit_topic_event(
                    "downloads",
                    json!({
                        "upload_retried": id,
                        "local_path": res.local_path,
                        "remote_path": res.remote_path,
                    }),
                );
            }
            Err(e) => {
                let err_str = e.to_string();
                bg_state.emit_system_log(
                    "error",
                    "upload",
                    format!("上传记录 #{id}（「{bg_label}」）重试失败: {err_str}"),
                    Some(json!({
                        "action": "upload.record_retry_failed",
                        "record_id": id,
                        "error": err_str,
                    })),
                );
                bg_state.emit_topic_event(
                    "downloads",
                    json!({ "upload_retry_failed": id, "error": err_str }),
                );
            }
        }
    });

    Json(json!({
        "started": true,
        "accepted": true,
        "running": true,
        "record_id": id,
        "local_path": record.file_path,
        "remote_path": record.remote_path,
        "status": "uploading",
        "message": "重试任务已启动",
    }))
    .into_response()
}

async fn run_upload_task(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(index): Path<usize>,
) -> Response {
    spawn_upload_task_inner(state, index).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, header};
    use hexgate_core::{
        BehaviorEvent, DownloadInfo, HexgateConfig, Result as HexResult, SpaceInfo, UploadOutcome,
        VfsFile, VfsKind,
    };
    use hexgate_db::{Database, StrmIncrementalBaselineRow};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    struct Mock115StorageDriver {
        name: String,
        list_calls: AtomicUsize,
        offline_calls: StdMutex<Vec<(String, String)>>,
    }

    impl Mock115StorageDriver {
        fn new(name: &str) -> Self {
            Self {
                name: name.to_owned(),
                list_calls: AtomicUsize::new(0),
                offline_calls: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for Mock115StorageDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            &self.name
        }
        async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![
                VfsFile {
                    id: "cid_movies".into(),
                    parent_id: "0".into(),
                    name: "Movies".into(),
                    path: "/Movies".into(),
                    is_dir: true,
                    ..Default::default()
                },
                VfsFile {
                    id: "cid_tv".into(),
                    parent_id: "0".into(),
                    name: "TV".into(),
                    path: "/TV".into(),
                    is_dir: true,
                    ..Default::default()
                },
            ])
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            let id = if norm == "/" {
                "0".to_owned()
            } else {
                format!("cid_{}", norm.trim_matches('/').replace('/', "_"))
            };
            Ok(VfsFile {
                id,
                name: norm.rsplit('/').next().unwrap_or("").to_owned(),
                path: norm,
                is_dir: true,
                ..Default::default()
            })
        }
        async fn mkdir(&self, _parent_id: &str, name: &str) -> HexResult<String> {
            Ok(format!("cid_{name}"))
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _max_depth: Option<u8>,
        ) -> HexResult<Vec<VfsFile>> {
            Ok(Vec::new())
        }
        async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> HexResult<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(&self, _renames: &HashMap<String, String>) -> HexResult<()> {
            Ok(())
        }
        async fn move_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn copy_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn list_changes(
            &self,
            _limit: usize,
            _pages: usize,
        ) -> HexResult<Vec<BehaviorEvent>> {
            Ok(Vec::new())
        }
        async fn upload_file(
            &self,
            _local_path: &std::path::Path,
            _remote_dir_id: &str,
            _remote_name: &str,
        ) -> HexResult<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
        async fn add_offline_download(&self, url: &str, target_dir_id: &str) -> HexResult<String> {
            let mut guard = self.offline_calls.lock().unwrap();
            let idx = guard.len() + 1;
            guard.push((url.to_owned(), target_dir_id.to_owned()));
            Ok(extract_magnet_info_hash(url).unwrap_or_else(|| format!("hash_{idx}")))
        }
    }

    async fn setup() -> (tempfile::TempDir, AppState, Router, String) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = crate::routes::build_router(state.clone());
        let tok = crate::auth::issue_admin_token(&state.jwt_secret(), "admin").unwrap();
        (dir, state, app, tok)
    }

    async fn call_api_raw(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let req_body = if let Some(b) = body {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        } else {
            Body::empty()
        };
        let resp = app
            .clone()
            .oneshot(req.body(req_body).unwrap())
            .await
            .unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (st, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn spawn_mock_open115_server() -> String {
        let mock = Router::new()
            .route(
                "/open/user/info",
                get(|headers: axum::http::HeaderMap| async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth == "Bearer expired-token" {
                        Json(
                            json!({ "state": false, "code": 40140125, "message": "token expired" }),
                        )
                    } else {
                        Json(json!({
                            "state": true,
                            "code": 0,
                            "data": {
                                "user_id": "115007",
                                "user_name": "Open115Tester",
                                "user_face_l": "https://img.example/avatar.png",
                                "vip_info": { "level_name": "年费VIP", "expire": 1893456000 },
                                "rt_space_info": {
                                    "all_total": { "size": 1000000 },
                                    "all_use": { "size": 250000 },
                                    "all_remain": { "size": 750000 }
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/open/refreshToken",
                post(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "access_token": "rotated-access-token",
                            "refresh_token": "rotated-refresh-token",
                            "expires_in": 7200
                        }
                    }))
                }),
            )
            .route(
                "/open/authCodeToToken",
                post(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "access_token": "oauth-code-access",
                            "refresh_token": "oauth-code-refresh",
                            "expires_in": 7200
                        }
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn open115_csrf_state_strictly_rejected_and_token_refresh_persists_to_config() {
        let (dir, state, app, tok) = setup().await;
        let mock_base = spawn_mock_open115_server().await;

        {
            let mut cfg = state.config.write();
            cfg.open_platform.client_id = "test-cid".into();
            cfg.open_platform.client_secret = "test-secret".into();
            cfg.open_platform.redirect_uri = "http://localhost:2084/api/115/open/callback".into();
            cfg.open_platform.extra.insert(
                "api_base".into(),
                serde_yaml_ng::Value::String(mock_base.clone()),
            );
            cfg.open_platform.extra.insert(
                "auth_base".into(),
                serde_yaml_ng::Value::String(mock_base.clone()),
            );
            cfg.open_platform.extra.insert(
                "qrcode_base".into(),
                serde_yaml_ng::Value::String(mock_base),
            );
            cfg.open_platform.accounts = vec![OpenPlatformAccount {
                name: "open-main".into(),
                user_id: String::new(),
                enabled: true,
                access_token: "expired-token".into(),
                refresh_token: "initial-refresh".into(),
                ..Default::default()
            }];
        }

        // 1. Callback without `state` MUST be rejected with 400 (never fall back to config)
        let (st_missing, body_missing) = call_api_raw(
            &app,
            "GET",
            "/api/115/open/callback?code=abc123",
            None,
            None,
        )
        .await;
        assert_eq!(st_missing, StatusCode::BAD_REQUEST, "body={body_missing}");
        assert!(body_missing.contains("state"));

        // 2. Callback with unknown/forged `state` MUST be rejected with 400
        let (st_forged, _) = call_api_raw(
            &app,
            "GET",
            "/api/115/open/callback?code=abc123&state=forged-csrf-token",
            None,
            None,
        )
        .await;
        assert_eq!(st_forged, StatusCode::BAD_REQUEST);

        // 3. Issue legitimate state via /api/115/open/authorize_url -> callback succeeds once, replay fails
        let (st_auth, auth_raw) =
            call_api_raw(&app, "GET", "/api/115/open/authorize_url", Some(&tok), None).await;
        assert_eq!(st_auth, StatusCode::OK, "auth_raw={auth_raw}");
        let auth_json: Value = serde_json::from_str(&auth_raw).unwrap();
        let oauth_state = auth_json["oauth_state"].as_str().unwrap().to_owned();
        assert!(!oauth_state.is_empty());

        let cb_uri = format!("/api/115/open/callback?code=goodcode&state={oauth_state}");
        let (st_cb, cb_body) = call_api_raw(&app, "GET", &cb_uri, None, None).await;
        assert_eq!(st_cb, StatusCode::OK, "cb_body={cb_body}");
        assert!(cb_body.contains("oauth-code-access"));
        assert!(cb_body.contains("oauth-code-refresh"));

        // Replaying the same state token MUST fail (one-time use)
        let (st_replay, _) = call_api_raw(&app, "GET", &cb_uri, None, None).await;
        assert_eq!(st_replay, StatusCode::BAD_REQUEST);

        // 4. POST /api/115/open/account/info triggers token refresh -> hook persists to config.yaml!
        let (st_info, info_raw) = call_api_raw(
            &app,
            "POST",
            "/api/115/open/account/info",
            Some(&tok),
            Some(json!({
                "account_name": "open-main",
                "access_token": "expired-token",
                "refresh_token": "initial-refresh"
            })),
        )
        .await;
        assert_eq!(st_info, StatusCode::OK, "info_raw={info_raw}");
        let info_json: Value = serde_json::from_str(&info_raw).unwrap();
        assert_eq!(info_json["user_name"], "Open115Tester");
        assert!(
            info_json["face"]
                .as_str()
                .is_some_and(|s| s.starts_with("/api/115/avatar/115007?v=")),
            "expected same-origin avatar proxy URL, got: {:?}",
            info_json["face"]
        );
        assert_eq!(info_json["token_refreshed"], true);
        assert_eq!(info_json["access_token"], "rotated-access-token");

        let persisted = HexgateConfig::load_or_default(dir.path().join("config.yaml")).unwrap();
        assert_eq!(
            persisted.open_platform.accounts[0].access_token,
            "rotated-access-token"
        );
        assert_eq!(
            persisted.open_platform.accounts[0].refresh_token,
            "rotated-refresh-token"
        );
        assert_eq!(persisted.open_platform.accounts[0].user_id, "115007");
    }

    #[tokio::test]
    async fn offline_add_splits_multiline_urls_and_registers_manual_offline_tracker() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(Mock115StorageDriver::new("115"));
        state.drivers.register("115", drv.clone());

        let hash_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let hash_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let multiline = format!(
            "magnet:?xt=urn:btih:{hash_a}\r\n\n   magnet:?xt=urn:btih:{hash_b}  \nmagnet:?xt=urn:btih:{hash_a}\n"
        );

        let (st, raw) = call_api_raw(
            &app,
            "POST",
            "/api/115/offline/add",
            Some(&tok),
            Some(json!({
                "url": multiline,
                "save_path": DEFAULT_TRANSFER_INBOX_DIR,
                "auto_organize": true,
                "strm_task_index": 2,
                "media_hint": { "tmdb_id": 693134, "title": "Dune" }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "raw={raw}");
        let resp: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["count"], 2);
        assert_eq!(resp["tracked"], 2);
        assert_eq!(resp["auto_organize"], true);

        let recorded = drv.offline_calls.lock().unwrap();
        assert_eq!(recorded.len(), 2, "duplicate & blank lines must be removed");

        assert!(state.manual_offline_tracker.contains_key(hash_a));
        assert!(state.manual_offline_tracker.contains_key(hash_b));
        let entry = state.manual_offline_tracker.get(hash_a).unwrap();
        assert!(entry.auto_organize);
        assert_eq!(entry.strm_task_index, 2);
        assert_eq!(entry.save_path, DEFAULT_TRANSFER_INBOX_DIR);
        assert!(entry.hint_json.contains("693134"));
    }

    #[tokio::test]
    async fn folders_endpoint_uses_persistent_cache_on_second_call_and_respects_refresh() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(Mock115StorageDriver::new("115"));
        state.drivers.register("115", drv.clone());

        // 1st call -> live fetch, populates cache
        let (st1, raw1) =
            call_api_raw(&app, "GET", "/api/115/folders?path=/", Some(&tok), None).await;
        assert_eq!(st1, StatusCode::OK, "raw1={raw1}");
        let j1: Value = serde_json::from_str(&raw1).unwrap();
        assert_eq!(j1["cached"], false);
        assert_eq!(j1["folders"].as_array().unwrap().len(), 2);
        assert_eq!(drv.list_calls.load(Ordering::SeqCst), 1);

        // 2nd call -> hits FileManagerService::list_with_cache with ZERO extra driver calls!
        let (st2, raw2) =
            call_api_raw(&app, "GET", "/api/115/folders?path=/", Some(&tok), None).await;
        assert_eq!(st2, StatusCode::OK, "raw2={raw2}");
        let j2: Value = serde_json::from_str(&raw2).unwrap();
        assert_eq!(j2["cached"], true);
        assert_eq!(j2["folders"].as_array().unwrap().len(), 2);
        assert_eq!(
            drv.list_calls.load(Ordering::SeqCst),
            1,
            "second call must NOT hit live 115 driver"
        );

        // Explicit refresh=1 bypasses cache
        let (st3, raw3) = call_api_raw(
            &app,
            "GET",
            "/api/115/folders?path=/&refresh=1",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "raw3={raw3}");
        let j3: Value = serde_json::from_str(&raw3).unwrap();
        assert_eq!(j3["cached"], false);
        assert_eq!(drv.list_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn strm_life_events_poll_returns_results_and_reset_clears_baselines() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(Mock115StorageDriver::new("115"));
        state.drivers.register("115", drv);

        state
            .store
            .save_strm_baseline(&StrmIncrementalBaselineRow {
                task_key: "primary::Movies".into(),
                account_key: "primary".into(),
                root_path: "/Movies".into(),
                output_dir: "/tmp/strm".into(),
                binding_generation: 1,
                cursor: "100".into(),
                root_cid: "0".into(),
                last_full_sync_at: Utc::now().to_rfc3339(),
                snapshot_gzip: Some(Vec::new()),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(state.store.list_strm_baselines().await.unwrap().len(), 1);

        let (st_poll, poll_raw) =
            call_api_raw(&app, "POST", "/api/strm/life-events/poll", Some(&tok), None).await;
        assert_eq!(st_poll, StatusCode::OK, "poll_raw={poll_raw}");
        let poll_json: Value = serde_json::from_str(&poll_raw).unwrap();
        assert!(poll_json["results"].is_array());
        assert_eq!(poll_json["results"].as_array().unwrap().len(), 1);
        assert_eq!(poll_json["accounts_polled"], 1);

        let (st_reset, reset_raw) = call_api_raw(
            &app,
            "POST",
            "/api/strm/life-events/reset",
            Some(&tok),
            Some(json!({ "account_key": "primary" })),
        )
        .await;
        assert_eq!(st_reset, StatusCode::OK, "reset_raw={reset_raw}");
        let reset_json: Value = serde_json::from_str(&reset_raw).unwrap();
        assert_eq!(reset_json["reset"], true);
        assert_eq!(reset_json["baselines_cleared"], 1);
        assert!(state.store.list_strm_baselines().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn direct_cache_lists_deletes_single_and_clears_all_non115_entries() {
        use crate::state::CachedNon115Url;
        use hexgate_core::StreamResolution;

        let (_dir, state, app, tok) = setup().await;
        let now = Instant::now();
        let key_alist = "alist1|/Movies/Dune.2024.mkv|Infuse/8.0".to_owned();
        let key_dav = "dav1|/Series/S01E01.mkv|VLC/3.0".to_owned();
        state.non115_url_cache.insert(
            key_alist.clone(),
            CachedNon115Url {
                resolution: StreamResolution {
                    url: "https://cdn.alist.example/dl/Dune.2024.mkv".into(),
                    file_name: "Dune.2024.mkv".into(),
                    pick_code: String::new(),
                    account_name: "alist1".into(),
                    driver_type: "openlist".into(),
                    cache_hit: false,
                    trace: "driver:alist1".into(),
                    headers: HashMap::new(),
                },
                created_at: now,
                expires_at: now + Duration::from_secs(300),
            },
        );
        state.non115_url_cache.insert(
            key_dav.clone(),
            CachedNon115Url {
                resolution: StreamResolution {
                    url: "https://dav.example/Series/S01E01.mkv".into(),
                    file_name: "S01E01.mkv".into(),
                    pick_code: String::new(),
                    account_name: "dav1".into(),
                    driver_type: "webdav".into(),
                    cache_hit: false,
                    trace: "driver:dav1".into(),
                    headers: HashMap::new(),
                },
                created_at: now,
                expires_at: now + Duration::from_secs(300),
            },
        );
        // Expired entry should be skipped and pruned
        state.non115_url_cache.insert(
            "dav1|/Expired.mkv|VLC/3.0".into(),
            CachedNon115Url {
                resolution: StreamResolution {
                    url: "https://dav.example/Expired.mkv".into(),
                    file_name: "Expired.mkv".into(),
                    driver_type: "webdav".into(),
                    ..Default::default()
                },
                created_at: now - Duration::from_secs(600),
                expires_at: now - Duration::from_secs(1),
            },
        );

        // 1. Listing includes live non115_url_cache entries and accurate counts
        let (st_list, raw_list) =
            call_api_raw(&app, "GET", "/api/playback/direct-cache", Some(&tok), None).await;
        assert_eq!(st_list, StatusCode::OK, "raw_list={raw_list}");
        let j_list: Value = serde_json::from_str(&raw_list).unwrap();
        assert_eq!(j_list["count"], 2);
        assert_eq!(j_list["non115_count"], 2);
        let items = j_list["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        let dune = items.iter().find(|it| it["key"] == key_alist).unwrap();
        assert_eq!(dune["file_name"], "Dune.2024.mkv");
        assert_eq!(dune["driver_name"], "alist1");
        assert_eq!(dune["driver_type"], "openlist");
        assert_eq!(dune["cdn_host"], "cdn.alist.example");
        assert_eq!(dune["source"], "storage:alist1:/Movies/Dune.2024.mkv");

        // Filter via ?q= matches non-115 entries
        let (st_q, raw_q) = call_api_raw(
            &app,
            "GET",
            "/api/playback/direct-cache?q=openlist",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_q, StatusCode::OK);
        let j_q: Value = serde_json::from_str(&raw_q).unwrap();
        assert_eq!(j_q["count"], 1);
        assert_eq!(j_q["items"][0]["key"], key_alist);

        // 2. Single-key deletion via DELETE /api/playback/direct-cache/{*key}
        let encoded_key = urlencoding::encode(&key_alist);
        let (st_del1, raw_del1) = call_api_raw(
            &app,
            "DELETE",
            &format!("/api/playback/direct-cache/{encoded_key}"),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_del1, StatusCode::OK, "raw_del1={raw_del1}");
        let j_del1: Value = serde_json::from_str(&raw_del1).unwrap();
        assert_eq!(j_del1["removed"], 1);
        assert!(!state.non115_url_cache.contains_key(&key_alist));
        assert!(state.non115_url_cache.contains_key(&key_dav));

        // 3. Clear-all via DELETE /api/playback/direct-cache clears remaining non115_url_cache
        let (st_clear, raw_clear) = call_api_raw(
            &app,
            "DELETE",
            "/api/playback/direct-cache",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_clear, StatusCode::OK, "raw_clear={raw_clear}");
        let j_clear: Value = serde_json::from_str(&raw_clear).unwrap();
        assert_eq!(j_clear["removed"], 1);
        assert!(state.non115_url_cache.is_empty());
    }

    #[tokio::test]
    async fn open115_authorize_url_auto_derives_redirect_uri_from_headers() {
        let (_dir, state, app, tok) = setup().await;
        {
            let mut cfg = state.config.write();
            cfg.open_platform.client_id = "cid-auto".into();
            cfg.open_platform.redirect_uri.clear();
        }

        // 1. Plain Host header -> http://<Host>/api/115/open/callback
        let req_host = Request::builder()
            .method("GET")
            .uri("/api/115/open/authorize_url")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::HOST, "192.168.1.50:2084")
            .body(Body::empty())
            .unwrap();
        let resp_host = app.clone().oneshot(req_host).await.unwrap();
        assert_eq!(resp_host.status(), StatusCode::OK);
        let body_host = axum::body::to_bytes(resp_host.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let j_host: Value = serde_json::from_slice(&body_host).unwrap();
        assert_eq!(
            j_host["redirect_uri"],
            "http://192.168.1.50:2084/api/115/open/callback"
        );

        // 2. X-Forwarded-Proto + X-Forwarded-Host -> https://<X-Forwarded-Host>/api/115/open/callback
        let req_fwd = Request::builder()
            .method("GET")
            .uri("/api/115/open/authorize_url")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::HOST, "127.0.0.1:2084")
            .header("x-forwarded-proto", "https")
            .header("x-forwarded-host", "hexgate.example.com")
            .body(Body::empty())
            .unwrap();
        let resp_fwd = app.clone().oneshot(req_fwd).await.unwrap();
        assert_eq!(resp_fwd.status(), StatusCode::OK);
        let body_fwd = axum::body::to_bytes(resp_fwd.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let j_fwd: Value = serde_json::from_slice(&body_fwd).unwrap();
        assert_eq!(
            j_fwd["redirect_uri"],
            "https://hexgate.example.com/api/115/open/callback"
        );
    }

    #[tokio::test]
    async fn upload_records_excludes_skipped_by_default_unless_explicit() {
        use hexgate_db::UploadRecordRow;

        let (_dir, state, app, tok) = setup().await;
        for (name, status, msg) in [
            ("done.mkv", "uploaded", "ok"),
            ("fail.mkv", "failed", "network error"),
            ("skip.mkv", "skipped", "already exists"),
        ] {
            state
                .store
                .insert_upload_record(&UploadRecordRow {
                    id: 0,
                    task_name: "MoviesUpload".into(),
                    driver_name: "115".into(),
                    binding_generation: 1,
                    file_name: name.into(),
                    file_path: format!("/local/{name}"),
                    remote_path: format!("/Movies/{name}"),
                    file_size: 1024,
                    sha1: String::new(),
                    ed2k: String::new(),
                    status: status.into(),
                    upload_type: String::new(),
                    message: msg.into(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }

        // Default ("All" tab): omits skipped rows
        let (st_all, raw_all) =
            call_api_raw(&app, "GET", "/api/upload/records", Some(&tok), None).await;
        assert_eq!(st_all, StatusCode::OK, "raw_all={raw_all}");
        let j_all: Value = serde_json::from_str(&raw_all).unwrap();
        assert_eq!(j_all["total"], 2);
        let recs_all = j_all["records"].as_array().unwrap();
        assert!(recs_all.iter().all(|r| r["status"] != "skipped"));

        // Explicit status=skipped returns skipped rows
        let (st_skip, raw_skip) = call_api_raw(
            &app,
            "GET",
            "/api/upload/records?status=skipped",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_skip, StatusCode::OK);
        let j_skip: Value = serde_json::from_str(&raw_skip).unwrap();
        assert_eq!(j_skip["total"], 1);
        assert_eq!(j_skip["records"][0]["file_name"], "skip.mkv");

        // Explicit empty exclude_status= returns ALL rows including skipped
        let (st_inc, raw_inc) = call_api_raw(
            &app,
            "GET",
            "/api/upload/records?exclude_status=",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_inc, StatusCode::OK);
        let j_inc: Value = serde_json::from_str(&raw_inc).unwrap();
        assert_eq!(j_inc["total"], 3);
    }

    struct MockRetryableDriver {
        name: String,
    }

    #[async_trait]
    impl StorageDriver for MockRetryableDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            &self.name
        }
        async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
            Ok(vec![])
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            Ok(VfsFile {
                id: "cid_movies".into(),
                name: "Movies".into(),
                path: normalize_cloud_path(path),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn mkdir(&self, _parent_id: &str, name: &str) -> HexResult<String> {
            Ok(format!("cid_{name}"))
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _max_depth: Option<u8>,
        ) -> HexResult<Vec<VfsFile>> {
            Ok(vec![VfsFile {
                id: "f_1".into(),
                parent_id: "cid_movies".into(),
                name: "Interstellar.2014.mkv".into(),
                path: "/Movies/Interstellar.2014.mkv".into(),
                size: 4096,
                is_dir: false,
                pick_code: "pc_interstellar".into(),
                ..Default::default()
            }])
        }
        async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> HexResult<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(&self, _renames: &HashMap<String, String>) -> HexResult<()> {
            Ok(())
        }
        async fn move_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn copy_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn list_changes(
            &self,
            _limit: usize,
            _pages: usize,
        ) -> HexResult<Vec<BehaviorEvent>> {
            Ok(Vec::new())
        }
        async fn upload_file(
            &self,
            local_path: &std::path::Path,
            remote_dir_id: &str,
            remote_name: &str,
        ) -> HexResult<UploadOutcome> {
            let size = std::fs::metadata(local_path)
                .map(|m| m.len() as i64)
                .unwrap_or(0);
            Ok(UploadOutcome {
                rapid: false,
                file_name: remote_name.to_owned(),
                file_size: size,
                sha1: "AABBCCDD".into(),
                remote_dir_id: remote_dir_id.to_owned(),
                pick_code: Some("pc_retried".into()),
            })
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    struct CapturePostUploadHook {
        events: StdMutex<Vec<hexgate_upload::PostUploadEvent>>,
    }

    #[async_trait]
    impl hexgate_upload::PostUploadHook for CapturePostUploadHook {
        async fn on_upload_completed(&self, event: hexgate_upload::PostUploadEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[tokio::test]
    async fn retry_upload_record_checks_retryability_and_honors_task_options_and_post_hook() {
        use hexgate_core::UploadTaskConfig;
        use hexgate_db::UploadRecordRow;

        let (dir, state, app, tok) = setup().await;
        let local_root = dir.path().join("upload_src");
        let sub_dir = local_root.join("MovieSub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let file_path = sub_dir.join("retry_me.mkv");
        std::fs::write(&file_path, b"video-data-for-retry").unwrap();

        state
            .drivers
            .register("115", Arc::new(MockRetryableDriver { name: "115".into() }));
        let hook = Arc::new(CapturePostUploadHook {
            events: StdMutex::new(Vec::new()),
        });
        state.upload.add_post_upload_hook(hook.clone());

        {
            let mut cfg = state.config.write();
            cfg.upload.tasks = vec![UploadTaskConfig {
                name: "AutoDelTask".into(),
                enabled: true,
                local_dir: local_root.to_string_lossy().into_owned(),
                remote_dir: "/Movies".into(),
                account_name: "115".into(),
                delete_after_upload: true,
                generate_strm: true,
                strm_task_index: 2,
                ..Default::default()
            }];
        }

        // 1. Non-retryable "uploaded" record -> 400 Bad Request
        let uploaded_id = state
            .store
            .insert_upload_record(&UploadRecordRow {
                id: 0,
                task_name: "AutoDelTask".into(),
                driver_name: "115".into(),
                binding_generation: 1,
                file_name: "done.mkv".into(),
                file_path: file_path.to_string_lossy().into_owned(),
                remote_path: "/Movies/done.mkv".into(),
                file_size: 20,
                sha1: String::new(),
                ed2k: String::new(),
                status: "uploaded".into(),
                upload_type: "normal".into(),
                message: "ok".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let (st_bad, _) = call_api_raw(
            &app,
            "POST",
            &format!("/api/upload/records/{uploaded_id}/retry"),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_bad, StatusCode::BAD_REQUEST);

        // 2. Retryable "skipped" record with "远程目录不存在" -> succeeds, deletes local file & prunes dir, fires PostUploadHook
        let retry_id = state
            .store
            .insert_upload_record(&UploadRecordRow {
                id: 0,
                task_name: "AutoDelTask".into(),
                driver_name: "115".into(),
                binding_generation: 1,
                file_name: "retry_me.mkv".into(),
                file_path: file_path.to_string_lossy().into_owned(),
                remote_path: "/Movies/MovieSub/retry_me.mkv".into(),
                file_size: 20,
                sha1: String::new(),
                ed2k: String::new(),
                status: "skipped".into(),
                upload_type: String::new(),
                message: "远程目录不存在".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let (st_ok, raw_ok) = call_api_raw(
            &app,
            "POST",
            &format!("/api/upload/records/{retry_id}/retry"),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK, "raw_ok={raw_ok}");
        let j_ok: Value = serde_json::from_str(&raw_ok).unwrap();
        assert_eq!(j_ok["started"], true);
        assert_eq!(j_ok["message"], "重试任务已启动");

        // Wait briefly for the spawned background retry task to finish
        for _ in 0..40 {
            if let Ok(Some(rec)) = state.store.get_upload_record(retry_id).await
                && rec.status == "uploaded"
                && !hook.events.lock().unwrap().is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            !file_path.exists(),
            "delete_after_upload from UploadTaskConfig must delete local file on retry"
        );
        assert!(
            !sub_dir.exists(),
            "empty parent subdir under local_root must be pruned after delete_after_upload"
        );
        assert!(
            local_root.exists(),
            "local_root boundary itself must remain"
        );

        let events = hook.events.lock().unwrap();
        assert_eq!(events.len(), 1, "PostUploadHook must fire on retry");
        assert_eq!(events[0].task_index, 0);
        assert!(events[0].generate_strm);
        assert_eq!(events[0].strm_task_index, 2);
    }

    #[tokio::test]
    async fn manual_strm_run_uses_effective_output_dir_and_scoped_baseline_and_idle_cancel_is_409()
    {
        let (dir, state, app, tok) = setup().await;

        // 1. Idle cancel for STRM & Upload returns 409 Conflict matching Go
        let (st_strm_cancel, raw_strm_cancel) =
            call_api_raw(&app, "POST", "/api/tasks/strm/cancel", Some(&tok), None).await;
        assert_eq!(
            st_strm_cancel,
            StatusCode::CONFLICT,
            "raw={raw_strm_cancel}"
        );
        let j_sc: Value = serde_json::from_str(&raw_strm_cancel).unwrap();
        assert!(j_sc["error"].as_str().unwrap_or("").contains("STRM"));

        let (st_up_cancel, raw_up_cancel) =
            call_api_raw(&app, "POST", "/api/tasks/upload/0/cancel", Some(&tok), None).await;
        assert_eq!(st_up_cancel, StatusCode::CONFLICT, "raw={raw_up_cancel}");
        let j_uc: Value = serde_json::from_str(&raw_up_cancel).unwrap();
        assert_eq!(j_uc["error"], "任务未在运行");

        // 1b. Active running task cancel returns 200 OK with cancelled=true
        let active_handle = state
            .runtime_tasks
            .start("upload:0", TaskKind::Upload, "RunningUpload", Some(0))
            .unwrap();
        let (st_up_active, raw_up_active) =
            call_api_raw(&app, "POST", "/api/tasks/upload/0/cancel", Some(&tok), None).await;
        assert_eq!(st_up_active, StatusCode::OK, "raw={raw_up_active}");
        let j_ua: Value = serde_json::from_str(&raw_up_active).unwrap();
        assert_eq!(j_ua["cancelled"], true);
        assert!(active_handle.is_cancelled());
        active_handle.mark_cancelled("cancelled in test");

        // 2. Manual STRM run with empty task.output_dir uses global strm.output_dir & scoped baseline key
        let global_out = dir.path().join("global_strm_out");
        std::fs::create_dir_all(&global_out).unwrap();
        state
            .drivers
            .register("115", Arc::new(MockRetryableDriver { name: "115".into() }));
        {
            let mut cfg = state.config.write();
            cfg.system.host = "127.0.0.1".into();
            cfg.cookies.main_cookies = vec![hexgate_core::config::CookieAccount {
                name: "main115".into(),
                cookie: "UID=778899_A1_1700000000; CID=c; SEID=s; KID=k".into(),
                enabled: true,
                ..Default::default()
            }];
            cfg.strm.output_dir = global_out.to_string_lossy().into_owned();
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "MoviesTask".into(),
                enabled: true,
                path: "/Movies".into(),
                output_dir: String::new(),
                storage_name: "115".into(),
                ..Default::default()
            }];
        }

        let (st_run, raw_run) =
            call_api_raw(&app, "POST", "/api/tasks/strm/0/run", Some(&tok), None).await;
        assert_eq!(st_run, StatusCode::OK, "raw_run={raw_run}");

        // Wait briefly for spawned STRM task to finish
        for _ in 0..40 {
            if !state.runtime_tasks.is_kind_running(TaskKind::Strm) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!state.runtime_tasks.is_kind_running(TaskKind::Strm));

        // Verify .strm file written into global fallback output_dir (task_root "/Movies" stripped per strmpath rules)
        let expected_strm = global_out.join("Interstellar.2014.strm");
        assert!(
            expected_strm.exists(),
            "expected STRM at {} via effective_output_dir fallback",
            expected_strm.display()
        );
        let snap = state.runtime_tasks.get("strm:0").unwrap();
        assert_eq!(snap.current_item, global_out.to_string_lossy());

        // Verify incremental baseline was persisted under path-isolated scoped_baseline_task_key_for_task
        let baselines = state.store.list_strm_baselines().await.unwrap();
        assert_eq!(baselines.len(), 1);
        assert_eq!(baselines[0].account_key, "uid:778899");
        assert_eq!(
            baselines[0].task_key,
            scoped_baseline_task_key_for_task(
                "uid:778899",
                "MoviesTask",
                "/Movies",
                &global_out.to_string_lossy(),
            )
        );
        assert_eq!(baselines[0].output_dir, global_out.to_string_lossy());
    }

    struct MockWebDavStrmDriver {
        name: String,
    }

    #[async_trait]
    impl StorageDriver for MockWebDavStrmDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::WebDav
        }
        fn account_name(&self) -> &str {
            &self.name
        }
        async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
            Ok(vec![VfsFile {
                id: "/Movies/Dune.2021.mkv".into(),
                parent_id: "/Movies".into(),
                name: "Dune.2021.mkv".into(),
                path: "/Movies/Dune.2021.mkv".into(),
                size: 8192,
                is_dir: false,
                pick_code: "pseudo_pc_should_not_appear".into(),
                ..Default::default()
            }])
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            Ok(VfsFile {
                id: norm.clone(),
                name: norm.rsplit('/').next().unwrap_or("").to_owned(),
                path: norm,
                is_dir: true,
                ..Default::default()
            })
        }
        async fn mkdir(&self, _parent_id: &str, name: &str) -> HexResult<String> {
            Ok(format!("/{name}"))
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _max_depth: Option<u8>,
        ) -> HexResult<Vec<VfsFile>> {
            self.list_dir("/Movies").await
        }
        async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> HexResult<DownloadInfo> {
            Ok(DownloadInfo {
                url: "https://dav.example.test/Movies/Dune.2021.mkv".into(),
                headers: HashMap::new(),
                file_name: "Dune.2021.mkv".into(),
                file_size: 8192,
                pick_code: String::new(),
            })
        }
        async fn batch_rename(&self, _renames: &HashMap<String, String>) -> HexResult<()> {
            Ok(())
        }
        async fn move_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn copy_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn list_changes(
            &self,
            _limit: usize,
            _pages: usize,
        ) -> HexResult<Vec<BehaviorEvent>> {
            Ok(Vec::new())
        }
        async fn upload_file(
            &self,
            _local_path: &std::path::Path,
            _remote_dir_id: &str,
            _remote_name: &str,
        ) -> HexResult<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    #[tokio::test]
    async fn manual_strm_run_and_check_use_runtime_non115_driver_kind_and_effective_output_dir() {
        let (dir, state, app, tok) = setup().await;
        let global_out = dir.path().join("webdav_strm_out");
        std::fs::create_dir_all(&global_out).unwrap();

        state.drivers.register(
            "nas-webdav",
            Arc::new(MockWebDavStrmDriver {
                name: "nas-webdav".into(),
            }),
        );
        {
            let mut cfg = state.config.write();
            cfg.system.host = "http://127.0.0.1:2083".into();
            cfg.strm.output_dir = global_out.to_string_lossy().into_owned();
            // Simulate UI / migrated Go task: storage_type defaults to "115" while storage_name points to WebDAV!
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "NasMovies".into(),
                enabled: true,
                path: "/Movies".into(),
                output_dir: String::new(),
                storage_name: "storage:nas-webdav".into(),
                storage_type: "115".into(),
                ..Default::default()
            }];
        }

        // 1. Check endpoint resolves non-115 driver and reports missing STRM
        let (st_chk, raw_chk) = call_api_raw(
            &app,
            "GET",
            "/api/strm/check?task_index=0",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_chk, StatusCode::OK, "raw_chk={raw_chk}");
        let j_chk: Value = serde_json::from_str(&raw_chk).unwrap();
        assert_eq!(j_chk["ready"], false);
        assert_eq!(j_chk["total_remote_media"], 1);

        // 2. Manual STRM run generates non-115 URL with `storage=nas-webdav&path=%2FMovies%2FDune.2021.mkv`
        let (st_run, raw_run) =
            call_api_raw(&app, "POST", "/api/tasks/strm/0/run", Some(&tok), None).await;
        assert_eq!(st_run, StatusCode::OK, "raw_run={raw_run}");
        for _ in 0..40 {
            if !state.runtime_tasks.is_kind_running(TaskKind::Strm) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!state.runtime_tasks.is_kind_running(TaskKind::Strm));

        let strm_file = global_out.join("Dune.2021.strm");
        assert!(
            strm_file.exists(),
            "expected STRM at {}",
            strm_file.display()
        );
        let content = std::fs::read_to_string(&strm_file).unwrap();
        assert!(
            content.contains("/strm/api/302?storage=nas-webdav&path=%2FMovies%2FDune.2021.mkv"),
            "non-115 STRM must include storage= and preserve leading /, got: {content}"
        );
        assert!(
            !content.contains("pickcode="),
            "non-115 STRM must never emit 115 pickcode=, got: {content}"
        );
    }

    #[tokio::test]
    async fn p115_folders_and_resolve_storage_driver_support_uid_and_stripped_names_without_primary_fallback()
     {
        let (_dir, state, app, tok) = setup().await;
        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![hexgate_core::config::CookieAccount {
                name: "张三 115 Android".into(),
                cookie: "UID=111222_A1_1700000000; CID=cid1; SEID=seid1; KID=kid1".into(),
                enabled: true,
                ..Default::default()
            }];
            cfg.cookies.guest_cookies = vec![hexgate_core::config::CookieAccount {
                name: "李四 TV".into(),
                cookie: "UID=333444_T1_1700000001; CID=cid2; SEID=seid2; KID=kid2".into(),
                enabled: true,
                ..Default::default()
            }];
        }
        state.sync_runtime_from_config().unwrap();

        // 1. resolve_storage_driver resolves cookie:uid:<uid>, uid:<uid>, and stripped logical names
        assert_eq!(
            resolve_storage_driver(&state, "cookie:uid:333444")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("李四 TV")
        );
        assert_eq!(
            resolve_storage_driver(&state, "uid:333444")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("李四 TV")
        );
        assert_eq!(
            resolve_storage_driver(&state, "李四")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("李四 TV")
        );
        assert_eq!(
            resolve_storage_driver(&state, "张三")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("张三 115 Android")
        );
        // Unknown explicit account MUST return None (never fall back to primary!)
        assert!(resolve_storage_driver(&state, "cookie:uid:999999").is_none());
        assert!(resolve_storage_driver(&state, "不存在的账号").is_none());

        // 2. resolve_folder_browser_storage supports cookie:uid:<uid> and stripped names
        let (k1, lbl1, t1) = resolve_folder_browser_storage(&state, "cookie:uid:333444").unwrap();
        assert_eq!(
            (k1.as_str(), lbl1.as_str(), t1.as_str()),
            ("李四 TV", "李四 TV", "115")
        );
        let (k2, lbl2, t2) = resolve_folder_browser_storage(&state, "李四").unwrap();
        assert_eq!(
            (k2.as_str(), lbl2.as_str(), t2.as_str()),
            ("李四 TV", "李四 TV", "115")
        );

        // 3. GET /api/115/folders with unknown explicit account returns 404 (never primary fallback)
        let (st_404, raw_404) = call_api_raw(
            &app,
            "GET",
            "/api/115/folders?driver_name=cookie:uid:999999",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_404, StatusCode::NOT_FOUND, "raw_404={raw_404}");
    }

    #[tokio::test]
    async fn resolve_storage_driver_handles_unnamed_115_account_and_legacy_admin_label() {
        let (_dir, state, _app, _tok) = setup().await;
        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![
                hexgate_core::config::CookieAccount {
                    name: String::new(),
                    cookie: "UID=111222_A1_1700000000; CID=cid1; SEID=seid1; KID=kid1".into(),
                    enabled: true,
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: String::new(),
                    cookie: "UID=333444_A1_1700000001; CID=cid2; SEID=seid2; KID=kid2".into(),
                    enabled: true,
                    ..Default::default()
                },
            ];
        }
        state.sync_runtime_from_config().unwrap();

        assert_eq!(
            resolve_storage_driver(&state, "管理员账号 #1")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("主账号 #1")
        );
        assert_eq!(
            resolve_storage_driver(&state, "主账号 #1")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("主账号 #1")
        );
        assert_eq!(
            resolve_storage_driver(&state, "管理员账号 #2")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("主账号 #2")
        );
        assert!(resolve_storage_driver(&state, "管理员账号 #3").is_none());

        let (k1, lbl1, t1) = resolve_folder_browser_storage(&state, "管理员账号 #1").unwrap();
        assert_eq!(
            (k1.as_str(), lbl1.as_str(), t1.as_str()),
            ("主账号 #1", "主账号 #1", "115")
        );
    }

    #[tokio::test]
    async fn open115_account_info_and_oauth_callback_persist_user_id_to_config() {
        let (dir, state, app, tok) = setup().await;
        let mock_base = spawn_mock_open115_server().await;

        {
            let mut cfg = state.config.write();
            cfg.system.host = "custom-host.local".into();
            cfg.open_platform.client_id = "test-cid".into();
            cfg.open_platform.client_secret = "test-secret".into();
            cfg.open_platform.redirect_uri = "http://localhost:2084/api/115/open/callback".into();
            cfg.open_platform.extra.insert(
                "api_base".into(),
                serde_yaml_ng::Value::String(mock_base.clone()),
            );
            cfg.open_platform.extra.insert(
                "auth_base".into(),
                serde_yaml_ng::Value::String(mock_base.clone()),
            );
            cfg.open_platform.extra.insert(
                "qrcode_base".into(),
                serde_yaml_ng::Value::String(mock_base),
            );
            cfg.open_platform.accounts = vec![
                OpenPlatformAccount {
                    name: "open-a".into(),
                    user_id: String::new(),
                    enabled: true,
                    access_token: "live-token-a".into(),
                    refresh_token: "refresh-a".into(),
                    ..Default::default()
                },
                OpenPlatformAccount {
                    name: "open-b".into(),
                    user_id: String::new(),
                    enabled: true,
                    access_token: String::new(),
                    refresh_token: String::new(),
                    ..Default::default()
                },
            ];
        }

        // 1. POST /api/115/open/account/info persists user_id onto open-a without touching open-b or system.host
        let (st_info, raw_info) = call_api_raw(
            &app,
            "POST",
            "/api/115/open/account/info",
            Some(&tok),
            Some(json!({ "account_name": "open-a" })),
        )
        .await;
        assert_eq!(st_info, StatusCode::OK, "raw_info={raw_info}");
        let persisted1 = HexgateConfig::load_or_default(dir.path().join("config.yaml")).unwrap();
        assert_eq!(persisted1.open_platform.accounts[0].user_id, "115007");
        assert_eq!(persisted1.open_platform.accounts[1].user_id, "");
        assert_eq!(persisted1.system.host, "custom-host.local");

        // 2. OAuth authorize_url + callback with account_name=open-b persists user_id and tokens onto open-b
        let (st_auth, raw_auth) = call_api_raw(
            &app,
            "GET",
            "/api/115/open/authorize_url?account_name=open-b",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_auth, StatusCode::OK, "raw_auth={raw_auth}");
        let j_auth: Value = serde_json::from_str(&raw_auth).unwrap();
        let oauth_state = j_auth["oauth_state"].as_str().unwrap().to_owned();

        let (st_cb, cb_body) = call_api_raw(
            &app,
            "GET",
            &format!("/api/115/open/callback?code=goodcode&state={oauth_state}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_cb, StatusCode::OK, "cb_body={cb_body}");
        assert!(cb_body.contains("115007"));

        let persisted2 = HexgateConfig::load_or_default(dir.path().join("config.yaml")).unwrap();
        assert_eq!(persisted2.open_platform.accounts[1].user_id, "115007");
        assert_eq!(
            persisted2.open_platform.accounts[1].access_token,
            "oauth-code-access"
        );
        assert_eq!(
            persisted2.open_platform.accounts[1].refresh_token,
            "oauth-code-refresh"
        );
        assert_eq!(persisted2.system.host, "custom-host.local");
    }

    #[tokio::test]
    async fn redirect_302_routes_support_head_requests() {
        let (_dir, state, app, tok) = setup().await;
        state.drivers.register(
            "nas-webdav",
            Arc::new(MockWebDavStrmDriver {
                name: "nas-webdav".into(),
            }),
        );

        // Verify none of the :2084 302/HLS routes reject HEAD with 405 Method Not Allowed
        for uri in [
            "/d/pickcode/pc123",
            "/d/pickcode/pc123/Dune.2021.mkv",
            "/d/nas-webdav/Movies/Dune.2021.mkv",
            "/strm/api/302?storage=nas-webdav&path=/Movies/Dune.2021.mkv",
            "/api/v1/hls/pc123",
        ] {
            let req = Request::builder()
                .method("HEAD")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_ne!(
                resp.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "HEAD {uri} must not return 405"
            );
        }

        // Verify HEAD /strm/api/302 on a registered storage resolves to 302 Found with empty body
        let req = Request::builder()
            .method("HEAD")
            .uri("/strm/api/302?storage=nas-webdav&path=/Movies/Dune.2021.mkv")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert!(resp.headers().get(header::LOCATION).is_some());
        let body_bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(body_bytes.is_empty());
    }

    #[tokio::test]
    async fn qr_login_leaves_shared_qr_pan_client_credential_none() {
        let (_dir, state, app, tok) = setup().await;
        // Bind and drop a local port and wire an explicit fail-fast test client so any unintended
        // outbound HTTP call fails fast locally without depending on global `system.proxy`.
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let offline_client = Pan115Client::new(Some(&format!("http://{closed_addr}"))).unwrap();
        let mut eps = offline_client.api_endpoints();
        eps.user_info = format!("http://{closed_addr}/user_info");
        offline_client.set_api_endpoints(eps);
        state.set_shared_qr_pan_client_for_test(offline_client);

        let shared = state.shared_qr_pan_client().unwrap();
        assert!(shared.credential().is_none());

        state.qr_sessions.insert(
            "qr_uid_detached".into(),
            QRCodeSession {
                uid: "qr_uid_detached".into(),
                time: 1700000000,
                sign: "sig".into(),
                qrcode: String::new(),
            },
        );

        // 1. qr_result response builder consumes session without mutating shared client
        let cred = hexgate_p115::Credential {
            uid: "888999_A1_1700000000".into(),
            cid: "cid-detached".into(),
            seid: "seid-detached".into(),
            kid: "kid-detached".into(),
        };
        let resp = build_qr_result_response(&state, "qr_uid_detached", cred).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let payload: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(payload["state"], true);
        assert_eq!(payload["uid"], "888999_A1_1700000000");
        assert!(state.qr_sessions.get("qr_uid_detached").is_none());
        assert!(
            state.shared_qr_pan_client().unwrap().credential().is_none(),
            "shared_qr_pan_client credential must remain None after QR result"
        );

        // 2. HTTP /api/115/qrcode/result & /api/115/qrcode/poll routes also keep shared client credential None
        let (st_res, _) = call_api_raw(
            &app,
            "POST",
            "/api/115/qrcode/result",
            Some(&tok),
            Some(json!({ "uid": "qr_uid_2", "app": "web" })),
        )
        .await;
        assert_eq!(st_res, StatusCode::BAD_GATEWAY);
        assert!(
            state.shared_qr_pan_client().unwrap().credential().is_none(),
            "shared_qr_pan_client credential must remain None after /api/115/qrcode/result"
        );

        let (st_poll, _) = call_api_raw(
            &app,
            "POST",
            "/api/115/qrcode/poll",
            Some(&tok),
            Some(json!({
                "session": { "uid": "qr_uid_3", "time": 1700000001, "sign": "s", "qrcode": "" },
                "app": "web"
            })),
        )
        .await;
        assert_eq!(st_poll, StatusCode::BAD_GATEWAY);
        assert!(
            state.shared_qr_pan_client().unwrap().credential().is_none(),
            "shared_qr_pan_client credential must remain None after /api/115/qrcode/poll"
        );
    }

    #[tokio::test]
    async fn collect_eligible_115_sync_targets_includes_multiple_unnamed_main_cookies() {
        let (_dir, state, _app, _tok) = setup().await;
        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![
                hexgate_core::config::CookieAccount {
                    name: String::new(),
                    cookie: "UID=111001_A1_1700000001; CID=cid1; SEID=seid1; KID=kid1".into(),
                    enabled: true,
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: String::new(),
                    cookie: "UID=222002_A1_1700000002; CID=cid2; SEID=seid2; KID=kid2".into(),
                    enabled: true,
                    ..Default::default()
                },
            ];
        }
        state.sync_runtime_from_config().unwrap();

        let targets = collect_eligible_115_sync_targets(&state).await;
        assert_eq!(
            targets.len(),
            2,
            "both unnamed main cookies must be collected"
        );
        assert_eq!(targets[0].account_key, "uid:111001");
        assert_eq!(targets[0].account_name, "主账号 #1");
        assert_eq!(targets[0].driver.account_name(), "主账号 #1");
        assert!(targets[0].is_default);

        assert_eq!(targets[1].account_key, "uid:222002");
        assert_eq!(targets[1].account_name, "主账号 #2");
        assert_eq!(targets[1].driver.account_name(), "主账号 #2");
        assert!(!targets[1].is_default);
        assert!(
            !Arc::ptr_eq(&targets[0].driver, &targets[1].driver),
            "each unnamed main cookie must resolve to its own distinct driver"
        );
    }

    #[tokio::test]
    async fn open115_account_lock_serializes_same_account_without_blocking_distinct_accounts() {
        assert_eq!(
            open115_account_lock_key("  Open-A ", ""),
            open115_account_lock_key("open-a", "rt-ignored")
        );
        assert_eq!(
            open115_account_lock_key("", "refresh-tok-1"),
            open115_account_lock_key("", "  refresh-tok-1  ")
        );
        assert_ne!(
            open115_account_lock_key("", "refresh-tok-1"),
            open115_account_lock_key("", "refresh-tok-2")
        );
        assert_eq!(open115_account_lock_key("", ""), "__default__");
        assert_eq!(
            open115_account_lock_key("", "masked***token"),
            "__default__"
        );

        let lock_a1 = open115_account_lock("LockTestAcctA", "");
        let lock_a2 = open115_account_lock("locktestaccta", "");
        let lock_b = open115_account_lock("LockTestAcctB", "");
        assert!(Arc::ptr_eq(&lock_a1, &lock_a2));
        assert!(!Arc::ptr_eq(&lock_a1, &lock_b));

        // Holding LockTestAcctA must NOT block LockTestAcctB.
        let held_a = lock_a1.lock().await;
        assert!(
            lock_b.try_lock().is_ok(),
            "distinct Open115 accounts must not block each other"
        );
        drop(held_a);

        // Concurrent acquisitions of the same account must strictly serialize (max_in_flight == 1).
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let run_one = |lock: Arc<tokio::sync::Mutex<()>>,
                       in_f: Arc<AtomicUsize>,
                       max_f: Arc<AtomicUsize>| async move {
            let _g = lock.lock().await;
            let cur = in_f.fetch_add(1, Ordering::SeqCst) + 1;
            max_f.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            in_f.fetch_sub(1, Ordering::SeqCst);
        };
        tokio::join!(
            run_one(lock_a1, in_flight.clone(), max_in_flight.clone()),
            run_one(lock_a2, in_flight, max_in_flight.clone()),
        );
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn open115_account_info_concurrent_expired_token_refreshes_only_once() {
        let (_dir, state, app, tok) = setup().await;
        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let refresh_hits_srv = refresh_hits.clone();

        let mock = Router::new()
            .route(
                "/open/user/info",
                get(|headers: axum::http::HeaderMap| async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth == "Bearer expired-race-token" {
                        Json(
                            json!({ "state": false, "code": 40140125, "message": "token expired" }),
                        )
                    } else {
                        Json(json!({
                            "state": true,
                            "code": 0,
                            "data": {
                                "user_id": "115099",
                                "user_name": "RaceTester",
                                "rt_space_info": {
                                    "all_total": { "size": 1000 },
                                    "all_use": { "size": 100 },
                                    "all_remain": { "size": 900 }
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/open/refreshToken",
                post(move || {
                    let hits = refresh_hits_srv.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(45)).await;
                        Json(json!({
                            "state": true,
                            "code": 0,
                            "data": {
                                "access_token": "fresh-race-token",
                                "refresh_token": "rotated-race-refresh",
                                "expires_in": 7200
                            }
                        }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        let mock_base = format!("http://{addr}");

        {
            let mut cfg = state.config.write();
            cfg.open_platform.client_id = "test-cid".into();
            cfg.open_platform.extra.insert(
                "api_base".into(),
                serde_yaml_ng::Value::String(mock_base.clone()),
            );
            cfg.open_platform
                .extra
                .insert("auth_base".into(), serde_yaml_ng::Value::String(mock_base));
            cfg.open_platform.accounts = vec![OpenPlatformAccount {
                name: "open-concurrent-race".into(),
                enabled: true,
                access_token: "expired-race-token".into(),
                refresh_token: "initial-race-refresh".into(),
                expires_in: 7200,
                token_obtained_at: 1,
                ..Default::default()
            }];
        }

        let (r1, r2) = tokio::join!(
            call_api_raw(
                &app,
                "POST",
                "/api/115/open/account/info",
                Some(&tok),
                Some(json!({ "account_name": "open-concurrent-race" })),
            ),
            call_api_raw(
                &app,
                "POST",
                "/api/115/open/account/info",
                Some(&tok),
                Some(json!({ "account_name": "open-concurrent-race" })),
            ),
        );
        assert_eq!(r1.0, StatusCode::OK, "r1={}", r1.1);
        assert_eq!(r2.0, StatusCode::OK, "r2={}", r2.1);
        assert_eq!(
            refresh_hits.load(Ordering::SeqCst),
            1,
            "per-account lock must serialize concurrent calls so /open/refreshToken executes once"
        );
    }

    #[tokio::test]
    async fn p115_folders_numeric_cid_skips_sqlite_l2_and_shares_canonical_driver_key() {
        let (_dir, state, app, tok) = setup().await;
        let drv = Arc::new(Mock115StorageDriver::new("main115"));
        state.drivers.register("115", drv.clone());
        state.drivers.register("main115", drv.clone());

        // 1. Bare numeric `cid` listing must NOT write synthetic paths into SQLite L2 tables
        let (st_cid, raw_cid) = call_api_raw(
            &app,
            "GET",
            "/api/115/folders?driver_name=115&cid=123456",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_cid, StatusCode::OK, "raw_cid={raw_cid}");
        assert!(
            state
                .store
                .get_remote_dir_cache("main115", "123456")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .store
                .get_remote_file_dir_cache("main115", "123456")
                .await
                .unwrap()
                .is_none()
        );

        // 2. Listing via alias "115" and canonical "main115" share the same canonical cache namespace
        let (st_a, raw_a) = call_api_raw(
            &app,
            "GET",
            "/api/115/folders?driver_name=115&path=/Movies",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_a, StatusCode::OK, "raw_a={raw_a}");
        let ja: Value = serde_json::from_str(&raw_a).unwrap();
        assert_eq!(ja["cached"], false);
        let calls_after_a = drv.list_calls.load(Ordering::SeqCst);

        let (st_b, raw_b) = call_api_raw(
            &app,
            "GET",
            "/api/115/folders?driver_name=main115&path=/Movies",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_b, StatusCode::OK, "raw_b={raw_b}");
        let jb: Value = serde_json::from_str(&raw_b).unwrap();
        assert_eq!(jb["cached"], true);
        assert_eq!(
            drv.list_calls.load(Ordering::SeqCst),
            calls_after_a,
            "canonical driver key must hit cache across alias '115' and 'main115'"
        );
    }

    #[tokio::test]
    async fn wave19_d2_p1_2_manual_strm_isolates_empty_task_names_and_reset_clears_4part_key() {
        let (dir, state, app, tok) = setup().await;
        let out_a = dir.path().join("out_movies_a");
        let out_b = dir.path().join("out_movies_b");
        std::fs::create_dir_all(&out_a).unwrap();
        std::fs::create_dir_all(&out_b).unwrap();

        state
            .drivers
            .register("115", Arc::new(MockRetryableDriver { name: "115".into() }));
        {
            let mut cfg = state.config.write();
            cfg.system.host = "127.0.0.1".into();
            cfg.cookies.main_cookies = vec![hexgate_core::config::CookieAccount {
                name: "main115".into(),
                cookie: "UID=889900_A1_1700000000; CID=c; SEID=s; KID=k".into(),
                enabled: true,
                ..Default::default()
            }];
            cfg.strm.tasks = vec![
                StrmTaskConfig {
                    name: String::new(),
                    enabled: true,
                    path: "/Movies".into(),
                    output_dir: out_a.to_string_lossy().into_owned(),
                    storage_name: "115".into(),
                    ..Default::default()
                },
                StrmTaskConfig {
                    name: String::new(),
                    enabled: true,
                    path: "/Movies".into(),
                    output_dir: out_b.to_string_lossy().into_owned(),
                    storage_name: "115".into(),
                    ..Default::default()
                },
            ];
        }

        // Run task #0 and wait for completion
        let (st0, raw0) =
            call_api_raw(&app, "POST", "/api/tasks/strm/0/run", Some(&tok), None).await;
        assert_eq!(st0, StatusCode::OK, "raw0={raw0}");
        for _ in 0..40 {
            if !state.runtime_tasks.is_kind_running(TaskKind::Strm) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!state.runtime_tasks.is_kind_running(TaskKind::Strm));

        // Run task #1 (also empty name, different output_dir) and wait for completion
        let (st1, raw1) =
            call_api_raw(&app, "POST", "/api/tasks/strm/1/run", Some(&tok), None).await;
        assert_eq!(st1, StatusCode::OK, "raw1={raw1}");
        for _ in 0..40 {
            if !state.runtime_tasks.is_kind_running(TaskKind::Strm) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!state.runtime_tasks.is_kind_running(TaskKind::Strm));

        // Both baselines must coexist under distinct path-isolated 4-part keys (no collision!)
        let baselines = state.store.list_strm_baselines().await.unwrap();
        assert_eq!(baselines.len(), 2, "baselines={baselines:?}");
        let expected_a = scoped_baseline_task_key_for_task(
            "uid:889900",
            "",
            "/Movies",
            &out_a.to_string_lossy(),
        );
        let expected_b = scoped_baseline_task_key_for_task(
            "uid:889900",
            "",
            "/Movies",
            &out_b.to_string_lossy(),
        );
        assert_ne!(expected_a, expected_b);
        let keys: HashSet<String> = baselines.iter().map(|b| b.task_key.clone()).collect();
        assert!(keys.contains(&expected_a));
        assert!(keys.contains(&expected_b));

        // Named 4-part baseline must also be cleared cleanly by POST /api/strm/life-events/reset { task_name }
        let named_key = scoped_baseline_task_key_for_task(
            "uid:889900",
            "AnimeTask",
            "/Anime",
            &out_a.to_string_lossy(),
        );
        state
            .store
            .save_strm_baseline(&StrmIncrementalBaselineRow {
                task_key: named_key.clone(),
                account_key: "uid:889900".into(),
                root_path: "/Anime".into(),
                output_dir: out_a.to_string_lossy().into_owned(),
                binding_generation: 1,
                cursor: "10".into(),
                root_cid: "0".into(),
                last_full_sync_at: Utc::now().to_rfc3339(),
                snapshot_gzip: Some(Vec::new()),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let (st_reset, raw_reset) = call_api_raw(
            &app,
            "POST",
            "/api/strm/life-events/reset",
            Some(&tok),
            Some(json!({ "account_key": "uid:889900", "task_name": "AnimeTask" })),
        )
        .await;
        assert_eq!(st_reset, StatusCode::OK, "raw_reset={raw_reset}");
        let j_reset: Value = serde_json::from_str(&raw_reset).unwrap();
        assert_eq!(j_reset["baselines_cleared"], 1);
        let remaining_keys: HashSet<String> = state
            .store
            .list_strm_baselines()
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.task_key)
            .collect();
        assert!(!remaining_keys.contains(&named_key));
        assert!(remaining_keys.contains(&expected_a));
        assert!(remaining_keys.contains(&expected_b));
    }

    #[test]
    fn d6_p2_3_qr_sessions_prunes_expired_and_caps_capacity() {
        let sessions: DashMap<String, QRCodeSession> = DashMap::new();
        let now = Instant::now();
        let now_unix = Utc::now().timestamp();
        let ttl = QR_SESSION_TTL;

        let mk = |uid: &str, ts: i64| QRCodeSession {
            uid: uid.into(),
            time: ts,
            sign: "sig".into(),
            qrcode: "qr".into(),
        };

        // 1. Expired session tracked via sidecar Instant (>15m ago)
        insert_qr_session_with_limits(
            &sessions,
            "qr-expired-instant".into(),
            mk("qr-expired-instant", now_unix),
            now - (ttl + Duration::from_secs(30)),
            now_unix - 930,
            ttl,
            MAX_QR_SESSIONS,
        );
        // 2. Expired session inserted directly (no sidecar entry, stale unix time)
        sessions.insert(
            "qr-expired-unix".into(),
            mk("qr-expired-unix", now_unix - 1200),
        );
        // 3. Fresh active session
        insert_qr_session_with_limits(
            &sessions,
            "qr-active-0".into(),
            mk("qr-active-0", now_unix),
            now - Duration::from_secs(300),
            now_unix - 300,
            ttl,
            MAX_QR_SESSIONS,
        );

        // Inserting a new session at `now` must prune both expired sessions and keep the active one
        insert_qr_session_with_limits(
            &sessions,
            "qr-active-1".into(),
            mk("qr-active-1", now_unix),
            now,
            now_unix,
            ttl,
            MAX_QR_SESSIONS,
        );
        assert!(!sessions.contains_key("qr-expired-instant"));
        assert!(!sessions.contains_key("qr-expired-unix"));
        assert!(sessions.contains_key("qr-active-0"));
        assert!(sessions.contains_key("qr-active-1"));

        // 4. Capacity cap (256): insert 260 fresh sessions with monotonically increasing timestamps
        for i in 0..260u64 {
            let sid = format!("qr-cap-{i:03}");
            let t = now + Duration::from_millis(i + 1);
            insert_qr_session_with_limits(
                &sessions,
                sid.clone(),
                mk(&sid, now_unix),
                t,
                now_unix,
                ttl,
                MAX_QR_SESSIONS,
            );
        }
        assert_eq!(sessions.len(), MAX_QR_SESSIONS);
        assert!(!sessions.contains_key("qr-active-0"));
        assert!(!sessions.contains_key("qr-active-1"));
        assert!(!sessions.contains_key("qr-cap-000"));
        assert!(!sessions.contains_key("qr-cap-003"));
        assert!(sessions.contains_key("qr-cap-004"));
        assert!(sessions.contains_key("qr-cap-259"));

        // Clean up sidecar entries for this test map
        let keys: Vec<String> = sessions.iter().map(|e| e.key().clone()).collect();
        for k in keys {
            remove_qr_session(&sessions, &k);
        }
    }

    #[tokio::test]
    async fn wave21_b3_d2_p2_1_life_events_reset_single_task_clears_scoped_dedup_key() {
        let (_dir, state, app, tok) = setup().await;
        let acct = "uid:778899";
        let key_a = scoped_baseline_task_key_for_task(acct, "TaskA", "/Movies", "/out/a");
        let key_b = scoped_baseline_task_key_for_task(acct, "TaskB", "/TV", "/out/b");

        for (task_key, root_path, out_dir) in
            [(&key_a, "/Movies", "/out/a"), (&key_b, "/TV", "/out/b")]
        {
            state
                .store
                .save_strm_baseline(&StrmIncrementalBaselineRow {
                    task_key: task_key.clone(),
                    account_key: acct.into(),
                    root_path: root_path.into(),
                    output_dir: out_dir.into(),
                    binding_generation: 1,
                    cursor: "100".into(),
                    root_cid: "0".into(),
                    last_full_sync_at: Utc::now().to_rfc3339(),
                    snapshot_gzip: Some(Vec::new()),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }

        let scoped_a = hexgate_strm::incremental::scoped_task_life_event_key(acct, &key_a);
        let scoped_b = hexgate_strm::incremental::scoped_task_life_event_key(acct, &key_b);
        state
            .store
            .mark_life_event_processed(acct, "ev-acct", "add", "f0", "root.mkv")
            .await
            .unwrap();
        state
            .store
            .mark_life_event_processed(&scoped_a, "ev-a-1", "add", "f1", "a.mkv")
            .await
            .unwrap();
        state
            .store
            .mark_life_event_processed(&scoped_b, "ev-b-1", "add", "f2", "b.mkv")
            .await
            .unwrap();

        let count_for = |key: String| {
            let pool = state.store.pool().clone();
            async move {
                let (cnt,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM strm_life_event_processed WHERE account_key = ?",
                )
                .bind(&key)
                .fetch_one(&pool)
                .await
                .unwrap();
                cnt
            }
        };

        assert_eq!(count_for(acct.to_owned()).await, 1);
        assert_eq!(count_for(scoped_a.clone()).await, 1);
        assert_eq!(count_for(scoped_b.clone()).await, 1);

        // 1. Reset single task by `task_name` ("TaskA") -> clears baseline + scoped dedup key for TaskA only
        let (st1, raw1) = call_api_raw(
            &app,
            "POST",
            "/api/strm/life-events/reset",
            Some(&tok),
            Some(json!({ "account_key": acct, "task_name": "TaskA" })),
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "raw1={raw1}");
        let j1: Value = serde_json::from_str(&raw1).unwrap();
        assert_eq!(j1["baselines_cleared"], 1);
        assert_eq!(
            count_for(scoped_a.clone()).await,
            0,
            "TaskA scoped dedup key must be cleared"
        );
        assert_eq!(
            count_for(scoped_b.clone()).await,
            1,
            "TaskB scoped dedup key must stay intact"
        );
        assert_eq!(
            count_for(acct.to_owned()).await,
            1,
            "Account-level dedup key must stay intact"
        );

        // 2. Reset single task by exact `task_key` (`key_b`) -> clears baseline + scoped dedup key for TaskB
        let (st2, raw2) = call_api_raw(
            &app,
            "POST",
            "/api/strm/life-events/reset",
            Some(&tok),
            Some(json!({ "account_key": acct, "task_key": key_b })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "raw2={raw2}");
        let j2: Value = serde_json::from_str(&raw2).unwrap();
        assert_eq!(j2["baselines_cleared"], 1);
        assert_eq!(
            count_for(scoped_b.clone()).await,
            0,
            "TaskB scoped dedup key must be cleared"
        );
        assert_eq!(
            count_for(acct.to_owned()).await,
            1,
            "Account-level dedup key must still stay intact"
        );
    }

    #[tokio::test]
    async fn wave24_b3_open115_oauth_callback_escapes_script_and_sets_no_store() {
        // 1. Helper unit checks for `<`, `>`, U+2028, U+2029 escaping
        let escaped = escape_inline_script_json(
            "{\"u\":\"</script><script>alert(1)</script>\u{2028}\u{2029}\"}",
        );
        assert!(!escaped.contains('<'));
        assert!(!escaped.contains('>'));
        assert!(!escaped.contains('\u{2028}'));
        assert!(!escaped.contains('\u{2029}'));
        assert!(
            escaped
                .contains("\\u003c/script\\u003e\\u003cscript\\u003ealert(1)\\u003c/script\\u003e")
        );
        assert!(escaped.contains("\\u2028\\u2029"));

        // 2. Mock Open115 server returning a hostile nickname containing `</script>` and line separators
        let mock = Router::new()
            .route(
                "/open/user/info",
                get(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "user_id": "115009",
                            "user_name": "evil</script><script>alert(1)</script>\u{2028}\u{2029}"
                        }
                    }))
                }),
            )
            .route(
                "/open/authCodeToToken",
                post(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "access_token": "oauth-xss-access",
                            "refresh_token": "oauth-xss-refresh",
                            "expires_in": 7200
                        }
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        let mock_base = format!("http://{addr}");

        let (_dir, state, app, tok) = setup().await;
        {
            let mut cfg = state.config.write();
            cfg.open_platform.client_id = "test-cid".into();
            cfg.open_platform.client_secret = "test-secret".into();
            cfg.open_platform.redirect_uri = "http://localhost:2084/api/115/open/callback".into();
            for key in ["api_base", "auth_base", "qrcode_base"] {
                cfg.open_platform
                    .extra
                    .insert(key.into(), serde_yaml_ng::Value::String(mock_base.clone()));
            }
        }

        // 3. Error HTML response (invalid state) must set Cache-Control: no-store & Pragma: no-cache
        let err_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/115/open/callback?code=abc&state=forged-state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            err_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            err_resp
                .headers()
                .get(header::PRAGMA)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );

        // 4. Success HTML response must escape inline <script> JSON payload & set no-store headers
        let (st_auth, raw_auth) =
            call_api_raw(&app, "GET", "/api/115/open/authorize_url", Some(&tok), None).await;
        assert_eq!(st_auth, StatusCode::OK, "raw_auth={raw_auth}");
        let j_auth: Value = serde_json::from_str(&raw_auth).unwrap();
        let oauth_state = j_auth["oauth_state"].as_str().unwrap().to_owned();

        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/api/115/open/callback?code=goodcode&state={oauth_state}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(
            ok_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            ok_resp
                .headers()
                .get(header::PRAGMA)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        let ok_bytes = axum::body::to_bytes(ok_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let ok_html = String::from_utf8_lossy(&ok_bytes);
        assert!(
            !ok_html.contains("evil</script>"),
            "raw </script> breakout must be escaped in inline script: {ok_html}"
        );
        assert!(
            !ok_html.contains("<script>alert(1)</script>"),
            "raw <script> injection must be escaped: {ok_html}"
        );
        assert!(
            !ok_html.contains('\u{2028}') && !ok_html.contains('\u{2029}'),
            "raw U+2028/U+2029 line separators must be escaped"
        );
        assert!(
            ok_html.contains("evil\\u003c/script\\u003e\\u003cscript\\u003ealert(1)\\u003c/script\\u003e\\u2028\\u2029"),
            "escaped JSON payload must remain intact for postMessage: {ok_html}"
        );
    }

    #[tokio::test]
    async fn spawn_strm_task_allows_empty_host_when_embedded_in_lux() {
        let (dir, state, _app, _tok) = setup().await;
        state
            .drivers
            .register("115", Arc::new(Mock115StorageDriver::new("115")));
        {
            let mut cfg = state.config.write();
            cfg.system.host.clear();
            cfg.strm.redirect_host.clear();
            cfg.strm.output_dir = dir.path().join("strm").to_string_lossy().into_owned();
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "Movies".into(),
                path: "/Movies".into(),
                storage_name: "115".into(),
                storage_type: "115".into(),
                ..Default::default()
            }];
        }

        // Standalone Hexgate still requires redirect_host or system.host.
        state.set_embedded_in_lux(false);
        let standalone_resp = spawn_strm_task_inner(state.clone(), 0).await;
        assert_eq!(standalone_resp.status(), StatusCode::BAD_REQUEST);
        let standalone_body = axum::body::to_bytes(standalone_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let standalone_text = String::from_utf8_lossy(&standalone_body);
        assert!(
            standalone_text.contains("公网访问地址"),
            "unexpected standalone response: {standalone_text}"
        );

        // Embedded Lux-Hex emits `lux://` in-process URLs and does not require a public host.
        state.set_embedded_in_lux(true);
        let embedded_resp = spawn_strm_task_inner(state.clone(), 0).await;
        let embedded_status = embedded_resp.status();
        let embedded_body = axum::body::to_bytes(embedded_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let embedded_text = String::from_utf8_lossy(&embedded_body);
        assert_eq!(
            embedded_status,
            StatusCode::OK,
            "embedded STRM run should succeed without public host, got: {embedded_text}"
        );
    }

    #[tokio::test]
    async fn p115_avatar_proxy_auth_ssrf_and_cache_contract() {
        let (_dir, state, app, tok) = setup().await;

        // 1. Requires AdminAuth (401 without token)
        let (st_unauth, _) = call_api_raw(&app, "GET", "/api/115/avatar/4577361", None, None).await;
        assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

        // 2. Rejects invalid non-numeric UIDs
        let (st_bad, _) =
            call_api_raw(&app, "GET", "/api/115/avatar/not-numeric", Some(&tok), None).await;
        assert_eq!(st_bad, StatusCode::BAD_REQUEST);

        // 3. Unknown UID returns 404 without polluting cache
        let (st_missing, _) =
            call_api_raw(&app, "GET", "/api/115/avatar/999999999", Some(&tok), None).await;
        assert_eq!(st_missing, StatusCode::NOT_FOUND);
        assert!(state.p115_avatar_cache.get("999999999").is_none());

        // 4. Proxy URL builder remembers URL and invalidates stale bytes when URL changes
        let png_bytes = Bytes::from_static(b"\x89PNG\r\n\x1a\nfake-png-body");
        let jpeg_bytes = Bytes::from_static(b"\xFF\xD8\xFF\xE0fake-jpeg-body");

        let v1 = build_p115_avatar_proxy_url(&state, "4577361", "https://photo.115.com/a.png");
        assert!(v1.starts_with("/api/115/avatar/4577361?v="), "v1={v1}");
        state
            .p115_avatar_cache
            .entry("4577361".to_owned())
            .and_modify(|e| {
                e.bytes = Some(png_bytes.clone());
                e.content_type = Some("image/png".to_owned());
                e.fetched_at = Some(Instant::now());
            });

        // Serve cached avatar with strict security headers
        let req = Request::builder()
            .method("GET")
            .uri("/api/115/avatar/4577361")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/png")
        );
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            resp.headers()
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some("default-src 'none'; sandbox")
        );
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body, png_bytes);

        // Changing upstream URL changes version hash & invalidates cached bytes
        let v2 = build_p115_avatar_proxy_url(&state, "4577361", "//thirdwx.qlogo.cn/mmopen/b.jpg");
        assert!(v2.starts_with("/api/115/avatar/4577361?v="), "v2={v2}");
        assert_ne!(v1, v2);
        let cached_after = state.p115_avatar_cache.get("4577361").unwrap();
        assert_eq!(
            cached_after.upstream_url,
            "https://thirdwx.qlogo.cn/mmopen/b.jpg"
        );
        assert!(cached_after.bytes.is_none());
        drop(cached_after);

        // 5. Production SSRF policy strictly blocks loopback, private, link-local & non-HTTP schemes
        for blocked in [
            "http://127.0.0.1:8080/a.png",
            "http://localhost/a.png",
            "http://10.0.0.1/a.png",
            "http://169.254.169.254/latest/meta-data/",
            "file:///etc/passwd",
        ] {
            assert_eq!(
                fetch_safe_remote_avatar(blocked).await,
                Err(StatusCode::BAD_GATEWAY),
                "expected SSRF guard to block {blocked}"
            );
        }

        // 6. Remote fetch behavior: octet-stream magic sniff, 403 Referer retry, redirect, SVG/oversize reject
        let png_for_mock = png_bytes.clone();
        let jpeg_for_mock = jpeg_bytes.clone();
        let mock = Router::new()
            .route(
                "/octet.png",
                get(move || {
                    let b = png_for_mock.clone();
                    async move { ([(header::CONTENT_TYPE, "application/octet-stream")], b) }
                }),
            )
            .route(
                "/referer-check.jpg",
                get(move |headers: HeaderMap| {
                    let b = jpeg_for_mock.clone();
                    async move {
                        let ref_hdr = headers
                            .get(header::REFERER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if ref_hdr == "https://115.com/" {
                            (StatusCode::OK, [(header::CONTENT_TYPE, "image/jpeg")], b)
                                .into_response()
                        } else {
                            StatusCode::FORBIDDEN.into_response()
                        }
                    }
                }),
            )
            .route(
                "/redirect",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "/referer-check.jpg")],
                    )
                }),
            )
            .route(
                "/evil.svg",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "image/svg+xml")],
                        "<svg onload=alert(1)/>",
                    )
                }),
            )
            .route(
                "/huge.png",
                get(|| async {
                    let mut big = Vec::with_capacity(MAX_P115_AVATAR_BYTES + 16);
                    big.extend_from_slice(b"\x89PNG\r\n\x1a\n");
                    big.resize(MAX_P115_AVATAR_BYTES + 16, b'a');
                    ([(header::CONTENT_TYPE, "image/png")], big)
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        let base = format!("http://{addr}");

        // Production fetch against local mock must still fail closed
        assert_eq!(
            fetch_safe_remote_avatar(&format!("{base}/octet.png")).await,
            Err(StatusCode::BAD_GATEWAY)
        );

        // Allow-private test hook validates sniffing, Referer retry, redirects, SVG & size rejection
        let (got_png, mime_png) =
            fetch_safe_remote_avatar_inner(&format!("{base}/octet.png"), true)
                .await
                .unwrap();
        assert_eq!(got_png, png_bytes);
        assert_eq!(mime_png, "image/png");

        let (got_jpeg, mime_jpeg) =
            fetch_safe_remote_avatar_inner(&format!("{base}/redirect"), true)
                .await
                .unwrap();
        assert_eq!(got_jpeg, jpeg_bytes);
        assert_eq!(mime_jpeg, "image/jpeg");

        assert_eq!(
            fetch_safe_remote_avatar_inner(&format!("{base}/evil.svg"), true).await,
            Err(StatusCode::BAD_GATEWAY)
        );
        assert_eq!(
            fetch_safe_remote_avatar_inner(&format!("{base}/huge.png"), true).await,
            Err(StatusCode::BAD_GATEWAY)
        );
    }

    #[tokio::test]
    async fn life_events_status_filters_virtual_scopes_and_explains_not_running_reason() {
        let (_dir, state, app, tok) = setup().await;

        // Seed legacy phantom virtual scope rows + one real account row
        state
            .store
            .reset_cursor_for_generation("115:global", 2)
            .await
            .unwrap();
        state
            .store
            .reset_cursor_for_generation("115:account:主账号", 2)
            .await
            .unwrap();
        state
            .store
            .reset_cursor_for_generation("strm:task:0", 2)
            .await
            .unwrap();
        state
            .store
            .upsert_life_event_state("uid:99999", 2, "id:42", 1, "")
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.strm.life_events.enabled = true;
            cfg.strm.tasks.clear();
        }

        let (st, raw) = call_api_raw(
            &app,
            "GET",
            "/api/strm/life-events/status",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "raw={raw}");
        let body: Value = serde_json::from_str(&raw).unwrap();
        let accounts = body["accounts"].as_array().unwrap();
        assert_eq!(
            accounts.len(),
            1,
            "virtual binding scopes must be excluded from life-events status: {accounts:?}"
        );
        assert_eq!(accounts[0]["account_key"], "uid:99999");
        assert_eq!(body["running"], false);
        assert!(
            body["not_running_reason"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "should explain why listener is not running: {body:?}"
        );
    }
}
