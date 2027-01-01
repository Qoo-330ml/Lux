//! Auth, session, SSE events, user preferences, profile/avatar/password, dashboard overview,
//! optimistic-lock config, real proxy probe, paginated logs/anomalies/export, 115 debug,
//! host metadata, WeChat Work callback, and shortcut APIs.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveDate, Utc};
use futures_util::future::join_all;
use futures_util::stream::Stream;
use hexgate_core::config::{
    AdminConfig, DEFAULT_TRANSFER_INBOX_DIR, GoNotificationConfig, MASKED_SECRET_SENTINEL,
    WeChatWorkAppNotificationConfig,
};
use hexgate_core::hexlog::{HexLogEvent, HexLogExportEntry, HexLogFact, format_narrative_export};
use hexgate_core::trusted_proxy::is_ip_trusted;
use hexgate_core::{HexError, HexgateConfig, StorageDriver, normalize_cloud_path};
use hexgate_db::{
    MediaItemRow, MediaPipelineJobRow, MediaSeasonRow, ShareTransferSnapshotRow, SystemLogQuery,
};
use hexgate_organizer::{DoubanClient, MEDIA_ERROR_SNAPSHOT_MISSING, TmdbClient};
use hexgate_p115::{
    clear_debug_115_events, is_debug_115_enabled, list_debug_115_events, set_debug_115_enabled,
};
use hexgate_services::{
    NotificationChannel, NotificationMessage, RichNotificationMessage, TestNotificationRequest,
    decrypt_wechat_work_callback_with_corp_id, extract_wechat_work_xml_encrypt,
};
use hexgate_sources::{AddTorrentOptions, SearchQuery, extract_magnet_info_hash};
use hexgate_subscription::{
    CandidateInput, QualityPreference, extract_115_share_code, inspect_resource_links,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::auth::{
    AdminAuth, constant_time_eq, extract_bearer_header, extract_client_ip, hash_password,
    issue_admin_token, verify_password,
};
use crate::routes::{api_err, api_ok, ensure_avatars_dir, verify_scoped_token_or_admin};
use crate::state::{AppState, DownloaderMediaHintEntry, ManualOfflineTrackEntry};

const CONFIG_REVISION_HEADER: &str = "x-hexgate-config-revision";
const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;
const MAX_PREF_VALUE_BYTES: usize = 64 * 1024;
const MAX_WECOM_CALLBACK_BODY_BYTES: usize = 2 * 1024 * 1024;
const EMBY_STATS_CACHE_TTL: Duration = Duration::from_secs(45);
const EMBY_STATS_FAILURE_TTL: Duration = Duration::from_secs(30);
const NET_IO_CACHE_TTL: Duration = Duration::from_secs(3);
const PAYLOAD_TOKEN_PREFIX: &str = "hexgate-payload://";

type NetIoSnapshot = (Instant, u64, u64, Vec<Value>);

static PROCESS_STARTED_AT: OnceLock<Instant> = OnceLock::new();
static WECOM_MENU_SYNCED_HASH: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
static NET_IO_CACHE: OnceLock<Mutex<Option<NetIoSnapshot>>> = OnceLock::new();

fn process_uptime_secs() -> u64 {
    PROCESS_STARTED_AT
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs()
}

/// Optional peer `SocketAddr` extractor that works in both live TCP servers and `oneshot` tests.
struct OptionalPeerAddr(Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for OptionalPeerAddr {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0);
        Ok(Self(addr))
    }
}

pub fn routes() -> Router<AppState> {
    let _ = PROCESS_STARTED_AT.get_or_init(Instant::now);
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/login", post(admin_login))
        .route("/api/session", get(get_session))
        .route("/api/events", get(sse_events))
        .route("/api/profile", get(get_profile).put(put_profile))
        .route("/api/profile/avatar", post(upload_profile_avatar))
        .route("/api/profile/password", put(update_profile_password))
        .route(
            "/api/user/preferences",
            get(list_user_preferences).put(put_user_preferences_bulk),
        )
        .route(
            "/api/user/preferences/{key}",
            get(get_user_preference)
                .put(put_user_preference)
                .delete(delete_user_preference),
        )
        .route("/api/dashboard/overview", get(dashboard_overview))
        .route("/api/dashboard/system", get(dashboard_system))
        .route("/api/system/status", get(get_system_status))
        .route("/api/config", get(get_config).put(update_config))
        .route("/api/config/proxy/test", post(test_config_proxy))
        .route("/api/notification/test", post(test_notification))
        .route(
            "/api/notification/wecom/sync-menu",
            post(sync_wecom_menu_handler),
        )
        .route("/api/system/host", get(get_system_host))
        .route("/api/logs", get(list_logs))
        .route("/api/logs/requests", get(list_api_request_logs_handler))
        .route("/api/logs/api-requests", get(list_api_request_logs_handler))
        .route("/api/logs/categories", get(list_log_categories))
        .route("/api/logs/anomalies", get(list_log_anomalies))
        .route("/api/logs/export", get(export_logs))
        .route("/api/logs/clear", post(clear_logs))
        .route("/api/debug/115", get(get_debug_115).post(set_debug_115))
        .route("/api/debug/115/clear", post(clear_debug_115))
        .route("/api/ip/{ip}", get(lookup_ip))
        .route(
            "/api/wechatwork/callback/{target}",
            get(wechatwork_callback_get).post(wechatwork_callback_post),
        )
        .route("/api/shortcut/search", get(shortcut_search))
        .route("/api/shortcut/transfer", post(shortcut_transfer))
        .route("/api/shortcut/token/rotate", post(rotate_shortcut_token))
        .route("/api/shortcut/token/generate", post(rotate_shortcut_token))
        .route(
            "/api/shortcut/token",
            get(get_shortcut_token_status).delete(revoke_shortcut_token),
        )
}

async fn healthz(State(state): State<AppState>) -> Response {
    api_ok(json!({
        "status": "ok",
        "engine": "hexgate-rs",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_seconds": process_uptime_secs(),
        "pool": state.pool115.stats(),
    }))
}

// =============================================================================
// Admin Login & Session
// =============================================================================

#[derive(Deserialize)]
struct LoginReq {
    username: String,
    password: String,
}

async fn admin_login(
    State(state): State<AppState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> Response {
    if state.is_embedded_in_lux()
        && std::env::var("LUX_HEXGATE_ALLOW_STANDALONE_LOGIN").as_deref() != Ok("1")
    {
        return api_err(
            StatusCode::FORBIDDEN,
            "Embedded Hexgate uses Lux SSO; standalone admin login is disabled",
        );
    }
    let cfg = state.config_snapshot();
    let client_ip = extract_client_ip(&cfg, &headers, peer_addr);
    if let Err(rejected) = state.rate_limiter.check_login(&client_ip) {
        state.emit_system_log(
            "warn",
            "system",
            format!("管理员登录频率超限（来源 IP {client_ip}）"),
            Some(json!({
                "action": "auth.login_rate_limited",
                "username": req.username,
                "client_ip": client_ip,
            })),
        );
        return rejected.into_response();
    }

    let expected_user = cfg.server.admin_username.clone();
    let expected_pass = cfg.server.admin_password.clone();
    let alt_admin_pass = cfg
        .admin
        .as_ref()
        .map(|a| a.password.clone())
        .unwrap_or_default();

    let user_ok = constant_time_eq(req.username.as_bytes(), expected_user.as_bytes());
    let pass_ok = verify_password(&req.password, &expected_pass)
        || (!alt_admin_pass.is_empty() && verify_password(&req.password, &alt_admin_pass));

    if !user_ok || !pass_ok {
        state.emit_system_log(
            "warn",
            "system",
            format!(
                "管理员账号「{}」登录失败（用户名或密码错误），来源 IP {}",
                if req.username.trim().is_empty() {
                    "空"
                } else {
                    req.username.trim()
                },
                if client_ip.is_empty() {
                    "unknown"
                } else {
                    &client_ip
                }
            ),
            Some(json!({
                "action": "auth.login_failed",
                "username": req.username,
                "client_ip": client_ip,
            })),
        );
        return api_err(StatusCode::UNAUTHORIZED, "用户名或密码错误");
    }

    match issue_admin_token(&state.jwt_secret(), &req.username) {
        Ok(token) => {
            state.emit_system_log(
                "success",
                "system",
                format!(
                    "管理员「{}」已登录管理控制台（来源 IP {}）",
                    req.username,
                    if client_ip.is_empty() {
                        "local"
                    } else {
                        &client_ip
                    }
                ),
                Some(json!({
                    "action": "auth.login_ok",
                    "username": req.username,
                    "client_ip": client_ip,
                })),
            );
            api_ok(json!({
                "token": token,
                "user": req.username,
                "username": req.username,
                "role": "admin",
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn get_session(State(state): State<AppState>, AdminAuth(claims): AdminAuth) -> Response {
    let user = if claims.user.is_empty() {
        claims.sub.clone()
    } else {
        claims.user.clone()
    };
    api_ok(json!({
        "authenticated": true,
        "user": user,
        "username": claims.sub,
        "role": claims.role,
        "emby_user_id": claims.emby_user_id,
        "embedded_in_lux": state.is_embedded_in_lux(),
    }))
}

// =============================================================================
// Profile, Avatar Upload & Password Update
// =============================================================================

fn sanitize_theme(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "light" => "light".to_owned(),
        "system" => "system".to_owned(),
        _ => "dark".to_owned(),
    }
}

fn limit_chars(value: &str, max_chars: usize) -> String {
    value.trim().chars().take(max_chars).collect()
}

fn is_valid_email(email: &str) -> bool {
    let s = email.trim();
    if s.is_empty() {
        return true;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && domain.contains('.')
        && !s.chars().any(char::is_whitespace)
}

fn decode_base64_flex(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Err("empty base64 payload".into());
    }
    let mut out = Vec::with_capacity(cleaned.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in cleaned {
        if b == b'=' {
            break;
        }
        let val: u8 = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("invalid base64 character".into()),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn detect_image_ext(content_type_or_name: &str, bytes: &[u8]) -> &'static str {
    let low = content_type_or_name.to_ascii_lowercase();
    if low.contains("png") || bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ".png"
    } else if low.contains("webp")
        || (bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
    {
        ".webp"
    } else if low.contains("gif") || bytes.starts_with(b"GIF8") {
        ".gif"
    } else if low.contains("jpeg") || low.contains("jpg") || bytes.starts_with(&[0xff, 0xd8, 0xff])
    {
        ".jpg"
    } else {
        ".png"
    }
}

fn save_avatar_bytes(
    state: &AppState,
    bytes: &[u8],
    hint: &str,
) -> Result<(String, String), String> {
    if bytes.is_empty() {
        return Err("头像文件不能为空".into());
    }
    if bytes.len() > MAX_AVATAR_BYTES {
        return Err("头像文件不能超过 5 MB".into());
    }
    let ext = detect_image_ext(hint, bytes);
    let digest = hex::encode(Sha256::digest(bytes));
    let filename = format!("{}{}", &digest[..32], ext);
    let dir = ensure_avatars_dir(&state.data_dir());
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建头像目录失败: {e}"))?;
    let target = dir.join(&filename);
    std::fs::write(&target, bytes).map_err(|e| format!("保存头像文件失败: {e}"))?;
    Ok((format!("/uploads/avatars/{filename}"), filename))
}

fn save_avatar_from_data_url(state: &AppState, data_url: &str) -> Result<(String, String), String> {
    let trimmed = data_url.trim();
    if !trimmed.starts_with("data:image/") {
        return Err("不是有效的图片 data URL".into());
    }
    let Some((header_part, b64_part)) = trimmed.split_once(',') else {
        return Err("无效的 data URL 格式".into());
    };
    let decoded = decode_base64_flex(b64_part)?;
    save_avatar_bytes(state, &decoded, header_part)
}

fn extract_multipart_file(content_type: &str, body: &[u8]) -> Result<(Vec<u8>, String), String> {
    let boundary = content_type
        .split(';')
        .map(str::trim)
        .find_map(|part| {
            let (k, v) = part.split_once('=')?;
            k.trim()
                .eq_ignore_ascii_case("boundary")
                .then(|| v.trim().trim_matches('"').to_owned())
        })
        .filter(|b| !b.is_empty())
        .ok_or_else(|| "multipart/form-data 缺少 boundary".to_owned())?;

    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();

    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&body[pos..], delim_bytes) {
        let mut part_start = pos + rel + delim_bytes.len();
        if body[part_start..].starts_with(b"--") {
            break;
        }
        if body[part_start..].starts_with(b"\r\n") {
            part_start += 2;
        } else if body[part_start..].starts_with(b"\n") {
            part_start += 1;
        }

        let next_delim_rel = find_subslice(&body[part_start..], delim_bytes)
            .ok_or_else(|| "multipart 报文不完整".to_owned())?;
        let mut part_end = part_start + next_delim_rel;
        if part_end >= 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end >= 1 && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }

        let part = &body[part_start..part_end];
        let header_split = find_subslice(part, b"\r\n\r\n")
            .map(|idx| (idx, 4))
            .or_else(|| find_subslice(part, b"\n\n").map(|idx| (idx, 2)));
        if let Some((h_end, sep_len)) = header_split {
            let headers_text = String::from_utf8_lossy(&part[..h_end]).to_string();
            let payload = &part[h_end + sep_len..];
            let lower = headers_text.to_ascii_lowercase();
            if lower.contains("filename=")
                || lower.contains("name=\"file\"")
                || lower.contains("name=\"avatar\"")
                || lower.contains("content-type: image/")
            {
                return Ok((payload.to_vec(), headers_text));
            }
        }
        pos = part_start + next_delim_rel;
    }
    Err("未在 multipart 请求中找到头像文件字段".into())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn profile_response_json(cfg: &HexgateConfig, fallback_user: &str) -> Value {
    let admin_user = if !cfg.server.admin_username.trim().is_empty() {
        cfg.server.admin_username.trim().to_owned()
    } else if let Some(ref a) = cfg.admin
        && !a.user.trim().is_empty()
    {
        a.user.trim().to_owned()
    } else {
        fallback_user.to_owned()
    };
    let display_name = if !cfg.profile.nickname.trim().is_empty() {
        cfg.profile.nickname.trim().to_owned()
    } else {
        admin_user.clone()
    };
    let avatar_url = if !cfg.profile.avatar_url.trim().is_empty() {
        cfg.profile.avatar_url.trim().to_owned()
    } else {
        "/avater.jpg".to_owned()
    };
    let theme = sanitize_theme(&cfg.profile.theme);

    json!({
        "data": {
            "display_name": display_name,
            "nickname": display_name,
            "email": cfg.profile.email.trim(),
            "avatar_url": avatar_url,
            "bio": cfg.profile.bio.trim(),
            "theme": theme,
            "ui_theme": "default",
        },
        "default_avatar_url": "/avater.jpg",
        "admin": {
            "user": admin_user,
            "password": "",
        },
        "username": admin_user,
        "role": "admin",
    })
}

async fn get_profile(AdminAuth(claims): AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let prefs: Vec<_> = state
        .store
        .list_user_preferences(&claims.sub)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|row| !is_reserved_pref_key(&row.pref_key))
        .collect();
    let mut body = profile_response_json(&cfg, &claims.sub);
    if let Some(obj) = body.as_object_mut() {
        obj.insert("preferences".into(), json!(prefs));
    }
    api_ok(body)
}

#[derive(Deserialize, Default)]
struct ProfilePatchData {
    #[serde(default, alias = "nickname")]
    display_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    bio: Option<String>,
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    ui_theme: Option<String>,
}

#[derive(Deserialize, Default)]
struct AdminPatchData {
    #[serde(default)]
    user: String,
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
struct PutProfileReq {
    #[serde(default)]
    data: Option<ProfilePatchData>,
    #[serde(default)]
    admin: Option<AdminPatchData>,
    // Legacy flat fields fallback
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    nickname: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    bio: Option<String>,
    #[serde(default)]
    theme: Option<String>,
}

async fn put_profile(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<PutProfileReq>,
) -> Response {
    if state.is_embedded_in_lux()
        && std::env::var("LUX_HEXGATE_ALLOW_STANDALONE_LOGIN").as_deref() != Ok("1")
    {
        return api_err(
            StatusCode::FORBIDDEN,
            "内嵌模式下管理员账户资料由 Lux 统一管理，请前往 Lux 账户设置修改",
        );
    }
    let mut cfg = state.config_snapshot();
    let patch = req.data.unwrap_or(ProfilePatchData {
        display_name: req.display_name.or(req.nickname),
        email: req.email,
        avatar_url: req.avatar_url,
        bio: req.bio,
        theme: req.theme,
        ui_theme: None,
    });

    if let Some(name) = patch.display_name {
        cfg.profile.nickname = limit_chars(&name, 64);
    }
    if let Some(email) = patch.email {
        let clean = limit_chars(&email, 254);
        if !is_valid_email(&clean) {
            return api_err(StatusCode::BAD_REQUEST, "邮箱格式不正确");
        }
        cfg.profile.email = clean;
    }
    if let Some(bio) = patch.bio {
        cfg.profile.bio = limit_chars(&bio, 512);
    }
    if let Some(theme) = patch.theme {
        cfg.profile.theme = sanitize_theme(&theme);
    }
    if patch.ui_theme.is_some() {
        cfg.profile.ui_theme = "default".to_owned();
    }
    if let Some(avatar_raw) = patch.avatar_url {
        let trimmed = avatar_raw.trim();
        if trimmed.starts_with("data:image/") {
            match save_avatar_from_data_url(&state, trimmed) {
                Ok((url, _)) => cfg.profile.avatar_url = url,
                Err(e) => {
                    state.emit_system_log(
                        "warn",
                        "system",
                        format!("保存管理员头像文件失败: {e}"),
                        None,
                    );
                    return api_err(StatusCode::BAD_REQUEST, format!("头像保存失败: {e}"));
                }
            }
        } else {
            cfg.profile.avatar_url = limit_chars(trimmed, 2048);
        }
    }

    if let Some(admin_patch) = req.admin {
        let next_user = limit_chars(&admin_patch.user, 64);
        if !next_user.is_empty() {
            cfg.server.admin_username = next_user.clone();
            cfg.admin.get_or_insert_with(AdminConfig::default).user = next_user;
        }
        let raw_pw = admin_patch.password.trim();
        if !raw_pw.is_empty() && raw_pw != MASKED_SECRET_SENTINEL {
            if raw_pw.len() > 128 {
                return api_err(StatusCode::BAD_REQUEST, "密码长度不能超过 128 位");
            }
            let hashed = match hash_password(raw_pw) {
                Ok(h) => h,
                Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
            };
            cfg.server.admin_password = hashed.clone();
            let admin = cfg.admin.get_or_insert_with(|| AdminConfig {
                user: cfg.server.admin_username.clone(),
                ..Default::default()
            });
            admin.user = cfg.server.admin_username.clone();
            admin.password = hashed;
        }
    }

    if let Err(e) = state.persist_config(None, cfg.clone()) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    state.emit_system_log("success", "system", "管理员个人信息已更新并保存", None);
    let mut resp = profile_response_json(&cfg, &claims.sub);
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("updated".into(), json!(true));
        obj.insert("message".into(), json!("个人信息已保存"));
    }
    api_ok(resp)
}

#[derive(Deserialize)]
struct AvatarBase64Req {
    #[serde(default, alias = "data_url", alias = "avatar_url")]
    avatar: String,
    #[serde(default)]
    base64: String,
    #[serde(default)]
    content_type: String,
    #[serde(default)]
    filename: String,
}

async fn upload_profile_avatar(
    _auth: AdminAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if state.is_embedded_in_lux()
        && std::env::var("LUX_HEXGATE_ALLOW_STANDALONE_LOGIN").as_deref() != Ok("1")
    {
        return api_err(
            StatusCode::FORBIDDEN,
            "内嵌模式下管理员头像由 Lux 统一管理，请前往 Lux 账户设置修改",
        );
    }
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let ct_lower = ct.to_ascii_lowercase();

    let saved = if ct_lower.starts_with("multipart/form-data") {
        match extract_multipart_file(&ct, &body) {
            Ok((file_bytes, part_headers)) => save_avatar_bytes(&state, &file_bytes, &part_headers),
            Err(e) => Err(e),
        }
    } else if ct_lower.starts_with("image/") {
        save_avatar_bytes(&state, &body, &ct_lower)
    } else {
        match serde_json::from_slice::<AvatarBase64Req>(&body) {
            Ok(req) => {
                if req.avatar.trim().starts_with("data:image/") {
                    save_avatar_from_data_url(&state, &req.avatar)
                } else if !req.base64.trim().is_empty() {
                    let hint = format!("{} {}", req.content_type, req.filename);
                    decode_base64_flex(&req.base64)
                        .and_then(|bytes| save_avatar_bytes(&state, &bytes, &hint))
                } else if !req.avatar.trim().is_empty() {
                    let hint = format!("{} {}", req.content_type, req.filename);
                    decode_base64_flex(&req.avatar)
                        .and_then(|bytes| save_avatar_bytes(&state, &bytes, &hint))
                } else {
                    Err("请提供 multipart 头像文件或 base64/data_url 图片数据".into())
                }
            }
            Err(_) => {
                let text = String::from_utf8_lossy(&body);
                if text.trim().starts_with("data:image/") {
                    save_avatar_from_data_url(&state, text.trim())
                } else {
                    Err("不支持的头像上传格式，请使用 multipart/form-data 或 JSON base64".into())
                }
            }
        }
    };

    let (avatar_url, filename) = match saved {
        Ok(pair) => pair,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e),
    };

    let mut cfg = state.config_snapshot();
    cfg.profile.avatar_url = avatar_url.clone();
    if let Err(e) = state.persist_config(None, cfg) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    state.emit_system_log(
        "success",
        "system",
        format!("管理员头像已更新：{avatar_url}"),
        None,
    );
    api_ok(json!({
        "avatar_url": avatar_url,
        "url": avatar_url,
        "filename": filename,
        "message": "头像已上传",
    }))
}

#[derive(Deserialize)]
struct UpdatePasswordReq {
    #[serde(default, alias = "old_password")]
    current_password: Option<String>,
    #[serde(default, alias = "password")]
    new_password: String,
    #[serde(default, alias = "user")]
    username: Option<String>,
}

async fn update_profile_password(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<UpdatePasswordReq>,
) -> Response {
    if state.is_embedded_in_lux()
        && std::env::var("LUX_HEXGATE_ALLOW_STANDALONE_LOGIN").as_deref() != Ok("1")
    {
        return api_err(
            StatusCode::FORBIDDEN,
            "内嵌模式下管理员密码由 Lux 统一管理，请前往 Lux 账户设置修改",
        );
    }
    // P1-41: Strictly require non-empty verified `current_password` before changing admin password.
    let current_pw = req.current_password.as_deref().unwrap_or("");
    if current_pw.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "请提供当前密码");
    }

    let mut cfg = state.config_snapshot();
    let stored_main = cfg.server.admin_password.clone();
    let stored_admin = cfg
        .admin
        .as_ref()
        .map(|a| a.password.clone())
        .unwrap_or_default();
    let matched = verify_password(current_pw, &stored_main)
        || (!stored_admin.is_empty() && verify_password(current_pw, &stored_admin));
    if !matched {
        return api_err(StatusCode::UNAUTHORIZED, "当前密码不正确");
    }

    let next_pw = req.new_password.trim();
    if next_pw.len() < 4 || next_pw.len() > 128 {
        return api_err(StatusCode::BAD_REQUEST, "新密码长度需在 4–128 位之间");
    }
    let hashed = match hash_password(next_pw) {
        Ok(h) => h,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };

    if let Some(ref u) = req.username {
        let clean = limit_chars(u, 64);
        if !clean.is_empty() {
            cfg.server.admin_username = clean;
        }
    }
    let effective_user = if !cfg.server.admin_username.trim().is_empty() {
        cfg.server.admin_username.clone()
    } else {
        claims.sub.clone()
    };
    cfg.server.admin_username = effective_user.clone();
    cfg.server.admin_password = hashed.clone();
    let admin = cfg.admin.get_or_insert_with(AdminConfig::default);
    admin.user = effective_user.clone();
    admin.password = hashed;

    if let Err(e) = state.persist_config(None, cfg) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    state.emit_system_log(
        "success",
        "system",
        format!("管理员「{effective_user}」已修改登录密码"),
        Some(json!({ "action": "profile.password_updated", "username": effective_user })),
    );
    api_ok(json!({
        "updated": true,
        "username": effective_user,
        "message": "密码已更新",
    }))
}

// =============================================================================
// User Preferences (Full & Scoped Key Compatibility)
// =============================================================================

#[derive(Deserialize, Default)]
struct PrefScopeQuery {
    #[serde(default)]
    scope: String,
}

fn is_valid_pref_key(key: &str) -> bool {
    let k = key.trim();
    !k.is_empty()
        && k.len() <= 64
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_reserved_pref_scope(scope: &str) -> bool {
    let low = scope.trim().to_ascii_lowercase();
    low.starts_with("__")
        || matches!(
            low.as_str(),
            "system"
                | "internal"
                | "secrets"
                | "tokens"
                | "scheduler"
                | "pt_extension"
                | "pt_cookie_sync"
                | "pt_manual_login"
                | "sub_smart_memory"
                | "plugin_ui_config"
        )
}

fn is_reserved_pref_key(key: &str) -> bool {
    let low = key.trim().to_ascii_lowercase();
    low.starts_with("__")
        || matches!(
            low.as_str(),
            "shortcut_token"
                | "jwt_secret"
                | "strm_sign_secret"
                | "webhook_api_key"
                | "cookie_sync_token"
                | "pt_extension_token"
                | "extension_token"
                | "admin_password"
                | "api_key"
                | "node_token"
                | "callback_secret"
                | "apply_secret"
        )
}

fn resolve_pref_scope(claims_user: &str, requested_scope: &str) -> Result<String, Response> {
    let owner = if !claims_user.trim().is_empty() {
        claims_user.trim().to_owned()
    } else {
        "admin".to_owned()
    };
    let req = requested_scope.trim();
    if req.is_empty() {
        if is_reserved_pref_scope(&owner) {
            return Err(api_err(
                StatusCode::FORBIDDEN,
                "禁止通过用户偏好接口访问系统内部作用域",
            ));
        }
        return Ok(owner);
    }
    if is_reserved_pref_scope(req) {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "禁止通过用户偏好接口访问系统内部作用域",
        ));
    }
    if req.len() > 64 || req.contains(['/', '\\', '\0']) {
        return Err(api_err(StatusCode::BAD_REQUEST, "偏好作用域格式无效"));
    }
    if !req.eq_ignore_ascii_case(&owner) {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "禁止跨作用域访问其他用户或系统偏好",
        ));
    }
    Ok(owner)
}

async fn list_user_preferences(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<PrefScopeQuery>,
) -> Response {
    let scope = match resolve_pref_scope(&claims.sub, &q.scope) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    match state.store.list_user_preferences(&scope).await {
        Ok(rows) => {
            let visible_rows: Vec<_> = rows
                .into_iter()
                .filter(|row| !is_reserved_pref_key(&row.pref_key))
                .collect();
            let mut data_map = serde_json::Map::new();
            for row in &visible_rows {
                if let Ok(parsed) = serde_json::from_str::<Value>(&row.value_json) {
                    data_map.insert(row.pref_key.clone(), parsed);
                }
            }
            api_ok(json!({
                "scope": scope,
                "data": Value::Object(data_map),
                "items": visible_rows,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn put_user_preferences_bulk(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<PrefScopeQuery>,
    Json(raw): Json<Value>,
) -> Response {
    let body_scope = raw.get("scope").and_then(Value::as_str).unwrap_or(&q.scope);
    let scope = match resolve_pref_scope(&claims.sub, body_scope) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    // Support { key, value, scope? } single-key update
    if let Some(key) = raw
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if is_reserved_pref_key(key) {
            return api_err(
                StatusCode::FORBIDDEN,
                "禁止通过用户偏好接口读写系统内部敏感键",
            );
        }
        if !is_valid_pref_key(key) {
            return api_err(StatusCode::BAD_REQUEST, "偏好键名格式无效");
        }
        let val = raw.get("value").cloned().unwrap_or(Value::Null);
        let serialized = val.to_string();
        if serialized.len() > MAX_PREF_VALUE_BYTES {
            return api_err(StatusCode::BAD_REQUEST, "偏好数据超过大小上限（64KB）");
        }
        if let Err(e) = state
            .store
            .put_user_preference(&scope, key, &serialized)
            .await
        {
            return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        state.emit_topic_event("preferences", json!({ "key": key, "scope": scope }));
        return api_ok(json!({
            "saved": true,
            "scope": scope,
            "key": key,
            "pref_key": key,
            "exists": true,
            "value": val,
        }));
    }

    // Support { data: { k: v } } or { preferences: { k: v } } or flat map { k: v }
    let map = raw
        .get("data")
        .or_else(|| raw.get("preferences"))
        .and_then(Value::as_object)
        .or_else(|| raw.as_object());
    let Some(map) = map else {
        return api_err(StatusCode::BAD_REQUEST, "偏好请求必须为 JSON 对象");
    };

    // Validate all keys and payload sizes before persisting any row.
    let mut pending = Vec::with_capacity(map.len());
    for (k, v) in map {
        if k == "scope" {
            continue;
        }
        if is_reserved_pref_key(k) {
            return api_err(
                StatusCode::FORBIDDEN,
                format!("禁止通过用户偏好接口读写系统内部敏感键: {k}"),
            );
        }
        if !is_valid_pref_key(k) {
            return api_err(StatusCode::BAD_REQUEST, format!("偏好键名格式无效: {k}"));
        }
        let serialized = v.to_string();
        if serialized.len() > MAX_PREF_VALUE_BYTES {
            return api_err(StatusCode::BAD_REQUEST, "偏好数据超过大小上限（64KB）");
        }
        pending.push((k.clone(), serialized));
    }

    let mut saved_keys = Vec::with_capacity(pending.len());
    for (k, serialized) in pending {
        if let Err(e) = state
            .store
            .put_user_preference(&scope, &k, &serialized)
            .await
        {
            return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        saved_keys.push(k);
    }
    state.emit_topic_event("preferences", json!({ "keys": saved_keys, "scope": scope }));
    api_ok(json!({
        "saved": true,
        "scope": scope,
        "keys": saved_keys,
    }))
}

async fn get_user_preference(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(q): Query<PrefScopeQuery>,
) -> Response {
    let key = key.trim().to_owned();
    if is_reserved_pref_key(&key) {
        return api_err(
            StatusCode::FORBIDDEN,
            "禁止通过用户偏好接口读取系统内部敏感键",
        );
    }
    if !is_valid_pref_key(&key) {
        return api_err(StatusCode::BAD_REQUEST, "偏好键名格式无效");
    }
    let scope = match resolve_pref_scope(&claims.sub, &q.scope) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    match state.store.get_user_preference(&scope, &key).await {
        Ok(Some(row)) => {
            let decoded: Value = serde_json::from_str(&row.value_json)
                .unwrap_or_else(|_| Value::String(row.value_json.clone()));
            api_ok(json!({
                "key": row.pref_key,
                "pref_key": row.pref_key,
                "user_key": row.user_key,
                "exists": true,
                "value": decoded,
                "value_json": row.value_json,
                "updated_at": row.updated_at,
            }))
        }
        Ok(None) => api_ok(json!({
            "key": key,
            "pref_key": key,
            "exists": false,
            "value": Value::Null,
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn put_user_preference(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(q): Query<PrefScopeQuery>,
    Json(raw): Json<Value>,
) -> Response {
    let key = key.trim().to_owned();
    if is_reserved_pref_key(&key) {
        return api_err(
            StatusCode::FORBIDDEN,
            "禁止通过用户偏好接口修改系统内部敏感键",
        );
    }
    if !is_valid_pref_key(&key) {
        return api_err(StatusCode::BAD_REQUEST, "偏好键名格式无效");
    }
    let scope = match resolve_pref_scope(&claims.sub, &q.scope) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let effective_value = match raw {
        Value::Object(ref obj) if obj.contains_key("value") && obj.len() <= 2 => {
            obj.get("value").cloned().unwrap_or(Value::Null)
        }
        other => other,
    };
    let serialized = effective_value.to_string();
    if serialized.len() > MAX_PREF_VALUE_BYTES {
        return api_err(StatusCode::BAD_REQUEST, "偏好数据超过大小上限（64KB）");
    }
    match state
        .store
        .put_user_preference(&scope, &key, &serialized)
        .await
    {
        Ok(()) => {
            state.emit_topic_event("preferences", json!({ "key": key, "scope": scope }));
            api_ok(json!({
                "saved": true,
                "key": key,
                "pref_key": key,
                "exists": true,
                "value": effective_value,
                "updated_at": Utc::now().to_rfc3339(),
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_user_preference(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(q): Query<PrefScopeQuery>,
) -> Response {
    let key = key.trim().to_owned();
    if is_reserved_pref_key(&key) {
        return api_err(
            StatusCode::FORBIDDEN,
            "禁止通过用户偏好接口删除系统内部敏感键",
        );
    }
    if !is_valid_pref_key(&key) {
        return api_err(StatusCode::BAD_REQUEST, "偏好键名格式无效");
    }
    let scope = match resolve_pref_scope(&claims.sub, &q.scope) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    match state.store.delete_user_preference(&scope, &key).await {
        Ok(n) => {
            state.emit_topic_event(
                "preferences",
                json!({ "key": key, "scope": scope, "deleted": true }),
            );
            api_ok(json!({ "deleted": n, "message": "已删除" }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// SSE Event Stream (P0-08 Graceful Shutdown + Go Flat Topic Filter + ms TS)
// =============================================================================

#[derive(Deserialize, Default)]
struct SseQuery {
    #[serde(default)]
    topics: String,
}

async fn sse_events(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<SseQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let topic_filter: HashSet<String> = q
        .topics
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let rx = state.events.subscribe();
    let shutdown_rx = state.shutdown_rx();

    let stream = futures_util::stream::unfold(
        (rx, shutdown_rx, topic_filter, false),
        |(mut rx, mut shutdown_rx, filter, sent_ready)| async move {
            if *shutdown_rx.borrow() {
                return None;
            }
            if !sent_ready {
                let ready = json!({ "ts": Utc::now().timestamp_millis() }).to_string();
                let ev = Event::default().event("ready").data(ready);
                return Some((Ok(ev), (rx, shutdown_rx, filter, true)));
            }
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return None;
                        }
                    }
                    recv = rx.recv() => {
                        match recv {
                            Ok(ev) => {
                                let norm = ev.topic.trim().to_ascii_lowercase();
                                if !filter.is_empty() && !filter.contains(&norm) {
                                    continue;
                                }
                                let payload = json!({
                                    "topic": norm,
                                    "topics": [norm],
                                    "detail": ev.payload,
                                    "ts": ev.timestamp.timestamp_millis(),
                                })
                                .to_string();
                                let sse_ev = Event::default().event("change").data(payload);
                                return Some((Ok(sse_ev), (rx, shutdown_rx, filter, true)));
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                }
            }
        },
    );

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(25))
            .text("heartbeat"),
    )
}

// =============================================================================
// Dashboard Overview (System Stats, Emby Stats, Heatmap, Calendar, Activities)
// =============================================================================

#[derive(Debug, Clone, Default)]
struct CachedEmbyStats {
    key: String,
    available: bool,
    movies: i64,
    series: i64,
    users: i64,
    expires_at: Option<Instant>,
}

static EMBY_STATS_CACHE: OnceLock<Mutex<CachedEmbyStats>> = OnceLock::new();

async fn fetch_emby_stats_cached(
    state: &AppState,
    emby_url: &str,
    api_key: &str,
) -> (bool, i64, i64, i64) {
    let base = emby_url.trim().trim_end_matches('/');
    let key = api_key.trim();
    if base.is_empty() || key.is_empty() {
        return (false, 0, 0, 0);
    }
    let cache_key = format!("{base}\0{key}");
    let cache = EMBY_STATS_CACHE.get_or_init(|| Mutex::new(CachedEmbyStats::default()));
    if let Ok(g) = cache.lock()
        && g.key == cache_key
        && g.expires_at.is_some_and(|exp| Instant::now() < exp)
    {
        return (g.available, g.movies, g.series, g.users);
    }

    // P1-35: Authenticate via `X-Emby-Token` header (never query string) and fall back from
    // `/emby/...` to prefixless paths on 404 (Jellyfin 10.9+ compatibility).
    let mut root = base.to_owned();
    while root.to_ascii_lowercase().ends_with("/emby") {
        let new_len = root.len().saturating_sub(5);
        root.truncate(new_len);
        root = root.trim_end_matches('/').to_owned();
    }
    let http = &state.proxy_http;

    let fetch_with_fallback = |path: &'static str| {
        let root_url = root.clone();
        let token = key.to_owned();
        async move {
            let primary = format!("{root_url}/emby{path}");
            let mut resp = http
                .get(&primary)
                .header("X-Emby-Token", &token)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .ok()?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                let fallback = format!("{root_url}{path}");
                resp = http
                    .get(&fallback)
                    .header("X-Emby-Token", &token)
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await
                    .ok()?;
            }
            if !resp.status().is_success() {
                return None;
            }
            resp.json::<Value>().await.ok()
        }
    };

    let (counts_opt, users_opt) = tokio::join!(
        fetch_with_fallback("/Items/Counts"),
        fetch_with_fallback("/Users"),
    );

    let mut available = false;
    let mut movies = 0i64;
    let mut series = 0i64;
    let mut users = 0i64;
    let mut counts_ok = false;
    let mut users_ok = false;

    if let Some(v) = counts_opt {
        movies = v.get("MovieCount").and_then(Value::as_i64).unwrap_or(0);
        series = v.get("SeriesCount").and_then(Value::as_i64).unwrap_or(0);
        available = true;
        counts_ok = true;
    }
    if let Some(arr) = users_opt.and_then(|v| v.as_array().cloned()) {
        users = arr.len() as i64;
        available = true;
        users_ok = true;
    }

    let ttl = if counts_ok && users_ok {
        EMBY_STATS_CACHE_TTL
    } else {
        EMBY_STATS_FAILURE_TTL
    };
    if let Ok(mut g) = cache.lock() {
        *g = CachedEmbyStats {
            key: cache_key,
            available,
            movies,
            series,
            users,
            expires_at: Some(Instant::now() + ttl),
        };
    }
    (available, movies, series, users)
}

fn collect_disk_path_options(cfg: &HexgateConfig) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |kind: &str, label: String, path: &str| {
        let p = path.trim();
        if p.is_empty() || p.contains("请填写") {
            return;
        }
        if seen.insert(p.to_owned()) {
            out.push(json!({ "kind": kind, "label": label, "path": p }));
        }
    };
    for (i, t) in cfg.strm.tasks.iter().enumerate() {
        let label = if t.name.trim().is_empty() {
            format!("STRM 任务 #{}", i + 1)
        } else {
            t.name.clone()
        };
        push("strm", label, &t.output_dir);
    }
    for (i, t) in cfg.upload.tasks.iter().enumerate() {
        let label = if t.name.trim().is_empty() {
            format!("文件监控 #{}", i + 1)
        } else {
            t.name.clone()
        };
        push("upload", label, &t.local_dir);
    }
    out
}

fn sample_disk_usage(path: &str) -> (u64, u64, u64, f64, String) {
    let target = if path.trim().is_empty() {
        "/"
    } else {
        path.trim()
    };
    let output = std::process::Command::new("df")
        .args(["-kP", target])
        .output()
        .ok();
    if let Some(out) = output
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(line) = stdout.lines().nth(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 6 {
                let total = cols[1].parse::<u64>().unwrap_or(0).saturating_mul(1024);
                let used = cols[2].parse::<u64>().unwrap_or(0).saturating_mul(1024);
                let free = cols[3].parse::<u64>().unwrap_or(0).saturating_mul(1024);
                let pct = if total > 0 {
                    (used as f64 / total as f64) * 100.0
                } else {
                    0.0
                };
                let mount = cols[5..].join(" ");
                return (total, used, free, pct, mount);
            }
        }
    }
    (0, 0, 0, 0.0, target.to_owned())
}

fn sample_memory_bytes() -> (u64, u64, u64, f64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = std::fs::read_to_string("/proc/meminfo") {
            let mut total = 0u64;
            let mut avail = 0u64;
            for line in raw.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    total = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0)
                        * 1024;
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0)
                        * 1024;
                }
            }
            if total > 0 {
                let used = total.saturating_sub(avail);
                let pct = (used as f64 / total as f64) * 100.0;
                return (total, used, avail, pct);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let total = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0);
        if total > 0 {
            let mut avail = 0u64;
            if let Ok(out) = std::process::Command::new("vm_stat").output()
                && out.status.success()
            {
                let text = String::from_utf8_lossy(&out.stdout);
                let page_size = text
                    .lines()
                    .next()
                    .and_then(|l| l.split("page size of ").nth(1))
                    .and_then(|r| r.split_whitespace().next())
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or(4096);
                let mut free_pages = 0u64;
                let mut inactive_pages = 0u64;
                for line in text.lines() {
                    let val = || {
                        line.split(':')
                            .nth(1)
                            .map(|s| s.trim().trim_end_matches('.'))
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0)
                    };
                    if line.starts_with("Pages free:") {
                        free_pages = val();
                    } else if line.starts_with("Pages inactive:") {
                        inactive_pages = val();
                    }
                }
                avail = (free_pages + inactive_pages).saturating_mul(page_size);
            }
            let used = total.saturating_sub(avail);
            let pct = (used as f64 / total as f64) * 100.0;
            return (total, used, avail, pct);
        }
    }
    (0, 0, 0, 0.0)
}

fn sample_network_io_cached() -> (u64, u64, Vec<Value>) {
    let cache = NET_IO_CACHE.get_or_init(|| Mutex::new(None));
    let now = Instant::now();
    if let Ok(guard) = cache.lock()
        && let Some((ts, sent, recv, ref ifaces)) = *guard
        && now.saturating_duration_since(ts) < NET_IO_CACHE_TTL
    {
        return (sent, recv, ifaces.clone());
    }

    let (sent, recv, ifaces) = sample_network_io_fresh();
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((now, sent, recv, ifaces.clone()));
    }
    (sent, recv, ifaces)
}

fn sample_network_io_fresh() -> (u64, u64, Vec<Value>) {
    let mut total_sent = 0u64;
    let mut total_recv = 0u64;
    let mut interfaces = Vec::new();

    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = std::fs::read_to_string("/proc/net/dev") {
            for line in raw.lines().skip(2) {
                let Some((iface, rest)) = line.split_once(':') else {
                    continue;
                };
                let name = iface.trim();
                if name.is_empty() || name == "lo" {
                    continue;
                }
                let cols: Vec<&str> = rest.split_whitespace().collect();
                if cols.len() >= 9 {
                    let rx = cols[0].parse::<u64>().unwrap_or(0);
                    let tx = cols[8].parse::<u64>().unwrap_or(0);
                    total_recv = total_recv.saturating_add(rx);
                    total_sent = total_sent.saturating_add(tx);
                    interfaces.push(json!({
                        "name": name,
                        "bytes_sent": tx,
                        "bytes_recv": rx,
                    }));
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("/usr/sbin/netstat")
            .args(["-ibn"])
            .output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut seen = HashSet::new();
            for line in text.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 10 {
                    continue;
                }
                let name = cols[0];
                if name.starts_with("lo") || !cols[2].starts_with("<Link#") {
                    continue;
                }
                let rx = cols[cols.len() - 5].parse::<u64>().unwrap_or(0);
                let tx = cols[cols.len() - 2].parse::<u64>().unwrap_or(0);
                if seen.insert(name.to_owned()) {
                    total_recv = total_recv.saturating_add(rx);
                    total_sent = total_sent.saturating_add(tx);
                    interfaces.push(json!({
                        "name": name,
                        "bytes_sent": tx,
                        "bytes_recv": rx,
                    }));
                }
            }
        }
    }

    (total_sent, total_recv, interfaces)
}

struct SystemStatsBundle {
    json: Value,
    mem_used_percent: f64,
    disk_used_percent: f64,
    disk_mount_point: String,
}

fn collect_system_stats(
    state: &AppState,
    cfg: &HexgateConfig,
    requested_disk_path: &str,
) -> SystemStatsBundle {
    let tele = state.telemetry.sample();
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let (mem_total, mem_used, mem_avail, mem_pct) = if tele.memory_total_mb > 0 {
        let total_b = tele.memory_total_mb.saturating_mul(1024 * 1024);
        let used_b = tele
            .memory_used_mb
            .min(tele.memory_total_mb)
            .saturating_mul(1024 * 1024);
        let avail_b = total_b.saturating_sub(used_b);
        let pct = ((used_b as f64 / total_b as f64) * 100.0 * 100.0).round() / 100.0;
        (total_b, used_b, avail_b, pct)
    } else {
        sample_memory_bytes()
    };

    let default_disk = cfg
        .strm
        .tasks
        .iter()
        .find(|t| t.enabled && !t.output_dir.trim().is_empty())
        .map(|t| t.output_dir.as_str())
        .unwrap_or("/");
    let disk_target = if !requested_disk_path.trim().is_empty() {
        requested_disk_path.trim()
    } else {
        default_disk
    };
    let (disk_total, disk_used, disk_free, disk_pct, mount_point) = sample_disk_usage(disk_target);
    let (bytes_sent, bytes_recv, interfaces) = sample_network_io_cached();

    let stats_json = json!({
        "cpu": {
            "usage": tele.cpu_percent,
            "cores": cores,
        },
        "mem": {
            "total": mem_total,
            "used": mem_used,
            "used_percent": mem_pct,
            "available": mem_avail,
            "used_mb": tele.memory_used_mb,
            "total_mb": tele.memory_total_mb,
        },
        "disk": {
            "total": disk_total,
            "used": disk_used,
            "used_percent": disk_pct,
            "free": disk_free,
            "mount_point": mount_point,
            "paths": collect_disk_path_options(cfg),
        },
        "network": {
            "bytes_sent": bytes_sent,
            "bytes_recv": bytes_recv,
            "rx_bytes_per_sec": tele.net_rx_bytes_per_sec,
            "tx_bytes_per_sec": tele.net_tx_bytes_per_sec,
            "net_rx_bytes_per_sec": tele.net_rx_bytes_per_sec,
            "net_tx_bytes_per_sec": tele.net_tx_bytes_per_sec,
            "interfaces": interfaces,
        },
        "goroutines_or_tasks": tele.goroutines_or_tasks,
        "uptime_secs": tele.uptime_secs,
        "telemetry": tele,
    });

    SystemStatsBundle {
        json: stats_json,
        mem_used_percent: mem_pct,
        disk_used_percent: disk_pct,
        disk_mount_point: mount_point,
    }
}

fn is_native_playback_proxy_enabled(cfg: &HexgateConfig) -> bool {
    if let Ok(env_val) = std::env::var("HEXGATE_PLAYBACK_ADDR") {
        let low = env_val.trim().to_ascii_lowercase();
        return !low.is_empty() && !matches!(low.as_str(), "off" | "none" | "disabled" | "false");
    }
    if cfg.system.playback_port > 0 {
        return true;
    }
    let low = cfg.server.playback_listen_addr.trim().to_ascii_lowercase();
    !matches!(low.as_str(), "off" | "none" | "disabled" | "false")
}

async fn collect_dashboard_warnings(
    state: &AppState,
    cfg: &HexgateConfig,
    emby_configured: bool,
    emby_avail: bool,
    mem_used_percent: f64,
    disk_used_percent: f64,
    disk_mount_point: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let main_enabled = cfg
        .cookies
        .main_cookies
        .iter()
        .filter(|c| c.enabled && !c.cookie.trim().is_empty())
        .count();
    let active_drivers = state.drivers.list().len();

    let embedded = state.is_embedded_in_lux();
    if main_enabled == 0 && active_drivers == 0 {
        warnings.push("还没有可用的 115 Cookie 账号或 WebDAV/OpenList 存储".to_owned());
    }
    if !embedded && (cfg.system.host.trim().is_empty() || cfg.system.host.contains("请填写")) {
        warnings.push("本机 IP 或域名未填写".to_owned());
    }
    if !cfg
        .strm
        .tasks
        .iter()
        .any(|t| t.enabled && !t.path.trim().is_empty())
    {
        warnings.push("还没有可用的 STRM 任务".to_owned());
    }

    // Disabled 115 accounts (both config-disabled and runtime-disabled)
    let mut seen_disabled = HashSet::new();
    for (idx, acct) in cfg.cookies.main_cookies.iter().enumerate() {
        if !acct.enabled && !acct.cookie.trim().is_empty() {
            let name = if acct.name.trim().is_empty() {
                format!("主账号 #{}", idx + 1)
            } else {
                acct.name.trim().to_owned()
            };
            if seen_disabled.insert(name.to_ascii_lowercase()) {
                warnings.push(format!("115 账号「{name}」已停用"));
            }
        }
    }
    for (idx, acct) in cfg.cookies.guest_cookies.iter().enumerate() {
        if !acct.enabled && !acct.cookie.trim().is_empty() {
            let name = if acct.name.trim().is_empty() {
                format!("游客账号 #{}", idx + 1)
            } else {
                acct.name.trim().to_owned()
            };
            if seen_disabled.insert(name.to_ascii_lowercase()) {
                warnings.push(format!("115 访客账号「{name}」已停用"));
            }
        }
    }
    let pool_debug = state.pool115.debug_snapshot();
    if let Some(accounts) = pool_debug.get("accounts").and_then(Value::as_array) {
        for acct in accounts {
            let rt_disabled = acct
                .get("runtime_disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let perm_disabled = acct
                .get("permanently_disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if rt_disabled || perm_disabled {
                let name = acct
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("未命名")
                    .trim();
                let reason = acct
                    .get("disabled_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if seen_disabled.insert(name.to_ascii_lowercase()) {
                    if reason.is_empty() {
                        warnings.push(format!("115 账号「{name}」已触发保护性停用"));
                    } else {
                        warnings.push(format!("115 账号「{name}」已触发保护性停用（{reason}）"));
                    }
                }
            }
        }
    }

    // Emby configuration / connectivity status (skipped in Lux embedded mode where in-process
    // bridges replace external Emby HTTP calls)
    if !embedded {
        let has_emby_url = !cfg.emby.url.trim().is_empty() && !cfg.emby.url.contains("请填写");
        let has_emby_key =
            !cfg.emby.api_key.trim().is_empty() && !cfg.emby.api_key.contains("请填写");
        if !emby_configured {
            if has_emby_url || has_emby_key {
                warnings.push("Emby 配置不完整（请同时填写服务器地址与 API Key）".to_owned());
            } else {
                warnings.push("尚未配置 Emby 服务器地址或 API Key".to_owned());
            }
        } else if !emby_avail {
            warnings.push("Emby 服务器当前连接异常，请检查服务器地址或 API Key".to_owned());
        }
    }

    // High pending deletions alert
    let pending_deletions: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pending_deletions WHERE status = 'pending'")
            .fetch_one(state.store.pool())
            .await
            .unwrap_or(0);
    if pending_deletions >= 20 {
        warnings.push(format!(
            "延迟回收站待清理文件较多（当前 {pending_deletions} 项），请及时核查"
        ));
    }

    // Memory / Disk utilization alerts
    if mem_used_percent >= 90.0 {
        warnings.push(format!("系统内存占用过高（当前 {mem_used_percent:.1}%）"));
    }
    if disk_used_percent >= 90.0 {
        warnings.push(format!(
            "磁盘空间不足（{disk_mount_point} 已使用 {disk_used_percent:.1}%）"
        ));
    }

    warnings
}

fn infer_driver_from_emby_source_cache(state: &AppState, item_id: &str) -> String {
    let iid = item_id.trim();
    if iid.is_empty() {
        return String::new();
    }
    let extract = |raw: &str| -> String {
        let s = raw.trim();
        if let Some(rest) = s.strip_prefix("pc:") {
            if let Some((storage, _)) = rest.split_once(':') {
                let st = storage.trim();
                if !st.is_empty() {
                    return st.to_owned();
                }
            }
            return "115".to_owned();
        }
        if let Some(rest) = s.strip_prefix("path:")
            && let Some((storage, _)) = rest.split_once(':')
        {
            let st = storage.trim();
            if !st.is_empty() {
                return st.to_owned();
            }
        }
        if s.starts_with("pickcode:") {
            return "115".to_owned();
        }
        String::new()
    };

    let primary_url = state.config.read().emby.url.clone();
    let scoped_primary = crate::emby_proxy::scoped_emby_item_key(&primary_url, iid);
    if let Some(entry) = state.emby_source_cache.get(&scoped_primary) {
        let drv = extract(&entry.value().0);
        if !drv.is_empty() {
            return drv;
        }
    }
    if let Some(entry) = state.emby_source_cache.get(iid) {
        let drv = extract(&entry.value().0);
        if !drv.is_empty() {
            return drv;
        }
    }
    for entry in state.emby_source_cache.iter() {
        if crate::emby_proxy::key_matches_emby_item_id(entry.key(), iid) {
            let drv = extract(&entry.value().0);
            if !drv.is_empty() {
                return drv;
            }
        }
    }
    String::new()
}

async fn resolve_session_location_fast(state: &AppState, ip: &str) -> String {
    let clean = ip.trim();
    if clean.is_empty() {
        return String::new();
    }
    match tokio::time::timeout(
        Duration::from_millis(150),
        state.services.iplocation.lookup_info(clean),
    )
    .await
    {
        Ok(Ok(info)) => {
            let formatted = info.formatted.trim();
            if !formatted.is_empty() && formatted != "未知位置" {
                formatted.to_owned()
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

async fn build_playback_heatmap(state: &AppState) -> Value {
    const WEEKS: i64 = 12;
    const TOTAL_DAYS: i64 = WEEKS * 7;

    let today: NaiveDate = Local::now().date_naive();
    let days_from_monday = today.weekday().num_days_from_monday() as i64;
    let current_week_start = today - ChronoDuration::days(days_from_monday);
    let start = current_week_start - ChronoDuration::days((WEEKS - 1) * 7);
    let end = current_week_start + ChronoDuration::days(6);

    let start_str = start.format("%Y-%m-%d").to_string();
    let end_str = end.format("%Y-%m-%d").to_string();

    let daily_map = state
        .store
        .list_playback_daily_stats_map(&start_str, &end_str)
        .await
        .unwrap_or_default();

    let mut points = Vec::with_capacity(TOTAL_DAYS as usize);
    let mut day_labels = Vec::with_capacity(TOTAL_DAYS as usize);
    let mut total = 0i64;
    let mut max_count = 0i64;

    for offset in 0..TOTAL_DAYS {
        let d = (start + ChronoDuration::days(offset))
            .format("%Y-%m-%d")
            .to_string();
        let cnt = daily_map.get(&d).copied().unwrap_or(0);
        total += cnt;
        if cnt > max_count {
            max_count = cnt;
        }
        day_labels.push(d.clone());
        points.push(json!({ "date": d, "count": cnt }));
    }

    let mut weeks = Vec::with_capacity(WEEKS as usize);
    for w in 0..(WEEKS as usize) {
        weeks.push(json!({
            "start_date": day_labels[w * 7],
            "end_date": day_labels[w * 7 + 6],
        }));
    }

    json!({
        "points": points,
        "weeks": weeks,
        "total": total,
        "max_count": max_count,
    })
}

fn build_scheduled_tasks_summary(cfg: &HexgateConfig, embedded_in_lux: bool) -> Vec<Value> {
    let mut tasks = Vec::new();
    let now_utc = Utc::now();

    let next_for_cron = |expr: &str| -> String {
        hexgate_core::cron::CronSchedule::parse(expr)
            .ok()
            .and_then(|s| s.next_after(now_utc))
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_default()
    };

    let emby_configured = !cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty();
    let sub_enabled = cfg.subscription.enabled && cfg.subscription.effective_scheduler_enabled();
    let has_pt = cfg
        .plugins
        .instances
        .iter()
        .any(|i| i.enabled && i.plugin_type.trim().eq_ignore_ascii_case("pt"));
    let delayed_enabled = cfg.emby.delayed_delete_enabled || cfg.emby.delete_remote_115_enabled;
    let hexpool_enabled = cfg.hexpool.enabled
        && !cfg.hexpool.pool_url.trim().is_empty()
        && !cfg.hexpool.node_token.trim().is_empty();

    // Built-in scheduled jobs matching `scheduler.rs`
    let mut builtins: Vec<(&str, &str, &str, String, bool)> = vec![
        (
            "db_cleanup",
            "每日数据库清理",
            "system",
            next_for_cron("0 4 * * *"),
            true,
        ),
        (
            "115_signin",
            "115 自动签到",
            "115",
            next_for_cron("5 8 * * *"),
            cfg.cookies.sign_in_enabled,
        ),
        (
            "guest_cleanup",
            "115 访客水位清理",
            "115",
            next_for_cron("0 4 * * *"),
            cfg.cookies.guest_cleanup_enabled
                || cfg
                    .cookies
                    .guest_cookies
                    .iter()
                    .any(|c| c.enabled && c.guest_cleanup_enabled),
        ),
    ];
    if !embedded_in_lux {
        builtins.push((
            "emby_shadow_sync",
            "Emby 影子库同步",
            "emby",
            next_for_cron("*/30 * * * *"),
            emby_configured,
        ));
    }
    builtins.extend([
        (
            "subscription_sweep",
            "追剧订阅巡检",
            "subscription",
            (now_utc
                + ChronoDuration::minutes(cfg.subscription.check_interval_minutes.max(1) as i64))
            .to_rfc3339(),
            sub_enabled,
        ),
        (
            "pt_keepalive",
            "PT 站点保活",
            "pt",
            next_for_cron("15 9 * * *"),
            has_pt,
        ),
        (
            "delayed_deletions",
            "延迟删片回收清理",
            "filemanager",
            next_for_cron("30 4 * * *"),
            delayed_enabled,
        ),
        (
            "hexpool_sync",
            "HexPool 共享索引同步",
            "hexpool",
            next_for_cron("0 */6 * * *"),
            hexpool_enabled,
        ),
    ]);

    for (id, name, kind, next_at, enabled) in builtins {
        tasks.push(json!({
            "id": id,
            "kind": kind,
            "name": name,
            "enabled": enabled,
            "running": false,
            "next_at": next_at,
        }));
    }

    for (idx, t) in cfg.strm.tasks.iter().enumerate() {
        if !t.enabled || !t.schedule || t.cron_expr.trim().is_empty() {
            continue;
        }
        tasks.push(json!({
            "id": format!("strm:{idx}"),
            "kind": "strm",
            "task_index": idx,
            "name": format!("STRM · {}", if t.name.is_empty() { format!("#{}", idx + 1) } else { t.name.clone() }),
            "cron_expr": t.cron_expr,
            "enabled": true,
            "next_at": next_for_cron(&t.cron_expr),
        }));
    }

    for (idx, t) in cfg.organizer.tasks.iter().enumerate() {
        if !t.enabled || !t.schedule || t.cron_expr.trim().is_empty() {
            continue;
        }
        tasks.push(json!({
            "id": format!("organizer:{idx}"),
            "kind": "organizer",
            "task_index": idx,
            "name": format!("整理 · {}", if t.name.is_empty() { format!("#{}", idx + 1) } else { t.name.clone() }),
            "cron_expr": t.cron_expr,
            "enabled": true,
            "next_at": next_for_cron(&t.cron_expr),
        }));
    }

    tasks
}

#[derive(Deserialize, Default)]
struct DashboardQuery {
    #[serde(default)]
    scope: String,
    #[serde(default)]
    disk_path: String,
}

async fn dashboard_system(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DashboardQuery>,
) -> Response {
    let cfg = state.config_snapshot();
    let stats = collect_system_stats(&state, &cfg, &q.disk_path);
    api_ok(json!({
        "system_stats": stats.json,
    }))
}

async fn get_system_status(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let drivers = state.drivers.list();
    let embedded = state.is_embedded_in_lux();
    let emby_configured = if embedded {
        true
    } else {
        !cfg.emby.url.trim().is_empty()
            && !cfg.emby.url.contains("请填写")
            && !cfg.emby.api_key.trim().is_empty()
            && !cfg.emby.api_key.contains("请填写")
    };
    let emby_avail = if embedded {
        true
    } else {
        fetch_emby_stats_cached(&state, &cfg.emby.url, &cfg.emby.api_key)
            .await
            .0
    };
    let stats = collect_system_stats(&state, &cfg, "");
    let warnings = collect_dashboard_warnings(
        &state,
        &cfg,
        emby_configured,
        emby_avail,
        stats.mem_used_percent,
        stats.disk_used_percent,
        &stats.disk_mount_point,
    )
    .await;
    let main_enabled = cfg
        .cookies
        .main_cookies
        .iter()
        .filter(|c| c.enabled && !c.cookie.trim().is_empty())
        .count();
    let strm_running = state
        .runtime_tasks
        .is_kind_running(hexgate_upload::TaskKind::Strm);
    let host_configured = if embedded {
        true
    } else {
        !cfg.system.host.trim().is_empty() && !cfg.system.host.contains("请填写")
    };
    let proxy_enabled = is_native_playback_proxy_enabled(&cfg);

    api_ok(json!({
        "caddy": if proxy_enabled { "running" } else { "stopped" },
        "proxy_mode": "native_axum",
        "native_proxy": if proxy_enabled { "native" } else { "disabled" },
        "engine": "hexgate-rs",
        "configured": main_enabled > 0 || !drivers.is_empty(),
        "warnings": warnings,
        "strm_running": strm_running,
        "host_configured": host_configured,
        "emby_configured": emby_configured,
        "telemetry": state.telemetry.sample(),
    }))
}

async fn dashboard_overview(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DashboardQuery>,
) -> Response {
    let cfg = state.config_snapshot();
    let scope = q.scope.trim().to_ascii_lowercase();

    if scope == "system" {
        let stats = collect_system_stats(&state, &cfg, &q.disk_path);
        return api_ok(json!({
            "system_stats": stats.json,
        }));
    }

    let pool = state.pool115.stats();
    let monitor_snapshots = state.services.monitor.active_session_snapshots();
    let active_playback_sessions = monitor_snapshots.len();
    let active_playback_users = monitor_snapshots
        .iter()
        .map(|s| s.user_id.as_str())
        .filter(|uid| !uid.is_empty())
        .collect::<HashSet<_>>()
        .len();
    let drivers = state.drivers.list();
    let hexpool = state.services.hexpool.stats().await.ok();
    let subscriptions = state.store.list_subscriptions().await.unwrap_or_default();
    let embedded = state.is_embedded_in_lux();
    let emby_configured = if embedded {
        true
    } else {
        !cfg.emby.url.trim().is_empty()
            && !cfg.emby.url.contains("请填写")
            && !cfg.emby.api_key.trim().is_empty()
            && !cfg.emby.api_key.contains("请填写")
    };

    let (emby_avail, movies, series, users, host_seven_days_added) = if embedded {
        if let Some(catalog) = state.host_catalog() {
            match catalog.library_stats().await {
                Ok(s) => (
                    true,
                    s.movie_count,
                    s.series_count,
                    s.user_count,
                    Some(s.added_last_7_days),
                ),
                Err(_) => (true, 0, 0, 0, None),
            }
        } else {
            (true, 0, 0, 0, None)
        }
    } else {
        let (avail, m, s, u) =
            fetch_emby_stats_cached(&state, &cfg.emby.url, &cfg.emby.api_key).await;
        (avail, m, s, u, None)
    };

    // P1-35: Align `seven_days_added` (`emby_date_created`) and `watch_calendar` with `/api/emby/stats`.
    let seven_days_added = match host_seven_days_added {
        Some(v) => v,
        None => crate::routes::emby_segments::compute_seven_days_added(&state).await,
    };
    let (watch_calendar_events, watch_calendar_total) =
        crate::routes::emby_segments::build_watch_calendar_data(&state, 30, None, None, None, 200)
            .await;

    let playback_heatmap = build_playback_heatmap(&state).await;
    let recent_logs = state
        .store
        .query_system_logs(SystemLogQuery {
            limit: Some(10),
            page: Some(1),
            include_total: Some(false),
            ..Default::default()
        })
        .await
        .map(|p| p.entries)
        .unwrap_or_default();

    let mut monitor_sessions: Vec<Value> = Vec::with_capacity(monitor_snapshots.len());
    for s in &monitor_snapshots {
        let poster_url = if !s.item_id.is_empty() {
            format!(
                "/api/emby/monitor/poster/{}",
                urlencoding::encode(&s.item_id)
            )
        } else {
            String::new()
        };
        let ip_type = if !s.ip_type.is_empty() {
            s.ip_type.clone()
        } else if s.ip.contains(':') {
            "IPv6".to_owned()
        } else if !s.ip.is_empty() {
            "IPv4".to_owned()
        } else {
            String::new()
        };
        let network = if !s.network.is_empty() {
            s.network.as_str()
        } else {
            s.ip.as_str()
        };
        let location = if !s.location.trim().is_empty() {
            s.location.clone()
        } else {
            resolve_session_location_fast(&state, &s.ip).await
        };
        let driver = if !s.driver.trim().is_empty() {
            s.driver.clone()
        } else {
            let cached_drv = infer_driver_from_emby_source_cache(&state, &s.item_id);
            if !cached_drv.is_empty() {
                cached_drv
            } else {
                state
                    .store
                    .get_active_playback_session(&s.session_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|r| r.driver)
                    .unwrap_or_default()
            }
        };
        let progress = if s.progress > 0.0 {
            s.progress.clamp(0.0, 100.0)
        } else if s.runtime_ticks > 0 && s.position_ticks > 0 {
            (((s.position_ticks as f64 / s.runtime_ticks as f64) * 100.0).clamp(0.0, 100.0) * 10.0)
                .round()
                / 10.0
        } else {
            0.0
        };
        monitor_sessions.push(json!({
            "session_id": s.session_id,
            "user_id": s.user_id,
            "user_name": s.user_name,
            "item_id": s.item_id,
            "series_name": s.series_name,
            "ip": s.ip,
            "ip_type": ip_type,
            "network": network,
            "location": location,
            "device": s.device_name,
            "device_name": s.device_name,
            "client": s.client,
            "media": s.item_name,
            "driver": driver,
            "play_method": s.play_method,
            "poster_url": poster_url,
            "position_ticks": s.position_ticks,
            "runtime_ticks": s.runtime_ticks,
            "progress": progress,
            "progress_percent": progress,
            "started_at": s.started_at,
            "last_seen_at": s.last_seen_at,
        }));
    }

    let scheduler_bridge = state.scheduler_bridge();
    let monitor_running = cfg.emby_monitor.enabled
        && emby_configured
        && (state.services.monitor.is_running() || scheduler_bridge.is_none());
    let scheduled_tasks = scheduler_bridge
        .map(|bridge| bridge.list_jobs())
        .unwrap_or_else(|| build_scheduled_tasks_summary(&cfg, embedded));

    let strm_running = state
        .runtime_tasks
        .is_kind_running(hexgate_upload::TaskKind::Strm);
    let main_enabled = cfg
        .cookies
        .main_cookies
        .iter()
        .filter(|c| c.enabled && !c.cookie.trim().is_empty())
        .count();
    let guest_enabled = cfg
        .cookies
        .guest_cookies
        .iter()
        .filter(|c| c.enabled && !c.cookie.trim().is_empty())
        .count();
    let host_configured = !cfg.system.host.trim().is_empty() && !cfg.system.host.contains("请填写");
    let proxy_enabled = is_native_playback_proxy_enabled(&cfg);

    let sys_stats_bundle = if scope != "panels" {
        Some(collect_system_stats(&state, &cfg, &q.disk_path))
    } else {
        None
    };
    let (mem_pct, disk_pct, mount_point) = if let Some(ref b) = sys_stats_bundle {
        (
            b.mem_used_percent,
            b.disk_used_percent,
            b.disk_mount_point.as_str(),
        )
    } else {
        let tele = state.telemetry.sample();
        let m_pct = if tele.memory_total_mb > 0 {
            (tele.memory_used_mb.min(tele.memory_total_mb) as f64 / tele.memory_total_mb as f64)
                * 100.0
        } else {
            0.0
        };
        (m_pct, 0.0, "/")
    };

    let warnings = collect_dashboard_warnings(
        &state,
        &cfg,
        emby_configured,
        emby_avail,
        mem_pct,
        disk_pct,
        mount_point,
    )
    .await;

    let mut payload = json!({
        "status": {
            "caddy": if proxy_enabled { "running" } else { "stopped" },
            "proxy_mode": "native_axum",
            "native_proxy": if proxy_enabled { "native" } else { "disabled" },
            "engine": "hexgate-rs",
            "configured": main_enabled > 0 || !drivers.is_empty(),
            "warnings": warnings,
            "strm_running": strm_running,
            "host_configured": host_configured,
            "emby_configured": emby_configured,
        },
        "emby_stats": {
            "available": emby_avail,
            "movies": movies,
            "series": series,
            "users": users,
            "seven_days_added": seven_days_added,
        },
        "emby_monitor": {
            "enabled": cfg.emby_monitor.enabled,
            "running": monitor_running,
            "emby_configured": emby_configured,
            "sessions": monitor_sessions,
        },
        "watch_calendar": {
            "calendar": {
                "events": &watch_calendar_events,
            },
            "events": &watch_calendar_events,
            "total": watch_calendar_total,
        },
        "scheduled_tasks": scheduled_tasks,
        "playback_heatmap": playback_heatmap,
        "recent_activities": recent_logs,
        "storage_summary": {
            "drivers": drivers,
            "driver_count": drivers.len(),
            "main_115_accounts": main_enabled,
            "guest_115_accounts": guest_enabled,
            "active_115_accounts": pool.active_accounts,
            "cached_urls": pool.cached_urls,
        },
        // Backward-compatible top-level summary fields
        "pool": pool,
        "active_playback_sessions": active_playback_sessions,
        "active_playback_users": active_playback_users,
        "drivers": drivers,
        "strm_task_count": cfg.strm.tasks.len(),
        "upload_task_count": cfg.upload.tasks.len(),
        "subscription_count": subscriptions.len(),
        "hexpool": hexpool,
    });

    if let Some(bundle) = sys_stats_bundle
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("system_stats".into(), bundle.json);
    }

    api_ok(payload)
}

// =============================================================================
// Config Read/Write with SHA-256 Optimistic Lock (P0-04, P0-05)
// =============================================================================

fn attach_config_headers(resp: &mut Response, rev: &str) {
    let clean = rev.trim();
    if clean.is_empty() {
        return;
    }
    let etag = format!("\"{clean}\"");
    if let Ok(val) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, val);
    }
    if let Ok(val) = HeaderValue::from_str(clean) {
        resp.headers_mut().insert(CONFIG_REVISION_HEADER, val);
    }
}

#[derive(Serialize)]
struct GetConfigResponse {
    data: HexgateConfig,
    revision: String,
}

#[derive(Deserialize)]
struct WrappedConfigPayload {
    data: HexgateConfig,
}

#[derive(Serialize)]
struct UpdateConfigResponse<P: Serialize> {
    saved: bool,
    message: &'static str,
    revision: String,
    data: HexgateConfig,
    pool: P,
}

async fn get_config(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let rev = state.config_revision();
    let masked = cfg.masked_for_api();
    // Serialize directly via typed struct rather than `serde_json::json!` (`Value`/`BTreeMap`)
    // so ordered map fields such as `movie` and `tv` category policies keep their exact order.
    let mut resp = api_ok(GetConfigResponse {
        data: masked,
        revision: rev.clone(),
    });
    attach_config_headers(&mut resp, &rev);
    resp
}

async fn update_config(
    _auth: AdminAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("invalid config payload: {e}"),
            );
        }
    };
    let existing = state.config_snapshot();

    let expected_rev = headers
        .get(CONFIG_REVISION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            headers
                .get(header::IF_MATCH)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            raw.get("revision")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });

    let is_wrapped = match raw.get("data") {
        Some(inner) if inner.is_object() => true,
        None if raw.is_object() && !raw.as_object().is_none_or(|m| m.is_empty()) => false,
        _ => {
            return api_err(
                StatusCode::BAD_REQUEST,
                "config payload must be a non-empty object or {\"data\": {...}}",
            );
        }
    };

    // Deserialize `HexgateConfig` directly from raw JSON bytes instead of `serde_json::Value`
    // (`BTreeMap`) so ordered map fields (`movie`, `tv` category policies) keep incoming order.
    let mut next: HexgateConfig = if is_wrapped {
        match serde_json::from_slice::<WrappedConfigPayload>(&body) {
            Ok(w) => w.data,
            Err(e) => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid config payload: {e}"),
                );
            }
        }
    } else {
        match serde_json::from_slice::<HexgateConfig>(&body) {
            Ok(cfg) => cfg,
            Err(e) => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid config payload: {e}"),
                );
            }
        }
    };

    if let Err(e) = next.system.validate_trusted_proxies() {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("前置可信代理格式无效: {e}"),
        );
    }

    if !state.is_embedded_in_lux()
        && let Err(msg) = validate_playback_ports(&next)
    {
        return api_err(StatusCode::BAD_REQUEST, msg);
    }

    // Resolve masked ("********") secrets BEFORE normalization so explicit "" clears a secret
    // and explicit server.admin_password updates are never shadowed by legacy admin.password.
    next.merge_secrets_from(&existing);

    // Embedded-in-Lux single-source-of-truth guard:
    // Outbound proxy, trusted proxy CIDRs, public base URL, SMTP mail, and Emby playback/media
    // notifications are managed exclusively by Lux. Never let a stale Hexgate full-config payload
    // overwrite the host-synced networking fields or re-enable duplicate legacy toggles.
    if state.is_embedded_in_lux() {
        next.system.proxy = existing.system.proxy.clone();
        next.system.trusted_proxies = existing.system.trusted_proxies.clone();
        next.system.public_host = existing.system.public_host.clone();
        next.system.playback_port = existing.system.playback_port;
        next.notification.email = Default::default();
        next.emby.event_notify_enabled = false;
        next.notification
            .events
            .retain(|ev| ev != "playback" && ev != "emby");

        // Preserve plugin-library lifecycle state (managed via `/api/plugins/packages/*`).
        next.plugins.installed_plugins = existing.plugins.installed_plugins.clone();
        next.plugins.disabled_plugins = existing.plugins.disabled_plugins.clone();
        next.plugins.uninstalled_plugins = existing.plugins.uninstalled_plugins.clone();

        // Actively adding/enabling a 115 account or plugin instance automatically activates its plugin.
        if next.count_plugin_configurations("115").1 > existing.count_plugin_configurations("115").1
        {
            next.plugins.mark_plugin_activated("115");
        }
        let prev_enabled_by_id: std::collections::HashMap<&str, bool> = existing
            .plugins
            .instances
            .iter()
            .map(|inst| (inst.id.as_str(), inst.enabled))
            .collect();
        let activated_types: Vec<String> = next
            .plugins
            .instances
            .iter()
            .filter(|inst| {
                inst.enabled
                    && !prev_enabled_by_id
                        .get(inst.id.as_str())
                        .copied()
                        .unwrap_or(false)
            })
            .map(|inst| inst.plugin_type.clone())
            .collect();
        for plugin_type in activated_types {
            next.plugins.mark_plugin_activated(&plugin_type);
        }
    }

    // Never allow a general `PUT /api/config` payload to re-inject legacy payment YAML keys.
    next.extra.remove("payment");
    next.system.extra.remove("payment_secret");

    // Go `internal/server/config.go` parity: lock HexPool sharing scope to STRM tasks & inbox,
    // preserve server-assigned node identity (`node_id` / `approval_status`) when omitted from
    // full-config saves, and enforce mandatory peer assist once HexPool is configured/enabled.
    next.hexpool.publish_driver.clear();
    next.hexpool.publish_mode.clear();
    next.hexpool.publish_dirs.clear();
    next.hexpool.receive_dir = DEFAULT_TRANSFER_INBOX_DIR.to_owned();
    if !existing.hexpool.node_id.trim().is_empty() && next.hexpool.node_id.trim().is_empty() {
        next.hexpool.node_id = existing.hexpool.node_id.clone();
    }
    if !existing.hexpool.approval_status.trim().is_empty()
        && next.hexpool.approval_status.trim().is_empty()
    {
        next.hexpool.approval_status = existing.hexpool.approval_status.clone();
    }
    if next.hexpool.enabled
        || !next.hexpool.pool_url.trim().is_empty()
        || !next.hexpool.node_id.trim().is_empty()
    {
        next.hexpool.assist_enabled = true;
    }

    let wecom_changed = wecom_apps_changed(&existing, &next);
    match state.persist_config(expected_rev.as_deref(), next) {
        Ok(new_rev) => {
            // Pass the normalized snapshot stored by `persist_config` so `after_config_saved`
            // sees the exact same runtime digest and never performs a redundant full reload.
            let saved_cfg = state.config_snapshot();
            let masked = saved_cfg.masked_for_api();
            state.after_config_saved(&existing, &saved_cfg).await;
            if wecom_changed {
                let st_wecom = state.clone();
                let cfg_wecom = saved_cfg;
                tokio::spawn(async move {
                    let _ = sync_wecom_menus(&st_wecom, &cfg_wecom, false).await;
                });
            }
            state.emit_debounced_event("dashboard", json!({ "source": "config" }));
            state.emit_system_log(
                "info",
                "config",
                "系统配置已保存并热生效",
                Some(json!({ "action": "config.saved", "revision": new_rev })),
            );
            let mut resp = api_ok(UpdateConfigResponse {
                saved: true,
                message: "配置已保存",
                revision: new_rev.clone(),
                data: masked,
                pool: state.pool115.stats(),
            });
            attach_config_headers(&mut resp, &new_rev);
            resp
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("config revision conflict") {
                let current_rev = state.config_revision();
                let mut resp = (
                    StatusCode::PRECONDITION_FAILED,
                    Json(json!({
                        "error": "配置已在其他页面或终端被修改，请刷新最新配置后再保存",
                        "code": "CONFIG_REVISION_CONFLICT",
                        "revision": current_rev,
                        "current_revision": current_rev,
                    })),
                )
                    .into_response();
                attach_config_headers(&mut resp, &current_rev);
                resp
            } else {
                api_err(StatusCode::INTERNAL_SERVER_ERROR, msg)
            }
        }
    }
}

// =============================================================================
// Real Proxy Connectivity Probe (Zero False-Positive Stub)
// =============================================================================

#[derive(Deserialize)]
struct ProxyTestReq {
    #[serde(default)]
    proxy: String,
    #[serde(default, alias = "url", alias = "test_url")]
    target: String,
}

async fn test_config_proxy(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<ProxyTestReq>,
) -> Response {
    let proxy_addr = if !req.proxy.trim().is_empty() {
        req.proxy.trim().to_owned()
    } else {
        state.config.read().system.proxy.trim().to_owned()
    };
    if proxy_addr.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "请先填写代理地址");
    }

    let parsed_proxy = match reqwest::Url::parse(&proxy_addr) {
        Ok(u) if !u.scheme().is_empty() && u.host_str().is_some() => u,
        _ => {
            return api_err(
                StatusCode::BAD_REQUEST,
                "代理地址格式无效，请填写完整地址，例如 http://127.0.0.1:7890",
            );
        }
    };

    let target_url = {
        let raw = req.target.trim();
        if raw.is_empty() {
            "https://api.themoviedb.org/3/configuration".to_owned()
        } else {
            raw.to_owned()
        }
    };
    match reqwest::Url::parse(&target_url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some() => {}
        _ => {
            return api_err(StatusCode::BAD_REQUEST, "目标探测 URL 格式无效");
        }
    }

    let proxy = match reqwest::Proxy::all(parsed_proxy.as_str()) {
        Ok(p) => p,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, format!("代理配置无效: {e}")),
    };
    let client = match reqwest::Client::builder()
        .proxy(proxy)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(8))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("创建代理测试客户端失败: {e}"),
            );
        }
    };

    let started = Instant::now();
    match client.get(&target_url).send().await {
        Ok(resp) => {
            let status_code = resp.status().as_u16();
            let _ = resp.bytes().await;
            let latency_ms = started.elapsed().as_millis() as u64;
            api_ok(json!({
                "ok": true,
                "proxy": proxy_addr,
                "target": target_url,
                "latency": latency_ms,
                "latency_ms": latency_ms,
                "status_code": status_code,
            }))
        }
        Err(e) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "ok": false,
                    "error": e.to_string(),
                    "proxy": proxy_addr,
                    "target": target_url,
                    "latency": latency_ms,
                    "latency_ms": latency_ms,
                })),
            )
                .into_response()
        }
    }
}

// =============================================================================
// Notification Test
// =============================================================================

#[derive(Deserialize, Default)]
struct NotifyTestReq {
    #[serde(default)]
    title: String,
    #[serde(default, alias = "body")]
    content: String,
    #[serde(default)]
    image: String,
    #[serde(default)]
    icon: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    channel: Option<NotificationChannel>,
    #[serde(default)]
    channel_id: String,
    #[serde(default, alias = "type")]
    channel_type: String,
    #[serde(default, alias = "config")]
    notification: Option<GoNotificationConfig>,
}

fn notification_public_base_url(cfg: &HexgateConfig) -> Option<String> {
    let mut base = cfg.system.public_host.trim().to_owned();
    if base.is_empty() || base.contains("请填写") {
        base = cfg.system.host.trim().to_owned();
        if base.is_empty() || base.contains("请填写") {
            return None;
        }
        if !base.contains("://") && !base.contains(':') && !base.starts_with('[') {
            let port = parse_port_from_addr(&cfg.server.listen_addr);
            if port > 0 {
                base = format!("{base}:{port}");
            }
        }
    }
    if !base.contains("://") {
        base = format!("http://{base}");
    }
    let trimmed = base.trim_end_matches('/').to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

async fn test_notification(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<NotifyTestReq>,
) -> Response {
    let effective_title = if req.title.trim().is_empty() {
        "🔔 Lux 通知测试成功".to_owned()
    } else {
        req.title.trim().to_owned()
    };
    let effective_content = if req.content.trim().is_empty() {
        "当前通知通道配置正常，可正常接收 Lux 入库与系统提醒。".to_owned()
    } else {
        req.content.trim().to_owned()
    };

    let legacy_msg = NotificationMessage {
        title: effective_title.clone(),
        body: effective_content.clone(),
        throttle_key: None,
        throttle_secs: 0,
    };

    if let Some(ch) = req.channel {
        return match state.services.notifications.send(&ch, &legacy_msg).await {
            Ok(sent) => {
                let message = if sent {
                    "测试通知已发送"
                } else {
                    "测试通知已跳过（限流中）"
                };
                api_ok(json!({
                    "sent": sent,
                    "delivered": usize::from(sent),
                    "title": legacy_msg.title,
                    "message": message,
                }))
            }
            Err(e) => api_err(
                StatusCode::BAD_GATEWAY,
                format!("notification send failed: {e}"),
            ),
        };
    }

    let cfg = state.config_snapshot();
    let target_channel_id = req.channel_id.trim();
    let target_channel_type = req.channel_type.trim();
    let has_inline_go = req.notification.is_some();

    // Direct single-channel test matching a Rust `notifications.channels` entry by id/name.
    if !target_channel_id.is_empty()
        && !has_inline_go
        && let Some(matched) = cfg.notifications.channels.iter().find(|c| {
            c.id.trim().eq_ignore_ascii_case(target_channel_id)
                || c.name.trim().eq_ignore_ascii_case(target_channel_id)
        })
    {
        let Some(ch) = AppState::build_notification_channel(matched) else {
            return api_err(StatusCode::BAD_REQUEST, "目标通知通道配置不完整");
        };
        return match state.services.notifications.send(&ch, &legacy_msg).await {
            Ok(sent) => api_ok(json!({
                "sent": sent,
                "delivered": usize::from(sent),
                "title": legacy_msg.title,
                "message": if sent { "测试通知已发送" } else { "测试通知已跳过（限流中）" },
            })),
            Err(e) => api_err(
                StatusCode::BAD_GATEWAY,
                format!("notification send failed: {e}"),
            ),
        };
    }

    let mut go_cfg = if let Some(inline_go) = req.notification {
        let mut merged_cfg = cfg.clone();
        merged_cfg.notification = inline_go;
        merged_cfg.merge_secrets_from(&cfg);
        merged_cfg.notification
    } else {
        cfg.notification.clone()
    };

    if !target_channel_type.is_empty() {
        go_cfg.channel_type = target_channel_type.to_owned();
    }
    if !target_channel_id.is_empty() {
        go_cfg
            .barks
            .retain(|b| b.name.trim().eq_ignore_ascii_case(target_channel_id));
        go_cfg
            .webhooks
            .retain(|w| w.name.trim().eq_ignore_ascii_case(target_channel_id));
        go_cfg
            .serverchans
            .retain(|s| s.name.trim().eq_ignore_ascii_case(target_channel_id));
        go_cfg
            .wechat_work_apps
            .retain(|wc| wc.name.trim().eq_ignore_ascii_case(target_channel_id));
    }

    let rust_channels: Vec<(String, NotificationChannel)> =
        if !has_inline_go && target_channel_id.is_empty() && target_channel_type.is_empty() {
            cfg.notifications
                .channels
                .iter()
                .filter(|c| c.enabled)
                .filter_map(|c| {
                    let ch = AppState::build_notification_channel(c)?;
                    let label = if !c.name.is_empty() {
                        c.name.clone()
                    } else if !c.id.is_empty() {
                        c.id.clone()
                    } else {
                        c.kind.clone()
                    };
                    Some((label, ch))
                })
                .collect()
        } else {
            Vec::new()
        };

    if !go_cfg.enabled && rust_channels.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "通知未启用或未配置可用通知通道");
    }

    let mut image = req.image.trim().to_owned();
    let mut icon = req.icon.trim().to_owned();
    let mut link = req.link.trim().to_owned();
    if let Some(base) = notification_public_base_url(&cfg) {
        if image.is_empty() {
            image = format!("{base}/notification-default.png");
        }
        if icon.is_empty() {
            icon = format!("{base}/icons.png");
        }
        if link.is_empty() {
            link = base;
        }
    }

    let test_req = TestNotificationRequest {
        title: effective_title.clone(),
        content: effective_content,
        image,
        icon,
        link,
    };

    let mut delivered = 0usize;
    let mut go_sent = 0usize;
    let mut go_message: Option<String> = None;
    let mut errors: Vec<String> = Vec::new();
    let mut config_error: Option<String> = None;

    if go_cfg.enabled {
        match state
            .services
            .notifications
            .send_test_notification(&go_cfg, &test_req)
            .await
        {
            Ok(res) => {
                go_sent = res.sent;
                delivered += res.sent;
                go_message = Some(res.message);
            }
            Err(HexError::InvalidInput(msg) | HexError::Config(msg)) => {
                config_error = Some(msg);
            }
            Err(e) => errors.push(e.to_string()),
        }
    }

    let rust_count = rust_channels.len();
    for (label, ch) in rust_channels {
        match state.services.notifications.send(&ch, &legacy_msg).await {
            Ok(true) => delivered += 1,
            Ok(false) => {}
            Err(e) => errors.push(format!("{label}: {e}")),
        }
    }

    if delivered > 0 {
        let message = if !errors.is_empty() {
            format!("测试通知已发送到 {delivered} 个通道（部分通道失败）")
        } else if delivered == go_sent
            && let Some(msg) = go_message
        {
            msg
        } else if delivered == 1 {
            "测试通知已发送".to_owned()
        } else {
            format!("测试通知已发送到 {delivered} 个通道")
        };
        api_ok(json!({
            "sent": true,
            "delivered": delivered,
            "total": rust_count + go_sent,
            "errors": errors,
            "title": effective_title,
            "message": message,
        }))
    } else if !errors.is_empty() {
        api_err(
            StatusCode::BAD_GATEWAY,
            format!("notification send failed: {}", errors.join("; ")),
        )
    } else {
        api_err(
            StatusCode::BAD_REQUEST,
            config_error.unwrap_or_else(|| "通知未启用或未配置可用通知通道".to_owned()),
        )
    }
}

// =============================================================================
// System Host & Runtime Metadata
// =============================================================================

fn detect_local_ipv4() -> String {
    // Offline UDP routing-table probe: `connect()` on a UDP socket selects the preferred
    // outbound NIC without transmitting any network packet.
    for probe in [
        "8.8.8.8:80",
        "1.1.1.1:80",
        "10.255.255.255:1",
        "192.168.0.1:80",
    ] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect(probe).is_ok()
            && let Ok(local) = sock.local_addr()
            && let IpAddr::V4(v4) = local.ip()
            && !v4.is_loopback()
            && !v4.is_unspecified()
            && !v4.is_link_local()
        {
            return v4.to_string();
        }
    }
    String::new()
}

fn is_peer_trusted_proxy(cfg: &HexgateConfig, peer_addr: Option<SocketAddr>) -> bool {
    let Some(peer) = peer_addr else {
        return false;
    };
    let (prefixes, _) = cfg.system.parsed_trusted_proxies();
    is_ip_trusted(peer.ip(), &prefixes)
}

fn normalize_usable_request_host(raw: &str) -> String {
    let first = raw.split(',').next().unwrap_or("").trim();
    if first.is_empty() {
        return String::new();
    }
    let host_only = if let Some(rest) = first.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        first.split(':').next().unwrap_or(first)
    }
    .trim();
    if host_only.is_empty() || host_only.eq_ignore_ascii_case("localhost") {
        return String::new();
    }
    if let Ok(ip) = host_only.parse::<IpAddr>()
        && (ip.is_loopback() || ip.is_unspecified() || ip.is_multicast())
    {
        return String::new();
    }
    host_only.to_owned()
}

fn candidate_request_host(headers: &HeaderMap, trust_forwarded: bool) -> String {
    if trust_forwarded
        && let Some(xfh) = headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
    {
        let clean = normalize_usable_request_host(xfh);
        if !clean.is_empty() {
            return clean;
        }
    }
    let raw_host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    normalize_usable_request_host(raw_host)
}

fn candidate_request_proto(headers: &HeaderMap, trust_forwarded: bool) -> String {
    if trust_forwarded
        && let Some(xfp) = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
    {
        let first = xfp
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if matches!(first.as_str(), "http" | "https") {
            return first;
        }
    }
    "http".to_owned()
}

fn parse_port_from_addr(addr: &str) -> u16 {
    addr.trim()
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(0)
}

async fn get_system_host(
    _auth: AdminAuth,
    State(state): State<AppState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
) -> Response {
    let cfg = state.config_snapshot();
    let listen_addr = cfg.server.listen_addr.clone();
    let effective_playback_port = cfg.effective_playback_port_with_env();
    let playback_addr = std::env::var("HEXGATE_PLAYBACK_ADDR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg.system.playback_port > 0 {
                format!("0.0.0.0:{}", cfg.system.playback_port)
            } else if !cfg.server.playback_listen_addr.trim().is_empty() {
                cfg.server.playback_listen_addr.clone()
            } else {
                format!("0.0.0.0:{effective_playback_port}")
            }
        });
    let configured_host = {
        let h = cfg.system.host.trim();
        if h.is_empty() || h.contains("请填写") {
            String::new()
        } else {
            h.to_owned()
        }
    };

    let peer_trusted = is_peer_trusted_proxy(&cfg, peer_addr);
    let request_host = candidate_request_host(&headers, peer_trusted);
    let proto = candidate_request_proto(&headers, peer_trusted);
    let detected_host = detect_local_ipv4();
    let host = if !request_host.is_empty() {
        request_host.clone()
    } else if !configured_host.is_empty() {
        configured_host.clone()
    } else {
        detected_host.clone()
    };
    let hostname = std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "hexgate".to_owned());

    api_ok(json!({
        "host": host,
        "request_host": request_host,
        "detected_host": detected_host,
        "configured_host": configured_host,
        "proto": proto,
        "scheme": proto,
        "trusted_proxy": peer_trusted,
        "hostname": hostname,
        "engine": "hexgate-rs",
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "listen_addr": listen_addr,
        "port": parse_port_from_addr(&listen_addr),
        "playback_listen_addr": playback_addr,
        "playback_port": effective_playback_port,
        "uptime_seconds": process_uptime_secs(),
    }))
}

fn validate_playback_ports(cfg: &HexgateConfig) -> std::result::Result<(), String> {
    let mgmt_port = std::env::var("SERVER_PORT")
        .ok()
        .and_then(|v| hexgate_core::parse_port_from_addr(&v))
        .or_else(|| hexgate_core::parse_port_from_addr(&cfg.server.listen_addr))
        .unwrap_or(2084);
    let main_port = cfg.effective_playback_port_with_env();
    if cfg.system.playback_port > 0 && cfg.system.playback_port == mgmt_port {
        return Err(format!(
            "302 播放端口 {} 不能与管理面板端口 {} 相同",
            cfg.system.playback_port, mgmt_port
        ));
    }
    let mut seen_additional = std::collections::HashSet::new();
    for srv in &cfg.emby.additional_servers {
        if !srv.enabled || srv.port == 0 {
            continue;
        }
        if srv.port == main_port {
            return Err(format!(
                "附加 Emby 端口 {} 不能与主 302 播放端口相同",
                srv.port
            ));
        }
        if srv.port == mgmt_port {
            return Err(format!(
                "附加 Emby 端口 {} 不能与管理面板端口相同",
                srv.port
            ));
        }
        if !seen_additional.insert(srv.port) {
            return Err(format!("附加 Emby 存在重复端口 {}", srv.port));
        }
    }
    Ok(())
}

// =============================================================================
// System Logs (Paginated, Categories, Anomalies, Export, Clear) & 115 Debug
// =============================================================================

#[derive(Deserialize, Default)]
struct LogsListQuery {
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    search: Option<String>,
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    after_id: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    include_total: Option<String>,
}

async fn list_logs(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<LogsListQuery>,
) -> Response {
    state.logs.flush().await;
    let include_total = q
        .include_total
        .as_deref()
        .map(|s| !s.eq_ignore_ascii_case("false") && s != "0")
        .unwrap_or(true);
    let query = SystemLogQuery {
        level: q.level,
        category: q.category,
        search: q.search,
        days: q.days,
        after_id: q.after_id,
        limit: q.limit,
        page: q.page,
        include_total: Some(include_total),
    };
    match state.store.query_system_logs(query).await {
        Ok(page) => api_ok(page),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn list_log_categories(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.list_log_categories().await {
        Ok(raw) => {
            let mut seen = HashSet::new();
            let mut categories = Vec::new();
            for cat in raw {
                let norm = cat.trim().to_ascii_lowercase();
                if norm.is_empty() || norm == "playback_route" {
                    continue;
                }
                if seen.insert(norm.clone()) {
                    categories.push(norm);
                }
            }
            categories.sort();
            api_ok(json!({ "categories": categories }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn list_log_anomalies(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.list_recent_log_anomaly_throttles(50).await {
        Ok(items) => api_ok(json!({ "data": items, "items": items })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct ExportLogsQuery {
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    search: Option<String>,
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    format: String,
}

async fn export_logs(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ExportLogsQuery>,
) -> Response {
    state.logs.flush().await;
    let query = SystemLogQuery {
        level: q.level,
        category: q.category,
        search: q.search,
        days: q.days,
        limit: q.limit,
        ..Default::default()
    };
    let entries = match state.store.export_system_logs(&query).await {
        Ok(rows) => rows,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    if q.format.trim().eq_ignore_ascii_case("json") {
        let disposition = format!("attachment; filename=\"hexgate-logs-{stamp}.json\"");
        let mut resp = api_ok(json!({
            "exported_at": Utc::now().to_rfc3339(),
            "count": entries.len(),
            "entries": entries,
        }));
        if let Ok(val) = HeaderValue::from_str(&disposition) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
        }
        return resp;
    }

    let out = format_narrative_export(entries.iter().map(|entry| HexLogExportEntry {
        timestamp: &entry.time,
        level: &entry.level,
        category: &entry.category,
        message: &entry.message,
        metadata_json: &entry.metadata,
    }));
    let disposition = format!("attachment; filename=\"hexgate-logs-{stamp}.log\"");
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_owned()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        out,
    )
        .into_response()
}

async fn clear_logs(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    state.logs.flush().await;
    match state.store.clear_system_logs().await {
        Ok(deleted) => {
            state.emit_system_log(
                "info",
                "system",
                "已清空系统历史日志，记录从此刻重新开始",
                None,
            );
            api_ok(json!({ "deleted": deleted, "message": "日志已清空" }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct ApiRequestLogsQuery {
    #[serde(default)]
    method: Option<String>,
    #[serde(default, alias = "path", alias = "url_prefix")]
    path_prefix: Option<String>,
    #[serde(default, alias = "min_status")]
    status_min: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
    #[serde(default)]
    page: Option<i64>,
}

async fn list_api_request_logs_handler(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ApiRequestLogsQuery>,
) -> Response {
    state.logs.flush().await;
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let offset = q
        .offset
        .unwrap_or_else(|| q.page.map(|p| (p.max(1) - 1) * limit).unwrap_or(0))
        .max(0);
    match state
        .store
        .list_api_request_logs(
            q.method.as_deref(),
            q.path_prefix.as_deref(),
            q.status_min,
            limit,
            offset,
        )
        .await
    {
        Ok(rows) => {
            let count = rows.len();
            api_ok(json!({
                "items": rows,
                "data": rows,
                "logs": rows,
                "count": count,
                "limit": limit,
                "offset": offset,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct Debug115Query {
    #[serde(default)]
    limit: Option<usize>,
}

async fn get_debug_115(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<Debug115Query>,
) -> Response {
    let limit = q.limit.unwrap_or(100);
    let enabled = is_debug_115_enabled();
    let events = list_debug_115_events(limit);
    let event_count = events.len();
    let mut snapshot = state.pool115.debug_snapshot();
    if let Some(obj) = snapshot.as_object_mut() {
        obj.insert("enabled".into(), json!(enabled));
        obj.insert("events".into(), json!(events));
        obj.insert("event_count".into(), json!(event_count));
    }
    api_ok(snapshot)
}

#[derive(Deserialize, Default)]
struct SetDebug115Req {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    clear: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn set_debug_115(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<SetDebug115Req>,
) -> Response {
    let mut cleared = false;
    if req.clear == Some(true) {
        clear_debug_115_events();
        cleared = true;
    }

    if let Some(enabled) = req.enabled {
        if enabled {
            state.bind_debug_115_log_hook();
        }
        set_debug_115_enabled(enabled);
        let persisted_val = if enabled { "true" } else { "false" };
        if let Err(e) = state
            .store
            .set_internal_state_json("debug_115_enabled", persisted_val)
            .await
        {
            return api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("持久化 115 调试模式失败: {e}"),
            );
        }
        let ev = if enabled {
            HexLogEvent::new("info", "system", "debug.115_enabled")
                .narrative("已开启 115 接口调试模式，后续将详细记录全部 115 API 请求")
                .group("调试", [HexLogFact::text("状态", "已开启")])
                .data("enabled", json!(true))
        } else {
            HexLogEvent::new("info", "system", "debug.115_disabled")
                .narrative("已关闭 115 接口调试模式")
                .group("调试", [HexLogFact::text("状态", "已关闭")])
                .data("enabled", json!(false))
        };
        state.emit_hexlog(&ev);
    } else if cleared {
        state.emit_system_log(
            "info",
            "system",
            "已清空 115 接口调试跟踪记录",
            Some(json!({ "action": "debug.115_cleared" })),
        );
    }

    let enabled = is_debug_115_enabled();
    let events = list_debug_115_events(req.limit.unwrap_or(100));
    let event_count = events.len();
    let mut snapshot = state.pool115.debug_snapshot();
    if let Some(obj) = snapshot.as_object_mut() {
        obj.insert("enabled".into(), json!(enabled));
        obj.insert("cleared".into(), json!(cleared));
        obj.insert("events".into(), json!(events));
        obj.insert("event_count".into(), json!(event_count));
    }
    api_ok(snapshot)
}

async fn clear_debug_115(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    clear_debug_115_events();
    state.emit_system_log(
        "info",
        "system",
        "已清空 115 接口调试跟踪记录",
        Some(json!({ "action": "debug.115_cleared" })),
    );
    api_ok(json!({
        "cleared": true,
        "enabled": is_debug_115_enabled(),
        "events": [],
        "event_count": 0,
    }))
}

async fn lookup_ip(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(ip): Path<String>,
) -> Response {
    match state.services.iplocation.lookup(&ip).await {
        Ok(loc) => api_ok(loc),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Shared Parallel Source Search & Unified Transfer (WeCom + iOS Shortcut)
// =============================================================================

fn url_has_sensitive_credentials_auth(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower.contains("passkey=")
        || lower.contains("authkey=")
        || lower.contains("torrent_pass=")
        || lower.contains("downhash=")
        || lower.contains("sign=")
        || lower.contains("token=")
        || lower.contains("apikey=")
        || lower.contains("api_key=")
        || lower.contains("secret=")
        || lower.contains("download.php?")
        || lower.contains("mteam-id://")
        || (lower.ends_with(".torrent") && !lower.contains("mikanani.me"))
}

fn strip_sensitive_query_params_auth(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = reqwest::Url::parse(trimmed) else {
        return trimmed.to_owned();
    };
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let low = k.trim().to_ascii_lowercase();
            !matches!(
                low.as_str(),
                "passkey"
                    | "authkey"
                    | "torrent_pass"
                    | "downhash"
                    | "sign"
                    | "token"
                    | "key"
                    | "apikey"
                    | "api_key"
                    | "secret"
            )
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    parsed.set_query(None);
    if !kept.is_empty() {
        let mut qp = parsed.query_pairs_mut();
        for (k, v) in kept {
            qp.append_pair(&k, &v);
        }
    }
    parsed.to_string()
}

fn is_pt_source_or_url_auth(plugin_type: &str, source_kind: &str, url: &str) -> bool {
    let pt = plugin_type.trim().to_ascii_lowercase();
    let sk = source_kind.trim().to_ascii_lowercase();
    matches!(pt.as_str(), "pt" | "torznab") || sk == "pt" || url_has_sensitive_credentials_auth(url)
}

fn format_human_bytes(bytes: i64) -> String {
    if bytes <= 0 {
        return String::new();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut unit_idx = 0usize;
    while val >= 1024.0 && unit_idx + 1 < UNITS.len() {
        val /= 1024.0;
        unit_idx += 1;
    }
    if unit_idx == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{val:.2} {}", UNITS[unit_idx])
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct CompactSearchResult {
    title: String,
    source: String,
    plugin_type: String,
    source_kind: String,
    kind: String,
    size_bytes: i64,
    size: String,
    share_code: String,
    receive_code: String,
    link: String,
    payload_token: String,
    detail_url: String,
    info_hash: String,
    seeders: Option<i32>,
}

#[allow(dead_code)]
impl CompactSearchResult {
    fn to_json(&self) -> Value {
        json!({
            "title": self.title,
            "source": self.source,
            "plugin_type": self.plugin_type,
            "source_kind": self.source_kind,
            "kind": self.kind,
            "size_bytes": self.size_bytes,
            "size": self.size,
            "share_code": self.share_code,
            "receive_code": self.receive_code,
            "link": self.link,
            "download_url": self.link,
            "payload_token": self.payload_token,
            "detail_url": self.detail_url,
            "info_hash": self.info_hash,
            "seeders": self.seeders,
        })
    }
}

async fn search_active_sources_parallel(
    state: &AppState,
    query: &SearchQuery,
    limit: usize,
) -> Vec<CompactSearchResult> {
    let sources: Vec<(String, Arc<dyn hexgate_sources::ResourceSource>)> = state
        .sources
        .iter()
        .map(|e| (e.key().clone(), e.value().clone()))
        .collect();
    if sources.is_empty() {
        return Vec::new();
    }

    let futs = sources.into_iter().map(|(id, src)| {
        let q = query.clone();
        async move {
            let plugin_type = src.kind().to_owned();
            let res = tokio::time::timeout(Duration::from_secs(12), src.search_rich(&q)).await;
            (id, plugin_type, res)
        }
    });

    let settled = join_all(futs).await;
    let mut out = Vec::new();
    let max_items = limit.max(1);

    for (id, plugin_type, res) in settled {
        let Ok(Ok(resp)) = res else {
            continue;
        };
        for it in resp.items {
            let raw_url = it.download_url.trim();
            let is_sensitive = is_pt_source_or_url_auth(&plugin_type, &it.source_kind, raw_url);
            let (safe_link, payload_token) = if raw_url.is_empty() {
                (String::new(), String::new())
            } else if is_sensitive {
                let tok = state.issue_payload_token(raw_url.to_owned());
                (tok.clone(), tok)
            } else if it.source_kind.trim().eq_ignore_ascii_case("torrent") {
                let tok = state.issue_payload_token(raw_url.to_owned());
                (raw_url.to_owned(), tok)
            } else {
                (raw_url.to_owned(), String::new())
            };

            let mut share_code = String::new();
            let mut receive_code = it.receive_code.trim().to_owned();
            let kind = if is_sensitive {
                "pt".to_owned()
            } else if let Some(found) = inspect_resource_links(raw_url).into_iter().next() {
                if found.kind == "115_share" {
                    share_code = found.share_code;
                    if receive_code.is_empty() {
                        receive_code = found.receive_code;
                    }
                }
                found.kind
            } else if it.source_kind.trim().eq_ignore_ascii_case("torrent") {
                "torrent".to_owned()
            } else {
                "link".to_owned()
            };

            out.push(CompactSearchResult {
                title: it.title.trim().to_owned(),
                source: id.clone(),
                plugin_type: plugin_type.clone(),
                source_kind: it.source_kind,
                kind,
                size_bytes: it.size_bytes,
                size: format_human_bytes(it.size_bytes),
                share_code,
                receive_code,
                link: safe_link,
                payload_token,
                detail_url: strip_sensitive_query_params_auth(&it.detail_url),
                info_hash: it.info_hash,
                seeders: it.seeders,
            });
            if out.len() >= max_items {
                return out;
            }
        }
    }

    out
}

fn path_under_cloud_root_auth(path: &str, root: &str) -> bool {
    let norm_p = normalize_cloud_path(path);
    let norm_r = normalize_cloud_path(root);
    if norm_r == "/" {
        return true;
    }
    norm_p == norm_r || norm_p.starts_with(&format!("{norm_r}/"))
}

fn resolve_transfer_inbox_path(cfg: &HexgateConfig, requested: &str) -> String {
    let req = requested.trim();
    if !req.is_empty() && req != "0" && req != "/" {
        if req.starts_with('/') {
            return normalize_cloud_path(req);
        }
        return req.to_owned();
    }
    if !cfg.organizer.share_transfer.save_path.trim().is_empty() {
        return normalize_cloud_path(&cfg.organizer.share_transfer.save_path);
    }
    DEFAULT_TRANSFER_INBOX_DIR.to_owned()
}

fn matching_strm_indexes_for_transfer(
    cfg: &HexgateConfig,
    org_task_opt: Option<&hexgate_core::OrganizerTaskConfig>,
    storage_name: &str,
) -> Vec<i64> {
    if let Some(org) = org_task_opt
        && let Some(explicit) = org.explicit_strm_task_index()
        && explicit < cfg.strm.tasks.len()
    {
        return vec![explicit as i64];
    }
    let st_norm = storage_name.trim().to_ascii_lowercase();
    cfg.strm
        .tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            if !t.enabled || t.path.trim().is_empty() {
                return false;
            }
            let t_drv = if !t.storage_name.trim().is_empty() {
                t.storage_name.trim().to_ascii_lowercase()
            } else {
                t.storage_type.trim().to_ascii_lowercase()
            };
            let drv_ok = st_norm.is_empty()
                || st_norm == "115"
                || t_drv.is_empty()
                || t_drv == "115"
                || t_drv == st_norm;
            if !drv_ok {
                return false;
            }
            if let Some(org) = org_task_opt {
                let movie_match = !org.movie_dest_path.trim().is_empty()
                    && (path_under_cloud_root_auth(&org.movie_dest_path, &t.path)
                        || path_under_cloud_root_auth(&t.path, &org.movie_dest_path));
                let tv_match = !org.tv_dest_path.trim().is_empty()
                    && (path_under_cloud_root_auth(&org.tv_dest_path, &t.path)
                        || path_under_cloud_root_auth(&t.path, &org.tv_dest_path));
                movie_match || tv_match
            } else {
                true
            }
        })
        .map(|(idx, _)| idx as i64)
        .collect()
}

async fn ensure_cloud_dir_id_auth(
    driver: &dyn StorageDriver,
    target_path_or_id: &str,
) -> hexgate_core::Result<String> {
    let trimmed = target_path_or_id.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return Ok(driver.get_dir_by_path("/").await?.id);
    }
    if !trimmed.starts_with('/') {
        return Ok(trimmed.to_owned());
    }
    let norm = normalize_cloud_path(trimmed);
    if let Ok(existing) = driver.get_dir_by_path(&norm).await {
        return Ok(existing.id);
    }
    let mut cur_path = String::new();
    let mut cur_id = driver.get_dir_by_path("/").await?.id;
    for seg in norm.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
        cur_path.push('/');
        cur_path.push_str(seg);
        if let Ok(d) = driver.get_dir_by_path(&cur_path).await {
            cur_id = d.id;
        } else {
            cur_id = driver.mkdir(&cur_id, seg).await?;
        }
    }
    Ok(cur_id)
}

fn parse_115_share_input(raw_link: &str, explicit_code: &str) -> Option<(String, String)> {
    let trimmed = raw_link.trim();
    if trimmed.is_empty() {
        return None;
    }
    let inspected = inspect_resource_links(trimmed);
    if let Some(found) = inspected.iter().find(|l| l.kind == "115_share") {
        let code = found.share_code.trim().to_owned();
        let pwd = if !explicit_code.trim().is_empty() {
            explicit_code.trim().to_owned()
        } else {
            found.receive_code.trim().to_owned()
        };
        if !code.is_empty() {
            return Some((code, pwd));
        }
    }
    if let Some(code) = extract_115_share_code(trimmed) {
        return Some((code, explicit_code.trim().to_owned()));
    }
    if !trimmed.contains("://")
        && !trimmed.contains('/')
        && !trimmed.contains(char::is_whitespace)
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Some((trimmed.to_owned(), explicit_code.trim().to_owned()));
    }
    None
}

#[derive(Debug, Default)]
struct UnifiedTransferInput {
    link: String,
    payload_token: String,
    receive_code: String,
    storage: String,
    target_dir: String,
    downloader_id: String,
    file_ids: Vec<String>,
    tmdb_id: i64,
    media_type: String,
    canonical_title: String,
    year: i64,
    season_number: Option<i64>,
    auto_organize: Option<bool>,
    auto_generate_strm: Option<bool>,
    origin: String,
}

async fn execute_unified_transfer(
    state: &AppState,
    input: UnifiedTransferInput,
) -> Result<Value, (StatusCode, String)> {
    let cfg = state.config_snapshot();
    let origin = if input.origin.trim().is_empty() {
        "shortcut".to_owned()
    } else {
        input.origin.trim().to_owned()
    };

    // 1. Redeem ephemeral payload token if present (never leaks raw PT passkeys to clients)
    let resolved_link = {
        let tok = input.payload_token.trim();
        let raw = input.link.trim();
        if !tok.is_empty() {
            state.resolve_payload_token(tok).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "资源检索令牌已过期或无效，请重新搜索后再试".to_owned(),
                )
            })?
        } else if raw.starts_with(PAYLOAD_TOKEN_PREFIX) {
            state.resolve_payload_token(raw).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "资源检索令牌已过期或无效，请重新搜索后再试".to_owned(),
                )
            })?
        } else {
            raw.to_owned()
        }
    };

    if resolved_link.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "请提供 115 分享链接、磁力链接、ed2k 链接或检索令牌".to_owned(),
        ));
    }

    let save_path = resolve_transfer_inbox_path(&cfg, &input.target_dir);
    let matched_org = cfg
        .organizer
        .tasks
        .iter()
        .enumerate()
        .find(|(_, t)| {
            t.enabled
                && !t.task_type.eq_ignore_ascii_case("local")
                && !t.source_path.trim().is_empty()
                && path_under_cloud_root_auth(&save_path, &t.source_path)
        })
        .or_else(|| {
            cfg.organizer
                .tasks
                .iter()
                .enumerate()
                .find(|(_, t)| t.enabled && !t.task_type.eq_ignore_ascii_case("local"))
        });
    let org_task_index = matched_org.map(|(i, _)| i as i64).unwrap_or(0);
    let org_task_opt = matched_org.map(|(_, t)| t);

    let storage_name = if !input.storage.trim().is_empty() {
        input.storage.trim().to_owned()
    } else if let Some(t) = org_task_opt
        && !t.driver_name.trim().is_empty()
    {
        t.driver_name.trim().to_owned()
    } else if !cfg.subscription.default_storage_id.trim().is_empty() {
        cfg.subscription.default_storage_id.trim().to_owned()
    } else {
        "115".to_owned()
    };

    let resolve_cloud_driver = || -> Option<Arc<dyn StorageDriver>> {
        state
            .drivers
            .get(&storage_name)
            .or_else(|| {
                state
                    .pool115
                    .driver_by_name(&storage_name)
                    .map(|d| d as Arc<dyn StorageDriver>)
            })
            .or_else(|| state.drivers.default_115())
            .or_else(|| {
                state
                    .pool115
                    .primary_driver()
                    .map(|d| d as Arc<dyn StorageDriver>)
            })
    };

    let auto_organize = input
        .auto_organize
        .unwrap_or(cfg.organizer.share_transfer.auto_organize);
    let auto_generate_strm = input.auto_generate_strm.unwrap_or_else(|| {
        cfg.organizer.share_transfer.auto_generate_strm
            || org_task_opt.is_some_and(|t| t.auto_generate_strm)
    });
    let strm_indexes = matching_strm_indexes_for_transfer(&cfg, org_task_opt, &storage_name);
    let media_type = {
        let mt = input.media_type.trim().to_ascii_lowercase();
        if mt == "movie" || mt == "tv" {
            mt
        } else {
            String::new()
        }
    };

    // Inspect link type cleanly: magnet / ed2k / 115_share / http(s) torrent
    let inspected = inspect_resource_links(&resolved_link);

    // Case A: 115 share link or bare share code
    if inspected.iter().any(|l| l.kind == "115_share")
        || (!resolved_link.contains("://")
            && !resolved_link.to_ascii_lowercase().starts_with("magnet:")
            && !resolved_link.to_ascii_lowercase().starts_with("ed2k://"))
    {
        let Some((share_code, receive_code)) =
            parse_115_share_input(&resolved_link, &input.receive_code)
        else {
            return Err((
                StatusCode::BAD_REQUEST,
                "无法识别有效的 115 分享链接或分享码".to_owned(),
            ));
        };
        let Some(driver) = resolve_cloud_driver() else {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("未找到支持分享转存的存储驱动: {storage_name}"),
            ));
        };
        let dir_id = ensure_cloud_dir_id_auth(driver.as_ref(), &save_path)
            .await
            .map_err(|e| {
                (
                    StatusCode::BAD_GATEWAY,
                    format!("解析/创建转存收件箱目录 {save_path} 失败: {e}"),
                )
            })?;

        let before_names: HashSet<String> = driver
            .list_dir(&dir_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.name)
            .collect();

        let file_ids_opt = (!input.file_ids.is_empty()).then_some(input.file_ids.as_slice());
        driver
            .receive_share_selective(&share_code, &receive_code, &dir_id, file_ids_opt)
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, format!("115 分享转存失败: {e}")))?;

        let after_names: Vec<String> = driver
            .list_dir(&dir_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.name)
            .filter(|n| !before_names.contains(n))
            .collect();

        let snapshot_id = if after_names.is_empty() {
            0
        } else {
            state
                .store
                .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                    share_code: share_code.clone(),
                    receive_code: receive_code.clone(),
                    save_path: save_path.clone(),
                    task_index: org_task_index,
                    top_level_json: serde_json::to_string(&after_names)
                        .unwrap_or_else(|_| "[]".into()),
                    files_json: "[]".into(),
                    status: "pending".into(),
                    ..Default::default()
                })
                .await
                .unwrap_or(0)
        };

        // Match Go `markMediaPipelineTransferred`: NEVER enqueue a pending organize job
        // when `snapshot_id == 0` / top-level snapshot is empty; route to `needs_review` with
        // `SNAPSHOT_MISSING` so the organizer never scans the whole inbox under locked identity.
        let (stage, status, error_code, error_message) = if auto_organize && snapshot_id == 0 {
            (
                "organize",
                "needs_review",
                MEDIA_ERROR_SNAPSHOT_MISSING,
                "转存完成但未能记录资源快照，已阻止自动整理",
            )
        } else if auto_organize && snapshot_id > 0 {
            ("organize", "pending", "", "")
        } else if auto_generate_strm {
            ("strm", "pending", "", "")
        } else {
            ("completed", "done", "", "")
        };

        let pipeline_job_id = state
            .store
            .create_media_pipeline_job(&MediaPipelineJobRow {
                id: 0,
                correlation_id: format!(
                    "{origin}_share_{}_{}",
                    share_code,
                    Uuid::now_v7().simple()
                ),
                identity_mode: if input.tmdb_id > 0 { "locked" } else { "infer" }.into(),
                origin: origin.clone(),
                subscription_id: 0,
                media_request_id: 0,
                media_type,
                tmdb_id: input.tmdb_id,
                canonical_title: input.canonical_title.trim().to_owned(),
                original_title: input.canonical_title.trim().to_owned(),
                media_year: input.year,
                season_number: input.season_number,
                start_episode_number: 0,
                total_episode_count: 1,
                organizer_task_index: org_task_index,
                strm_task_indexes_json: serde_json::to_string(&strm_indexes)
                    .unwrap_or_else(|_| "[]".into()),
                auto_organize,
                auto_generate_strm,
                overwrite_existing: false,
                snapshot_id,
                stage: stage.into(),
                status: status.into(),
                error_code: error_code.into(),
                error_message: error_message.into(),
                attempts: 0,
                last_attempt_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("创建媒体流水线任务失败: {e}"),
                )
            })?;

        // P0-4: Immediately bind `share_transfer_snapshots.pipeline_job_id` so locked-identity
        // protection & cancellation release work reliably.
        if snapshot_id > 0 && pipeline_job_id > 0 {
            let _ = state
                .store
                .bind_share_transfer_snapshot_pipeline(snapshot_id, pipeline_job_id)
                .await;
        }

        state.emit_debounced_event(
            "downloads",
            json!({
                "action": "share_transferred",
                "origin": origin,
                "share_code": share_code,
                "save_path": save_path,
                "pipeline_job_id": pipeline_job_id,
            }),
        );
        state.emit_system_log(
            "success",
            "organizer",
            format!(
                "[{origin}] 115 分享转存（{share_code}）已入库至「{save_path}」，已创建流水线 #{pipeline_job_id}"
            ),
            Some(json!({
                "action": "shortcut.share_transferred",
                "origin": origin,
                "share_code": share_code,
                "save_path": save_path,
                "pipeline_job_id": pipeline_job_id,
                "snapshot_id": snapshot_id,
            })),
        );

        return Ok(json!({
            "ok": true,
            "kind": "115_share",
            "delivery": "115_share",
            "message": "转存已受理，后续识别整理/STRM 将在后台执行",
            "save_path": save_path,
            "pipeline_job_id": pipeline_job_id,
            "snapshot_id": snapshot_id,
            "data": {
                "share_code": share_code,
                "receive_code": receive_code,
                "save_path": save_path,
                "top_level": after_names,
                "organizer_task": org_task_index,
                "strm_tasks": strm_indexes,
                "pipeline_job_id": pipeline_job_id,
            }
        }));
    }

    // Case B: Magnet or ED2K link -> 115 offline download (or configured downloader) + MediaPipelineJob
    if let Some(found) = inspected
        .iter()
        .find(|l| l.kind == "magnet" || l.kind == "ed2k")
    {
        let dl_url = found.url.clone();
        let kind = found.kind.clone();
        let prefer_downloader = !input.downloader_id.trim().is_empty();

        let (delivery, delivery_target, info_hash) =
            if !prefer_downloader && let Some(driver) = resolve_cloud_driver() {
                let dir_id = ensure_cloud_dir_id_auth(driver.as_ref(), &save_path)
                    .await
                    .map_err(|e| {
                        (
                            StatusCode::BAD_GATEWAY,
                            format!("解析/创建离线目录 {save_path} 失败: {e}"),
                        )
                    })?;
                match driver.add_offline_download(&dl_url, &dir_id).await {
                    Ok(returned_hash) => {
                        let eff_hash = if !returned_hash.trim().is_empty() {
                            returned_hash.trim().to_owned()
                        } else {
                            found.info_hash.clone()
                        };
                        let track_key = if !eff_hash.is_empty() {
                            eff_hash.clone()
                        } else {
                            dl_url.clone()
                        };
                        state.manual_offline_tracker.insert(
                            track_key.clone(),
                            ManualOfflineTrackEntry {
                                info_hash: track_key,
                                account_name: driver.account_name().to_owned(),
                                save_dir_id: dir_id,
                                save_path: save_path.clone(),
                                hint_json: json!({
                                    "origin": origin,
                                    "tmdb_id": input.tmdb_id,
                                    "media_type": media_type,
                                    "canonical_title": input.canonical_title.trim(),
                                    "original_title": input.canonical_title.trim(),
                                    "year": input.year,
                                    "season_number": input.season_number.unwrap_or(0),
                                    "organizer_task_index": org_task_index,
                                    "strm_task_indexes": strm_indexes,
                                })
                                .to_string(),
                                added_at: Utc::now().timestamp(),
                                auto_organize,
                                strm_task_index: strm_indexes.first().copied().unwrap_or(-1),
                            },
                        );
                        ("115_offline".to_owned(), storage_name.clone(), eff_hash)
                    }
                    Err(offline_err) => {
                        // Fallback to configured torrent downloader for magnet links if available
                        if kind == "magnet"
                            && let Some((dl_id, dl)) =
                                pick_downloader_for_transfer(state, &cfg, &input.downloader_id)
                        {
                            let opts = AddTorrentOptions {
                                save_path: (!input.target_dir.trim().is_empty())
                                    .then(|| input.target_dir.trim().to_owned()),
                                tags: vec!["Lux".into(), origin.clone()],
                                ..Default::default()
                            };
                            let sub_res =
                                dl.add_url_with_options(&dl_url, &opts).await.map_err(|e| {
                                    (
                                        StatusCode::BAD_GATEWAY,
                                        format!("115 离线失败({offline_err})且下载器提交失败: {e}"),
                                    )
                                })?;
                            let eff_hash = if !sub_res.info_hash.trim().is_empty() {
                                sub_res.info_hash.trim().to_ascii_lowercase()
                            } else if !found.info_hash.trim().is_empty() {
                                found.info_hash.trim().to_ascii_lowercase()
                            } else {
                                extract_magnet_info_hash(&dl_url).unwrap_or_default()
                            };
                            if !eff_hash.is_empty()
                                && (input.tmdb_id > 0 || !input.canonical_title.trim().is_empty())
                            {
                                state.register_downloader_media_hint(
                                    &dl_id,
                                    &eff_hash,
                                    DownloaderMediaHintEntry {
                                        tmdb_id: input.tmdb_id,
                                        media_type: media_type.clone(),
                                        canonical_title: input.canonical_title.trim().to_owned(),
                                        original_title: input.canonical_title.trim().to_owned(),
                                        media_year: input.year,
                                        season_number: input.season_number.filter(|&s| s > 0),
                                        origin: origin.clone(),
                                        recorded_at: Utc::now().timestamp(),
                                    },
                                );
                            }
                            ("downloader".to_owned(), dl_id, eff_hash)
                        } else {
                            return Err((
                                StatusCode::BAD_GATEWAY,
                                format!("115 离线下载提交失败: {offline_err}"),
                            ));
                        }
                    }
                }
            } else if kind == "magnet"
                && let Some((dl_id, dl)) =
                    pick_downloader_for_transfer(state, &cfg, &input.downloader_id)
            {
                let opts = AddTorrentOptions {
                    save_path: (!input.target_dir.trim().is_empty())
                        .then(|| input.target_dir.trim().to_owned()),
                    tags: vec!["Lux".into(), origin.clone()],
                    ..Default::default()
                };
                let sub_res = dl
                    .add_url_with_options(&dl_url, &opts)
                    .await
                    .map_err(|e| (StatusCode::BAD_GATEWAY, format!("提交下载器失败: {e}")))?;
                let eff_hash = if !sub_res.info_hash.trim().is_empty() {
                    sub_res.info_hash.trim().to_ascii_lowercase()
                } else if !found.info_hash.trim().is_empty() {
                    found.info_hash.trim().to_ascii_lowercase()
                } else {
                    extract_magnet_info_hash(&dl_url).unwrap_or_default()
                };
                if !eff_hash.is_empty()
                    && (input.tmdb_id > 0 || !input.canonical_title.trim().is_empty())
                {
                    state.register_downloader_media_hint(
                        &dl_id,
                        &eff_hash,
                        DownloaderMediaHintEntry {
                            tmdb_id: input.tmdb_id,
                            media_type: media_type.clone(),
                            canonical_title: input.canonical_title.trim().to_owned(),
                            original_title: input.canonical_title.trim().to_owned(),
                            media_year: input.year,
                            season_number: input.season_number.filter(|&s| s > 0),
                            origin: origin.clone(),
                            recorded_at: Utc::now().timestamp(),
                        },
                    );
                }
                ("downloader".to_owned(), dl_id, eff_hash)
            } else {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    "未配置可用的 115 存储或下载器，无法提交离线任务".to_owned(),
                ));
            };

        // Match Go handoff (P0-5 / P1-25): NEVER pre-enqueue a `snapshot_id=0` pipeline job
        // before offline/BT download completes. The offline completion poller
        // (`poll_manual_offline_tracker`) or standalone downloader completion poller creates
        // the scoped `MediaPipelineJob` once files actually arrive.
        let pipeline_job_id: i64 = 0;

        state.emit_debounced_event(
            "downloads",
            json!({
                "action": "offline_submitted",
                "origin": origin,
                "kind": kind,
                "delivery": delivery,
                "target": delivery_target,
                "info_hash": info_hash,
                "pipeline_job_id": pipeline_job_id,
            }),
        );
        state.emit_system_log(
            "success",
            "download",
            format!(
                "[{origin}] 已通过 {delivery}（{delivery_target}）提交 {kind} 任务，下载完成后将自动进入整理流水线"
            ),
            Some(json!({
                "action": "shortcut.offline_submitted",
                "origin": origin,
                "kind": kind,
                "delivery": delivery,
                "info_hash": info_hash,
                "pipeline_job_id": pipeline_job_id,
            })),
        );

        return Ok(json!({
            "ok": true,
            "kind": kind,
            "delivery": delivery,
            "target": delivery_target,
            "info_hash": info_hash,
            "save_path": save_path,
            "pipeline_job_id": pipeline_job_id,
            "message": format!("已提交 {delivery} 任务，下载完成后将自动整理并刷新 STRM"),
        }));
    }

    // Case C: HTTP(S) torrent / PT URL (including redeemed payload_token) -> submit to downloader
    let lower_url = resolved_link.to_ascii_lowercase();
    if lower_url.starts_with("http://") || lower_url.starts_with("https://") {
        let Some((dl_id, dl)) = pick_downloader_for_transfer(state, &cfg, &input.downloader_id)
        else {
            return Err((
                StatusCode::BAD_GATEWAY,
                "未配置可用的下载器（qBittorrent / Transmission），无法投递种子链接".to_owned(),
            ));
        };
        let opts = AddTorrentOptions {
            save_path: (!input.target_dir.trim().is_empty())
                .then(|| input.target_dir.trim().to_owned()),
            tags: vec!["Lux".into(), origin.clone()],
            ..Default::default()
        };
        let sub_res = dl
            .add_url_with_options(&resolved_link, &opts)
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, format!("提交下载器失败: {e}")))?;
        let eff_hash = sub_res.info_hash.trim().to_ascii_lowercase();
        if !eff_hash.is_empty() && (input.tmdb_id > 0 || !input.canonical_title.trim().is_empty()) {
            state.register_downloader_media_hint(
                &dl_id,
                &eff_hash,
                DownloaderMediaHintEntry {
                    tmdb_id: input.tmdb_id,
                    media_type: media_type.clone(),
                    canonical_title: input.canonical_title.trim().to_owned(),
                    original_title: input.canonical_title.trim().to_owned(),
                    media_year: input.year,
                    season_number: input.season_number.filter(|&s| s > 0),
                    origin: origin.clone(),
                    recorded_at: Utc::now().timestamp(),
                },
            );
        }

        // Match Go handoff (P0-5 / P1-25): do NOT pre-enqueue `snapshot_id=0` pipeline jobs
        // before the BT downloader completes.
        let pipeline_job_id: i64 = 0;

        state.emit_debounced_event(
            "downloads",
            json!({
                "action": "torrent_submitted",
                "origin": origin,
                "downloader_id": dl_id,
                "info_hash": eff_hash,
                "pipeline_job_id": pipeline_job_id,
            }),
        );
        state.emit_system_log(
            "success",
            "download",
            format!("[{origin}] 已投递种子至下载器「{dl_id}」，下载完成后将自动进入整理流水线"),
            Some(json!({
                "action": "shortcut.torrent_submitted",
                "origin": origin,
                "downloader_id": dl_id,
                "info_hash": eff_hash,
                "pipeline_job_id": pipeline_job_id,
            })),
        );

        return Ok(json!({
            "ok": true,
            "kind": "torrent",
            "delivery": "downloader",
            "downloader_id": dl_id,
            "info_hash": eff_hash,
            "pipeline_job_id": pipeline_job_id,
            "message": format!("已投递至下载器「{dl_id}」，下载完成后将自动整理并刷新 STRM"),
        }));
    }

    Err((
        StatusCode::BAD_REQUEST,
        "不支持的链接格式，请提供 115 分享链接、磁力链接、ed2k 链接或种子检索令牌".to_owned(),
    ))
}

fn pick_downloader_for_transfer(
    state: &AppState,
    cfg: &HexgateConfig,
    explicit_id: &str,
) -> Option<(String, Arc<dyn hexgate_sources::DownloaderClient>)> {
    let want = explicit_id.trim();
    if !want.is_empty()
        && let Some(entry) = state.downloaders.get(want)
    {
        return Some((want.to_owned(), entry.value().clone()));
    }
    let default_id = cfg.subscription.default_downloader_id.trim();
    if !default_id.is_empty()
        && let Some(entry) = state.downloaders.get(default_id)
    {
        return Some((default_id.to_owned(), entry.value().clone()));
    }
    state
        .downloaders
        .iter()
        .next()
        .map(|e| (e.key().clone(), e.value().clone()))
}

// =============================================================================
// WeChat Work Callback Verification, Bidirectional Interaction Bot & Menu Sync
// =============================================================================

#[derive(Deserialize, Default)]
struct WeComCallbackQuery {
    #[serde(default)]
    key: String,
    #[serde(default)]
    msg_signature: String,
    #[serde(default)]
    timestamp: String,
    #[serde(default)]
    nonce: String,
    #[serde(default)]
    echostr: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct WeComInboundMessage {
    to_user_name: String,
    from_user_name: String,
    create_time: i64,
    msg_type: String,
    content: String,
    event: String,
    event_key: String,
    msg_id: String,
    agent_id: String,
}

fn unescape_xml_entities(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn extract_xml_tag_value(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rel_end = xml[start..].find(&close)?;
    let inner = xml[start..start + rel_end].trim();
    if let Some(cdata) = inner
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        return Some(cdata.to_owned());
    }
    Some(unescape_xml_entities(inner))
}

fn parse_wecom_xml(xml: &str) -> Result<WeComInboundMessage, String> {
    let trimmed = xml.trim();
    if trimmed.is_empty() || (!trimmed.contains("<xml") && !trimmed.contains("<MsgType>")) {
        return Err("无效的企业微信回调 XML 报文".into());
    }
    let msg = WeComInboundMessage {
        to_user_name: extract_xml_tag_value(trimmed, "ToUserName")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        from_user_name: extract_xml_tag_value(trimmed, "FromUserName")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        create_time: extract_xml_tag_value(trimmed, "CreateTime")
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0),
        msg_type: extract_xml_tag_value(trimmed, "MsgType")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        content: extract_xml_tag_value(trimmed, "Content")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        event: extract_xml_tag_value(trimmed, "Event")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        event_key: extract_xml_tag_value(trimmed, "EventKey")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        msg_id: extract_xml_tag_value(trimmed, "MsgId")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        agent_id: extract_xml_tag_value(trimmed, "AgentID")
            .or_else(|| extract_xml_tag_value(trimmed, "AgentId"))
            .unwrap_or_default()
            .trim()
            .to_owned(),
    };
    if msg.msg_type.is_empty() && msg.from_user_name.is_empty() {
        return Err("企业微信回调 XML 缺少 MsgType/FromUserName 字段".into());
    }
    Ok(msg)
}

fn wecom_allowed_users(app: &WeChatWorkAppNotificationConfig) -> Vec<String> {
    let mut raw_sources: Vec<String> = Vec::new();
    if !app.admin_users.trim().is_empty() {
        raw_sources.push(app.admin_users.clone());
    }
    for key in ["allowed_users", "touser", "to_user"] {
        if let Some(val) = app.extra.get(key) {
            if let Some(s) = val.as_str()
                && !s.trim().is_empty()
            {
                raw_sources.push(s.to_owned());
            } else if let Some(seq) = val.as_sequence() {
                for item in seq {
                    if let Some(s) = item.as_str()
                        && !s.trim().is_empty()
                    {
                        raw_sources.push(s.to_owned());
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for src in raw_sources {
        for part in src.split([',', '，', ';', '；', '|', '\n', '\r', '\t', ' ']) {
            let p = part.trim();
            if !p.is_empty() {
                out.push(p.to_owned());
            }
        }
    }
    out
}

fn wecom_sender_allowed(app: &WeChatWorkAppNotificationConfig, from_user: &str) -> bool {
    let sender = from_user.trim();
    if sender.is_empty() {
        return false;
    }
    let allowed = wecom_allowed_users(app);
    if allowed.is_empty() {
        return false;
    }
    allowed
        .iter()
        .any(|u| u == "*" || u.eq_ignore_ascii_case("@all") || u.eq_ignore_ascii_case(sender))
}

fn wecom_dedupe_key(msg: &WeComInboundMessage) -> String {
    let mid = msg.msg_id.trim();
    if !mid.is_empty() {
        mid.to_owned()
    } else {
        format!(
            "{}:{}:{}:{}",
            msg.from_user_name.trim(),
            msg.create_time,
            msg.event.trim(),
            msg.event_key.trim()
        )
    }
}

fn build_wecom_menu_payload() -> Value {
    let btn = |name: &str, key: &str| {
        json!({
            "type": "click",
            "name": name,
            "key": key,
        })
    };
    json!({
        "button": [
            {
                "name": "资源",
                "sub_button": [
                    btn("搜索资源", "hexgate_search"),
                    btn("转存115", "hexgate_transfer"),
                    btn("我的订阅", "hexgate_subscriptions"),
                ]
            },
            {
                "name": "管理",
                "sub_button": [
                    btn("系统状态", "hexgate_status"),
                    btn("任务状态", "hexgate_tasks"),
                    btn("最近错误", "hexgate_errors"),
                ]
            },
            {
                "name": "Lux",
                "sub_button": [
                    btn("打开面板", "hexgate_panel"),
                    btn("用户管理", "hexgate_users"),
                    btn("邀请码", "hexgate_invites"),
                    btn("使用帮助", "hexgate_help"),
                ]
            }
        ]
    })
}

fn wecom_menu_app_key(index: usize, app: &WeChatWorkAppNotificationConfig) -> String {
    let corp_id = app.corp_id.trim();
    let agent_id = app.agent_id.trim();
    if !corp_id.is_empty() || !agent_id.is_empty() {
        format!("{corp_id}\0{agent_id}")
    } else {
        format!("idx:{index}")
    }
}

fn wecom_menu_app_fingerprint(app: &WeChatWorkAppNotificationConfig) -> String {
    let joined = [
        app.corp_id.trim(),
        app.agent_id.trim(),
        app.secret.trim(),
        app.proxy_url.trim(),
        app.token.trim(),
        app.encoding_aes_key.trim(),
    ]
    .join("\0");
    hex::encode(Sha256::digest(joined.as_bytes()))
}

fn wecom_apps_changed(old_cfg: &HexgateConfig, new_cfg: &HexgateConfig) -> bool {
    type NormalizedWecomApp = (bool, String, String, String, String, String, String, String);
    let normalize = |cfg: &HexgateConfig| -> Vec<NormalizedWecomApp> {
        cfg.notification
            .wechat_work_apps
            .iter()
            .map(|a| {
                (
                    a.enabled,
                    a.corp_id.trim().to_owned(),
                    a.agent_id.trim().to_owned(),
                    a.secret.trim().to_owned(),
                    a.proxy_url.trim().to_owned(),
                    a.token.trim().to_owned(),
                    a.encoding_aes_key.trim().to_owned(),
                    a.admin_users.trim().to_owned(),
                )
            })
            .collect()
    };
    normalize(old_cfg) != normalize(new_cfg)
}

fn host_wecom_app_to_config(
    app: hexgate_core::HostWecomAppConfig,
) -> WeChatWorkAppNotificationConfig {
    let mut extra = std::collections::BTreeMap::new();
    let admin_users = app.admin_users.trim().to_owned();
    let to_user = app.to_user.trim();
    if admin_users.is_empty() && !to_user.is_empty() && !to_user.eq_ignore_ascii_case("@all") {
        extra.insert(
            "touser".to_owned(),
            serde_yaml_ng::Value::String(to_user.to_owned()),
        );
    }
    WeChatWorkAppNotificationConfig {
        name: app.name,
        enabled: app.enabled,
        corp_id: app.corp_id,
        agent_id: app.agent_id,
        secret: app.secret,
        proxy_url: app.proxy_url,
        token: app.token,
        encoding_aes_key: app.encoding_aes_key,
        admin_users,
        extra,
    }
}

pub(crate) async fn sync_wecom_menu_for_host_app_inner(
    state: &AppState,
    app: hexgate_core::HostWecomAppConfig,
) -> std::result::Result<(), String> {
    let cfg = host_wecom_app_to_config(app);
    sync_wecom_menu_for_app(state, &cfg).await
}

async fn sync_wecom_menu_for_app(
    state: &AppState,
    app: &WeChatWorkAppNotificationConfig,
) -> Result<(), String> {
    let menu = build_wecom_menu_payload();
    state
        .services
        .notifications
        .replace_wechat_work_app_menu(app, &menu)
        .await
        .map_err(|e| e.to_string())
}

async fn sync_wecom_menus(state: &AppState, cfg: &HexgateConfig, force: bool) -> Value {
    let host_apps = if let Some(bridge) = state.host_notifications() {
        bridge.list_wecom_apps().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let all_apps: Vec<WeChatWorkAppNotificationConfig> = cfg
        .notification
        .wechat_work_apps
        .iter()
        .cloned()
        .chain(host_apps.into_iter().map(host_wecom_app_to_config))
        .collect();

    let cache = WECOM_MENU_SYNCED_HASH.get_or_init(|| Mutex::new(HashMap::new()));
    let mut pending: Vec<(usize, WeChatWorkAppNotificationConfig, String, String)> = Vec::new();
    let mut active_keys = HashSet::new();
    let mut seen_pending = HashSet::new();

    if let Ok(mut guard) = cache.lock() {
        for (idx, app) in all_apps.iter().enumerate() {
            if !app.enabled
                || app.corp_id.trim().is_empty()
                || app.secret.trim().is_empty()
                || app.agent_id.trim().is_empty()
            {
                continue;
            }
            let key = wecom_menu_app_key(idx, app);
            active_keys.insert(key.clone());
            let fp = wecom_menu_app_fingerprint(app);
            if !force && guard.get(&key).is_some_and(|prev| prev == &fp) {
                continue;
            }
            if !seen_pending.insert(key.clone()) {
                continue;
            }
            pending.push((idx, app.clone(), key, fp));
        }
        guard.retain(|k, _| active_keys.contains(k));
    }

    let mut synced = 0usize;
    let mut failed = 0usize;
    let mut results = Vec::with_capacity(pending.len());

    for (idx, app, key, fp) in pending {
        let app_name = if app.name.trim().is_empty() {
            format!("应用 #{}", idx + 1)
        } else {
            app.name.trim().to_owned()
        };
        match sync_wecom_menu_for_app(state, &app).await {
            Ok(()) => {
                if let Ok(mut guard) = cache.lock() {
                    guard.insert(key, fp);
                }
                synced += 1;
                state.emit_system_log(
                    "info",
                    "wechatwork",
                    format!("已同步企业微信应用「{app_name}」自定义菜单"),
                    Some(json!({ "action": "wecom.menu_synced", "app_name": app_name })),
                );
                results.push(json!({
                    "index": idx,
                    "name": app_name,
                    "ok": true,
                }));
            }
            Err(err) => {
                failed += 1;
                state.emit_system_log(
                    "warn",
                    "wechatwork",
                    format!("同步企业微信应用「{app_name}」自定义菜单失败: {err}"),
                    Some(json!({
                        "action": "wecom.menu_sync_failed",
                        "app_name": app_name,
                        "error": err,
                    })),
                );
                results.push(json!({
                    "index": idx,
                    "name": app_name,
                    "ok": false,
                    "error": err,
                }));
            }
        }
    }

    json!({
        "ok": failed == 0,
        "synced": synced,
        "failed": failed,
        "results": results,
    })
}

#[derive(Deserialize, Default)]
struct SyncWeComMenuReq {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    destination_id: Option<String>,
}

async fn sync_wecom_menu_handler(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<SyncWeComMenuReq>>,
) -> Response {
    let cfg = state.config_snapshot();
    if let Some(Json(ref req)) = body
        && let Some(dest_id) = req
            .destination_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let Some(bridge) = state.host_notifications() else {
            return api_err(StatusCode::NOT_FOUND, "指定的企业微信应用不存在");
        };
        let app = match bridge.get_wecom_app(dest_id).await {
            Ok(Some(a)) => host_wecom_app_to_config(a),
            Ok(None) => return api_err(StatusCode::NOT_FOUND, "指定的企业微信应用不存在"),
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
        return match sync_wecom_menu_for_app(&state, &app).await {
            Ok(()) => api_ok(json!({
                "ok": true,
                "synced": 1,
                "failed": 0,
                "message": "企业微信自定义菜单已同步",
            })),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e),
        };
    }
    if let Some(Json(req)) = body
        && let Some(idx) = req.index
    {
        let Some(app) = cfg.notification.wechat_work_apps.get(idx) else {
            return api_err(StatusCode::NOT_FOUND, "指定的企业微信应用不存在");
        };
        return match sync_wecom_menu_for_app(&state, app).await {
            Ok(()) => {
                let cache = WECOM_MENU_SYNCED_HASH.get_or_init(|| Mutex::new(HashMap::new()));
                if let Ok(mut guard) = cache.lock() {
                    guard.insert(
                        wecom_menu_app_key(idx, app),
                        wecom_menu_app_fingerprint(app),
                    );
                }
                api_ok(json!({
                    "ok": true,
                    "synced": 1,
                    "failed": 0,
                    "message": "企业微信自定义菜单已同步",
                }))
            }
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e),
        };
    }

    let host_apps = if let Some(bridge) = state.host_notifications() {
        bridge.list_wecom_apps().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let enabled_count = cfg
        .notification
        .wechat_work_apps
        .iter()
        .filter(|a| {
            a.enabled
                && !a.corp_id.trim().is_empty()
                && !a.secret.trim().is_empty()
                && !a.agent_id.trim().is_empty()
        })
        .count()
        + host_apps
            .iter()
            .filter(|a| {
                a.enabled
                    && !a.corp_id.trim().is_empty()
                    && !a.secret.trim().is_empty()
                    && !a.agent_id.trim().is_empty()
            })
            .count();
    if enabled_count == 0 {
        return api_err(
            StatusCode::BAD_REQUEST,
            "没有已启用且配置完整的企业微信应用（需配置 CorpID / AgentID / Secret）",
        );
    }

    let report = sync_wecom_menus(&state, &cfg, true).await;
    if report["failed"].as_u64().unwrap_or(0) > 0 && report["synced"].as_u64().unwrap_or(0) == 0 {
        return (StatusCode::BAD_GATEWAY, Json(report)).into_response();
    }
    api_ok(report)
}

fn wecom_help_text() -> String {
    [
        "发送 115 分享链接 / 磁力 / ed2k：直接转存或离线并入库",
        "发送「订阅 片名」或「订阅 tv 12345」：一键追更订阅",
        "发送「追更 订阅ID」：立即定向搜源投递",
        "发送「搜 片名」或「search 片名」：跨源快速检索",
        "发送「体检」/「health」：订阅全链路体检",
        "发送「状态」/「status」：查看系统状态与资源概况",
        "发送「订阅」/「sub」：查看订阅列表（「sub run」全量巡检）",
        "发送「strm」/「整理」：立即触发 STRM 同步或媒体整理",
        "发送「115」/「账号」/「预算」：查看 115 账号与配额健康",
        "发送「任务」/「错误」/「回收」/「帮助」：运维快捷查询",
    ]
    .join("\n")
}

fn trim_wecom_prefix<'a>(content: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    let trimmed = content.trim();
    let lower = trimmed.to_ascii_lowercase();
    for p in prefixes {
        let p_low = p.to_ascii_lowercase();
        if lower.starts_with(&p_low) {
            let rest = trimmed[p.len()..].trim();
            if !rest.is_empty() {
                return Some(rest);
            }
        }
    }
    None
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut s: String = trimmed.chars().take(max_chars).collect();
        s.push('…');
        s
    }
}

async fn wecom_status_summary(state: &AppState, cfg: &HexgateConfig) -> String {
    let tele = state.telemetry.sample();
    let pool = state.pool115.stats();
    let drivers_count = state.drivers.list().len();
    let active_sessions = state.services.monitor.active_session_snapshots().len();
    let embedded_lux = state.is_embedded_in_lux() || state.host_catalog().is_some();
    let emby_configured =
        embedded_lux || (!cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty());
    let configured = pool.active_accounts > 0 || drivers_count > 0;
    let proxy_label = if is_native_playback_proxy_enabled(cfg) {
        "运行中 (Native Axum)"
    } else {
        "已停用"
    };
    let media_server_status = if embedded_lux {
        "媒体库：内置 Lux 直连"
    } else if emby_configured {
        "Emby：已配置"
    } else {
        "Emby：未配置"
    };
    format!(
        "Lux：{}\n302 代理：{}\n{}\n115 活跃账号：{} 个 | 存储驱动：{} 个\n正在播放：{} 路\nCPU：{:.1}% | 内存：{}/{} MB",
        if configured { "正常" } else { "未就绪" },
        proxy_label,
        media_server_status,
        pool.active_accounts,
        drivers_count,
        active_sessions,
        tele.cpu_percent,
        tele.memory_used_mb,
        tele.memory_total_mb,
    )
}

async fn wecom_115_accounts_summary(state: &AppState, cfg: &HexgateConfig) -> String {
    let debug_snap = state.pool115.debug_snapshot();
    let budgets = state.budgets.list_snapshots();
    let mut lines = Vec::new();

    if let Some(accounts) = debug_snap.get("accounts").and_then(Value::as_array) {
        for acct in accounts {
            let name = acct.get("name").and_then(Value::as_str).unwrap_or("未命名");
            let is_guest = acct
                .get("is_guest")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let avail = acct
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason = acct
                .get("disabled_reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            let role = if is_guest { "访客" } else { "主账号" };
            let st = if avail {
                "正常".to_owned()
            } else if !reason.is_empty() {
                format!("停用({reason})")
            } else {
                "停用".to_owned()
            };
            lines.push(format!("[{role}] {name}：{st}"));
        }
    }

    for b in budgets.iter().take(8) {
        let st = if b.background_blocked {
            "后台让路/冷却"
        } else {
            "正常"
        };
        if b.daily_budget > 0 {
            lines.push(format!(
                "配额 {}：{}/{}（后台上限 {}）| {}",
                b.account_name, b.used, b.daily_budget, b.background_limit, st
            ));
        } else {
            lines.push(format!(
                "配额 {}：已用 {}（不限）| {}",
                b.account_name, b.used, st
            ));
        }
    }

    if lines.is_empty() {
        let disabled_cnt = cfg
            .cookies
            .main_cookies
            .iter()
            .filter(|c| !c.enabled && !c.cookie.trim().is_empty())
            .count();
        if disabled_cnt > 0 {
            format!("当前无活跃 115 账号（有 {disabled_cnt} 个已停用配置）。")
        } else {
            "当前未配置可用的 115 账号。".to_owned()
        }
    } else {
        lines.join("\n")
    }
}

async fn wecom_subscriptions_summary(state: &AppState) -> String {
    let subs = match state.store.list_subscriptions().await {
        Ok(list) => list,
        Err(e) => return format!("查询订阅失败：{e}"),
    };
    if subs.is_empty() {
        return "当前暂无资源订阅。\n发送「搜 片名」搜索资源，或「sub run」触发巡检。".to_owned();
    }
    let mut lines = Vec::new();
    for sub in subs.iter().take(10) {
        let title = state
            .store
            .get_media_item(sub.media_item_id)
            .await
            .ok()
            .flatten()
            .map(|m| m.title)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("Media #{}", sub.media_item_id));
        let st = match sub.status.as_str() {
            "completed" => "收齐",
            "paused" => "暂停",
            _ => "追更",
        };
        lines.push(format!(
            "#{} [{}] {}",
            sub.id,
            st,
            truncate_chars(&title, 24)
        ));
    }
    lines.push("回复「sub run」或「追更」可立即触发订阅巡检。".to_owned());
    lines.join("\n")
}

async fn wecom_tasks_summary(state: &AppState, cfg: &HexgateConfig) -> String {
    let jobs = state
        .scheduler_bridge()
        .map(|b| b.list_jobs())
        .unwrap_or_else(|| build_scheduled_tasks_summary(cfg, state.is_embedded_in_lux()));
    if jobs.is_empty() {
        return "暂无计划任务。".to_owned();
    }
    let lines: Vec<String> = jobs
        .iter()
        .take(8)
        .map(|j| {
            let name = j
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("未命名任务");
            let enabled = j.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let next_at = j.get("next_at").and_then(Value::as_str).unwrap_or("-");
            format!(
                "{} [{}] · 下次 {}",
                name,
                if enabled { "启用" } else { "关闭" },
                truncate_chars(next_at, 19)
            )
        })
        .collect();
    lines.join("\n")
}

async fn wecom_errors_summary(state: &AppState) -> String {
    state.logs.flush().await;
    let entries = state
        .store
        .query_system_logs(SystemLogQuery {
            level: Some("error".into()),
            limit: Some(5),
            page: Some(1),
            include_total: Some(false),
            ..Default::default()
        })
        .await
        .map(|p| p.entries)
        .unwrap_or_default();
    if entries.is_empty() {
        return "最近没有错误日志。".to_owned();
    }
    entries
        .iter()
        .map(|e| {
            format!(
                "{} {}",
                truncate_chars(&e.time, 16),
                truncate_chars(&e.message, 80)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn wecom_pending_deletions_summary(state: &AppState) -> String {
    match state.store.list_pending_deletions(10).await {
        Ok(items) if !items.is_empty() => items
            .iter()
            .map(|it| format!("#{} {}", it.id, truncate_chars(&it.remote_path, 40)))
            .collect::<Vec<_>>()
            .join("\n"),
        Ok(_) => "延迟回收站当前为空。".to_owned(),
        Err(e) => format!("查询回收站失败：{e}"),
    }
}

async fn wecom_trigger_scheduler_job(
    state: &AppState,
    job_id: &str,
    label: &str,
) -> (String, String) {
    let Some(bridge) = state.scheduler_bridge() else {
        return (
            format!("{label}未就绪"),
            "后台调度器尚未初始化，请稍后重试或在控制台手动触发。".to_owned(),
        );
    };
    match bridge.trigger_job(job_id).await {
        Ok(res) => {
            let detail = res
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("已触发任务 {job_id}"));
            (format!("已触发{label}"), detail)
        }
        Err(e) => (format!("触发{label}失败"), e.to_string()),
    }
}

async fn wecom_subscription_health_summary(state: &AppState, cfg: &HexgateConfig) -> String {
    let subs = state.store.list_subscriptions().await.unwrap_or_default();
    let claims = state
        .store
        .list_episode_claims(100)
        .await
        .unwrap_or_default();
    let source_count = state.sources.len();
    let has_storage = !state.drivers.list().is_empty() || state.pool115.primary_driver().is_some();
    let has_tmdb = state.has_effective_tmdb_api_key();
    let embedded_lux_catalog = state.is_embedded_in_lux() || state.host_catalog().is_some();
    let has_emby = embedded_lux_catalog
        || (!cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty());
    let scheduler_enabled = cfg.subscription.effective_scheduler_enabled();

    let mut worst = "ok";
    let mut rows: Vec<(&str, &str, String)> = Vec::new();
    let mut push_check = |st: &'static str, label: &'static str, detail: String| {
        if st == "error" {
            worst = "error";
        } else if st == "warn" && worst != "error" {
            worst = "warn";
        }
        rows.push((st, label, detail));
    };

    if scheduler_enabled {
        push_check(
            "ok",
            "后台自动巡检",
            format!(
                "运行中（每 {} 分钟轮询被动源）",
                cfg.subscription.effective_feed_poll_interval_minutes()
            ),
        );
    } else {
        push_check("warn", "后台自动巡检", "已手动暂停".into());
    }
    if has_tmdb {
        push_check("ok", "TMDB 元数据", "API Key 已配置".into());
    } else {
        push_check("error", "TMDB 元数据", "尚未配置 TMDB API Key".into());
    }
    if has_storage {
        let storage_label = if !cfg.subscription.default_storage_id.trim().is_empty() {
            cfg.subscription.default_storage_id.trim().to_owned()
        } else {
            state
                .drivers
                .list()
                .first()
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "115".into())
        };
        push_check("ok", "目标云盘落点", format!("已就绪（{storage_label}）"));
    } else {
        push_check("error", "目标云盘落点", "尚未启用云盘存储实例".into());
    }
    if embedded_lux_catalog {
        push_check("ok", "Lux 媒体库直连对账", "已内置直连 Lux 媒体库".into());
    } else if has_emby {
        push_check("ok", "Emby 影子库对账", "已接入 Emby".into());
    } else {
        push_check("warn", "Emby 影子库对账", "未配置 Emby 连接".into());
    }
    if source_count > 0 {
        push_check(
            "ok",
            "资源获取通道",
            format!("已启用 {source_count} 个外部源"),
        );
    } else {
        push_check("warn", "资源获取通道", "尚未启用外部资源源插件".into());
    }
    push_check(
        "ok",
        "订阅与防重锁",
        format!("追踪 {} 项订阅 · {} 条活跃锁定", subs.len(), claims.len()),
    );

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(format!("总体状态：{}", worst.to_ascii_uppercase()));
    for (st, label, detail) in rows {
        let icon = match st {
            "error" => "❌",
            "warn" => "⚠️",
            _ => "✅",
        };
        lines.push(format!("{icon} {label}：{}", truncate_chars(&detail, 45)));
    }
    lines.join("\n")
}

#[derive(Debug, Default, Clone)]
struct WeComReply {
    title: String,
    content: String,
    link: String,
    image: String,
}

impl WeComReply {
    fn text(title: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            content: content.into(),
            link: String::new(),
            image: String::new(),
        }
    }

    fn with_link(mut self, link: impl Into<String>) -> Self {
        self.link = link.into();
        self
    }

    fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = image.into();
        self
    }
}

fn tmdb_wecom_cover_url(backdrop_path: &str, poster_path: &str) -> String {
    let normalize = |raw: &str, size: &str| -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return Some(trimmed.to_owned());
        }
        let clean = trimmed.trim_start_matches('/');
        (!clean.is_empty()).then(|| format!("https://image.tmdb.org/t/p/{size}/{clean}"))
    };
    normalize(backdrop_path, "w780")
        .or_else(|| normalize(poster_path, "w500"))
        .unwrap_or_default()
}

async fn wecom_quick_subscribe(state: &AppState, cfg: &HexgateConfig, arg: &str) -> WeComReply {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return WeComReply::text("⚠️ 订阅失败", "请发送「订阅 片名」或「订阅 tv TMDB_ID」。");
    }

    let mut kind = String::new();
    let mut tmdb_id: i64 = 0;
    let mut matched_title = String::new();
    let mut matched_original_title = String::new();
    let mut matched_year: i64 = 0;
    let mut matched_release_date = String::new();
    let mut matched_poster_path = String::new();
    let mut matched_backdrop_path = String::new();

    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    if fields.len() == 2 {
        let k = fields[0].to_ascii_lowercase();
        let parsed_kind = match k.as_str() {
            "movie" | "电影" => Some("movie"),
            "tv" | "剧集" | "剧" => Some("tv"),
            _ => None,
        };
        if let Some(pk) = parsed_kind
            && let Ok(id) = fields[1].parse::<i64>()
            && id > 0
        {
            kind = pk.to_owned();
            tmdb_id = id;
        }
    }

    let tmdb_cli = state.shared_tmdb_client();
    if tmdb_id == 0 {
        let Some(ref tmdb) = tmdb_cli else {
            return WeComReply::text(
                "⚠️ 订阅失败",
                "尚未配置 TMDB API Key，无法按片名检索；请发送「订阅 tv TMDB_ID」或先配置 TMDB。",
            );
        };
        let mut hits = tmdb
            .search_options("movie", trimmed, None)
            .await
            .unwrap_or_default();
        if hits.is_empty() {
            hits = tmdb
                .search_options("tv", trimmed, None)
                .await
                .unwrap_or_default();
        }
        let Some(first) = hits.into_iter().next() else {
            return WeComReply::text(
                "⚠️ 订阅失败",
                format!(
                    "未找到「{trimmed}」的 TMDB 条目，请尝试精确片名或发送「订阅 tv TMDB_ID」。"
                ),
            );
        };
        kind = if first.media_type.eq_ignore_ascii_case("tv") {
            "tv".into()
        } else {
            "movie".into()
        };
        tmdb_id = first.tmdb_id;
        matched_title = first.title;
        matched_original_title = first.original_title;
        matched_year = first.year.unwrap_or(0) as i64;
        matched_release_date = first.release_date;
        matched_poster_path = first.poster_path;
        matched_backdrop_path = first.backdrop_path;
    }

    // Reuse existing subscription for `(kind, tmdb_id)` matching Go `CreateSubscription`
    if let Ok(Some(existing_id)) = sqlx::query_scalar::<_, i64>(
        r#"SELECT s.id FROM subscriptions s
           JOIN media_items m ON m.id = s.media_item_id
           WHERE LOWER(m.kind) = LOWER(?) AND m.tmdb_id = ?
           ORDER BY s.id DESC LIMIT 1"#,
    )
    .bind(&kind)
    .bind(tmdb_id)
    .fetch_optional(state.store.pool())
    .await
    {
        let sub = state
            .store
            .get_subscription(existing_id)
            .await
            .ok()
            .flatten();
        let media = match sub.as_ref() {
            Some(s) => state
                .store
                .get_media_item(s.media_item_id)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let wanted = state
            .store
            .list_wanted_items(existing_id)
            .await
            .unwrap_or_default();
        let total = wanted.len();
        let fulfilled = wanted.iter().filter(|w| w.status == "fulfilled").count();
        let missing = total.saturating_sub(fulfilled);
        let title = media
            .as_ref()
            .map(|m| m.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("TMDB #{tmdb_id}"));
        let year = media.as_ref().map(|m| m.year).unwrap_or(0);
        let storage_label = sub
            .as_ref()
            .map(|s| s.target_storage_id.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "默认云盘".into());
        let cover = media
            .as_ref()
            .map(|m| tmdb_wecom_cover_url(&m.backdrop_path, &m.poster_path))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| tmdb_wecom_cover_url(&matched_backdrop_path, &matched_poster_path));
        return WeComReply::text(
            format!("♻️ 已复用订阅 · {title}"),
            format!(
                "#{existing_id}《{title}》({year})\n进度：{fulfilled}/{total} 已入库（缺口 {missing}）\n目标云盘：{storage_label}\n回复「追更 {existing_id}」可立即触发搜源。"
            ),
        )
        .with_image(cover);
    }

    let mut seasons_episodes: Vec<(i64, i64)> = Vec::new();
    let mut media_seasons_to_save: Vec<MediaSeasonRow> = Vec::new();
    let media = if let Some(ref tmdb) = tmdb_cli
        && let Ok(det) = tmdb.fetch_subscription_details(&kind, tmdb_id).await
    {
        if kind == "tv" {
            for s in &det.seasons {
                if s.season_number <= 0 {
                    continue;
                }
                let ep_count = (s.episode_count.max(s.episodes.len() as i32) as i64).max(1);
                media_seasons_to_save.push(MediaSeasonRow {
                    id: 0,
                    media_item_id: 0,
                    season_number: s.season_number as i64,
                    name: s.name.clone(),
                    air_date: s.air_date.clone(),
                    episode_count: ep_count,
                    episodes_json: serde_json::to_string(&s.episodes)
                        .unwrap_or_else(|_| "[]".into()),
                    created_at: String::new(),
                    updated_at: String::new(),
                });
                seasons_episodes.push((s.season_number as i64, ep_count));
            }
        }
        MediaItemRow {
            id: 0,
            kind: kind.clone(),
            tmdb_id: det.tmdb_id,
            imdb_id: det.imdb_id,
            douban_id: String::new(),
            title: if det.title.trim().is_empty() {
                format!("TMDB #{tmdb_id}")
            } else {
                det.title
            },
            original_title: det.original_title,
            year: det.year.unwrap_or(0) as i64,
            status: det.status,
            release_date: det.release_date,
            poster_path: det.poster_path,
            backdrop_path: det.backdrop_path,
            created_at: String::new(),
            updated_at: String::new(),
        }
    } else {
        if kind == "tv" {
            seasons_episodes.push((1, 1));
        }
        MediaItemRow {
            id: 0,
            kind: kind.clone(),
            tmdb_id,
            imdb_id: String::new(),
            douban_id: String::new(),
            title: if !matched_title.trim().is_empty() {
                matched_title
            } else {
                format!("TMDB #{tmdb_id}")
            },
            original_title: matched_original_title,
            year: matched_year,
            status: String::new(),
            release_date: matched_release_date,
            poster_path: matched_poster_path,
            backdrop_path: matched_backdrop_path,
            created_at: String::new(),
            updated_at: String::new(),
        }
    };

    let target_storage = if !cfg.subscription.default_storage_id.trim().is_empty() {
        cfg.subscription.default_storage_id.trim().to_owned()
    } else {
        "115".to_owned()
    };

    let sub_id = match state
        .subscription
        .subscribe_media(&media, &seasons_episodes, &target_storage)
        .await
    {
        Ok(id) => id,
        Err(e) => return WeComReply::text("⚠️ 订阅失败", e.to_string()),
    };

    if let Ok(Some(sub)) = state.store.get_subscription(sub_id).await {
        if !media_seasons_to_save.is_empty() {
            for ms in &mut media_seasons_to_save {
                ms.media_item_id = sub.media_item_id;
            }
            let _ = state
                .store
                .upsert_media_seasons(sub.media_item_id, &media_seasons_to_save)
                .await;
        }
        let follow_future = if kind == "tv" { 1_i64 } else { 0_i64 };
        let _ = sqlx::query(
            "UPDATE subscriptions SET follow_future = ?, upgrade_enabled = 1, updated_at = ? WHERE id = ?",
        )
        .bind(follow_future)
        .bind(Utc::now().to_rfc3339())
        .bind(sub_id)
        .execute(state.store.pool())
        .await;
    }

    let wanted = state
        .store
        .list_wanted_items(sub_id)
        .await
        .unwrap_or_default();
    let total = wanted.len();
    let fulfilled = wanted.iter().filter(|w| w.status == "fulfilled").count();
    let missing = total.saturating_sub(fulfilled);
    let storage_label = if target_storage.trim().is_empty() {
        "默认云盘"
    } else {
        target_storage.as_str()
    };

    state.emit_topic_event(
        "subscriptions",
        json!({ "action": "created", "subscription_id": sub_id, "origin": "wechatwork" }),
    );
    let cover = tmdb_wecom_cover_url(&media.backdrop_path, &media.poster_path);
    WeComReply::text(
        format!("✅ 已创建订阅 · {}", media.title),
        format!(
            "#{sub_id}《{}》({})\n进度：{fulfilled}/{total} 已入库（缺口 {missing}）\n目标云盘：{storage_label}\n回复「追更 {sub_id}」可立即触发搜源。",
            media.title, media.year
        ),
    )
    .with_image(cover)
}

async fn wecom_search_subscription_by_id(state: &AppState, arg: &str) -> (String, String) {
    let Ok(sub_id) = arg.trim().parse::<i64>() else {
        return (
            "参数错误".into(),
            "请发送「追更 订阅ID」，例如：追更 1".into(),
        );
    };
    if sub_id <= 0 {
        return (
            "参数错误".into(),
            "请发送「追更 订阅ID」，例如：追更 1".into(),
        );
    }

    let sub = match state.store.get_subscription(sub_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return ("搜源失败".into(), format!("订阅 #{sub_id} 不存在")),
        Err(e) => return ("搜源失败".into(), e.to_string()),
    };
    let media = state
        .store
        .get_media_item(sub.media_item_id)
        .await
        .ok()
        .flatten();
    let title = media
        .as_ref()
        .map(|m| m.title.clone())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| format!("订阅 #{sub_id}"));
    let tmdb_id = media.as_ref().map(|m| m.tmdb_id).unwrap_or(0);
    let imdb_id = media
        .as_ref()
        .map(|m| m.imdb_id.clone())
        .unwrap_or_default();
    let media_type = media
        .as_ref()
        .map(|m| m.kind.clone())
        .filter(|k| !k.trim().is_empty())
        .unwrap_or_else(|| "tv".into());

    let query = SearchQuery {
        keyword: title.clone(),
        tmdb_id: (tmdb_id > 0).then_some(tmdb_id),
        imdb_id: (!imdb_id.trim().is_empty()).then_some(imdb_id),
        media_type,
        ..Default::default()
    };

    let sources: Vec<Arc<dyn hexgate_sources::ResourceSource>> =
        state.sources.iter().map(|e| e.value().clone()).collect();
    let queried_sources = sources.len();
    let search_futs = sources.into_iter().map(|src| {
        let q = query.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(12), src.search(&q))
                .await
                .ok()
                .and_then(|res| res.ok())
                .unwrap_or_default()
        }
    });
    let live_batches = join_all(search_futs).await;

    let mut seen_fp = HashSet::new();
    let mut candidates: Vec<CandidateInput> = Vec::new();
    for batch in live_batches {
        for cand in batch {
            let key = if !cand.fingerprint.trim().is_empty() {
                cand.fingerprint.trim().to_owned()
            } else {
                format!("{}|{}", cand.source_kind, cand.download_url)
            };
            if seen_fp.insert(key) {
                candidates.push(cand);
            }
        }
    }

    if let Ok(cached_rows) = state
        .store
        .list_resource_candidates(None, None, (tmdb_id > 0).then_some(tmdb_id), 200)
        .await
    {
        for row in cached_rows {
            let cand = CandidateInput::from(&row);
            let key = if !cand.fingerprint.trim().is_empty() {
                cand.fingerprint.trim().to_owned()
            } else {
                format!("{}|{}", cand.source_kind, cand.download_url)
            };
            if seen_fp.insert(key) {
                candidates.push(cand);
            }
        }
    }
    let fetched_items = candidates.len();

    match crate::routes::organizer_sub::execute_subscription_dispatch(
        state,
        sub_id,
        tmdb_id,
        &candidates,
        &QualityPreference::default(),
    )
    .await
    {
        Ok(outcome) => (
            format!("搜源完成：{title}"),
            format!(
                "查询源：{queried_sources} · 抓取：{fetched_items} · 命中：{} · 本轮投递：{} 单元",
                outcome.best_candidates.len(),
                outcome.delivered_count
            ),
        ),
        Err(e) => ("搜源失败".into(), e.to_string()),
    }
}

async fn wecom_quick_search(state: &AppState, keyword: &str) -> WeComReply {
    let kw = keyword.trim();
    if kw.is_empty() {
        return WeComReply::text("🧭 使用帮助", wecom_help_text());
    }
    let query = SearchQuery {
        keyword: kw.to_owned(),
        ..Default::default()
    };
    let hits = search_active_sources_parallel(state, &query, 8).await;
    if !hits.is_empty() {
        let mut lines = Vec::with_capacity(hits.len() + 1);
        for (i, h) in hits.iter().enumerate() {
            let size_part = if h.size.is_empty() {
                String::new()
            } else {
                format!(" · {}", h.size)
            };
            let share_hint = if !h.share_code.is_empty() {
                format!(" [115:{}]", h.share_code)
            } else {
                format!(" [{}]", h.kind)
            };
            lines.push(format!(
                "{}. [{}]{} {}{}",
                i + 1,
                h.source,
                share_hint,
                truncate_chars(&h.title, 42),
                size_part
            ));
        }
        lines.push("提示：直接发送 115 分享链接或磁力/ed2k 可一键转存入库。".to_owned());
        return WeComReply::text(format!("🔍 搜索结果 · {kw}"), lines.join("\n"));
    }

    // TMDB fallback matching Go `handleWeChatWorkSearchOrHelp`
    if let Some(tmdb) = state.shared_tmdb_client() {
        let mut tmdb_hits = tmdb
            .search_options("movie", kw, None)
            .await
            .unwrap_or_default();
        if tmdb_hits.is_empty() {
            tmdb_hits = tmdb
                .search_options("tv", kw, None)
                .await
                .unwrap_or_default();
        }
        if !tmdb_hits.is_empty() {
            let top_cover = tmdb_hits
                .first()
                .map(|m| tmdb_wecom_cover_url(&m.backdrop_path, &m.poster_path))
                .unwrap_or_default();
            let lines: Vec<String> = tmdb_hits
                .iter()
                .take(5)
                .map(|m| {
                    let kind = if m.media_type == "tv" {
                        "剧集"
                    } else {
                        "电影"
                    };
                    let year_str = m.year.map(|y| format!(" ({y})")).unwrap_or_default();
                    format!("· [{kind}] {}{} · TMDB:{}", m.title, year_str, m.tmdb_id)
                })
                .collect();
            return WeComReply::text(format!("🎬 TMDB 搜索 · {kw}"), lines.join("\n"))
                .with_image(top_cover);
        }
    }

    WeComReply::text(
        "🔍 搜索无结果",
        format!("未找到「{kw}」的可用资源。\n发送 115 分享链接或磁力/ed2k 可直接转存入库。"),
    )
}

async fn dispatch_wecom_message(
    state: &AppState,
    cfg: &HexgateConfig,
    msg: &WeComInboundMessage,
) -> Option<WeComReply> {
    let msg_type = msg.msg_type.trim().to_ascii_lowercase();

    if msg_type == "event" {
        let ev = msg.event.trim().to_ascii_lowercase();
        let key = msg.event_key.trim();
        if ev != "click" && key.is_empty() {
            return None;
        }
        let public_base = notification_public_base_url(cfg).unwrap_or_default();
        let make_link = |title: &str, path: &str| -> WeComReply {
            if public_base.is_empty() {
                WeComReply::text(title, "请先配置 system.public_host 或 system.host。")
            } else {
                let full = format!("{public_base}{path}");
                WeComReply::text(title, format!("点击下方卡片打开：{full}")).with_link(full)
            }
        };
        let reply = match key.to_ascii_lowercase().as_str() {
            "hexgate_search" | "search" => WeComReply::text(
                "🔍 搜索资源",
                "请直接发送电影/剧集名称，或发送「搜 关键词」。",
            ),
            "hexgate_transfer" | "transfer" => WeComReply::text(
                "📥 转存 115",
                "请直接发送 115 分享链接、磁力链接或 ed2k 链接。",
            ),
            "hexgate_subscriptions" | "sub" | "subscriptions" => {
                WeComReply::text("📌 我的订阅", wecom_subscriptions_summary(state).await)
            }
            "hexgate_status" | "status" => {
                WeComReply::text("📊 系统状态", wecom_status_summary(state, cfg).await)
            }
            "hexgate_tasks" | "tasks" => {
                WeComReply::text("⚙️ 任务状态", wecom_tasks_summary(state, cfg).await)
            }
            "hexgate_errors" | "errors" => {
                WeComReply::text("🚨 最近错误", wecom_errors_summary(state).await)
            }
            "hexgate_panel" => make_link("🏠 Lux 面板", "/"),
            "hexgate_users" => make_link("👥 用户管理", "/monitor?section=management&tab=users"),
            "hexgate_invites" => make_link("🎟️ 邀请码", "/monitor?section=management&tab=invites"),
            "hexgate_strm" | "strm" => {
                let (t, c) = wecom_trigger_scheduler_job(state, "strm:0", "STRM 同步").await;
                WeComReply::text(t, c)
            }
            "hexgate_organize" | "organize" => {
                let (t, c) = wecom_trigger_scheduler_job(state, "organizer:0", "媒体整理").await;
                WeComReply::text(t, c)
            }
            _ => WeComReply::text("🧭 使用帮助", wecom_help_text()),
        };
        return Some(reply);
    }

    if msg_type != "text" {
        return Some(WeComReply::text(
            "ℹ️ 暂不支持",
            "请发送 115 分享链接、磁力/ed2k 或命令关键词（发送「帮助」查看命令）。",
        ));
    }

    let content = msg.content.trim();
    if content.is_empty() {
        return None;
    }

    // 1. Direct 115 share link, magnet, or ed2k -> automatic transfer/offline + MediaPipelineJob
    let inspected = inspect_resource_links(content);
    if !inspected.is_empty() {
        return match execute_unified_transfer(
            state,
            UnifiedTransferInput {
                link: content.to_owned(),
                origin: "wechatwork".to_owned(),
                ..Default::default()
            },
        )
        .await
        {
            Ok(res) => {
                let save_path = res
                    .get("save_path")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_TRANSFER_INBOX_DIR);
                let job_id = res
                    .get("pipeline_job_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let kind = res.get("kind").and_then(Value::as_str).unwrap_or("link");
                Some(WeComReply::text(
                    "📥 转存/离线已受理",
                    format!("类型：{kind}\n保存目录：{save_path}\n媒体流水线：#{job_id}"),
                ))
            }
            Err((_, err)) => Some(WeComReply::text("❌ 转存失败", err)),
        };
    }

    let lower = content.to_ascii_lowercase();
    match lower.as_str() {
        "帮助" | "help" => return Some(WeComReply::text("🧭 使用帮助", wecom_help_text())),
        "状态" | "status" => {
            return Some(WeComReply::text(
                "📊 系统状态",
                wecom_status_summary(state, cfg).await,
            ));
        }
        "任务" | "tasks" => {
            return Some(WeComReply::text(
                "⚙️ 任务状态",
                wecom_tasks_summary(state, cfg).await,
            ));
        }
        "错误" | "errors" => {
            return Some(WeComReply::text(
                "🚨 最近错误",
                wecom_errors_summary(state).await,
            ));
        }
        "115" | "账号" | "预算" | "budget" => {
            return Some(WeComReply::text(
                "☁️ 115 账号与配额",
                wecom_115_accounts_summary(state, cfg).await,
            ));
        }
        "回收" | "待删除" | "deletions" => {
            return Some(WeComReply::text(
                "🗑️ 延迟回收站",
                wecom_pending_deletions_summary(state).await,
            ));
        }
        "订阅" | "sub" | "subs" | "subscriptions" => {
            return Some(WeComReply::text(
                "📌 我的订阅",
                wecom_subscriptions_summary(state).await,
            ));
        }
        "体检" | "health" => {
            return Some(WeComReply::text(
                "🩺 订阅全链路体检",
                wecom_subscription_health_summary(state, cfg).await,
            ));
        }
        "追更" | "sub run" | "订阅 触发" | "触发订阅" => {
            let (t, c) = wecom_trigger_scheduler_job(state, "subscription_sweep", "订阅巡检").await;
            return Some(WeComReply::text(t, c));
        }
        "strm" => {
            let (t, c) = wecom_trigger_scheduler_job(state, "strm:0", "STRM 同步").await;
            return Some(WeComReply::text(t, c));
        }
        "整理" | "organize" => {
            let (t, c) = wecom_trigger_scheduler_job(state, "organizer:0", "媒体整理").await;
            return Some(WeComReply::text(t, c));
        }
        _ => {}
    }

    if let Some(arg) = trim_wecom_prefix(content, &["strm "]) {
        let idx = arg.parse::<usize>().unwrap_or(0);
        let (t, c) = wecom_trigger_scheduler_job(state, &format!("strm:{idx}"), "STRM 同步").await;
        return Some(WeComReply::text(t, c));
    }

    if let Some(arg) = trim_wecom_prefix(content, &["整理 ", "organize "]) {
        let idx = arg.parse::<usize>().unwrap_or(0);
        let (t, c) =
            wecom_trigger_scheduler_job(state, &format!("organizer:{idx}"), "媒体整理").await;
        return Some(WeComReply::text(t, c));
    }

    // P1-36: `订阅 <片名 | tv/movie TMDB_ID>` creates/reuses a subscription directly.
    if let Some(arg) = trim_wecom_prefix(content, &["订阅 ", "sub "]) {
        let low_arg = arg.to_ascii_lowercase();
        if matches!(low_arg.as_str(), "run" | "trigger" | "触发" | "巡检") {
            let (t, c) = wecom_trigger_scheduler_job(state, "subscription_sweep", "订阅巡检").await;
            return Some(WeComReply::text(t, c));
        }
        return Some(wecom_quick_subscribe(state, cfg, arg).await);
    }

    // P1-36: `追更 <id>` runs targeted search & dispatch for that specific subscription.
    if let Some(arg) = trim_wecom_prefix(content, &["追更 ", "搜源 ", "searchsub "]) {
        let low_arg = arg.to_ascii_lowercase();
        if matches!(low_arg.as_str(), "run" | "trigger" | "触发" | "巡检") {
            let (t, c) = wecom_trigger_scheduler_job(state, "subscription_sweep", "订阅巡检").await;
            return Some(WeComReply::text(t, c));
        }
        let (t, c) = wecom_search_subscription_by_id(state, arg).await;
        return Some(WeComReply::text(t, c));
    }

    if let Some(kw) = trim_wecom_prefix(content, &["搜 ", "搜索 ", "search "]) {
        return Some(wecom_quick_search(state, kw).await);
    }

    // Default: search across active sources / TMDB, falling back to help when unconfigured
    if !state.sources.is_empty() || state.shared_tmdb_client().is_some() {
        Some(wecom_quick_search(state, content).await)
    } else {
        Some(WeComReply::text("🧭 使用帮助", wecom_help_text()))
    }
}

async fn handle_wecom_interaction(
    state: AppState,
    app: WeChatWorkAppNotificationConfig,
    plain_xml: String,
) {
    let app_name = if app.name.trim().is_empty() {
        "未命名".to_owned()
    } else {
        app.name.trim().to_owned()
    };

    let msg = match parse_wecom_xml(&plain_xml) {
        Ok(m) => m,
        Err(err) => {
            state.emit_system_log(
                "warn",
                "wechatwork",
                format!("解析企业微信应用「{app_name}」回调 XML 失败: {err}"),
                Some(json!({ "action": "wecom.parse_failed", "app_name": app_name })),
            );
            return;
        }
    };

    if !wecom_sender_allowed(&app, &msg.from_user_name) {
        state.emit_system_log(
            "warn",
            "wechatwork",
            format!(
                "已拒绝未授权企业微信用户「{}」向应用「{app_name}」发起交互",
                if msg.from_user_name.is_empty() {
                    "空"
                } else {
                    &msg.from_user_name
                }
            ),
            Some(json!({
                "action": "wecom.unauthorized",
                "app_name": app_name,
                "from_user": msg.from_user_name,
            })),
        );
        return;
    }

    let dedupe_key = wecom_dedupe_key(&msg);
    if state.check_and_mark_wecom_msg_dedupe(&dedupe_key) {
        return;
    }

    let cfg = state.config_snapshot();
    let Some(mut dispatched) = dispatch_wecom_message(&state, &cfg, &msg).await else {
        return;
    };
    if dispatched.link.trim().is_empty()
        && let Some(base) = notification_public_base_url(&cfg)
    {
        dispatched.link = base;
    }

    let title = dispatched.title.clone();
    let reply = RichNotificationMessage {
        title: dispatched.title,
        content: dispatched.content,
        image: dispatched.image,
        icon: String::new(),
        link: dispatched.link,
    };
    if let Err(err) = state
        .services
        .notifications
        .send_wechat_work_app_to(&app, &msg.from_user_name, &reply)
        .await
    {
        state.emit_system_log(
            "warn",
            "wechatwork",
            format!(
                "回复企业微信用户「{}」消息失败（标题：{title}）: {err}",
                msg.from_user_name
            ),
            Some(json!({
                "action": "wecom.reply_failed",
                "app_name": app_name,
                "from_user": msg.from_user_name,
                "title": title,
            })),
        );
    }
}

async fn load_wecom_app(
    state: &AppState,
    target: &str,
) -> Result<WeChatWorkAppNotificationConfig, Response> {
    let target = target.trim();
    let app = if let Some(bridge) = state.host_notifications() {
        if let Ok(Some(host_app)) = bridge.get_wecom_app(target).await {
            host_wecom_app_to_config(host_app)
        } else if let Ok(index) = target.parse::<usize>() {
            let legacy = {
                let cfg = state.config.read();
                cfg.notification.wechat_work_apps.get(index).cloned()
            };
            if let Some(a) = legacy {
                a
            } else if let Some(host_app) = bridge
                .list_wecom_apps()
                .await
                .ok()
                .and_then(|list| list.into_iter().nth(index))
            {
                host_wecom_app_to_config(host_app)
            } else {
                return Err((StatusCode::NOT_FOUND, "wechat work app not found").into_response());
            }
        } else {
            return Err((StatusCode::NOT_FOUND, "wechat work app not found").into_response());
        }
    } else if let Ok(index) = target.parse::<usize>() {
        let cfg = state.config.read();
        let Some(a) = cfg.notification.wechat_work_apps.get(index).cloned() else {
            return Err((StatusCode::NOT_FOUND, "wechat work app not found").into_response());
        };
        a
    } else {
        return Err((StatusCode::NOT_FOUND, "wechat work app not found").into_response());
    };
    // P1-36: Reject callbacks targeting a disabled WeChat Work app.
    if !app.enabled {
        return Err((StatusCode::FORBIDDEN, "wechat work app is disabled").into_response());
    }
    if app.token.trim().is_empty() || app.encoding_aes_key.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Token or EncodingAESKey not configured",
        )
            .into_response());
    }
    Ok(app)
}

async fn wechatwork_callback_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(target): Path<String>,
    Query(q): Query<WeComCallbackQuery>,
) -> Response {
    if let Err(resp) = verify_scoped_token_or_admin(
        &state,
        &headers,
        Some(&q.key),
        hexgate_core::HostApiTokenScope::Webhook,
    )
    .await
    {
        return resp;
    }
    let app = match load_wecom_app(&state, &target).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    match decrypt_wechat_work_callback_with_corp_id(
        &app.token,
        &app.encoding_aes_key,
        &q.msg_signature,
        &q.timestamp,
        &q.nonce,
        &q.echostr,
        &app.corp_id,
    ) {
        Ok(plain) => (StatusCode::OK, plain).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn wechatwork_callback_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(target): Path<String>,
    Query(q): Query<WeComCallbackQuery>,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_scoped_token_or_admin(
        &state,
        &headers,
        Some(&q.key),
        hexgate_core::HostApiTokenScope::Webhook,
    )
    .await
    {
        return resp;
    }
    let app = match load_wecom_app(&state, &target).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if body.len() > MAX_WECOM_CALLBACK_BODY_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    }
    let xml_str = String::from_utf8_lossy(&body);
    let encrypted = match extract_wechat_work_xml_encrypt(&xml_str) {
        Ok(enc) => enc,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    match decrypt_wechat_work_callback_with_corp_id(
        &app.token,
        &app.encoding_aes_key,
        &q.msg_signature,
        &q.timestamp,
        &q.nonce,
        &encrypted,
        &app.corp_id,
    ) {
        Ok(plain) => {
            let app_name = if app.name.trim().is_empty() {
                target.clone()
            } else {
                app.name.trim().to_owned()
            };
            state.emit_system_log(
                "info",
                "wechatwork",
                format!(
                    "已接收企业微信应用「{app_name}」回调消息（{} 字节）",
                    plain.len()
                ),
                Some(json!({
                    "action": "wecom.callback_received",
                    "app_target": target,
                    "app_name": app_name,
                    "bytes": plain.len(),
                })),
            );
            // Promptly ACK within WeCom's 5s timeout and execute bidirectional command + reply asynchronously.
            let state_bg = state.clone();
            tokio::spawn(async move {
                handle_wecom_interaction(state_bg, app, plain).await;
            });
            (StatusCode::OK, "success").into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

// =============================================================================
// iOS Shortcuts (Search / Unified Transfer / Config-Only Token Lifecycle)
// =============================================================================

#[derive(Deserialize, Default)]
struct ShortcutSearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    query: String,
    #[serde(default, rename = "type")]
    media_type: String,
    #[serde(default)]
    year: Option<i32>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    token: String,
}

fn verify_shortcut_token(
    state: &AppState,
    headers: &HeaderMap,
    query_or_body_token: &str,
) -> Result<(), Response> {
    // Strictly read from config.yaml (`system.shortcut_token`) — never fall back to
    // `user_preferences`, preventing revoked tokens from continuing to work.
    let expected = state.config.read().system.shortcut_token.trim().to_owned();
    let presented = headers
        .get("x-shortcut-token")
        .or_else(|| headers.get("x-api-key"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| extract_bearer_header(headers))
        .or_else(|| {
            let t = query_or_body_token.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });

    if expected.is_empty() {
        return match presented {
            Some(_) => Err(api_err(
                StatusCode::UNAUTHORIZED,
                "快捷指令令牌无效或已吊销",
            )),
            None => Err(api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "shortcut token is not configured",
            )),
        };
    }

    match presented {
        Some(t) if constant_time_eq(t.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(api_err(
            StatusCode::UNAUTHORIZED,
            "快捷指令令牌无效或已吊销",
        )),
    }
}

fn serialize_shortcut_tmdb_match(m: &hexgate_organizer::TmdbMatch) -> Value {
    json!({
        "id": m.tmdb_id,
        "title": m.title,
        "original_title": m.original_title,
        "year": m.year.unwrap_or(0),
        "type": m.media_type,
        "score": m.score,
        "runtime": m.runtime,
        "confidence": m.confidence,
        "ambiguous_count": m.ambiguous_count,
        "genre_ids": m.genre_ids,
        "original_language": m.original_language,
        "origin_country": m.origin_country,
        "seasons": m.seasons,
        "release_date": m.release_date,
        "poster_path": m.poster_path,
        "overview": m.overview,
        "vote_average": m.vote_average,
    })
}

fn serialize_shortcut_douban_hint(subj: &hexgate_organizer::DoubanSubject) -> Value {
    json!({
        "id": subj.id,
        "title": subj.title,
        "original_title": subj.original_title,
        "year": subj.year.unwrap_or(0),
        "media_type": subj.media_type,
        "imdb_id": subj.imdb_id,
        "rating": subj.rating,
        "poster_url": subj.poster_url,
        "overview": subj.overview,
        "cast_cn": subj.cast_cn,
    })
}

async fn shortcut_search_with_clients(
    _state: &AppState,
    tmdb: Option<Arc<TmdbClient>>,
    douban: Arc<DoubanClient>,
    keyword: &str,
    media_type: &str,
    year: Option<i32>,
    limit: usize,
) -> Response {
    // Go `internal/server/shortcut.go` parity (P2):
    // Shortcut search queries ONLY TMDB + Douban fallback — NEVER blindly scans PT/PanSou/TG sources.
    let max_results = limit.clamp(1, 20);
    let mut tmdb_results: Vec<Value> = Vec::new();
    let mut tmdb_err: Option<String> = None;
    let mut should_try_douban = false;

    if let Some(tmdb_cli) = tmdb {
        match tmdb_cli.search_options(media_type, keyword, year).await {
            Ok(matches) => {
                tmdb_results = matches
                    .iter()
                    .take(max_results)
                    .map(serialize_shortcut_tmdb_match)
                    .collect();
                if tmdb_results.is_empty() {
                    should_try_douban = true;
                }
            }
            Err(e) => {
                tmdb_err = Some(e.to_string());
                should_try_douban = true;
            }
        }
    } else {
        should_try_douban = true;
    }

    let mut douban_hint: Option<Value> = None;
    if should_try_douban && let Ok(Some(subj)) = douban.search_subject(keyword, media_type).await {
        douban_hint = Some(serialize_shortcut_douban_hint(&subj));
    }

    if let Some(err_msg) = tmdb_err
        && douban_hint.is_none()
    {
        return api_err(StatusCode::BAD_GATEWAY, err_msg);
    }

    let mut payload = json!({
        "query": keyword,
        "count": tmdb_results.len(),
        "results": tmdb_results,
        "tmdb_results": tmdb_results,
    });
    if let Some(hint) = douban_hint
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("douban_hint".into(), hint);
    }

    api_ok(payload)
}

async fn shortcut_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ShortcutSearchQuery>,
) -> Response {
    if let Err(resp) = verify_shortcut_token(&state, &headers, &q.token) {
        return resp;
    }
    let keyword = if !q.q.trim().is_empty() {
        q.q.trim().to_owned()
    } else {
        q.query.trim().to_owned()
    };
    if keyword.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "缺少搜索关键词 q");
    }

    let media_type = if q.media_type.trim().eq_ignore_ascii_case("tv") {
        "tv".to_owned()
    } else {
        "movie".to_owned()
    };
    let limit = q.limit.unwrap_or(8).clamp(1, 50);

    shortcut_search_with_clients(
        &state,
        state.shared_tmdb_client(),
        state.shared_douban_client(),
        &keyword,
        &media_type,
        q.year,
        limit,
    )
    .await
}

#[derive(Deserialize, Default)]
struct ShortcutTransferReq {
    #[serde(default, alias = "storage_id", alias = "driver_name")]
    storage: String,
    #[serde(default, alias = "url", alias = "share_url")]
    link: String,
    #[serde(default)]
    share_code: String,
    #[serde(default)]
    payload_token: String,
    #[serde(default, alias = "pwd", alias = "password")]
    receive_code: String,
    #[serde(default, alias = "save_path")]
    target_dir: String,
    #[serde(default)]
    downloader_id: String,
    #[serde(default)]
    file_ids: Vec<String>,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    media_type: String,
    #[serde(default, alias = "title")]
    canonical_title: String,
    #[serde(default, alias = "media_year")]
    year: i64,
    #[serde(default, alias = "season")]
    season_number: Option<i64>,
    #[serde(default)]
    auto_organize: Option<bool>,
    #[serde(default)]
    auto_generate_strm: Option<bool>,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    token: String,
}

async fn shortcut_transfer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ShortcutTransferReq>,
) -> Response {
    if let Err(resp) = verify_shortcut_token(&state, &headers, &req.token) {
        return resp;
    }
    let effective_link = if !req.link.trim().is_empty() {
        req.link
    } else {
        req.share_code
    };
    let origin = if req.origin.trim().is_empty() {
        "shortcut".to_owned()
    } else {
        req.origin
    };
    match execute_unified_transfer(
        &state,
        UnifiedTransferInput {
            link: effective_link,
            payload_token: req.payload_token,
            receive_code: req.receive_code,
            storage: req.storage,
            target_dir: req.target_dir,
            downloader_id: req.downloader_id,
            file_ids: req.file_ids,
            tmdb_id: req.tmdb_id,
            media_type: req.media_type,
            canonical_title: req.canonical_title,
            year: req.year,
            season_number: req.season_number,
            auto_organize: req.auto_organize,
            auto_generate_strm: req.auto_generate_strm,
            origin,
        },
    )
    .await
    {
        Ok(payload) => api_ok(payload),
        Err((status, msg)) => api_err(status, msg),
    }
}

fn mask_shortcut_token(tok: &str) -> String {
    let trimmed = tok.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() > 8 {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}****{tail}")
    } else {
        MASKED_SECRET_SENTINEL.to_owned()
    }
}

async fn get_shortcut_token_status(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    // Strictly read from config.yaml (`system.shortcut_token`) — never fall back to SQLite.
    let tok = state.config.read().system.shortcut_token.trim().to_owned();
    let configured = !tok.is_empty();
    let preview = mask_shortcut_token(&tok);
    api_ok(json!({
        "configured": configured,
        "masked": preview,
    }))
}

async fn rotate_shortcut_token(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let token = format!("hxsc_{}", Uuid::new_v4().simple());
    let mut cfg = state.config_snapshot();
    cfg.system.shortcut_token = token.clone();
    if let Err(e) = state.persist_config(None, cfg) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    // Clear any legacy user_preferences row so config.yaml is the sole source of truth.
    let _ = state
        .store
        .delete_user_preference("system", "shortcut_token")
        .await;
    state.emit_system_log(
        "info",
        "system",
        "已轮换 iOS 快捷指令专用令牌，旧令牌已即时失效",
        Some(json!({ "action": "shortcut.token_rotated" })),
    );
    api_ok(json!({
        "token": token,
        "message": "快捷指令令牌已轮换",
    }))
}

async fn revoke_shortcut_token(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let mut cfg = state.config_snapshot();
    cfg.system.shortcut_token = String::new();
    if let Err(e) = state.persist_config(None, cfg) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    if let Err(e) = state
        .store
        .delete_user_preference("system", "shortcut_token")
        .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    state.emit_system_log(
        "info",
        "system",
        "已吊销 iOS 快捷指令专用令牌",
        Some(json!({ "action": "shortcut.token_revoked" })),
    );
    api_ok(json!({
        "revoked": true,
        "message": "快捷指令令牌已吊销",
    }))
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use hexgate_core::config::{BarkNotificationConfig, CookieAccount};
    use hexgate_core::hexlog::{HexLogEvent, HexLogFact};
    use hexgate_db::Database;
    use hexgate_services::ActivePlaybackSession;
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    use super::*;
    use crate::state::SchedulerBridge;

    async fn setup_app() -> (tempfile::TempDir, AppState, Router, String) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = routes().with_state(state.clone());
        let token = issue_admin_token(&state.jwt_secret(), "admin").unwrap();
        (dir, state, app, token)
    }

    async fn send_req(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        extra_headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        let req = match body {
            Some(v) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec();
        (status, headers, bytes)
    }

    #[tokio::test]
    async fn config_get_put_preserves_cookies_clears_empty_secret_and_runs_after_config_saved() {
        let (_dir, state, app, tok) = setup_app().await;

        {
            let mut cfg = state.config_snapshot();
            cfg.emby.url = "http://127.0.0.1:8096".into();
            cfg.emby.api_key = "emby-real-secret".into();
            cfg.system.shortcut_token = "shortcut-real-secret".into();
            cfg.cookies.main_cookies = vec![CookieAccount {
                name: "main1".into(),
                cookie: "UID=123456_A1_abc; CID=cid1; SEID=seid1".into(),
                enabled: true,
                ..Default::default()
            }];
            cfg.notification.barks = vec![BarkNotificationConfig {
                name: "my-bark".into(),
                url: "https://api.day.app/my-bark-key".into(),
                enabled: true,
                ..Default::default()
            }];
            state.persist_config(None, cfg.clone()).unwrap();
            state
                .after_config_saved(&HexgateConfig::default(), &cfg)
                .await;
        }
        assert!(state.services.segments.emby_config().is_some());

        // 1. GET /api/config preserves 115 cookie & Bark URL, masks high-security secrets
        let (st, headers, bytes) =
            send_req(&app, "GET", "/api/config", Some(&tok), &[], None).await;
        assert_eq!(st, StatusCode::OK);
        let rev = headers
            .get(CONFIG_REVISION_HEADER)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let mut got: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            got["data"]["cookies"]["main_cookies"][0]["cookie"],
            "UID=123456_A1_abc; CID=cid1; SEID=seid1"
        );
        assert_eq!(
            got["data"]["notification"]["barks"][0]["url"],
            "https://api.day.app/my-bark-key"
        );
        assert_eq!(
            got["data"]["system"]["shortcut_token"],
            MASKED_SECRET_SENTINEL
        );
        assert_eq!(got["data"]["emby"]["api_key"], MASKED_SECRET_SENTINEL);

        // 2. PUT /api/config: keep shortcut_token masked, explicitly clear emby.api_key & emby.url
        got["data"]["emby"]["api_key"] = json!("");
        got["data"]["emby"]["url"] = json!("");
        got["data"]["system"]["host"] = json!("http://192.168.1.99:2083");

        let (st, _, _) = send_req(
            &app,
            "PUT",
            "/api/config",
            Some(&tok),
            &[(CONFIG_REVISION_HEADER, &rev)],
            Some(json!({ "data": got["data"] })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let saved = state.config_snapshot();
        assert_eq!(saved.system.shortcut_token, "shortcut-real-secret");
        assert_eq!(saved.emby.api_key, "");
        assert_eq!(saved.emby.url, "");
        assert_eq!(saved.system.host, "http://192.168.1.99:2083");
        // Verified `after_config_saved` cleared MediaSegments Emby config when URL became blank
        assert!(state.services.segments.emby_config().is_none());
    }

    #[tokio::test]
    async fn shortcut_token_uses_config_only_and_revoke_blocks_old_and_legacy_tokens() {
        let (_dir, state, app, tok) = setup_app().await;

        // Seed legacy user_preferences row that used to bypass revocation
        state
            .store
            .put_user_preference(
                "system",
                "shortcut_token",
                &json!({ "token": "legacy-pref-token" }).to_string(),
            )
            .await
            .unwrap();

        // Legacy user_preferences token MUST NOT work when config.yaml has no shortcut_token
        let (st, _, _) = send_req(
            &app,
            "GET",
            "/api/shortcut/search?q=dune",
            None,
            &[("x-shortcut-token", "legacy-pref-token")],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // Rotate token -> saved strictly to config.yaml AND clears legacy pref row
        let (st, _, bytes) = send_req(
            &app,
            "POST",
            "/api/shortcut/token/rotate",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let rot: Value = serde_json::from_slice(&bytes).unwrap();
        let issued = rot["token"].as_str().unwrap().to_owned();
        assert!(!issued.is_empty());
        assert_eq!(state.config_snapshot().system.shortcut_token, issued);
        assert!(
            state
                .store
                .get_user_preference("system", "shortcut_token")
                .await
                .unwrap()
                .is_none()
        );

        // Valid token works
        let (st, _, _) = send_req(
            &app,
            "GET",
            "/api/shortcut/search?q=dune",
            None,
            &[("x-shortcut-token", &issued)],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Re-seed legacy row to verify revoke clears BOTH config.yaml AND user_preferences
        state
            .store
            .put_user_preference(
                "system",
                "shortcut_token",
                &json!({ "token": issued }).to_string(),
            )
            .await
            .unwrap();

        // Revoke token
        let (st, _, bytes) =
            send_req(&app, "DELETE", "/api/shortcut/token", Some(&tok), &[], None).await;
        assert_eq!(st, StatusCode::OK);
        let rev_json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(rev_json["revoked"], true);
        assert!(state.config_snapshot().system.shortcut_token.is_empty());
        assert!(
            state
                .store
                .get_user_preference("system", "shortcut_token")
                .await
                .unwrap()
                .is_none()
        );

        // Verify disk config.yaml also cleared shortcut_token
        let on_disk = HexgateConfig::load_or_default(&state.config_path).unwrap();
        assert!(on_disk.system.shortcut_token.is_empty());

        // Old token is immediately rejected (401); unconfigured without token returns 503
        let (st, _, _) = send_req(
            &app,
            "GET",
            "/api/shortcut/search?q=dune",
            None,
            &[("x-shortcut-token", &issued)],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let (st, _, _) =
            send_req(&app, "GET", "/api/shortcut/search?q=dune", None, &[], None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn user_preferences_isolates_system_scopes_and_sensitive_keys() {
        let (_dir, state, app, tok) = setup_app().await;

        state
            .store
            .put_user_preference("system", "shortcut_token", r#"{"token":"secret"}"#)
            .await
            .unwrap();
        state
            .store
            .put_user_preference("pt_extension", "token", r#"{"token":"pt-secret"}"#)
            .await
            .unwrap();
        state
            .store
            .put_user_preference("__scheduler_meta__", "job1", r#"{"ok":true}"#)
            .await
            .unwrap();
        state
            .store
            .put_user_preference("admin", "shortcut_token", r#""leaked""#)
            .await
            .unwrap();
        state
            .store
            .put_user_preference("admin", "ui_density", r#""compact""#)
            .await
            .unwrap();

        // Reserved scopes return 403 across list / get / put / delete
        for scope in [
            "system",
            "__scheduler_meta__",
            "pt_extension",
            "pt_manual_login",
        ] {
            let (st, _, _) = send_req(
                &app,
                "GET",
                &format!("/api/user/preferences?scope={scope}"),
                Some(&tok),
                &[],
                None,
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "scope={scope} list must 403");

            let (st, _, _) = send_req(
                &app,
                "GET",
                &format!("/api/user/preferences/token?scope={scope}"),
                Some(&tok),
                &[],
                None,
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "scope={scope} get must 403");

            let (st, _, _) = send_req(
                &app,
                "PUT",
                &format!("/api/user/preferences/token?scope={scope}"),
                Some(&tok),
                &[],
                Some(json!({ "value": "pwned" })),
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "scope={scope} put must 403");

            let (st, _, _) = send_req(
                &app,
                "DELETE",
                &format!("/api/user/preferences/token?scope={scope}"),
                Some(&tok),
                &[],
                None,
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "scope={scope} delete must 403");
        }

        // Sensitive keys return 403 even on caller's own scope
        for key in [
            "shortcut_token",
            "__scheduler_meta__",
            "__internal_flag",
            "jwt_secret",
            "webhook_api_key",
            "cookie_sync_token",
        ] {
            let (st, _, _) = send_req(
                &app,
                "GET",
                &format!("/api/user/preferences/{key}"),
                Some(&tok),
                &[],
                None,
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "key={key} get must 403");

            let (st, _, _) = send_req(
                &app,
                "PUT",
                &format!("/api/user/preferences/{key}"),
                Some(&tok),
                &[],
                Some(json!({ "value": "x" })),
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "key={key} put must 403");
        }

        // Bulk write with forbidden key fails atomically without partial writes
        let (st, _, _) = send_req(
            &app,
            "PUT",
            "/api/user/preferences",
            Some(&tok),
            &[],
            Some(json!({ "data": { "safe_key": "ok", "jwt_secret": "bad" } })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(
            state
                .store
                .get_user_preference("admin", "safe_key")
                .await
                .unwrap()
                .is_none()
        );

        // List filters out sensitive keys and returns normal preferences
        let (st, _, bytes) =
            send_req(&app, "GET", "/api/user/preferences", Some(&tok), &[], None).await;
        assert_eq!(st, StatusCode::OK);
        let listed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(listed["data"]["ui_density"], "compact");
        assert!(listed["data"].get("shortcut_token").is_none());
    }

    #[tokio::test]
    async fn notification_test_honors_content_image_body_alias_and_returns_message() {
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let rec_clone = received.clone();
        let mock_bark = Router::new().route(
            "/push",
            post(move |Json(payload): Json<Value>| {
                let rec = rec_clone.clone();
                async move {
                    rec.lock().unwrap().push(payload);
                    StatusCode::OK
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_bark).await;
        });

        let (_dir, state, app, tok) = setup_app().await;
        {
            let mut cfg = state.config_snapshot();
            cfg.notification.enabled = true;
            cfg.notification.barks = vec![BarkNotificationConfig {
                name: "bark-main".into(),
                url: format!("http://{addr}/push"),
                enabled: true,
                ..Default::default()
            }];
            state.persist_config(None, cfg).unwrap();
        }

        // Frontend contract: title + content + image -> returns clear `message`
        let (st, _, bytes) = send_req(
            &app,
            "POST",
            "/api/notification/test",
            Some(&tok),
            &[],
            Some(json!({
                "title": "Hexgate 测试通知",
                "content": "通知通道配置成功",
                "image": "https://img.example/poster.jpg"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let resp: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(resp["sent"], true);
        assert_eq!(resp["delivered"], 1);
        assert_eq!(resp["message"], "测试通知已发送");

        // Legacy `body` alias also works
        let (st, _, bytes) = send_req(
            &app,
            "POST",
            "/api/notification/test",
            Some(&tok),
            &[],
            Some(json!({
                "title": "Legacy Title",
                "body": "Legacy Body"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let resp2: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(resp2["message"], "测试通知已发送");

        let payloads = received.lock().unwrap().clone();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["title"], "Hexgate 测试通知");
        assert_eq!(payloads[0]["body"], "通知通道配置成功");
        assert_eq!(payloads[0]["image"], "https://img.example/poster.jpg");
        assert_eq!(payloads[1]["title"], "Legacy Title");
        assert_eq!(payloads[1]["body"], "Legacy Body");
    }

    #[tokio::test]
    async fn export_logs_renders_hexlog_v1_chinese_narrative() {
        let (_dir, state, app, tok) = setup_app().await;
        let ev = HexLogEvent::new("success", "organizer", "organizer.move")
            .narrative("已整理电影《沙丘》")
            .flow("/inbox/Dune.mkv", "/Movies/Dune (2021)/Dune.mkv")
            .metric("文件", "1 个")
            .group("归属", [HexLogFact::text("TMDB", "438631")]);
        state.emit_hexlog(&ev);

        let (st, headers, bytes) =
            send_req(&app, "GET", "/api/logs/export", Some(&tok), &[], None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            headers
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("text/plain")
        );
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("◈ Lux · "));
        assert!(text.contains("整理 [SUCCESS]"));
        assert!(text.contains("已整理电影《沙丘》"));
        assert!(text.contains("  · 路径：/inbox/Dune.mkv ➔ /Movies/Dune (2021)/Dune.mkv"));
        assert!(text.contains("  · 归属：TMDB 438631"));
        assert!(text.contains("  · 指标：文件 1 个"));
    }

    #[tokio::test]
    async fn dashboard_overview_uses_live_monitor_snapshots_and_scheduler_bridge() {
        struct MockSchedulerBridge;
        impl SchedulerBridge for MockSchedulerBridge {
            fn list_jobs(&self) -> Vec<Value> {
                vec![json!({
                    "id": 42,
                    "kind": "strm",
                    "name": "Live STRM Job",
                    "next_at": "2026-12-26T12:00:00Z"
                })]
            }
            fn trigger_job<'a>(
                &'a self,
                _id: &'a str,
            ) -> Pin<Box<dyn Future<Output = hexgate_core::Result<Value>> + Send + 'a>>
            {
                Box::pin(async { Ok(json!({ "ok": true })) })
            }
        }

        let (_dir, state, app, tok) = setup_app().await;
        state.set_scheduler_bridge(Arc::new(MockSchedulerBridge));
        state
            .services
            .monitor
            .record_playback(
                ActivePlaybackSession {
                    session_id: "sess-live-1".into(),
                    user_id: "u-1".into(),
                    user_name: "Neo".into(),
                    item_id: "item-99".into(),
                    item_name: "The Matrix".into(),
                    client_ip: "203.0.113.10".into(),
                    network: "203.0.113.10".into(),
                    location: "上海 · 电信".into(),
                    driver: "115-main".into(),
                    device_name: "Apple TV".into(),
                    client_name: "Infuse".into(),
                    progress: 42.5,
                    position_ticks: 10_000_000,
                    runtime_ticks: 23_529_411,
                    started_at: "2026-12-26T06:00:00Z".into(),
                    ..Default::default()
                },
                5,
            )
            .await
            .unwrap();

        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/dashboard/overview?scope=panels",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let overview: Value = serde_json::from_slice(&bytes).unwrap();
        let sess = &overview["emby_monitor"]["sessions"][0];
        assert_eq!(sess["session_id"], "sess-live-1");
        assert_eq!(sess["location"], "上海 · 电信");
        assert_eq!(sess["driver"], "115-main");
        assert_eq!(sess["progress_percent"], 42.5);
        assert_eq!(sess["position_ticks"], 10_000_000);
        assert_eq!(sess["runtime_ticks"], 23_529_411);

        assert_eq!(overview["scheduled_tasks"][0]["id"], 42);
        assert_eq!(overview["scheduled_tasks"][0]["name"], "Live STRM Job");
    }

    #[tokio::test]
    async fn dashboard_real_telemetry_live_warnings_and_enriched_sessions() {
        let (_dir, state, app, tok) = setup_app().await;

        // Seed a disabled 115 account & 20 pending deletions to trigger real live warnings
        {
            let mut cfg = state.config_snapshot();
            cfg.cookies.main_cookies.push(CookieAccount {
                name: "main-disabled".into(),
                cookie: "UID=555_A1_xyz; CID=c; SEID=s".into(),
                enabled: false,
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }
        for i in 0..20 {
            state
                .store
                .enqueue_pending_deletion(&hexgate_db::PendingDeletionRow {
                    id: 0,
                    source: "emby_delete".into(),
                    driver_name: "115".into(),
                    remote_file_id: format!("fid-{i}"),
                    remote_path: format!("/Movies/old-{i}.mkv"),
                    local_path: String::new(),
                    size_bytes: 1024,
                    reason: "emby_delete".into(),
                    status: "pending".into(),
                    purge_after: "2099-01-01T00:00:00Z".into(),
                    error_message: String::new(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }

        // Seed emby_source_cache + active session without prefilled location/driver/progress
        state.emby_source_cache.insert(
            "item-enrich".into(),
            (
                "pc:115-main:pc_demo_1".into(),
                Instant::now() + Duration::from_secs(300),
            ),
        );
        state
            .services
            .monitor
            .record_playback(
                ActivePlaybackSession {
                    session_id: "sess-enrich-1".into(),
                    user_id: "u-enrich".into(),
                    user_name: "Trinity".into(),
                    item_id: "item-enrich".into(),
                    item_name: "Inception".into(),
                    client_ip: "192.168.1.50".into(),
                    device_name: "Apple TV".into(),
                    client_name: "Infuse".into(),
                    position_ticks: 5_000_000,
                    runtime_ticks: 20_000_000,
                    progress: 0.0,
                    ..Default::default()
                },
                5,
            )
            .await
            .unwrap();

        // 1. Full overview includes real telemetry, honest native proxy status, warnings, enriched sessions & built-in jobs
        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/dashboard/overview",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let overview: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(overview["status"]["proxy_mode"], "native_axum");
        assert_eq!(overview["status"]["caddy"], "running");
        assert_eq!(overview["status"]["native_proxy"], "native");
        assert!(overview["system_stats"]["cpu"]["cores"].as_u64().unwrap() >= 1);
        assert!(
            overview["system_stats"]["telemetry"]["goroutines_or_tasks"]
                .as_u64()
                .unwrap()
                >= 1
        );
        assert!(
            overview["system_stats"]["network"]
                .get("rx_bytes_per_sec")
                .is_some()
        );
        assert!(
            overview["system_stats"]["network"]
                .get("tx_bytes_per_sec")
                .is_some()
        );

        let warnings: Vec<String> = overview["status"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        assert!(!warnings.is_empty(), "warnings must not be hardcoded empty");
        assert!(
            warnings.iter().any(|w| w.contains("main-disabled")),
            "expected disabled 115 account warning in {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("延迟回收站") && w.contains("20")),
            "expected high pending deletions warning in {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("Emby")),
            "expected missing Emby config warning in {warnings:?}"
        );

        let sess = &overview["emby_monitor"]["sessions"][0];
        assert_eq!(sess["session_id"], "sess-enrich-1");
        assert_eq!(sess["location"], "内网/本地");
        assert_eq!(sess["driver"], "115-main");
        assert_eq!(sess["progress"], 25.0);
        assert_eq!(sess["progress_percent"], 25.0);

        // Built-in scheduled jobs present even without SchedulerBridge
        let job_ids: Vec<&str> = overview["scheduled_tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|j| j.get("id").and_then(Value::as_str))
            .collect();
        assert!(job_ids.contains(&"db_cleanup"));
        assert!(job_ids.contains(&"115_signin"));
        assert!(job_ids.contains(&"subscription_sweep"));

        // 2. Dedicated /api/dashboard/system and /api/system/status endpoints
        let (st, _, sys_bytes) =
            send_req(&app, "GET", "/api/dashboard/system", Some(&tok), &[], None).await;
        assert_eq!(st, StatusCode::OK);
        let sys_json: Value = serde_json::from_slice(&sys_bytes).unwrap();
        assert!(sys_json["system_stats"]["telemetry"].is_object());

        let (st, _, status_bytes) =
            send_req(&app, "GET", "/api/system/status", Some(&tok), &[], None).await;
        assert_eq!(st, StatusCode::OK);
        let status_json: Value = serde_json::from_slice(&status_bytes).unwrap();
        assert_eq!(status_json["proxy_mode"], "native_axum");
        assert!(!status_json["warnings"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn debug_115_toggles_real_p115_flag_persists_sqlite_and_manages_trace_ring() {
        static DEBUG_TEST_SERIAL: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        let _lock = DEBUG_TEST_SERIAL
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let (_dir, state, app, tok) = setup_app().await;
        clear_debug_115_events();
        set_debug_115_enabled(false);

        // Enable via POST /api/debug/115
        let (st, _, bytes) = send_req(
            &app,
            "POST",
            "/api/debug/115",
            Some(&tok),
            &[],
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let resp: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(resp["enabled"], true);
        assert!(is_debug_115_enabled());
        assert_eq!(
            state
                .store
                .get_internal_state_json("debug_115_enabled")
                .await
                .unwrap()
                .as_deref(),
            Some("true")
        );

        // Record trace events through hexgate_p115 and verify:
        // 1) GET /api/debug/115 returns sanitized ring events
        // 2) GET /api/logs?category=115 receives bridged hexgate.log.v1 system logs
        // 3) GET /api/logs/requests receives bridged api_request_logs rows
        hexgate_p115::record_debug_115_event(hexgate_p115::Debug115Event::new(
            "sdk",
            "main1",
            "GET",
            "https://webapi.115.com/files?cid=0&access_token=SUPERSECRET",
            200,
            18,
            true,
            "UID=999_A1_1; ok",
        ));
        hexgate_p115::record_debug_115_event(hexgate_p115::Debug115Event::new(
            "open_api",
            "open1",
            "POST",
            "https://proapi.115.com/open/ufile/downurl?access_token=OPEN_SECRET",
            429,
            55,
            false,
            "Authorization: Bearer OPEN_BEARER_SECRET; rate limited",
        ));

        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/debug/115?limit=10",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let got: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(got["enabled"], true);
        let events = got["events"].as_array().unwrap();
        assert!(events.len() >= 2);
        let sdk_ev = events
            .iter()
            .find(|e| e["account"] == "main1")
            .expect("sdk debug event");
        assert!(!sdk_ev["endpoint"].as_str().unwrap().contains("SUPERSECRET"));
        assert!(!sdk_ev["detail"].as_str().unwrap().contains("999_A1_1"));

        // Verify bridged system_logs (what the frontend Logs page renders under "存储与 115")
        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/logs?category=115&limit=20",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let logs_page: Value = serde_json::from_slice(&bytes).unwrap();
        let entries = logs_page["entries"].as_array().unwrap();
        assert!(
            entries.len() >= 2,
            "expected bridged 115 request logs in system_logs, got: {logs_page}"
        );
        let sdk_log = entries
            .iter()
            .find(|row| {
                row["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("https://webapi.115.com/files")
            })
            .expect("bridged Cookie SDK log entry");
        assert_eq!(sdk_log["category"], "115");
        assert_eq!(sdk_log["level"], "info");
        assert!(!sdk_log["message"].as_str().unwrap().contains("SUPERSECRET"));
        assert!(
            !sdk_log["metadata"]
                .as_str()
                .unwrap()
                .contains("SUPERSECRET")
        );
        assert!(!sdk_log["metadata"].as_str().unwrap().contains("999_A1_1"));
        let sdk_meta: Value = serde_json::from_str(sdk_log["metadata"].as_str().unwrap()).unwrap();
        assert_eq!(sdk_meta["schema"], "hexgate.log.v1");
        assert_eq!(sdk_meta["action"], "115.debug.sdk");

        let open_log = entries
            .iter()
            .find(|row| {
                row["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("https://proapi.115.com/open/ufile/downurl")
            })
            .expect("bridged OpenAPI log entry");
        assert_eq!(open_log["category"], "115");
        assert_eq!(open_log["level"], "warn");
        assert!(
            !open_log["message"]
                .as_str()
                .unwrap()
                .contains("OPEN_SECRET")
        );
        assert!(
            !open_log["message"]
                .as_str()
                .unwrap()
                .contains("OPEN_BEARER_SECRET")
        );
        assert!(
            !open_log["metadata"]
                .as_str()
                .unwrap()
                .contains("OPEN_BEARER_SECRET")
        );
        let open_meta: Value =
            serde_json::from_str(open_log["metadata"].as_str().unwrap()).unwrap();
        assert_eq!(open_meta["action"], "115.debug.open_api");

        // Verify bridged api_request_logs (/api/logs/requests)
        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/logs/requests?limit=20",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let req_logs: Value = serde_json::from_slice(&bytes).unwrap();
        let req_items = req_logs["items"].as_array().unwrap();
        let sdk_req = req_items
            .iter()
            .find(|row| row["account_name"] == "main1")
            .expect("bridged sdk api_request_log");
        assert_eq!(sdk_req["driver_type"], "115");
        assert_eq!(sdk_req["status_code"], 200);
        assert_eq!(sdk_req["is_success"], true);
        assert!(!sdk_req["url"].as_str().unwrap().contains("SUPERSECRET"));
        let open_req = req_items
            .iter()
            .find(|row| row["account_name"] == "open1")
            .expect("bridged open_api api_request_log");
        assert_eq!(open_req["driver_type"], "115open");
        assert_eq!(open_req["status_code"], 429);
        assert_eq!(open_req["is_success"], false);
        assert!(
            !open_req["error_msg"]
                .as_str()
                .unwrap()
                .contains("OPEN_BEARER_SECRET")
        );

        // Clear via POST /api/debug/115/clear
        let (st, _, bytes) =
            send_req(&app, "POST", "/api/debug/115/clear", Some(&tok), &[], None).await;
        assert_eq!(st, StatusCode::OK);
        let cleared: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(cleared["cleared"], true);
        assert!(list_debug_115_events(10).is_empty());

        // Disable & verify persistence
        let (st, _, bytes) = send_req(
            &app,
            "POST",
            "/api/debug/115",
            Some(&tok),
            &[],
            Some(json!({ "enabled": false, "clear": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let off: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(off["enabled"], false);
        assert!(!is_debug_115_enabled());
        assert_eq!(
            state
                .store
                .get_internal_state_json("debug_115_enabled")
                .await
                .unwrap()
                .as_deref(),
            Some("false")
        );

        // Once disabled, further 115 trace events must NOT be written to system_logs or api_request_logs
        let count_before = entries.len();
        hexgate_p115::record_debug_115_event(hexgate_p115::Debug115Event::new(
            "sdk",
            "disabled_acct",
            "GET",
            "https://webapi.115.com/should_not_record",
            200,
            5,
            true,
            "ignored",
        ));
        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/logs?category=115&limit=20",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let after_logs: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            after_logs["entries"].as_array().unwrap().len(),
            count_before
        );
    }

    #[tokio::test]
    async fn system_host_rejects_untrusted_forwarded_headers_and_honors_trusted_proxy() {
        let (_dir, state, app, tok) = setup_app().await;

        // 1. Without ConnectInfo / trusted_proxies, X-Forwarded-Host & X-Forwarded-Proto MUST be ignored
        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/system/host",
            Some(&tok),
            &[
                ("host", "127.0.0.1:2084"),
                ("x-forwarded-host", "evil.attacker.example"),
                ("x-forwarded-proto", "https"),
            ],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let untrusted_resp: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(untrusted_resp["trusted_proxy"], false);
        assert_eq!(untrusted_resp["request_host"], "");
        assert_eq!(untrusted_resp["proto"], "http");
        assert_ne!(untrusted_resp["host"], "evil.attacker.example");
        if let Some(detected) = untrusted_resp["detected_host"].as_str()
            && !detected.is_empty()
        {
            let ip: IpAddr = detected.parse().unwrap();
            assert!(!ip.is_loopback() && !ip.is_unspecified());
            assert_eq!(untrusted_resp["host"], detected);
        }

        // 2. Configure trusted_proxies = ["10.0.0.0/8"] and test trusted vs untrusted peer SocketAddr
        {
            let mut cfg = state.config_snapshot();
            cfg.system.trusted_proxies = vec!["10.0.0.0/8".into()];
            state.persist_config(None, cfg).unwrap();
        }

        let mut trusted_req = Request::builder()
            .method("GET")
            .uri("/api/system/host")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::HOST, "127.0.0.1:2084")
            .header("x-forwarded-host", "media.internal.example:8443")
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap();
        trusted_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 7], 51234))));
        let resp = app.clone().oneshot(trusted_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let trusted_json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(trusted_json["trusted_proxy"], true);
        assert_eq!(trusted_json["request_host"], "media.internal.example");
        assert_eq!(trusted_json["host"], "media.internal.example");
        assert_eq!(trusted_json["proto"], "https");

        // Untrusted external peer MUST still have X-Forwarded-Host rejected
        let mut ext_req = Request::builder()
            .method("GET")
            .uri("/api/system/host")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::HOST, "127.0.0.1:2084")
            .header("x-forwarded-host", "spoofed.evil.example")
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap();
        ext_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([198, 51, 100, 9], 51234))));
        let resp2 = app.clone().oneshot(ext_req).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = axum::body::to_bytes(resp2.into_body(), 65536)
            .await
            .unwrap();
        let ext_json: Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!(ext_json["trusted_proxy"], false);
        assert_eq!(ext_json["request_host"], "");
        assert_eq!(ext_json["proto"], "http");
        assert_ne!(ext_json["host"], "spoofed.evil.example");
    }

    #[tokio::test]
    async fn api_request_logs_endpoint_filters_by_method_path_prefix_and_status() {
        let (_dir, state, app, tok) = setup_app().await;

        let mk_entry = |method: &str, url: &str, status: i64| hexgate_db::ApiRequestLogEntry {
            event_type: "api".into(),
            category: "115".into(),
            method: method.into(),
            url: url.into(),
            status_code: status,
            driver_type: "115".into(),
            account_name: "main1".into(),
            duration_ms: 42,
            is_success: status < 400,
            error_msg: if status >= 400 {
                "upstream err".into()
            } else {
                String::new()
            },
            request_size: 128,
            response_size: 256,
            client_ip: "127.0.0.1".into(),
            extra: "{}".into(),
        };
        state
            .store
            .insert_api_request_log(&mk_entry("GET", "/api/115/files", 200))
            .await
            .unwrap();
        state
            .store
            .insert_api_request_log(&mk_entry("POST", "/api/115/upload", 502))
            .await
            .unwrap();
        state
            .store
            .insert_api_request_log(&mk_entry("POST", "/api/emby/sync", 500))
            .await
            .unwrap();

        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/logs/requests?method=post&path_prefix=/api/115/&status_min=500&limit=10",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let filtered: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(filtered["count"], 1);
        assert_eq!(filtered["items"][0]["method"], "POST");
        assert_eq!(filtered["items"][0]["url"], "/api/115/upload");
        assert_eq!(filtered["items"][0]["status_code"], 502);

        // Alias path /api/logs/api-requests returns both /api/115/ logs
        let (st, _, bytes2) = send_req(
            &app,
            "GET",
            "/api/logs/api-requests?path_prefix=/api/115/",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let all_115: Value = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(all_115["count"], 2);
    }

    #[tokio::test]
    async fn wecom_interaction_xml_allowlist_dedupe_commands_menu_sync_and_hexpool_config_lock() {
        // Mock WeCom HTTP API (gettoken, menu/delete, menu/create, message/send)
        let menu_ops = Arc::new(Mutex::new(Vec::<String>::new()));
        let sent_replies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let menu_ops_del = menu_ops.clone();
        let menu_ops_create = menu_ops.clone();
        let sent_clone = sent_replies.clone();

        let mock_wecom = Router::new()
            .route(
                "/cgi-bin/gettoken",
                get(|| async {
                    Json(json!({
                        "errcode": 0,
                        "errmsg": "ok",
                        "access_token": "mock_wecom_token_123",
                        "expires_in": 7200
                    }))
                }),
            )
            .route(
                "/cgi-bin/menu/delete",
                get(move || {
                    let ops = menu_ops_del.clone();
                    async move {
                        ops.lock().unwrap().push("delete".into());
                        Json(json!({ "errcode": 0, "errmsg": "ok" }))
                    }
                }),
            )
            .route(
                "/cgi-bin/menu/create",
                post(move |Json(payload): Json<Value>| {
                    let ops = menu_ops_create.clone();
                    async move {
                        let btn_count = payload["button"].as_array().map(|a| a.len()).unwrap_or(0);
                        ops.lock().unwrap().push(format!("create:{btn_count}"));
                        Json(json!({ "errcode": 0, "errmsg": "ok" }))
                    }
                }),
            )
            .route(
                "/cgi-bin/message/send",
                post(move |Json(payload): Json<Value>| {
                    let replies = sent_clone.clone();
                    async move {
                        replies.lock().unwrap().push(payload);
                        Json(json!({ "errcode": 0, "errmsg": "ok" }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wecom_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_wecom).await;
        });

        // 1. Unit checks for XML parsing, allowlist, menu payload
        let parsed_text = parse_wecom_xml(
            "<xml><ToUserName><![CDATA[ww_corp]]></ToUserName><FromUserName><![CDATA[alice]]></FromUserName><CreateTime>1700000001</CreateTime><MsgType><![CDATA[text]]></MsgType><Content><![CDATA[状态]]></Content><MsgId>msg_1001</MsgId></xml>",
        )
        .unwrap();
        assert_eq!(parsed_text.from_user_name, "alice");
        assert_eq!(parsed_text.msg_type, "text");
        assert_eq!(parsed_text.content, "状态");
        assert_eq!(parsed_text.msg_id, "msg_1001");

        let parsed_click = parse_wecom_xml(
            "<xml><FromUserName><![CDATA[alice]]></FromUserName><CreateTime>1700000002</CreateTime><MsgType><![CDATA[event]]></MsgType><Event><![CDATA[click]]></Event><EventKey><![CDATA[hexgate_status]]></EventKey></xml>",
        )
        .unwrap();
        assert_eq!(parsed_click.event, "click");
        assert_eq!(parsed_click.event_key, "hexgate_status");

        let menu_payload = build_wecom_menu_payload();
        assert_eq!(menu_payload["button"].as_array().unwrap().len(), 3);
        assert_eq!(menu_payload["button"][0]["name"], "资源");
        assert_eq!(menu_payload["button"][1]["name"], "管理");
        assert_eq!(menu_payload["button"][2]["name"], "Lux");

        let (_dir, state, app, tok) = setup_app().await;
        // 43-char standard base64 (without trailing '=') representing 32 bytes of 0x33
        let aes_key = "MzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzM".to_owned();
        assert_eq!(aes_key.len(), 43);

        // Configure WeCom app + webhook key + HexPool node_id
        {
            let mut cfg = state.config_snapshot();
            cfg.system.webhook_api_key = "wk-wecom-test".into();
            cfg.hexpool.node_id = "node-immutable-42".into();
            cfg.hexpool.approval_status = "approved".into();
            cfg.notification.enabled = true;
            cfg.notification.wechat_work_apps = vec![WeChatWorkAppNotificationConfig {
                name: "OpsBot".into(),
                enabled: true,
                corp_id: "ww123".into(),
                agent_id: "1000002".into(),
                secret: "wecom-secret".into(),
                proxy_url: format!("http://{wecom_addr}"),
                token: "cbToken".into(),
                encoding_aes_key: aes_key.clone(),
                admin_users: "alice".into(),
                ..Default::default()
            }];
            state.persist_config(None, cfg).unwrap();
        }

        // Verify allowlist helper
        let app_cfg = state.config_snapshot().notification.wechat_work_apps[0].clone();
        assert!(wecom_sender_allowed(&app_cfg, "alice"));
        assert!(wecom_sender_allowed(&app_cfg, "ALICE"));
        assert!(!wecom_sender_allowed(&app_cfg, "mallory"));
        assert!(!wecom_sender_allowed(
            &WeChatWorkAppNotificationConfig::default(),
            "alice"
        ));

        // 2. Manual POST /api/notification/wecom/sync-menu -> delete before create with 3 columns
        let (st, _, bytes) = send_req(
            &app,
            "POST",
            "/api/notification/wecom/sync-menu",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let sync_res: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(sync_res["ok"], true);
        assert_eq!(sync_res["synced"], 1);
        assert_eq!(
            *menu_ops.lock().unwrap(),
            vec!["delete".to_owned(), "create:3".to_owned()]
        );

        // 3. End-to-end encrypted callback POST: allowed user gets reply, duplicate MsgId is deduped,
        //    unauthorized user is silently rejected!
        let post_wecom_cb = |plain_xml: &str| {
            let app = app.clone();
            let aes_key = aes_key.clone();
            let plain_xml = plain_xml.to_owned();
            async move {
                let (enc, sig) = hexgate_services::encrypt_wechat_work_callback(
                    "cbToken",
                    &aes_key,
                    "ww123",
                    "1700000100",
                    "nonce7",
                    &plain_xml,
                )
                .unwrap();
                let body = format!("<xml><Encrypt><![CDATA[{enc}]]></Encrypt></xml>");
                let uri = format!(
                    "/api/wechatwork/callback/0?key=wk-wecom-test&msg_signature={sig}&timestamp=1700000100&nonce=nonce7"
                );
                let req = Request::builder()
                    .method("POST")
                    .uri(&uri)
                    .body(Body::from(body))
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let text = String::from_utf8(
                    axum::body::to_bytes(resp.into_body(), 65536)
                        .await
                        .unwrap()
                        .to_vec(),
                )
                .unwrap();
                (status, text)
            }
        };

        let status_xml = "<xml><ToUserName><![CDATA[ww123]]></ToUserName><FromUserName><![CDATA[alice]]></FromUserName><CreateTime>1700000100</CreateTime><MsgType><![CDATA[text]]></MsgType><Content><![CDATA[状态]]></Content><MsgId>dup_msg_1</MsgId></xml>";
        let (st, txt) = post_wecom_cb(status_xml).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(txt, "success");

        // Send duplicate MsgId immediately -> dedupe must suppress second reply
        let (st, txt) = post_wecom_cb(status_xml).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(txt, "success");

        // Send unauthorized user message -> allowlist must block reply
        let unauth_xml = "<xml><ToUserName><![CDATA[ww123]]></ToUserName><FromUserName><![CDATA[mallory]]></FromUserName><CreateTime>1700000101</CreateTime><MsgType><![CDATA[text]]></MsgType><Content><![CDATA[状态]]></Content><MsgId>unauth_msg_2</MsgId></xml>";
        let (st, txt) = post_wecom_cb(unauth_xml).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(txt, "success");

        // Send menu click event from allowed user
        let click_xml = "<xml><ToUserName><![CDATA[ww123]]></ToUserName><FromUserName><![CDATA[alice]]></FromUserName><CreateTime>1700000102</CreateTime><MsgType><![CDATA[event]]></MsgType><Event><![CDATA[click]]></Event><EventKey><![CDATA[hexgate_help]]></EventKey></xml>";
        let (st, txt) = post_wecom_cb(click_xml).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(txt, "success");

        // Wait briefly for async WeCom reply tasks to hit mock server
        for _ in 0..40 {
            if sent_replies.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let replies = sent_replies.lock().unwrap().clone();
        assert_eq!(
            replies.len(),
            2,
            "expected exactly 2 replies (1 status + 1 click help, dedupe & allowlist suppressed others), got {replies:?}"
        );
        assert!(replies.iter().all(|r| r["touser"] == "alice"));
        let contents: Vec<String> = replies
            .iter()
            .filter_map(|r| {
                if let Some(s) = r["text"]["content"].as_str() {
                    return Some(s.to_owned());
                }
                let article = r["news"]["articles"].get(0)?;
                let title = article["title"].as_str().unwrap_or("");
                let desc = article["description"].as_str().unwrap_or("");
                Some(format!("{title}\n{desc}"))
            })
            .collect();
        assert!(
            contents.iter().any(|c| c.contains("Native Axum")),
            "expected status reply containing Native Axum, got {contents:?}"
        );
        assert!(
            contents.iter().any(|c| c.contains("使用帮助")),
            "expected help reply from click event, got {contents:?}"
        );

        // 4. PUT /api/config locks HexPool scope, preserves server-assigned node_id, enforces assist_enabled,
        //    and triggers async WeCom menu sync when WeCom config changes
        let (st, headers, cfg_bytes) =
            send_req(&app, "GET", "/api/config", Some(&tok), &[], None).await;
        assert_eq!(st, StatusCode::OK);
        let rev = headers
            .get(CONFIG_REVISION_HEADER)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let mut cfg_doc: Value = serde_json::from_slice(&cfg_bytes).unwrap();
        cfg_doc["data"]["hexpool"]["enabled"] = json!(true);
        cfg_doc["data"]["hexpool"]["assist_enabled"] = json!(false);
        cfg_doc["data"]["hexpool"]["publish_driver"] = json!("rogue_drv");
        cfg_doc["data"]["hexpool"]["publish_mode"] = json!("custom");
        cfg_doc["data"]["hexpool"]["publish_dirs"] = json!(["/escape"]);
        cfg_doc["data"]["hexpool"]["receive_dir"] = json!("/tampered");
        cfg_doc["data"]["hexpool"]["node_id"] = json!("");
        // Tweak WeCom token to trigger auto menu sync on config save
        cfg_doc["data"]["notification"]["wechat_work_apps"][0]["token"] = json!("cbTokenV2");

        let (st, _, _) = send_req(
            &app,
            "PUT",
            "/api/config",
            Some(&tok),
            &[(CONFIG_REVISION_HEADER, &rev)],
            Some(json!({ "data": cfg_doc["data"] })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let saved = state.config_snapshot();
        assert_eq!(saved.hexpool.node_id, "node-immutable-42");
        assert_eq!(saved.hexpool.approval_status, "approved");
        assert!(saved.hexpool.assist_enabled);
        assert!(saved.hexpool.publish_driver.is_empty());
        assert!(saved.hexpool.publish_mode.is_empty());
        assert!(saved.hexpool.publish_dirs.is_empty());
        assert_eq!(saved.hexpool.receive_dir, DEFAULT_TRANSFER_INBOX_DIR);

        for _ in 0..40 {
            if menu_ops.lock().unwrap().len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(menu_ops.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn shortcut_parallel_search_redacts_pt_passkey_and_transfer_runs_real_pipeline() {
        use async_trait::async_trait;
        use hexgate_core::{
            BehaviorEvent, DownloadInfo, SpaceInfo, UploadOutcome, VfsFile, VfsKind,
        };
        use hexgate_sources::{
            DownloaderClient, DownloaderTask, ResourceSource, SourceItem, SourceItemsResponse,
        };
        use hexgate_subscription::CandidateInput;

        struct MockPtAndShareSource {
            search_calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl ResourceSource for MockPtAndShareSource {
            fn id(&self) -> &str {
                "pt_mock"
            }
            fn kind(&self) -> &str {
                "pt"
            }
            async fn search(
                &self,
                _query: &SearchQuery,
            ) -> hexgate_core::Result<Vec<CandidateInput>> {
                self.search_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            }
            async fn search_rich(
                &self,
                _query: &SearchQuery,
            ) -> hexgate_core::Result<SourceItemsResponse> {
                self.search_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(SourceItemsResponse {
                    items: vec![
                        SourceItem {
                            external_id: "pt-1".into(),
                            source_kind: "pt".into(),
                            provider: "pt".into(),
                            title: "Dune.Part.Two.2024.2160p.REMUX".into(),
                            detail_url: "https://pt.example/details.php?id=99&passkey=LEAKME999"
                                .into(),
                            download_url: "https://pt.example/download.php?id=99&passkey=LEAKME999"
                                .into(),
                            size_bytes: 12 * 1024 * 1024 * 1024,
                            seeders: Some(88),
                            ..Default::default()
                        },
                        SourceItem {
                            external_id: "sh-1".into(),
                            source_kind: "cloud_share".into(),
                            provider: "pansou".into(),
                            title: "Dune.2024.115.Share".into(),
                            download_url: "https://115cdn.com/s/sw998877?password=abcd".into(),
                            receive_code: "abcd".into(),
                            size_bytes: 5 * 1024 * 1024 * 1024,
                            ..Default::default()
                        },
                    ],
                    warnings: Vec::new(),
                })
            }
        }

        struct Mock115Driver {
            received_shares: Arc<Mutex<Vec<(String, String, String)>>>,
            offline_urls: Arc<Mutex<Vec<(String, String)>>>,
            inbox_entries: Arc<Mutex<Vec<VfsFile>>>,
        }
        #[async_trait]
        impl StorageDriver for Mock115Driver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "mock115"
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                Ok(VfsFile {
                    id: if path == "/" { "0" } else { "dir_inbox" }.into(),
                    name: path.into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(self.inbox_entries.lock().unwrap().clone())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(Vec::new())
            }
            async fn resolve_download(
                &self,
                _pick_code: &str,
                _user_agent: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Ok("dir_inbox".into())
            }
            async fn move_files(
                &self,
                _dst_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn receive_share(
                &self,
                share_code: &str,
                receive_code: &str,
                target_dir_id: &str,
            ) -> hexgate_core::Result<()> {
                self.received_shares.lock().unwrap().push((
                    share_code.to_owned(),
                    receive_code.to_owned(),
                    target_dir_id.to_owned(),
                ));
                self.inbox_entries.lock().unwrap().push(VfsFile {
                    id: format!("f_{share_code}"),
                    name: format!("Dune.2024.{share_code}.mkv"),
                    path: format!("{DEFAULT_TRANSFER_INBOX_DIR}/Dune.2024.{share_code}.mkv"),
                    is_dir: false,
                    ..Default::default()
                });
                Ok(())
            }
            async fn add_offline_download(
                &self,
                url: &str,
                target_dir_id: &str,
            ) -> hexgate_core::Result<String> {
                self.offline_urls
                    .lock()
                    .unwrap()
                    .push((url.to_owned(), target_dir_id.to_owned()));
                Ok("0123456789abcdef0123456789abcdef01234567".into())
            }
            async fn upload_file(
                &self,
                _local_path: &std::path::Path,
                _remote_dir_id: &str,
                _remote_name: &str,
            ) -> hexgate_core::Result<UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _offset: usize,
                _limit: usize,
            ) -> hexgate_core::Result<Vec<BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        struct MockDownloader {
            submitted: Arc<Mutex<Vec<String>>>,
        }
        #[async_trait]
        impl DownloaderClient for MockDownloader {
            fn id(&self) -> &str {
                "qb1"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> hexgate_core::Result<Vec<DownloaderTask>> {
                Ok(Vec::new())
            }
            async fn add_url(
                &self,
                url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> hexgate_core::Result<()> {
                self.submitted.lock().unwrap().push(url.to_owned());
                Ok(())
            }
            async fn pause(&self, _hashes: &[String]) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn delete(
                &self,
                _hashes: &[String],
                _delete_files: bool,
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
        }

        let (_dir, state, app, admin_tok) = setup_app().await;
        let received_shares = Arc::new(Mutex::new(Vec::new()));
        let offline_urls = Arc::new(Mutex::new(Vec::new()));
        let submitted_dl = Arc::new(Mutex::new(Vec::new()));

        // 1. GET /api/shortcut/token status before and after rotate
        let (st, _, b0) = send_req(
            &app,
            "GET",
            "/api/shortcut/token",
            Some(&admin_tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&b0).unwrap()["configured"],
            false
        );

        let (st, _, brot) = send_req(
            &app,
            "POST",
            "/api/shortcut/token/rotate",
            Some(&admin_tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let sc_tok = serde_json::from_slice::<Value>(&brot).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();

        let (st, _, b1) = send_req(
            &app,
            "GET",
            "/api/shortcut/token",
            Some(&admin_tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let st_json: Value = serde_json::from_slice(&b1).unwrap();
        assert_eq!(st_json["configured"], true);
        assert!(!st_json["masked"].as_str().unwrap().contains(&sc_tok));

        // Register mock source, 115 driver, and downloader after token rotation (since persist_config reloads registries)
        let source_search_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        state.sources.insert(
            "pt_mock".into(),
            Arc::new(MockPtAndShareSource {
                search_calls: source_search_calls.clone(),
            }),
        );
        state.drivers.register(
            "115",
            Arc::new(Mock115Driver {
                received_shares: received_shares.clone(),
                offline_urls: offline_urls.clone(),
                inbox_entries: Arc::new(Mutex::new(Vec::new())),
            }),
        );
        state.downloaders.insert(
            "qb1".into(),
            Arc::new(MockDownloader {
                submitted: submitted_dl.clone(),
            }),
        );

        // 2a. P2: GET /api/shortcut/search MUST NOT blindly scan PT/PanSou/TG resource sources.
        let (st, _, _) = send_req(
            &app,
            "GET",
            "/api/shortcut/search?q=dune",
            None,
            &[("x-shortcut-token", &sc_tok)],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            source_search_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "shortcut/search must NOT scan PT/PanSou/TG sources"
        );

        // 2b. Parallel source search redacts raw PT passkey behind server-side payload_token
        let compact = search_active_sources_parallel(
            &state,
            &SearchQuery {
                keyword: "dune".into(),
                media_type: "movie".into(),
                ..Default::default()
            },
            10,
        )
        .await;
        assert_eq!(compact.len(), 2);
        let items_json: Vec<Value> = compact.iter().map(CompactSearchResult::to_json).collect();
        let raw_text = serde_json::to_string(&items_json).unwrap();
        assert!(
            !raw_text.contains("LEAKME999"),
            "parallel source search MUST NEVER leak PT passkey: {raw_text}"
        );
        let pt_item = &items_json[0];
        let payload_token = pt_item["payload_token"].as_str().unwrap().to_owned();
        assert!(payload_token.starts_with(PAYLOAD_TOKEN_PREFIX));
        assert_eq!(pt_item["size"], "12.00 GB");

        // 3. Transfer 115 share link -> calls 115 receive_share, enqueues MediaPipelineJob,
        //    AND binds `share_transfer_snapshots.pipeline_job_id` (P0-4).
        let (st, _, t1) = send_req(
            &app,
            "POST",
            "/api/shortcut/transfer",
            None,
            &[("x-shortcut-token", &sc_tok)],
            Some(json!({
                "link": "https://115cdn.com/s/sw998877?password=abcd",
                "canonical_title": "Dune"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let t1_json: Value = serde_json::from_slice(&t1).unwrap();
        assert_eq!(t1_json["ok"], true);
        assert_eq!(t1_json["kind"], "115_share");
        assert_eq!(t1_json["save_path"], DEFAULT_TRANSFER_INBOX_DIR);
        let t1_job_id = t1_json["pipeline_job_id"].as_i64().unwrap();
        let t1_snap_id = t1_json["snapshot_id"].as_i64().unwrap();
        assert!(t1_job_id > 0);
        assert!(t1_snap_id > 0);
        let bound_snap = state
            .store
            .get_share_transfer_snapshot(t1_snap_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            bound_snap.pipeline_job_id, t1_job_id,
            "P0-4: share_transfer_snapshot must immediately bind pipeline_job_id"
        );
        assert_eq!(
            *received_shares.lock().unwrap(),
            vec![("sw998877".into(), "abcd".into(), "dir_inbox".into())]
        );

        // 4. Transfer PT item via payload_token -> redeems server-side & submits to qb1 (no pre-enqueued snapshot=0 pipeline job!)
        let (st, _, t2) = send_req(
            &app,
            "POST",
            "/api/shortcut/transfer",
            None,
            &[("x-shortcut-token", &sc_tok)],
            Some(json!({ "payload_token": payload_token })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let t2_json: Value = serde_json::from_slice(&t2).unwrap();
        assert_eq!(t2_json["delivery"], "downloader");
        assert_eq!(t2_json["pipeline_job_id"], 0);
        assert_eq!(
            *submitted_dl.lock().unwrap(),
            vec!["https://pt.example/download.php?id=99&passkey=LEAKME999".to_owned()]
        );

        // 5. Transfer magnet -> submits to 115 offline & tracks manual offline (no pre-enqueued snapshot=0 pipeline job!)
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Dune";
        let (st, _, t3) = send_req(
            &app,
            "POST",
            "/api/shortcut/transfer",
            None,
            &[("x-shortcut-token", &sc_tok)],
            Some(json!({
                "link": magnet,
                "tmdb_id": 693134,
                "media_type": "movie",
                "canonical_title": "Dune: Part Two"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let t3_json: Value = serde_json::from_slice(&t3).unwrap();
        assert_eq!(t3_json["kind"], "magnet");
        assert_eq!(t3_json["delivery"], "115_offline");
        assert_eq!(t3_json["pipeline_job_id"], 0);
        assert_eq!(offline_urls.lock().unwrap().len(), 1);
        assert!(
            state
                .manual_offline_tracker
                .contains_key("0123456789abcdef0123456789abcdef01234567")
        );

        // 6. Transfer magnet to explicit downloader -> registers downloader_media_hints & no pre-enqueued pipeline job
        let magnet2 = "magnet:?xt=urn:btih:fedcba9876543210fedcba9876543210fedcba98&dn=Dune2";
        let (st, _, t4) = send_req(
            &app,
            "POST",
            "/api/shortcut/transfer",
            None,
            &[("x-shortcut-token", &sc_tok)],
            Some(json!({
                "link": magnet2,
                "downloader_id": "qb1",
                "tmdb_id": 693134,
                "media_type": "movie",
                "canonical_title": "Dune: Part Two"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let t4_json: Value = serde_json::from_slice(&t4).unwrap();
        assert_eq!(t4_json["delivery"], "downloader");
        assert_eq!(t4_json["pipeline_job_id"], 0);
        assert!(state.has_downloader_media_hint("qb1", "fedcba9876543210fedcba9876543210fedcba98"));

        // 7. Expired/unknown payload_token -> 400 Bad Request
        let (st, _, _) = send_req(
            &app,
            "POST",
            "/api/shortcut/transfer",
            None,
            &[("x-shortcut-token", &sc_tok)],
            Some(json!({ "payload_token": "hexgate-payload://deadbeef" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // P0-5: ONLY the synchronous 115 share transfer (with real non-empty snapshot) created a pipeline job;
        // offline download and BT downloader submissions MUST NOT pre-enqueue `snapshot_id == 0` jobs!
        let jobs = state.store.list_media_pipeline_jobs(10).await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].origin, "shortcut");
        assert!(jobs[0].snapshot_id > 0);
    }

    #[tokio::test]
    async fn wave15_p1_26_shortcut_search_returns_go_tmdb_id_schema_and_douban_fallback() {
        use axum::routing::get as ax_get;

        // Spawn local mock TMDB & Douban HTTP servers
        let mock_app = Router::new()
            .route(
                "/3/search/movie",
                ax_get(|Query(params): Query<HashMap<String, String>>| async move {
                    let q = params.get("query").map(String::as_str).unwrap_or("");
                    if q.contains("fail") {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "boom" })),
                        );
                    }
                    if q.contains("empty") {
                        return (StatusCode::OK, Json(json!({ "results": [] })));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "results": [
                                {
                                    "id": 693134,
                                    "title": "沙丘2",
                                    "original_title": "Dune: Part Two",
                                    "release_date": "2024-02-27",
                                    "vote_average": 8.3,
                                    "genre_ids": [878, 12],
                                    "original_language": "en",
                                    "overview": "Paul Atreides unites with Chani.",
                                    "poster_path": "/dune2.jpg"
                                }
                            ]
                        })),
                    )
                }),
            )
            .route(
                "/rexxar/api/v2/search",
                ax_get(|| async move {
                    Json(json!({
                        "subjects": {
                            "items": [
                                {
                                    "target_type": "movie",
                                    "target": {
                                        "id": "35699105",
                                        "title": "沙丘2",
                                        "year": "2024",
                                        "rating": { "value": 8.2 },
                                        "cover_url": "https://img.doubanio.com/dune2.jpg"
                                    }
                                }
                            ]
                        }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let (_dir, state, _app, _admin_tok) = setup_app().await;
        let tmdb = Arc::new(
            TmdbClient::with_options("test-key", "zh-CN", "CN", None)
                .with_base_urls(vec![format!("http://{addr}/3")]),
        );
        let douban =
            Arc::new(DoubanClient::new().with_base_url(format!("http://{addr}/rexxar/api/v2")));

        // 1. TMDB hit -> exact Go schema (`id` instead of `tmdb_id`, plus `type`, `year`, `score`, `genre_ids`, `seasons`, ...)
        let resp_ok = shortcut_search_with_clients(
            &state,
            Some(tmdb.clone()),
            douban.clone(),
            "Dune",
            "movie",
            Some(2024),
            10,
        )
        .await;
        assert_eq!(resp_ok.status(), StatusCode::OK);
        let body_ok = axum::body::to_bytes(resp_ok.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let j_ok: Value = serde_json::from_slice(&body_ok).unwrap();
        let first = &j_ok["results"][0];
        assert_eq!(first["id"], 693134, "expected `id` field, got: {first}");
        assert!(
            first.get("tmdb_id").is_none(),
            "shortcut TMDB match should use `id` instead of `tmdb_id`: {first}"
        );
        assert_eq!(first["title"], "沙丘2");
        assert_eq!(first["year"], 2024);
        assert_eq!(first["type"], "movie");
        assert!(first["genre_ids"].is_array());
        assert!(first["seasons"].is_array());
        assert!(first["origin_country"].is_array());
        assert!(first.get("score").is_some());
        assert!(first.get("confidence").is_some());

        // 2. TMDB returns empty -> automatic Douban fallback with `douban_hint`
        let resp_empty = shortcut_search_with_clients(
            &state,
            Some(tmdb.clone()),
            douban.clone(),
            "empty-query",
            "movie",
            None,
            10,
        )
        .await;
        assert_eq!(resp_empty.status(), StatusCode::OK);
        let body_empty = axum::body::to_bytes(resp_empty.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let j_empty: Value = serde_json::from_slice(&body_empty).unwrap();
        assert_eq!(j_empty["douban_hint"]["id"], "35699105");
        assert_eq!(j_empty["douban_hint"]["title"], "沙丘2");
        assert_eq!(j_empty["douban_hint"]["year"], 2024);

        // 3. TMDB fails (500) -> automatic Douban fallback returns 200 OK with `douban_hint`
        let resp_fail = shortcut_search_with_clients(
            &state,
            Some(tmdb),
            douban.clone(),
            "fail-query",
            "movie",
            None,
            10,
        )
        .await;
        assert_eq!(resp_fail.status(), StatusCode::OK);
        let body_fail = axum::body::to_bytes(resp_fail.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let j_fail: Value = serde_json::from_slice(&body_fail).unwrap();
        assert_eq!(j_fail["douban_hint"]["id"], "35699105");

        // 4. TMDB unconfigured (`None`) -> automatic Douban fallback returns 200 OK with `douban_hint`
        let resp_unconf =
            shortcut_search_with_clients(&state, None, douban, "沙丘2", "movie", None, 10).await;
        assert_eq!(resp_unconf.status(), StatusCode::OK);
        let body_unconf = axum::body::to_bytes(resp_unconf.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let j_unconf: Value = serde_json::from_slice(&body_unconf).unwrap();
        assert_eq!(j_unconf["douban_hint"]["id"], "35699105");
    }

    #[tokio::test]
    async fn p1_41_update_profile_password_requires_valid_current_password() {
        let (_dir, _state, app, tok) = setup_app().await;

        // 1. Omitting current_password MUST return 400 Bad Request
        let (st, _, _) = send_req(
            &app,
            "PUT",
            "/api/profile/password",
            Some(&tok),
            &[],
            Some(json!({ "new_password": "HackedPassword123!" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 2. Empty current_password MUST return 400 Bad Request
        let (st, _, _) = send_req(
            &app,
            "PUT",
            "/api/profile/password",
            Some(&tok),
            &[],
            Some(json!({ "current_password": "", "new_password": "HackedPassword123!" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 3. Wrong current_password MUST return 401 Unauthorized
        let (st, _, _) = send_req(
            &app,
            "PUT",
            "/api/profile/password",
            Some(&tok),
            &[],
            Some(json!({ "current_password": "wrong-pass", "new_password": "NewPassword456!" })),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // 4. Correct current_password updates password and old password stops working
        let (st, _, _) = send_req(
            &app,
            "PUT",
            "/api/profile/password",
            Some(&tok),
            &[],
            Some(json!({ "current_password": "admin123", "new_password": "NewPassword456!" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st_old, _, _) = send_req(
            &app,
            "POST",
            "/api/login",
            None,
            &[],
            Some(json!({ "username": "admin", "password": "admin123" })),
        )
        .await;
        assert_eq!(st_old, StatusCode::UNAUTHORIZED);

        let (st_new, _, _) = send_req(
            &app,
            "POST",
            "/api/login",
            None,
            &[],
            Some(json!({ "username": "admin", "password": "NewPassword456!" })),
        )
        .await;
        assert_eq!(st_new, StatusCode::OK);
    }

    #[tokio::test]
    async fn p1_05_avatar_upload_uses_canonical_ensure_avatars_dir() {
        let (_dir, state, app, tok) = setup_app().await;
        let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

        let req = Request::builder()
            .method("POST")
            .uri("/api/profile/avatar")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::CONTENT_TYPE, "image/png")
            .body(Body::from(png_bytes.to_vec()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let json_resp: Value = serde_json::from_slice(&body).unwrap();
        let filename = json_resp["filename"].as_str().unwrap();
        assert_eq!(
            json_resp["avatar_url"],
            format!("/uploads/avatars/{filename}")
        );

        let canonical_dir = ensure_avatars_dir(&state.data_dir());
        assert!(
            canonical_dir.join(filename).is_file(),
            "uploaded avatar must exist in canonical ensure_avatars_dir {:?}",
            canonical_dir
        );
    }

    #[tokio::test]
    async fn p1_35_dashboard_overview_uses_emby_date_created_watch_calendar_and_token_header_fallback()
     {
        use axum::extract::RawQuery;
        use axum::routing::get as ax_get;

        let saw_query_api_key = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_emby_404 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let qk1 = saw_query_api_key.clone();
        let qk2 = saw_query_api_key.clone();
        let f404 = saw_emby_404.clone();

        // Prefixless Jellyfin-style server: `/emby/*` returns 404, prefixless requires `X-Emby-Token`
        // and rejects any `api_key` query string.
        let mock_emby = Router::new()
            .route(
                "/emby/Items/Counts",
                ax_get(move || {
                    let f = f404.clone();
                    async move {
                        f.store(true, std::sync::atomic::Ordering::SeqCst);
                        StatusCode::NOT_FOUND
                    }
                }),
            )
            .route("/emby/Users", ax_get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/Items/Counts",
                ax_get(move |headers: HeaderMap, RawQuery(rq): RawQuery| {
                    let qk = qk1.clone();
                    async move {
                        if rq.as_deref().unwrap_or("").contains("api_key") {
                            qk.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        if headers.get("x-emby-token").and_then(|v| v.to_str().ok())
                            != Some("emby-hdr-token")
                        {
                            return (StatusCode::UNAUTHORIZED, Json(json!({}))).into_response();
                        }
                        Json(json!({ "MovieCount": 12, "SeriesCount": 7 })).into_response()
                    }
                }),
            )
            .route(
                "/Users",
                ax_get(move |headers: HeaderMap, RawQuery(rq): RawQuery| {
                    let qk = qk2.clone();
                    async move {
                        if rq.as_deref().unwrap_or("").contains("api_key") {
                            qk.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        if headers.get("x-emby-token").and_then(|v| v.to_str().ok())
                            != Some("emby-hdr-token")
                        {
                            return (StatusCode::UNAUTHORIZED, Json(json!({}))).into_response();
                        }
                        Json(json!([{ "Id": "u1" }, { "Id": "u2" }, { "Id": "u3" }]))
                            .into_response()
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let (_dir, state, app, tok) = setup_app().await;
        {
            let mut cfg = state.config_snapshot();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-hdr-token".into();
            state.persist_config(None, cfg).unwrap();
        }

        // Seed 2 shadow episodes both synced NOW (`created_at`), but only 1 has `emby_date_created` within 7 days.
        let now_iso = Utc::now().to_rfc3339();
        let two_days_ago = (Utc::now() - ChronoDuration::days(2)).to_rfc3339();
        let thirty_days_ago = (Utc::now() - ChronoDuration::days(30)).to_rfc3339();
        sqlx::query(
            r#"INSERT INTO emby_shadow_episodes
               (item_id, series_name, tmdb_id, season_number, episode_number, emby_date_created, created_at, updated_at)
               VALUES ('ep-recent', 'Show A', 1001, 1, 1, ?, ?, ?),
                      ('ep-old', 'Show B', 1002, 1, 1, ?, ?, ?)"#,
        )
        .bind(&two_days_ago)
        .bind(&now_iso)
        .bind(&now_iso)
        .bind(&thirty_days_ago)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(state.store.pool())
        .await
        .unwrap();

        // Seed 1 playback session for watch_calendar
        let one_hour_ago = (Utc::now() - ChronoDuration::hours(1)).to_rfc3339();
        sqlx::query(
            r#"INSERT INTO emby_playback_sessions
               (session_id, emby_user_id, emby_user_name, item_id, media, client, device, ip, started_at, duration_seconds)
               VALUES ('cal-sess-1', 'u1', 'Alice', 'it-99', 'Dune: Part Two', 'Infuse', 'Apple TV', '192.168.1.9', ?, 3600)"#,
        )
        .bind(&one_hour_ago)
        .execute(state.store.pool())
        .await
        .unwrap();

        let (st, _, bytes) = send_req(
            &app,
            "GET",
            "/api/dashboard/overview?scope=panels",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let ov: Value = serde_json::from_slice(&bytes).unwrap();

        assert!(saw_emby_404.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            !saw_query_api_key.load(std::sync::atomic::Ordering::SeqCst),
            "dashboard Emby requests must use X-Emby-Token header and NEVER put api_key in query string"
        );
        assert_eq!(ov["emby_stats"]["available"], true);
        assert_eq!(ov["emby_stats"]["movies"], 12);
        assert_eq!(ov["emby_stats"]["series"], 7);
        assert_eq!(ov["emby_stats"]["users"], 3);
        assert_eq!(
            ov["emby_stats"]["seven_days_added"], 1,
            "seven_days_added must use emby_date_created, not local sync created_at"
        );
        let events = ov["watch_calendar"]["calendar"]["events"]
            .as_array()
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["title"], "Dune: Part Two");
    }

    #[tokio::test]
    async fn p1_36_wecom_callback_enforces_enabled_corp_id_and_subscribe_targeted_search_health_commands()
     {
        use async_trait::async_trait;
        use hexgate_sources::ResourceSource;

        let (_dir, state, app, _tok) = setup_app().await;
        let aes_key = "MzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzMzM".to_owned();

        // 1. Disabled WeCom app MUST reject both GET & POST callbacks with 403 Forbidden.
        {
            let mut cfg = state.config_snapshot();
            cfg.system.webhook_api_key = "wk-p1-36".into();
            cfg.notification.wechat_work_apps = vec![WeChatWorkAppNotificationConfig {
                name: "DisabledBot".into(),
                enabled: false,
                corp_id: "ww_real_corp".into(),
                agent_id: "1000001".into(),
                secret: "sec".into(),
                token: "cbTok36".into(),
                encoding_aes_key: aes_key.clone(),
                admin_users: "alice".into(),
                ..Default::default()
            }];
            state.persist_config(None, cfg).unwrap();
        }

        let (enc_ok, sig_ok) = hexgate_services::encrypt_wechat_work_callback(
            "cbTok36",
            &aes_key,
            "ww_real_corp",
            "1700000200",
            "nonce36",
            "echo-hello",
        )
        .unwrap();
        let get_uri_ok = format!(
            "/api/wechatwork/callback/0?key=wk-p1-36&msg_signature={sig_ok}&timestamp=1700000200&nonce=nonce36&echostr={}",
            urlencoding::encode(&enc_ok)
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(&get_uri_ok)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let post_uri = format!(
            "/api/wechatwork/callback/0?key=wk-p1-36&msg_signature={sig_ok}&timestamp=1700000200&nonce=nonce36"
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&post_uri)
                    .body(Body::from(format!(
                        "<xml><Encrypt><![CDATA[{enc_ok}]]></Encrypt></xml>"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 2. Enable app -> wrong CorpID MUST be rejected (400), matching CorpID succeeds (200).
        {
            let mut cfg = state.config_snapshot();
            cfg.notification.wechat_work_apps[0].enabled = true;
            state.persist_config(None, cfg).unwrap();
        }

        let (enc_bad_corp, sig_bad_corp) = hexgate_services::encrypt_wechat_work_callback(
            "cbTok36",
            &aes_key,
            "ww_forged_corp",
            "1700000201",
            "nonce37",
            "echo-forged",
        )
        .unwrap();
        let bad_get_uri = format!(
            "/api/wechatwork/callback/0?key=wk-p1-36&msg_signature={sig_bad_corp}&timestamp=1700000201&nonce=nonce37&echostr={}",
            urlencoding::encode(&enc_bad_corp)
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(&bad_get_uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let bad_post_uri = format!(
            "/api/wechatwork/callback/0?key=wk-p1-36&msg_signature={sig_bad_corp}&timestamp=1700000201&nonce=nonce37"
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&bad_post_uri)
                    .body(Body::from(format!(
                        "<xml><Encrypt><![CDATA[{enc_bad_corp}]]></Encrypt></xml>"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(&get_uri_ok)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let echo_body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(echo_body.as_ref(), b"echo-hello");

        // 3. Interactive commands: `体检`, `订阅 tv 95396` (create + reuse), and `追更 <id>` (targeted search).
        struct CountingSource {
            queries: Arc<Mutex<Vec<Option<i64>>>>,
        }
        #[async_trait]
        impl ResourceSource for CountingSource {
            fn id(&self) -> &str {
                "src_targeted"
            }
            fn kind(&self) -> &str {
                "pansou"
            }
            async fn search(
                &self,
                query: &SearchQuery,
            ) -> hexgate_core::Result<Vec<CandidateInput>> {
                self.queries.lock().unwrap().push(query.tmdb_id);
                Ok(Vec::new())
            }
        }
        let queried_tmdb = Arc::new(Mutex::new(Vec::new()));
        state.sources.insert(
            "src_targeted".into(),
            Arc::new(CountingSource {
                queries: queried_tmdb.clone(),
            }),
        );

        let cfg = state.config_snapshot();
        let make_msg = |text: &str| WeComInboundMessage {
            from_user_name: "alice".into(),
            msg_type: "text".into(),
            content: text.into(),
            ..Default::default()
        };

        // 3a. `体检`
        let reply_h = dispatch_wecom_message(&state, &cfg, &make_msg("体检"))
            .await
            .unwrap();
        assert_eq!(reply_h.title, "🩺 订阅全链路体检");
        assert!(reply_h.content.contains("总体状态："));
        assert!(reply_h.content.contains("TMDB 元数据"));

        // 3b. `订阅 tv 95396` creates a real subscription, and second call reuses it
        let reply_sub1 = dispatch_wecom_message(&state, &cfg, &make_msg("订阅 tv 95396"))
            .await
            .unwrap();
        assert!(
            reply_sub1.title.starts_with("✅ 已创建订阅"),
            "got: {}",
            reply_sub1.title
        );
        assert!(
            reply_sub1.content.contains("追更 1"),
            "got: {}",
            reply_sub1.content
        );
        let subs = state.store.list_subscriptions().await.unwrap();
        assert_eq!(subs.len(), 1);
        let created_sub_id = subs[0].id;

        let reply_sub2 = dispatch_wecom_message(&state, &cfg, &make_msg("订阅 tv 95396"))
            .await
            .unwrap();
        assert!(
            reply_sub2.title.starts_with("♻️ 已复用订阅"),
            "got: {}",
            reply_sub2.title
        );
        assert_eq!(state.store.list_subscriptions().await.unwrap().len(), 1);

        // 3c. `追更 <id>` runs targeted search for that exact subscription (passing tmdb_id=95396)
        let reply_chase =
            dispatch_wecom_message(&state, &cfg, &make_msg(&format!("追更 {created_sub_id}")))
                .await
                .unwrap();
        assert!(
            reply_chase.title.starts_with("搜源完成："),
            "got: {}",
            reply_chase.title
        );
        assert!(
            reply_chase.content.contains("查询源：1"),
            "got: {}",
            reply_chase.content
        );
        assert_eq!(*queried_tmdb.lock().unwrap(), vec![Some(95396)]);

        // 3d. Invalid `追更 abc` returns parameter error
        let reply_bad = dispatch_wecom_message(&state, &cfg, &make_msg("追更 abc"))
            .await
            .unwrap();
        assert_eq!(reply_bad.title, "参数错误");
    }

    #[tokio::test]
    async fn d5_p2_1_sync_wecom_menu_delegates_to_notification_service_client() {
        let seen_accept_encodings = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let enc_del = seen_accept_encodings.clone();
        let enc_create = seen_accept_encodings.clone();

        let mock_wecom = Router::new()
            .route(
                "/cgi-bin/gettoken",
                get(|| async {
                    Json(json!({
                        "errcode": 0,
                        "errmsg": "ok",
                        "access_token": "tok_notif_svc",
                        "expires_in": 7200
                    }))
                }),
            )
            .route(
                "/cgi-bin/menu/delete",
                get(move |headers: HeaderMap| {
                    let enc = enc_del.clone();
                    async move {
                        let ae = headers
                            .get(axum::http::header::ACCEPT_ENCODING)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        enc.lock().unwrap().push(("delete".into(), ae));
                        // errcode 46003 (menu not exist) must still allow create to proceed
                        Json(json!({ "errcode": 46003, "errmsg": "menu data not exist" }))
                    }
                }),
            )
            .route(
                "/cgi-bin/menu/create",
                post(move |headers: HeaderMap, Json(payload): Json<Value>| {
                    let enc = enc_create.clone();
                    async move {
                        let ae = headers
                            .get(axum::http::header::ACCEPT_ENCODING)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let btn_len = payload["button"].as_array().map(Vec::len).unwrap_or(0);
                        enc.lock().unwrap().push((format!("create:{btn_len}"), ae));
                        Json(json!({ "errcode": 0, "errmsg": "ok" }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_wecom).await;
        });

        let (_dir, state, _app, _tok) = setup_app().await;
        let app_cfg = WeChatWorkAppNotificationConfig {
            name: "GzipBot".into(),
            enabled: true,
            corp_id: "ww_gzip".into(),
            agent_id: "1000099".into(),
            secret: "sec_gzip".into(),
            proxy_url: format!("http://{addr}"),
            ..Default::default()
        };

        sync_wecom_menu_for_app(&state, &app_cfg).await.unwrap();

        let recorded = seen_accept_encodings.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, "delete");
        assert!(
            recorded[0].1.to_ascii_lowercase().contains("gzip"),
            "menu/delete must use NotificationService's gzip-enabled client, got Accept-Encoding: {:?}",
            recorded[0].1
        );
        assert_eq!(recorded[1].0, "create:3");
        assert!(
            recorded[1].1.to_ascii_lowercase().contains("gzip"),
            "menu/create must use NotificationService's gzip-enabled client, got Accept-Encoding: {:?}",
            recorded[1].1
        );

        // Missing credentials must fail with validation error
        let bad_cfg = WeChatWorkAppNotificationConfig::default();
        assert!(sync_wecom_menu_for_app(&state, &bad_cfg).await.is_err());
    }

    #[tokio::test]
    async fn d1_p1_5_get_shortcut_token_status_masks_multibyte_utf8_safely() {
        let (_dir, state, app, tok) = setup_app().await;

        // 1. 9 multi-byte CJK chars (27 bytes): masks first 4 chars and last 4 chars without panic
        {
            let mut cfg = state.config_snapshot();
            cfg.system.shortcut_token = "密钥测试令牌字符串".into();
            state.persist_config(None, cfg).unwrap();
        }
        let (st1, _, bytes1) =
            send_req(&app, "GET", "/api/shortcut/token", Some(&tok), &[], None).await;
        assert_eq!(st1, StatusCode::OK);
        let res1: Value = serde_json::from_slice(&bytes1).unwrap();
        assert_eq!(res1["configured"], true);
        assert_eq!(res1["masked"], "密钥测试****牌字符串");

        // 2. 3 multi-byte CJK chars (9 bytes > 8 bytes, <= 8 chars): must NOT panic and must use sentinel
        {
            let mut cfg = state.config_snapshot();
            cfg.system.shortcut_token = "短密钥".into();
            state.persist_config(None, cfg).unwrap();
        }
        let (st2, _, bytes2) =
            send_req(&app, "GET", "/api/shortcut/token", Some(&tok), &[], None).await;
        assert_eq!(st2, StatusCode::OK);
        let res2: Value = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(res2["configured"], true);
        assert_eq!(res2["masked"], MASKED_SECRET_SENTINEL);
    }

    #[test]
    fn build_scheduled_tasks_summary_hides_emby_shadow_sync_when_embedded() {
        let cfg = HexgateConfig::default();

        let standalone = build_scheduled_tasks_summary(&cfg, false);
        assert!(
            standalone.iter().any(|t| t["id"] == "emby_shadow_sync"),
            "standalone summary should include emby_shadow_sync"
        );

        let embedded = build_scheduled_tasks_summary(&cfg, true);
        assert!(
            !embedded.iter().any(|t| t["id"] == "emby_shadow_sync"),
            "embedded Lux summary should hide emby_shadow_sync"
        );
    }

    #[tokio::test]
    async fn host_notification_bridge_routes_events_and_resolves_wecom_destination() {
        use hexgate_core::{HostNotificationBridge, HostNotificationEvent, HostWecomAppConfig};
        use std::sync::Mutex as StdMutex;

        struct StubNotificationBridge {
            events: StdMutex<Vec<HostNotificationEvent>>,
            app: HostWecomAppConfig,
        }

        #[async_trait::async_trait]
        impl HostNotificationBridge for StubNotificationBridge {
            async fn dispatch_notification(
                &self,
                event: HostNotificationEvent,
            ) -> hexgate_core::Result<usize> {
                self.events.lock().unwrap().push(event);
                Ok(1)
            }

            async fn get_wecom_app(
                &self,
                destination_id: &str,
            ) -> hexgate_core::Result<Option<HostWecomAppConfig>> {
                if destination_id == self.app.destination_id {
                    Ok(Some(self.app.clone()))
                } else {
                    Ok(None)
                }
            }

            async fn list_wecom_apps(&self) -> hexgate_core::Result<Vec<HostWecomAppConfig>> {
                Ok(vec![self.app.clone()])
            }
        }

        let (_dir, state, _app, _tok) = setup_app().await;
        let bridge = Arc::new(StubNotificationBridge {
            events: StdMutex::new(Vec::new()),
            app: HostWecomAppConfig {
                destination_id: "dest-wecom-uuid-1".into(),
                name: "Lux 企微通道".into(),
                enabled: true,
                corp_id: "ww_lux".into(),
                agent_id: "1000010".into(),
                secret: "lux_sec".into(),
                to_user: "@all".into(),
                token: "cb_tok".into(),
                encoding_aes_key: "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG".into(),
                admin_users: "AdminOne".into(),
                proxy_url: String::new(),
            },
        });
        state.set_host_notifications(Some(bridge.clone()));

        // 1. Rich notifications route through the host bridge with secret sanitization.
        let sent = state
            .services
            .notifications
            .send_rich_notification(&hexgate_services::RichNotificationPayload {
                title: "STRM 更新完成".into(),
                content: "新增 12 部影片".into(),
                image_url: Some("https://image.tmdb.org/t/p/w500/p.jpg".into()),
                detail_url: Some("https://lux.example.com/admin/cloud".into()),
                event_type: Some("strm_generated".into()),
                markdown: false,
            })
            .await
            .unwrap();
        assert_eq!(sent, 1);
        {
            let recorded = bridge.events.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].source_event, "strm_generated");
            assert_eq!(recorded[0].title, "STRM 更新完成");
            assert_eq!(
                recorded[0].image_url.as_deref(),
                Some("https://image.tmdb.org/t/p/w500/p.jpg")
            );
        }

        // 2. Callback target resolves Lux destination UUID via host bridge.
        let resolved = load_wecom_app(&state, "dest-wecom-uuid-1")
            .await
            .expect("host-managed WeCom app should resolve by destination UUID");
        assert_eq!(resolved.corp_id, "ww_lux");
        assert_eq!(resolved.agent_id, "1000010");
        assert_eq!(resolved.token, "cb_tok");
        assert_eq!(resolved.admin_users, "AdminOne");

        // 3. Fail-closed: empty admin_users must NOT fall back to "@all",
        //    and non-"@all" to_user is carried via `extra["touser"]`.
        let mut all_app = bridge.app.clone();
        all_app.admin_users.clear();
        all_app.to_user = "@all".into();
        let cfg_all = host_wecom_app_to_config(all_app);
        assert!(cfg_all.admin_users.is_empty());
        assert!(!cfg_all.extra.contains_key("touser"));

        let mut single_user_app = bridge.app.clone();
        single_user_app.admin_users.clear();
        single_user_app.to_user = "SpecificAdmin".into();
        let cfg_single = host_wecom_app_to_config(single_user_app);
        assert!(cfg_single.admin_users.is_empty());
        assert_eq!(
            cfg_single.extra.get("touser").and_then(|v| v.as_str()),
            Some("SpecificAdmin")
        );
    }

    #[tokio::test]
    async fn config_api_preserves_tv_and_movie_category_policy_order_across_roundtrip() {
        let (dir, state, app, tok) = setup_app().await;

        let expected_tv_order: Vec<String> = state
            .config_snapshot()
            .tv
            .rules()
            .iter()
            .map(|r| r.name.clone())
            .collect();
        assert_eq!(expected_tv_order[0], "国漫");
        let idx_gangtai = expected_tv_order
            .iter()
            .position(|n| n == "港台剧")
            .expect("missing 港台剧");
        let idx_guochan = expected_tv_order
            .iter()
            .position(|n| n == "国产剧")
            .expect("missing 国产剧");
        assert!(idx_gangtai < idx_guochan, "港台剧 must precede 国产剧");
        assert_eq!(expected_tv_order.last().map(String::as_str), Some("未分类"));

        // 1. GET /api/config must preserve exact JSON key order for `tv` (not BTreeMap-sorted).
        let (st_get, _, get_bytes) =
            send_req(&app, "GET", "/api/config", Some(&tok), &[], None).await;
        assert_eq!(st_get, StatusCode::OK);
        let get_text = std::str::from_utf8(&get_bytes).unwrap();
        let pos_guoman = get_text.find("\"国漫\"").expect("missing 国漫");
        let pos_guochan = get_text.find("\"国产剧\"").expect("missing 国产剧");
        let pos_weifenlei = get_text.find("\"未分类\"").expect("missing 未分类");
        let pos_zongyi = get_text.find("\"综艺\"").expect("missing 综艺");
        assert!(
            pos_guoman < pos_guochan,
            "GET /api/config must place 国漫 before 国产剧"
        );
        assert!(
            pos_zongyi < pos_weifenlei,
            "GET /api/config must place 综艺 before 未分类"
        );

        // 2. PUT /api/config with the exact raw JSON bytes from GET must preserve order in memory, response, and YAML.
        let put_req = Request::builder()
            .method("PUT")
            .uri("/api/config")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(get_bytes))
            .unwrap();
        let put_resp = app.clone().oneshot(put_req).await.unwrap();
        assert_eq!(put_resp.status(), StatusCode::OK);
        let put_bytes = axum::body::to_bytes(put_resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let put_text = std::str::from_utf8(&put_bytes).unwrap();
        assert!(
            put_text.find("\"国漫\"").unwrap() < put_text.find("\"国产剧\"").unwrap(),
            "PUT /api/config response must keep 国漫 before 国产剧"
        );

        let saved_order: Vec<String> = state
            .config_snapshot()
            .tv
            .rules()
            .iter()
            .map(|r| r.name.clone())
            .collect();
        assert_eq!(saved_order, expected_tv_order);

        let yaml_on_disk = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        let reloaded: HexgateConfig = serde_yaml_ng::from_str(&yaml_on_disk).unwrap();
        let reloaded_order: Vec<String> =
            reloaded.tv.rules().iter().map(|r| r.name.clone()).collect();
        assert_eq!(reloaded_order, expected_tv_order);
    }

    #[tokio::test]
    async fn organizer_rules_presets_and_preview_api_work_with_draft_overrides() {
        let (_dir, state, _auth_app, tok) = setup_app().await;
        let app = crate::routes::organizer_sub::routes().with_state(state);

        let (st_presets, _, presets_bytes) = send_req(
            &app,
            "GET",
            "/api/organizer/rules/presets",
            Some(&tok),
            &[],
            None,
        )
        .await;
        assert_eq!(st_presets, StatusCode::OK);
        let presets_val: serde_json::Value = serde_json::from_slice(&presets_bytes).unwrap();
        let cat_presets = presets_val["category_presets"].as_array().unwrap();
        assert_eq!(cat_presets.len(), 3);
        assert_eq!(cat_presets[0]["id"], "fine");
        assert!(presets_val["naming_presets"].as_array().unwrap().len() >= 4);

        // Preview with default fine TV policy + draft naming override (TMDB ID + Season 02)
        let preview_body = serde_json::json!({
            "media_type": "tv",
            "file_name": "Severance.S02E05.2160p.WEB-DL.DV.HEVC.DDP5.1-NTb.mkv",
            "title": "人生切割术",
            "original_title": "Severance",
            "year": 2022,
            "tmdb_id": 95396,
            "origin_country": ["US"],
            "original_language": "en",
            "vote_average": 8.4,
            "naming": {
                "mode": "fields",
                "separator": " - ",
                "season_dir_format": "season_pad",
                "include_tmdb_id": true,
                "tmdb_id_format": "tmdb",
                "tv_fields": ["quality", "hdr", "video_codec"]
            }
        });
        let (st_preview, _, preview_bytes) = send_req(
            &app,
            "POST",
            "/api/organizer/rules/preview",
            Some(&tok),
            &[],
            Some(preview_body),
        )
        .await;
        assert_eq!(st_preview, StatusCode::OK);
        let preview_val: serde_json::Value = serde_json::from_slice(&preview_bytes).unwrap();
        assert_eq!(preview_val["plan"]["category"], "美剧");
        assert_eq!(
            preview_val["plan"]["target_path"],
            "/Media/TV/美剧/人生切割术 (2022) {tmdb-95396}/Season 02/人生切割术 - S02E05 - 2160p - Dolby Vision - HEVC.mkv"
        );
        assert!(
            preview_val["trace"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["name"] == "美剧" && item["matched"] == true)
        );
    }
}
