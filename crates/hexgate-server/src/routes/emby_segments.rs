//! Emby/Lux monitor, 6-linkage Emby Webhook (`POST /api/emby/event`), risk events,
//! local-only user deletion (P0-01), password-enforced invites (P0-02), ops/media proxy,
//! shadow library sync, and Media Segments (intro/credits + backfill + circuit breaker).

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path as AxumPath, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::{Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use hexgate_core::config::{ClientControlRule, EmbyConfig, normalize_monitor_risk_action};
use hexgate_core::host_bridges::HostProvisionUserRequest;
use hexgate_core::{HexError, HexgateConfig, StorageDriver, normalize_cloud_path};
use hexgate_db::{
    EmbyPlaybackSessionQuery, EmbyRiskEventQuery, EmbyShadowEpisodeRow, MediaSegmentQuery,
    MediaSegmentRow, PendingDeletionRow, PlaybackStatEvent,
};
use hexgate_p115::PlaybackRouteContext;
use hexgate_services::emby_client::{
    EmbyItemDetail, extract_provider_ids, parse_i64_safe, provider_id_ignore_case,
};
use hexgate_services::{
    ActivePlaybackSession, EmbyHttpClient, EmbyUser, MediaSegmentBackfillWorker,
    RichNotificationPayload, RiskAlert, SeasonIntroMarkRow, SegmentItemMeta, SegmentLookupQuery,
    format_episode_display_title, is_notification_event_enabled, join_emby_endpoint,
    normalize_imdb_id, normalize_storage_id,
};
use hexgate_subscription::StoreEmbyShadowLookup;
use parking_lot::Mutex;
use rand::RngCore;
use rand::rngs::OsRng;
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest as _, Sha256};
use tracing::{info, warn};
use uuid::Uuid;

use crate::auth::{AdminAuth, extract_client_ip};
use crate::routes::{api_err, verify_scoped_token_or_admin};
use crate::state::AppState;

static SHADOW_SYNC_RUNNING: AtomicBool = AtomicBool::new(false);

struct ShadowSyncGuard;

impl ShadowSyncGuard {
    fn try_acquire() -> Option<Self> {
        SHADOW_SYNC_RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for ShadowSyncGuard {
    fn drop(&mut self) {
        SHADOW_SYNC_RUNNING.store(false, Ordering::SeqCst);
    }
}
static NEXT_PREHEAT_DEDUPE: OnceLock<DashMap<String, Instant>> = OnceLock::new();
static SELF_HEAL_DEDUPE: OnceLock<DashMap<String, Instant>> = OnceLock::new();
static WEBHOOK_NOTIFY_DEDUPE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
static ARRIVAL_NOTIFY_DEDUPE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

const ARRIVAL_NOTIFY_DEDUPE_TTL: Duration = Duration::from_secs(300);
const PLAYBACK_NOTIFY_DEDUPE_TTL: Duration = Duration::from_secs(7200);
const NEXT_PREHEAT_DEDUPE_TTL: Duration = Duration::from_secs(600);
const SELF_HEAL_DEDUPE_TTL: Duration = Duration::from_secs(30);
const MAX_NOTIFY_DEDUPE_ENTRIES: usize = 4096;
const MAX_PLAYBACK_DEDUPE_ENTRIES: usize = 4096;
const EMBY_SHADOW_MOVIE_IMDB_USER_KEY: &str = "__emby_shadow_movie_imdb__";

fn next_preheat_dedupe() -> &'static DashMap<String, Instant> {
    NEXT_PREHEAT_DEDUPE.get_or_init(DashMap::new)
}

fn self_heal_dedupe() -> &'static DashMap<String, Instant> {
    SELF_HEAL_DEDUPE.get_or_init(DashMap::new)
}

/// Claim a TTL deduplication slot in a bounded `DashMap<String, Instant>`.
/// Prunes expired entries and enforces `max_entries` before inserting to prevent unbounded growth.
fn claim_ttl_dedupe_slot(
    map: &DashMap<String, Instant>,
    key: &str,
    ttl: Duration,
    max_entries: usize,
    now: Instant,
) -> bool {
    if key.is_empty() {
        return true;
    }
    if map.get(key).is_some_and(|entry| *entry.value() > now) {
        return false;
    }
    map.retain(|_, exp| *exp > now);
    if max_entries > 0 && map.len() >= max_entries {
        let remove_count = map.len() - max_entries + 1;
        if remove_count == 1 {
            let oldest = map
                .iter()
                .min_by_key(|e| *e.value())
                .map(|e| e.key().clone());
            if let Some(old_key) = oldest {
                map.remove(&old_key);
            }
        } else {
            let mut entries: Vec<(String, Instant)> =
                map.iter().map(|e| (e.key().clone(), *e.value())).collect();
            entries.sort_unstable_by_key(|(_, exp)| *exp);
            for (old_key, _) in entries.into_iter().take(remove_count) {
                map.remove(&old_key);
            }
        }
    }
    match map.entry(key.to_owned()) {
        dashmap::mapref::entry::Entry::Occupied(mut occ) => {
            if *occ.get() > now {
                false
            } else {
                *occ.get_mut() = now + ttl;
                true
            }
        }
        dashmap::mapref::entry::Entry::Vacant(vac) => {
            vac.insert(now + ttl);
            true
        }
    }
}

fn webhook_notify_dedupe() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    WEBHOOK_NOTIFY_DEDUPE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn arrival_notify_dedupe() -> &'static Mutex<HashMap<String, Instant>> {
    ARRIVAL_NOTIFY_DEDUPE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        // Public Emby webhook (P0-11) & invites (P0-02)
        .route("/api/emby/event", post(emby_webhook_event))
        .route(
            "/api/public/emby-invites/{token}",
            get(inspect_public_invite),
        )
        .route(
            "/api/public/emby-invites/{token}/register",
            post(register_public_invite),
        )
        // Emby Ops: Libraries, Fanart, Avatars, Posters, Stats, Watch Calendar & Shadow Sync
        .route("/api/emby/libraries", get(list_emby_libraries))
        .route("/api/emby/fanart", get(serve_emby_fanart))
        .route(
            "/api/emby/user-avatar/{user_id}",
            get(proxy_emby_user_avatar),
        )
        .route(
            "/api/emby/monitor/poster/{item_id}",
            get(proxy_emby_item_poster),
        )
        .route("/api/emby/poster/{item_id}", get(proxy_emby_item_poster))
        .route("/api/emby/image/{item_id}", get(proxy_emby_item_poster))
        .route("/api/emby/stats", get(emby_stats))
        .route("/api/emby/watch-calendar", get(emby_watch_calendar))
        .route("/api/emby/watch_calendar", get(emby_watch_calendar))
        .route("/api/emby/shadow/sync", post(trigger_emby_shadow_sync))
        .route("/api/emby/shadow/status", get(emby_shadow_status))
        // Monitor, Risk, Playback Sessions & Client Candidates
        .route("/api/emby/monitor/status", get(emby_monitor_status))
        .route("/api/emby/risk-events", get(emby_risk_events))
        .route("/api/emby/playback-sessions", get(emby_playback_sessions))
        .route("/api/emby/client-candidates", get(emby_client_candidates))
        .route(
            "/api/emby/monitor/client-candidates",
            get(emby_client_candidates),
        )
        .route(
            "/api/emby/client-candidates/{id}/ignore",
            post(ignore_client_candidate),
        )
        .route(
            "/api/emby/monitor/client-candidates/{id}/ignore",
            post(ignore_client_candidate),
        )
        .route("/api/emby/invites", get(list_invites).post(create_invite))
        .route("/api/emby/invites/{code}", delete(delete_invite))
        // Emby Users & Groups (P0-01 local-only delete!)
        .route("/api/users/emby", get(list_emby_users))
        .route("/api/users/emby/batch-expiry", post(batch_add_expiry))
        .route(
            "/api/users/emby/batch-clear-expiry",
            post(batch_clear_expiry),
        )
        .route(
            "/api/users/emby/batch-never-expire",
            post(batch_set_never_expire),
        )
        .route(
            "/api/users/emby/groups",
            get(list_user_groups).post(create_user_group),
        )
        .route(
            "/api/users/emby/groups/{group_id}",
            delete(delete_user_group),
        )
        .route(
            "/api/users/emby/groups/{group_id}/members",
            post(add_group_member),
        )
        .route(
            "/api/users/emby/groups/{group_id}/members/{user_id}",
            delete(remove_group_member),
        )
        .route(
            "/api/users/emby/groups/{group_id}/disabled",
            put(set_group_disabled),
        )
        .route("/api/users/emby/{user_id}", delete(delete_emby_user))
        .route(
            "/api/users/emby/{user_id}/disabled",
            put(set_emby_user_disabled),
        )
        .route(
            "/api/users/emby/{user_id}/expiry",
            put(set_emby_user_expiry),
        )
        .route(
            "/api/users/emby/{user_id}/ip-threshold",
            put(set_emby_user_ip_threshold),
        )
        // Media Segments, Batch Lookup, Config, Recheck, Circuit Breakers & Season Intro Marks
        .route(
            "/api/emby/segments",
            get(emby_segments_get).post(emby_segments_save),
        )
        .route("/api/emby/segments/batch", post(emby_segments_batch))
        .route("/api/segments/batch", post(emby_segments_batch))
        .route("/api/emby/segments/status", get(emby_segments_status))
        .route("/api/emby/segments/config", put(emby_segments_config_put))
        .route("/api/emby/segments/items", get(emby_segments_items))
        .route("/api/emby/segments/recheck", post(emby_segments_recheck))
        .route("/api/segments/recheck", post(emby_segments_recheck))
        .route("/api/emby/segments/circuits", get(emby_segments_circuits))
        .route(
            "/api/emby/segments/circuit/{source}/reset",
            post(emby_segments_circuit_reset),
        )
        .route(
            "/api/emby/segments/marks",
            get(list_season_marks).post(upsert_season_mark),
        )
        .route(
            "/api/segments/marks",
            get(list_season_marks).post(upsert_season_mark),
        )
        .route("/api/emby/segments/marks/{id}", delete(delete_season_mark))
        .route("/api/segments/marks/{id}", delete(delete_season_mark))
}

// =============================================================================
// Shared Emby Helpers & Provisioning Rollback (NEVER used for admin delete!)
// =============================================================================

fn emby_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .unwrap_or_default()
}

fn emby_endpoint(base_url: &str, path: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/emby") {
        format!("{base}{path}")
    } else {
        format!("{base}/emby{path}")
    }
}

/// ONLY used to roll back a half-provisioned remote Emby account when invite registration
/// fails immediately after `POST /Users/New` (e.g., library policy or DB transaction error).
/// **NEVER** called by `DELETE /api/users/emby/{user_id}` (P0-01 redline!).
async fn rollback_provisioned_emby_user(cfg: &EmbyConfig, user_id: &str) {
    let base = cfg.url.trim();
    let key = cfg.api_key.trim();
    let uid = user_id.trim();
    if base.is_empty() || key.is_empty() || uid.is_empty() {
        return;
    }
    let http = emby_http_client();
    let url = emby_endpoint(base, &format!("/Users/{}", urlencoding::encode(uid)));
    if let Err(e) = http.delete(&url).header("X-Emby-Token", key).send().await {
        warn!(user_id = %uid, error = %e, "invite provisioning rollback delete failed");
    }
}

/// Optional peer socket address extractor so routes work seamlessly under both live TCP
/// connections and `tower::ServiceExt::oneshot` in-memory tests.
struct OptionalPeerAddr(Option<std::net::SocketAddr>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for OptionalPeerAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<std::net::SocketAddr>>()
            .map(|c| c.0);
        Ok(Self(addr))
    }
}

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        }
    }
    out
}

fn generate_invite_token() -> String {
    let mut buf = [0u8; 24];
    OsRng.fill_bytes(&mut buf);
    base64url_encode(&buf)
}

fn generate_invite_code() -> String {
    let mut buf = [0u8; 6];
    OsRng.fill_bytes(&mut buf);
    format!("inv_{}", hex::encode(buf))
}

fn hash_invite_token(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.trim().as_bytes()))
}

async fn effective_ip_threshold(state: &AppState, user_id: &str) -> usize {
    if let Ok(Some(acc)) = state.services.monitor.get_user_by_id(user_id).await
        && acc.ip_threshold > 0
    {
        return acc.ip_threshold as usize;
    }
    state.config.read().emby_monitor.max_concurrent_ips.max(1)
}

/// Resolve the effective action label matching `EmbyMonitorService`'s exact Go policy
/// without re-executing `stop_session` or `disable_user` (enforcement already happens once
/// inside `EmbyMonitorService::record_playback_all` when `emby_monitor.enabled` is true).
fn effective_risk_action_label(cfg: &HexgateConfig, risk_type: &str) -> &'static str {
    if !cfg.emby_monitor.enabled {
        return "audit";
    }
    match risk_type.trim().to_ascii_lowercase().as_str() {
        "client_control" => {
            normalize_monitor_risk_action(&cfg.emby_monitor.client_control.risk_action, "audit")
        }
        "concurrent_stream" => {
            normalize_monitor_risk_action(&cfg.emby_monitor.concurrent_stream.risk_action, "audit")
        }
        _ => cfg.emby_monitor.normalized_risk_action(),
    }
}

fn risk_type_zh_label(risk_type: &str) -> &str {
    match risk_type.trim().to_ascii_lowercase().as_str() {
        "concurrent_ip" | "multi_ip" | "ip_limit" => "多 IP 并发",
        "concurrent_stream" | "concurrent_streams" | "stream_limit" => "并发流超限",
        "client_control" | "client_blocked" => "客户端受限",
        "multi_device" | "device_limit" => "多设备并发",
        "speed_limit" => "带宽限速告警",
        "ban" | "auto_ban" => "封禁触发",
        other if !other.is_empty() => risk_type.trim(),
        _ => "风险异常",
    }
}

fn risk_action_zh_label(action: &str) -> &str {
    match action.trim().to_ascii_lowercase().as_str() {
        "audit" | "log" => "仅审计记录",
        "warn" | "notify" => "发送警告",
        "stop" | "stop_session" | "kick" => "中止播放会话",
        "disable" | "disable_user" | "ban" => "停用账号",
        other if !other.is_empty() => action.trim(),
        _ => "仅审计记录",
    }
}

/// Dispatch a rich risk alert notification via `NotificationService::send_rich_notification`,
/// sharing a single 300-second throttle key (`emby_risk:{user_id}:{risk_type}`) across both
/// webhook and session-poller paths so the same risk event never fires twice.
pub(crate) async fn notify_emby_risk_alert(
    state: &AppState,
    session: Option<&ActivePlaybackSession>,
    alert: &RiskAlert,
) {
    let cfg = state.config.read().clone();
    if !cfg.emby_monitor.enabled || !is_notification_event_enabled(&cfg.notification, "risk") {
        return;
    }
    let dedupe_key = format!("emby_risk:{}:{}", alert.user_id, alert.risk_type);
    if state
        .services
        .notifications
        .should_suppress(&dedupe_key, 300)
    {
        return;
    }

    let action = risk_action_zh_label(effective_risk_action_label(&cfg, &alert.risk_type));
    let risk_label = risk_type_zh_label(&alert.risk_type);
    let user_label = if !alert.user_name.trim().is_empty() {
        alert.user_name.trim()
    } else {
        alert.user_id.trim()
    };
    let mut lines = vec![
        format!("类型：{risk_label}"),
        format!("策略：{action}"),
        format!("详情：{}", alert.detail),
    ];
    if let Some(session) = session {
        if !session.item_name.trim().is_empty() {
            lines.push(format!("媒体：{}", session.item_name.trim()));
        }
        let device_parts: Vec<&str> = [session.client_name.trim(), session.device_name.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if !device_parts.is_empty() {
            lines.push(format!("设备：{}", device_parts.join(" / ")));
        }
        if !session.client_ip.trim().is_empty() {
            lines.push(format!("IP：{}", session.client_ip.trim()));
        }
    }

    let mut payload =
        RichNotificationPayload::new(format!("🛡️ Emby 风控告警 · {user_label}"), lines.join("\n"))
            .with_event_type("risk");

    if let Some(session) = session
        && !session.item_id.trim().is_empty()
        && let Some(poster) = emby_poster_proxy_public_url(&cfg, &session.item_id)
    {
        payload = payload.with_image_url(poster);
    }
    if let Some(base) = hexgate_public_base_url(&cfg) {
        payload = payload.with_detail_url(base);
    }

    let notifications = state.services.notifications.clone();
    tokio::spawn(async move {
        let _ = notifications.send_rich_notification(&payload).await;
    });
}

async fn notify_risk_alert(state: &AppState, session: &ActivePlaybackSession, alert: &RiskAlert) {
    notify_emby_risk_alert(state, Some(session), alert).await;
}

/// Backward-compatible Emby `/Sessions` single-pass poller (delegates to Stage 2E `EmbyMonitorService`).
#[allow(dead_code)]
pub(crate) async fn poll_emby_sessions_once(state: &AppState) -> usize {
    if !state.config.read().emby_monitor.enabled {
        return 0;
    }
    match state.services.monitor.poll_sessions_once().await {
        Ok(summary) => summary.live_sessions,
        Err(e) => {
            warn!(error = %e, "Emby /Sessions poll failed");
            0
        }
    }
}

// =============================================================================
// P0-11: Complete 6-Linkage Emby Webhook (`POST /api/emby/event`)
// =============================================================================

#[derive(Deserialize, Default)]
struct WebhookKeyQuery {
    #[serde(default, alias = "key", alias = "token")]
    api_key: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    path: String,
}

async fn verify_emby_webhook_auth(
    state: &AppState,
    headers: &HeaderMap,
    query_key: &str,
) -> Result<(), Response> {
    let effective_key = headers
        .get("x-hexgate-emby-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let q = query_key.trim();
            (!q.is_empty()).then_some(q)
        });
    verify_scoped_token_or_admin(
        state,
        headers,
        effective_key,
        hexgate_core::HostApiTokenScope::Webhook,
    )
    .await
}

fn first_nested_str(val: &Value, pointers: &[&str]) -> String {
    for ptr in pointers {
        if let Some(v) = val.pointer(ptr) {
            if let Some(s) = v.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    return t.to_owned();
                }
            } else if let Some(n) = v.as_i64() {
                return n.to_string();
            }
        }
    }
    String::new()
}

fn first_nested_i64(val: &Value, pointers: &[&str]) -> i64 {
    for ptr in pointers {
        if let Some(v) = val.pointer(ptr) {
            if let Some(n) = v.as_i64() {
                return n;
            }
            if let Some(f) = v.as_f64() {
                return f as i64;
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.trim().parse::<i64>()
            {
                return n;
            }
        }
    }
    0
}

fn first_nested_opt_i64(val: &Value, pointers: &[&str]) -> Option<i64> {
    for ptr in pointers {
        if let Some(v) = val.pointer(ptr) {
            if v.is_null() {
                continue;
            }
            if let Some(n) = v.as_i64() {
                return Some(n);
            }
            if let Some(f) = v.as_f64() {
                return Some(f as i64);
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.trim().parse::<i64>()
            {
                return Some(n);
            }
        }
    }
    None
}

fn normalize_emby_event_name(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("system.notification.") {
        s = rest.to_owned();
    }
    let normalized = s
        .replace(['_', '-', ' ', ':'], ".")
        .trim_matches('.')
        .to_owned();
    if normalized.is_empty() {
        return String::new();
    }
    let compact = normalized.replace('.', "");
    if compact.contains("playbackstart") || compact.contains("playbackstarted") {
        "playback.start".into()
    } else if compact.contains("playbackprogress") {
        "playback.progress".into()
    } else if compact.contains("playbackpause") || compact.contains("playbackpaused") {
        "playback.pause".into()
    } else if compact.contains("playbackunpause")
        || compact.contains("playbackunpaused")
        || compact.contains("playbackresume")
    {
        "playback.resume".into()
    } else if compact.contains("playbackstop")
        || compact.contains("playbackstopped")
        || compact == "playbackend"
    {
        "playback.stop".into()
    } else if compact.contains("itemadded")
        || compact.contains("mediaitemadded")
        || compact.contains("itemcreated")
        || compact == "librarynew"
    {
        "library.new".into()
    } else if compact.contains("libraryscan") {
        "library.scan".into()
    } else if compact.contains("itemdeleted")
        || compact.contains("itemremoved")
        || compact.contains("mediaitemremoved")
        || compact == "librarydeleted"
    {
        "library.deleted".into()
    } else {
        normalized
    }
}

fn is_delete_event(ev: &str) -> bool {
    matches!(ev, "library.deleted" | "item.deleted" | "item.removed")
        || ev.contains("delete")
        || ev.contains("remove")
}

fn is_library_new_event(ev: &str) -> bool {
    matches!(ev, "library.new" | "library.scan" | "item.added")
}

fn is_playback_event(ev: &str) -> bool {
    let normalized = normalize_emby_event_name(ev);
    matches!(
        normalized.as_str(),
        "playback.start"
            | "playback.pause"
            | "playback.resume"
            | "playback.unpause"
            | "playback.stop"
            | "playback.progress"
    )
}

fn is_playback_stop_event(ev: &str) -> bool {
    let normalized = normalize_emby_event_name(ev);
    matches!(normalized.as_str(), "playback.stop" | "stop" | "end")
        || (normalized.contains("playback")
            && (normalized.contains("stop") || normalized.contains("end")))
}

fn emby_event_allowed(configured: &[String], event_name: &str) -> bool {
    if event_name.is_empty() {
        return false;
    }
    if configured.is_empty() {
        return matches!(
            event_name,
            "playback.start"
                | "playback.pause"
                | "playback.resume"
                | "playback.stop"
                | "library.new"
                | "library.deleted"
        );
    }
    configured.iter().any(|allowed| {
        let a = normalize_emby_event_name(allowed);
        a == "*"
            || a == "all"
            || a == event_name
            || (a == "playback.progress"
                && matches!(event_name, "playback.pause" | "playback.resume"))
    })
}

fn normalize_emby_playback_notify_event(event_name: &str, val: &Value) -> String {
    if event_name != "playback.progress" {
        return event_name.to_owned();
    }
    let is_paused = val
        .pointer("/Session/PlayState/IsPaused")
        .or_else(|| val.pointer("/PlayState/IsPaused"))
        .or_else(|| val.get("IsPaused"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_paused {
        "playback.pause".into()
    } else {
        "playback.resume".into()
    }
}

fn playback_behavior_label(event_name: &str) -> &'static str {
    match event_name {
        "playback.start" | "playback.resume" | "playback.unpause" => "play",
        "playback.pause" => "pause",
        "playback.stop" => "stop",
        _ => "",
    }
}

fn extract_management_port(listen_addr: &str) -> u16 {
    let trimmed = listen_addr.trim();
    if let Some((_, p)) = trimmed.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
        && port > 0
    {
        return port;
    }
    if let Ok(port) = trimmed.parse::<u16>()
        && port > 0
    {
        return port;
    }
    2084
}

pub(crate) fn hexgate_public_base_url(cfg: &HexgateConfig) -> Option<String> {
    let raw = if !cfg.system.public_host.trim().is_empty() {
        cfg.system.public_host.trim()
    } else {
        cfg.system.host.trim()
    };
    let clean = raw.trim_end_matches('/');
    if clean.is_empty() || clean.contains("请填写") {
        return None;
    }
    if clean.starts_with("http://") || clean.starts_with("https://") {
        return Some(clean.to_owned());
    }
    // Check if host already includes an explicit port (e.g. "example.com:2084" or "[::1]:2084")
    let has_port = if clean.starts_with('[') {
        clean.contains("]:")
    } else {
        clean.matches(':').count() == 1
    };
    if has_port {
        Some(format!("http://{clean}"))
    } else {
        let port = extract_management_port(&cfg.server.listen_addr);
        if clean.contains(':') {
            Some(format!("http://[{clean}]:{port}"))
        } else {
            Some(format!("http://{clean}:{port}"))
        }
    }
}

fn emby_poster_proxy_public_url(cfg: &HexgateConfig, item_id: &str) -> Option<String> {
    let base = hexgate_public_base_url(cfg)?;
    let iid = item_id.trim();
    if iid.is_empty() {
        return None;
    }
    Some(format!(
        "{base}/api/emby/poster/{}",
        urlencoding::encode(iid)
    ))
}

fn rewrite_emby_image_url_to_public_proxy(cfg: &HexgateConfig, raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    if let Ok(emby_base) = Url::parse(cfg.emby.url.trim().trim_end_matches('/'))
        && emby_base.scheme().eq_ignore_ascii_case(parsed.scheme())
        && emby_base
            .host_str()
            .zip(parsed.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        && emby_base.port_or_known_default() == parsed.port_or_known_default()
    {
        let segs: Vec<&str> = parsed.path().trim_matches('/').split('/').collect();
        for i in 0..segs.len().saturating_sub(2) {
            if segs[i].eq_ignore_ascii_case("items") && segs[i + 2].eq_ignore_ascii_case("images") {
                let decoded = urlencoding::decode(segs[i + 1])
                    .map(|s| s.into_owned())
                    .unwrap_or_else(|_| segs[i + 1].to_owned());
                if !decoded.trim().is_empty()
                    && let Some(proxied) = emby_poster_proxy_public_url(cfg, decoded.trim())
                {
                    return Some(proxied);
                }
            }
        }
    }
    Some(raw_url.trim().to_owned())
}

fn webhook_poster_item_id(val: &Value, item_type: &str, item_id: &str, series_id: &str) -> String {
    let parent_thumb = first_nested_str(
        val,
        &[
            "/Item/ParentThumbItemId",
            "/Item/ParentThumbItemID",
            "/NowPlayingItem/ParentThumbItemId",
            "/Session/NowPlayingItem/ParentThumbItemId",
            "/ParentThumbItemId",
        ],
    );
    let parent_id = first_nested_str(
        val,
        &[
            "/Item/ParentId",
            "/Item/ParentID",
            "/NowPlayingItem/ParentId",
            "/Session/NowPlayingItem/ParentId",
            "/ParentId",
        ],
    );
    if item_type.eq_ignore_ascii_case("episode") {
        for cand in [
            series_id,
            parent_thumb.as_str(),
            parent_id.as_str(),
            item_id,
        ] {
            if !cand.trim().is_empty() {
                return cand.trim().to_owned();
            }
        }
    }
    for cand in [
        item_id,
        series_id,
        parent_thumb.as_str(),
        parent_id.as_str(),
    ] {
        if !cand.trim().is_empty() {
            return cand.trim().to_owned();
        }
    }
    String::new()
}

fn find_nearest_fanart_url(
    state: &AppState,
    cfg: &HexgateConfig,
    media_path: &str,
) -> Option<String> {
    let base = hexgate_public_base_url(cfg)?;
    let trimmed = media_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut current = PathBuf::from(trimmed);
    if current.is_file()
        || current
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
    {
        current = current.parent()?.to_path_buf();
    }
    for _ in 0..4 {
        if !is_path_within_strm_dirs(state, &current) {
            break;
        }
        let cand = current.join("fanart.jpg");
        if cand.is_file() && is_path_within_strm_dirs(state, &cand) {
            let p = cand.canonicalize().unwrap_or(cand);
            return Some(format!(
                "{base}/api/emby/fanart?path={}",
                urlencoding::encode(&p.to_string_lossy())
            ));
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    None
}

fn build_webhook_poster_url(
    state: &AppState,
    cfg: &HexgateConfig,
    val: &Value,
    item_type: &str,
    item_id: &str,
    series_id: &str,
    hexgate_path: &str,
) -> Option<String> {
    let payload_img = first_nested_str(
        val,
        &[
            "/BackdropImageUrl",
            "/PrimaryImageUrl",
            "/ImageUrl",
            "/Item/BackdropImageUrl",
            "/Item/PrimaryImageUrl",
            "/Item/ImageUrl",
        ],
    );
    if !payload_img.is_empty()
        && let Some(url) = rewrite_emby_image_url_to_public_proxy(cfg, &payload_img)
    {
        return Some(url);
    }
    if let Some(fanart) = find_nearest_fanart_url(state, cfg, hexgate_path) {
        return Some(fanart);
    }
    let poster_id = webhook_poster_item_id(val, item_type, item_id, series_id);
    if !poster_id.is_empty() {
        return emby_poster_proxy_public_url(cfg, &poster_id);
    }
    None
}

fn truncate_overview(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn playback_method_label_zh(method: &str) -> &str {
    match method.trim().to_ascii_lowercase().as_str() {
        "directplay" => "直接播放",
        "directstream" => "直接串流",
        "transcode" => "转码",
        _ => method.trim(),
    }
}

fn format_playback_progress_bar(pct: f64) -> String {
    let clamped = pct.clamp(0.0, 100.0);
    let filled = ((clamped / 10.0).round() as usize).min(10);
    let empty = 10 - filled;
    format!(
        "{}{} {:.1}%",
        "█".repeat(filled),
        "░".repeat(empty),
        clamped
    )
}

fn emby_path_to_hexgate(cfg: &EmbyConfig, emby_path: &str) -> String {
    let raw = emby_path.trim();
    if raw.is_empty() {
        return String::new();
    }
    let from = cfg.emby_strm_path.trim().trim_end_matches('/');
    let to = cfg.hexgate_strm_path.trim().trim_end_matches('/');
    if from.is_empty() || to.is_empty() {
        return raw.to_owned();
    }
    if let Some(rest) = raw.strip_prefix(from)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return format!("{to}{rest}");
    }
    raw.to_owned()
}

fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(c) = path.canonicalize() {
        return Some(c);
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(cp) = parent.canonicalize()
    {
        return Some(cp.join(name));
    }
    Some(path.to_path_buf())
}

fn collect_strm_allowed_roots(state: &AppState) -> Vec<PathBuf> {
    let cfg = state.config.read();
    let mut out = Vec::new();
    if !cfg.strm.output_dir.trim().is_empty() {
        out.push(PathBuf::from(cfg.strm.output_dir.trim()));
    }
    if !cfg.emby.hexgate_strm_path.trim().is_empty() {
        out.push(PathBuf::from(cfg.emby.hexgate_strm_path.trim()));
    }
    for t in &cfg.strm.tasks {
        if !t.output_dir.trim().is_empty() {
            out.push(PathBuf::from(t.output_dir.trim()));
        }
    }
    out
}

fn is_path_within_strm_dirs(state: &AppState, candidate: &Path) -> bool {
    let dirs = collect_strm_allowed_roots(state);
    let Some(clean_cand) = canonicalize_best_effort(candidate) else {
        return false;
    };
    dirs.into_iter().any(|root| {
        let clean_root = root.canonicalize().unwrap_or(root);
        !clean_root.as_os_str().is_empty() && clean_cand.starts_with(&clean_root)
    })
}

fn find_strm_task_driver(state: &AppState, candidate: &Path) -> String {
    let Some(clean_cand) = canonicalize_best_effort(candidate) else {
        return String::new();
    };
    let cfg = state.config.read();
    for task in &cfg.strm.tasks {
        let dir = if task.output_dir.trim().is_empty() {
            cfg.strm.output_dir.trim()
        } else {
            task.output_dir.trim()
        };
        if dir.is_empty() {
            continue;
        }
        let root = PathBuf::from(dir);
        let clean_root = root.canonicalize().unwrap_or(root);
        if !clean_root.as_os_str().is_empty()
            && clean_cand.starts_with(&clean_root)
            && !task.storage_name.trim().is_empty()
        {
            return task.storage_name.trim().to_owned();
        }
    }
    String::new()
}

fn extract_segment_meta_from_webhook(val: &Value) -> Option<SegmentItemMeta> {
    let item_id = first_nested_str(
        val,
        &[
            "/Item/Id",
            "/Item/ID",
            "/NowPlayingItem/Id",
            "/Session/NowPlayingItem/Id",
            "/ItemId",
            "/ItemID",
            "/item_id",
        ],
    );
    if item_id.is_empty() {
        return None;
    }
    let item_type = first_nested_str(
        val,
        &[
            "/Item/Type",
            "/NowPlayingItem/Type",
            "/Session/NowPlayingItem/Type",
            "/ItemType",
            "/item_type",
        ],
    );
    let series_id = first_nested_str(
        val,
        &[
            "/Item/SeriesId",
            "/Item/SeriesID",
            "/NowPlayingItem/SeriesId",
            "/Session/NowPlayingItem/SeriesId",
            "/SeriesId",
            "/SeriesID",
        ],
    );
    let raw_season_opt = first_nested_opt_i64(
        val,
        &[
            "/Item/ParentIndexNumber",
            "/NowPlayingItem/ParentIndexNumber",
            "/Session/NowPlayingItem/ParentIndexNumber",
            "/SeasonNumber",
            "/ParentIndexNumber",
        ],
    );
    let episode_number = first_nested_i64(
        val,
        &[
            "/Item/IndexNumber",
            "/NowPlayingItem/IndexNumber",
            "/Session/NowPlayingItem/IndexNumber",
            "/EpisodeNumber",
            "/IndexNumber",
        ],
    );

    let is_episode =
        item_type.eq_ignore_ascii_case("episode") || (!series_id.is_empty() && episode_number > 0);
    if !is_episode {
        return None;
    }
    // Single-season TV shows where Emby/Jellyfin omits ParentIndexNumber default to season 1;
    // explicit season 0 (Specials) is skipped for normal episode numbering.
    let season_number = match raw_season_opt {
        Some(s) if s > 0 => s,
        Some(_) => return None,
        None => 1,
    };

    let series_name = first_nested_str(
        val,
        &[
            "/Item/SeriesName",
            "/NowPlayingItem/SeriesName",
            "/Session/NowPlayingItem/SeriesName",
            "/SeriesName",
        ],
    );
    let episode_name = first_nested_str(
        val,
        &[
            "/Item/Name",
            "/NowPlayingItem/Name",
            "/Session/NowPlayingItem/Name",
            "/Name",
            "/ItemName",
        ],
    );
    let imdb_id = first_nested_str(
        val,
        &[
            "/Item/ProviderIds/Imdb",
            "/Item/ProviderIds/IMDB",
            "/Item/ProviderIds/imdb",
            "/NowPlayingItem/ProviderIds/Imdb",
            "/Provider_imdb",
            "/ProviderIds/Imdb",
        ],
    );
    let tmdb_id = first_nested_i64(
        val,
        &[
            "/Item/ProviderIds/Tmdb",
            "/Item/ProviderIds/TMDB",
            "/Item/ProviderIds/tmdb",
            "/NowPlayingItem/ProviderIds/Tmdb",
            "/Provider_tmdb",
            "/ProviderIds/Tmdb",
        ],
    );
    let tvdb_id = first_nested_i64(
        val,
        &[
            "/Item/ProviderIds/Tvdb",
            "/Item/ProviderIds/TVDB",
            "/Item/ProviderIds/tvdb",
            "/NowPlayingItem/ProviderIds/Tvdb",
            "/Provider_tvdb",
            "/ProviderIds/Tvdb",
        ],
    );
    let run_time_ticks = first_nested_i64(
        val,
        &[
            "/Item/RunTimeTicks",
            "/NowPlayingItem/RunTimeTicks",
            "/Session/NowPlayingItem/RunTimeTicks",
            "/RunTimeTicks",
            "/RuntimeTicks",
        ],
    );

    let mut meta = SegmentItemMeta {
        item_id,
        item_type: "Episode".into(),
        series_id: series_id.clone(),
        series_key: String::new(),
        series_name,
        episode_name,
        imdb_id,
        tmdb_id,
        tvdb_id,
        season_number,
        episode_number,
        run_time_ms: if run_time_ticks > 0 {
            run_time_ticks / 10_000
        } else {
            0
        },
    };
    meta.series_key = meta.canonical_series_key();
    Some(meta)
}

fn should_send_webhook_notification(event_name: &str, dedupe_key: &str) -> bool {
    if dedupe_key.is_empty() {
        return true;
    }
    let now = Instant::now();
    if is_library_new_event(event_name) {
        let mut guard = arrival_notify_dedupe().lock();
        guard.retain(|_, exp| *exp > now);
        if guard.get(dedupe_key).is_some_and(|exp| *exp > now) {
            return false;
        }
        if guard.len() >= MAX_NOTIFY_DEDUPE_ENTRIES {
            guard.clear();
        }
        guard.insert(dedupe_key.to_owned(), now + ARRIVAL_NOTIFY_DEDUPE_TTL);
        return true;
    }
    if !is_playback_event(event_name) {
        return true;
    }
    let behavior = playback_behavior_label(event_name);
    if behavior.is_empty() {
        return true;
    }
    let mut guard = webhook_notify_dedupe().lock();
    guard.retain(|_, (_, exp)| *exp > now);
    if let Some((prev_behavior, exp)) = guard.get_mut(dedupe_key)
        && prev_behavior == behavior
    {
        *exp = now + PLAYBACK_NOTIFY_DEDUPE_TTL;
        return false;
    }
    if guard.len() >= MAX_NOTIFY_DEDUPE_ENTRIES {
        guard.clear();
    }
    guard.insert(
        dedupe_key.to_owned(),
        (behavior.to_owned(), now + PLAYBACK_NOTIFY_DEDUPE_TTL),
    );
    true
}

#[derive(Debug, Clone, Default)]
struct ParsedStrmTarget {
    storage: String,
    cloud_path: Option<String>,
    pick_code: Option<String>,
}

fn parse_strm_cloud_target(strm_content: &str) -> Option<ParsedStrmTarget> {
    let line = strm_content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let parse_str = if line.starts_with('/') {
        format!("http://hexgate.local{line}")
    } else {
        line.to_owned()
    };
    if let Ok(parsed) = Url::parse(&parse_str) {
        let url_path = parsed.path();
        if url_path.eq_ignore_ascii_case("/strm/api/302") {
            let mut storage = String::new();
            let mut pick_code: Option<String> = None;
            let mut cloud_path: Option<String> = None;
            for (k, v) in parsed.query_pairs() {
                let val = v.trim();
                if val.is_empty() {
                    continue;
                }
                if k.eq_ignore_ascii_case("storage") || k.eq_ignore_ascii_case("driver") {
                    storage = val.to_owned();
                } else if k.eq_ignore_ascii_case("pickcode") || k.eq_ignore_ascii_case("pick_code")
                {
                    pick_code = Some(val.to_owned());
                } else if k.eq_ignore_ascii_case("path") {
                    cloud_path = Some(normalize_cloud_path(val));
                }
            }
            if pick_code.is_some() || cloud_path.is_some() {
                return Some(ParsedStrmTarget {
                    storage,
                    cloud_path,
                    pick_code,
                });
            }
        }
        if let Some(rest) = url_path.strip_prefix("/d/pickcode/") {
            let raw_pc = rest.split('/').next().unwrap_or("");
            let decoded = urlencoding::decode(raw_pc)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| raw_pc.to_owned());
            if !decoded.trim().is_empty() {
                return Some(ParsedStrmTarget {
                    storage: "115".into(),
                    cloud_path: None,
                    pick_code: Some(decoded.trim().to_owned()),
                });
            }
        }
        if let Some(rest) = url_path.strip_prefix("/d/")
            && let Some((st, fp)) = rest.split_once('/')
        {
            let storage = urlencoding::decode(st)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| st.to_owned());
            let decoded_path = urlencoding::decode(fp)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| fp.to_owned());
            if !storage.trim().is_empty() && !decoded_path.trim().is_empty() {
                return Some(ParsedStrmTarget {
                    storage: storage.trim().to_owned(),
                    cloud_path: Some(normalize_cloud_path(&decoded_path)),
                    pick_code: None,
                });
            }
        }
        for (k, v) in parsed.query_pairs() {
            let val = v.trim();
            if !val.is_empty()
                && (k.eq_ignore_ascii_case("pickcode") || k.eq_ignore_ascii_case("pick_code"))
            {
                return Some(ParsedStrmTarget {
                    storage: "115".into(),
                    cloud_path: None,
                    pick_code: Some(val.to_owned()),
                });
            }
        }
    }

    // Legacy raw-string fallback for non-standard URLs
    if let Some(pos) = line.find("/d/pickcode/") {
        let rest = &line[pos + "/d/pickcode/".len()..];
        let pc = rest
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .trim()
            .to_owned();
        if !pc.is_empty() {
            return Some(ParsedStrmTarget {
                storage: "115".into(),
                cloud_path: None,
                pick_code: Some(pc),
            });
        }
    }
    if let Some(pos) = line.find("pickcode=") {
        let rest = &line[pos + "pickcode=".len()..];
        let pc = rest
            .split(['&', '#'])
            .next()
            .unwrap_or("")
            .trim()
            .to_owned();
        if !pc.is_empty() {
            return Some(ParsedStrmTarget {
                storage: "115".into(),
                cloud_path: None,
                pick_code: Some(pc),
            });
        }
    }
    if let Some(pos) = line.find("/d/115/") {
        let rest = &line[pos + "/d/115/".len()..];
        let raw_path = rest.split(['?', '#']).next().unwrap_or("");
        let decoded = urlencoding::decode(raw_path)
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| raw_path.to_owned());
        if !decoded.trim().is_empty() {
            return Some(ParsedStrmTarget {
                storage: "115".into(),
                cloud_path: Some(normalize_cloud_path(&decoded)),
                pick_code: None,
            });
        }
    }
    None
}

/// Parse an `emby_source_cache` / `emby_path_cache` string supporting ALL prefix formats:
/// - `pc:<storage>:<pick_code>` (written by `emby_proxy.rs`)
/// - `pc:<pick_code>`
/// - `pickcode:<pick_code>`
/// - `path:<storage>:<cloud_path>` (written by `emby_proxy.rs`)
/// - Full STRM URL or bare cloud path `/...`
fn parse_cached_emby_source(raw: &str) -> Option<ParsedStrmTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("pc:") {
        if let Some((storage, pc)) = rest.split_once(':') {
            let pc = pc.trim();
            if !pc.is_empty() {
                return Some(ParsedStrmTarget {
                    storage: storage.trim().to_owned(),
                    cloud_path: None,
                    pick_code: Some(pc.to_owned()),
                });
            }
        } else if !rest.trim().is_empty() {
            return Some(ParsedStrmTarget {
                storage: "115".into(),
                cloud_path: None,
                pick_code: Some(rest.trim().to_owned()),
            });
        }
    }
    if let Some(rest) = trimmed.strip_prefix("pickcode:") {
        let pc = rest.trim();
        if !pc.is_empty() {
            return Some(ParsedStrmTarget {
                storage: "115".into(),
                cloud_path: None,
                pick_code: Some(pc.to_owned()),
            });
        }
    }
    if let Some(rest) = trimmed.strip_prefix("path:")
        && let Some((storage, path)) = rest.split_once(':')
    {
        let p = path.trim();
        if !p.is_empty() {
            return Some(ParsedStrmTarget {
                storage: storage.trim().to_owned(),
                cloud_path: Some(normalize_cloud_path(p)),
                pick_code: None,
            });
        }
    }
    if let Some(parsed) = parse_strm_cloud_target(trimmed) {
        return Some(parsed);
    }
    if trimmed.starts_with('/') {
        return Some(ParsedStrmTarget {
            storage: "115".into(),
            cloud_path: Some(normalize_cloud_path(trimmed)),
            pick_code: None,
        });
    }
    None
}

async fn resolve_pickcode_from_cloud_path_readonly(
    state: &AppState,
    storage: &str,
    cloud_path: &str,
) -> Option<String> {
    let norm = normalize_cloud_path(cloud_path);
    if norm.is_empty() {
        return None;
    }
    let binding_gen = state
        .store
        .get_binding_generation_high_water()
        .await
        .unwrap_or(1);
    if let Ok(Some(pc)) = state.store.get_pickcode_by_path(&norm, binding_gen).await
        && !pc.trim().is_empty()
    {
        return Some(pc.trim().to_owned());
    }
    if let Ok(Some(row)) = state.store.get_remote_file_by_path(storage, &norm).await
        && !row.pick_code.trim().is_empty()
    {
        return Some(row.pick_code.trim().to_owned());
    }
    if !storage.is_empty()
        && let Ok(Some(row)) = state.store.get_remote_file_by_path("", &norm).await
        && !row.pick_code.trim().is_empty()
    {
        return Some(row.pick_code.trim().to_owned());
    }
    if let Ok(Some(file_row)) = state.store.get_file_by_path(&norm).await
        && !file_row.pick_code.trim().is_empty()
    {
        return Some(file_row.pick_code.trim().to_owned());
    }
    None
}

#[derive(Debug, Clone, Default)]
struct ResolvedCloudDeletionTarget {
    driver_name: String,
    remote_file_id: String,
    remote_path: String,
    pick_code: String,
    size_bytes: i64,
}

impl ResolvedCloudDeletionTarget {
    fn is_resolved(&self) -> bool {
        !self.remote_file_id.is_empty()
            || !self.remote_path.is_empty()
            || !self.pick_code.is_empty()
    }
}

/// Resolve the real cloud storage target (driver, `remote_file_id`, `remote_path`, `size_bytes`)
/// from a local `.strm` file on disk. NEVER returns an Emby `item_id`.
async fn resolve_cloud_deletion_target_from_strm(
    state: &AppState,
    local_strm: &Path,
) -> Option<ResolvedCloudDeletionTarget> {
    let content = tokio::fs::read_to_string(local_strm).await.ok()?;
    let parsed = parse_strm_cloud_target(&content)?;
    let mut driver_name = parsed.storage.trim().to_owned();
    if driver_name.is_empty() {
        driver_name = find_strm_task_driver(state, local_strm);
    }
    if driver_name.is_empty() {
        driver_name = "115".into();
    }

    let mut remote_file_id = String::new();
    let mut remote_path = parsed.cloud_path.clone().unwrap_or_default();
    let mut pick_code = parsed.pick_code.clone().unwrap_or_default();
    let mut size_bytes: i64 = 0;

    // 1. Resolve via cloud_path (`remote_file_cache` -> `files`)
    if !remote_path.is_empty() {
        let norm = normalize_cloud_path(&remote_path);
        remote_path = norm.clone();

        if let Ok(Some(row)) = state
            .store
            .get_remote_file_by_path(&driver_name, &norm)
            .await
        {
            if !row.file_id.trim().is_empty() {
                remote_file_id = row.file_id.trim().to_owned();
            }
            if !row.pick_code.trim().is_empty() && pick_code.is_empty() {
                pick_code = row.pick_code.trim().to_owned();
            }
            if row.size > 0 {
                size_bytes = row.size;
            }
        }
        if remote_file_id.is_empty()
            && !driver_name.is_empty()
            && let Ok(Some(row)) = state.store.get_remote_file_by_path("", &norm).await
        {
            if !row.file_id.trim().is_empty() {
                remote_file_id = row.file_id.trim().to_owned();
            }
            if !row.driver_name.trim().is_empty() {
                driver_name = row.driver_name.trim().to_owned();
            }
            if !row.pick_code.trim().is_empty() && pick_code.is_empty() {
                pick_code = row.pick_code.trim().to_owned();
            }
            if row.size > 0 && size_bytes == 0 {
                size_bytes = row.size;
            }
        }
        if remote_file_id.is_empty()
            && let Ok(Some(fid)) = state
                .store
                .resolve_remote_file_id_by_path(&driver_name, &norm)
                .await
            && !fid.trim().is_empty()
        {
            remote_file_id = fid.trim().to_owned();
        }
        if remote_file_id.is_empty()
            && !driver_name.is_empty()
            && let Ok(Some(fid)) = state.store.resolve_remote_file_id_by_path("", &norm).await
            && !fid.trim().is_empty()
        {
            remote_file_id = fid.trim().to_owned();
        }
        if (remote_file_id.is_empty() || size_bytes == 0)
            && let Ok(Some(file_row)) = state.store.get_file_by_path(&norm).await
        {
            if remote_file_id.is_empty() && !file_row.fid.trim().is_empty() {
                remote_file_id = file_row.fid.trim().to_owned();
            }
            if pick_code.is_empty() && !file_row.pick_code.trim().is_empty() {
                pick_code = file_row.pick_code.trim().to_owned();
            }
            if size_bytes == 0 && file_row.size > 0 {
                size_bytes = file_row.size;
            }
        }
        if pick_code.is_empty()
            && let Some(pc) =
                resolve_pickcode_from_cloud_path_readonly(state, &driver_name, &norm).await
        {
            pick_code = pc;
        }
    }

    // 2. Resolve via pick_code (`remote_file_cache` -> `files` -> `path_pickcode`)
    if !pick_code.is_empty() && (remote_file_id.is_empty() || remote_path.is_empty()) {
        if let Ok(Some(row)) = state.store.get_remote_file_by_pick_code(&pick_code).await {
            if remote_file_id.is_empty() && !row.file_id.trim().is_empty() {
                remote_file_id = row.file_id.trim().to_owned();
            }
            if remote_path.is_empty() && !row.path.trim().is_empty() {
                remote_path = normalize_cloud_path(&row.path);
            }
            if !row.driver_name.trim().is_empty() {
                driver_name = row.driver_name.trim().to_owned();
            }
            if size_bytes == 0 && row.size > 0 {
                size_bytes = row.size;
            }
        }
        if (remote_file_id.is_empty() || remote_path.is_empty())
            && let Ok(Some(file_row)) = state.store.get_file_by_pick_code(&pick_code).await
        {
            if remote_file_id.is_empty() && !file_row.fid.trim().is_empty() {
                remote_file_id = file_row.fid.trim().to_owned();
            }
            if remote_path.is_empty() && !file_row.path.trim().is_empty() {
                remote_path = normalize_cloud_path(&file_row.path);
            }
            if size_bytes == 0 && file_row.size > 0 {
                size_bytes = file_row.size;
            }
        }
        if remote_path.is_empty()
            && let Ok(Some((mapped_path,))) = sqlx::query_as::<_, (String,)>(
                "SELECT path FROM path_pickcode WHERE pick_code = ? ORDER BY updated_at DESC LIMIT 1",
            )
            .bind(&pick_code)
            .fetch_optional(state.store.pool())
            .await
            && !mapped_path.trim().is_empty()
        {
            remote_path = normalize_cloud_path(&mapped_path);
            if remote_file_id.is_empty()
                && let Ok(Some(fid)) = state
                    .store
                    .resolve_remote_file_id_by_path(&driver_name, &remote_path)
                    .await
            {
                remote_file_id = fid;
            }
        }
    }

    let resolved = ResolvedCloudDeletionTarget {
        driver_name,
        remote_file_id,
        remote_path,
        pick_code,
        size_bytes,
    };
    resolved.is_resolved().then_some(resolved)
}

fn is_generic_115_driver_alias(raw: &str) -> bool {
    let trimmed = normalize_storage_id(raw).trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("115")
        || trimmed.eq_ignore_ascii_case("p115")
        || trimmed.eq_ignore_ascii_case("pan115")
        || trimmed.eq_ignore_ascii_case("dual115")
        || trimmed.eq_ignore_ascii_case("115open")
        || trimmed.eq_ignore_ascii_case("default")
}

async fn enrich_cloud_deletion_target_from_driver(
    state: &AppState,
    cloud: &mut ResolvedCloudDeletionTarget,
) -> Option<Arc<dyn StorageDriver>> {
    let driver_opt = resolve_delete_storage_driver(state, &cloud.driver_name);
    if !cloud.remote_file_id.trim().is_empty() {
        return driver_opt;
    }

    let trimmed = normalize_storage_id(&cloud.driver_name).trim().to_owned();
    let is_generic_115 = is_generic_115_driver_alias(&trimmed);
    let p115_driver = if is_generic_115 {
        state.pool115.primary_driver()
    } else {
        state.resolve_115_driver_strict(&trimmed)
    };
    let is_115_family = driver_opt.as_ref().is_some_and(|d| {
        matches!(
            d.kind(),
            hexgate_core::VfsKind::P115 | hexgate_core::VfsKind::P115Open
        )
    }) || p115_driver.is_some();

    // 0. Prefer zero-request offline pick_code decode for 115 / 115Open before any network call
    if is_115_family
        && cloud.remote_file_id.trim().is_empty()
        && !cloud.pick_code.trim().is_empty()
        && !cloud.pick_code.trim().starts_with('/')
        && let Some(fid) = hexgate_core::pick_code_to_id_string(cloud.pick_code.trim())
    {
        cloud.remote_file_id = fid;
        return driver_opt;
    }

    // 1. Resolve via cloud path (`remote_path` or path-like `pick_code`) using the storage driver
    let path_candidate = if !cloud.remote_path.trim().is_empty() {
        Some(cloud.remote_path.clone())
    } else if cloud.pick_code.trim().starts_with('/') {
        Some(cloud.pick_code.clone())
    } else {
        None
    };
    if let (Some(driver), Some(raw_path)) = (driver_opt.as_ref(), path_candidate.as_deref()) {
        let norm = normalize_cloud_path(raw_path);
        if let Some((parent, name)) = norm.rsplit_once('/') {
            let parent_dir = if parent.is_empty() { "/" } else { parent };
            if !name.is_empty()
                && let Ok(dir) = driver.get_dir_by_path(parent_dir).await
                && let Ok(Some(f)) = driver.search_file_in_dir(&dir.id, name).await
            {
                if !f.id.trim().is_empty() {
                    cloud.remote_file_id = f.id.trim().to_owned();
                }
                if cloud.pick_code.trim().is_empty() && !f.pick_code.trim().is_empty() {
                    cloud.pick_code = f.pick_code.trim().to_owned();
                }
                if cloud.remote_path.trim().is_empty() {
                    cloud.remote_path = norm;
                }
                if cloud.size_bytes <= 0 && f.size > 0 {
                    cloud.size_bytes = f.size;
                }
            }
        }
    }

    // 2. Fallback: resolve via 115 Cookie driver `get_file_info_by_pick_code` ONLY when
    // offline decode failed and a Cookie (`VfsKind::P115`) driver is targeted
    let allow_cookie_lookup = driver_opt
        .as_ref()
        .map(|d| d.kind() == hexgate_core::VfsKind::P115)
        .unwrap_or(true);
    if allow_cookie_lookup
        && cloud.remote_file_id.trim().is_empty()
        && !cloud.pick_code.trim().is_empty()
        && let Some(d115) = p115_driver
        && let Ok(f) = d115
            .get_file_info_by_pick_code(cloud.pick_code.trim())
            .await
    {
        if !f.id.trim().is_empty() {
            cloud.remote_file_id = f.id.trim().to_owned();
        }
        if cloud.remote_path.trim().is_empty() && !f.path.trim().is_empty() {
            cloud.remote_path = normalize_cloud_path(&f.path);
        }
        if cloud.size_bytes <= 0 && f.size > 0 {
            cloud.size_bytes = f.size;
        }
    }

    driver_opt
}

fn resolve_delete_storage_driver(
    state: &AppState,
    driver_name: &str,
) -> Option<Arc<dyn StorageDriver>> {
    let trimmed = normalize_storage_id(driver_name).trim();
    if !trimmed.is_empty()
        && let Some(d) = state.drivers.get(trimmed)
    {
        return Some(d);
    }
    if is_generic_115_driver_alias(trimmed) {
        return state
            .drivers
            .get("115")
            .or_else(|| state.drivers.get("115open"))
            .or_else(|| state.drivers.get("dual115"))
            .or_else(|| state.drivers.default_115())
            .or_else(|| {
                state
                    .drivers
                    .list()
                    .into_iter()
                    .find(|s| {
                        matches!(
                            s.kind,
                            hexgate_core::VfsKind::P115 | hexgate_core::VfsKind::P115Open
                        )
                    })
                    .and_then(|s| state.drivers.get(&s.name))
            })
            .or_else(|| {
                state
                    .pool115
                    .primary_driver()
                    .map(|d| d as Arc<dyn StorageDriver>)
            });
    }
    for prefix in ["115:", "p115:", "dual115:", "115open:"] {
        if trimmed.len() > prefix.len()
            && trimmed.is_char_boundary(prefix.len())
            && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            let rest = trimmed[prefix.len()..].trim();
            if !rest.is_empty()
                && let Some(d) = state.drivers.get(rest)
            {
                return Some(d);
            }
        }
    }
    if let Some(d115) = state.resolve_115_driver_strict(trimmed) {
        return Some(d115 as Arc<dyn StorageDriver>);
    }
    for summary in state.drivers.list() {
        if let Some(d) = state.drivers.get(&summary.name)
            && d.account_name().trim().eq_ignore_ascii_case(trimmed)
        {
            return Some(d);
        }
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

async fn cleanup_caches_after_immediate_delete(
    state: &AppState,
    driver_name: &str,
    remote_file_id: &str,
    remote_path: &str,
    pick_code: &str,
) {
    let canonical_driver = state
        .services
        .filemanager
        .resolve_canonical_driver_key(driver_name);
    let mut driver_keys: Vec<String> = Vec::new();
    let drv_trimmed = driver_name.trim();
    if !drv_trimmed.is_empty() {
        driver_keys.push(drv_trimmed.to_owned());
    }
    let canon_trimmed = canonical_driver.trim();
    if !canon_trimmed.is_empty() && !driver_keys.iter().any(|k| k == canon_trimmed) {
        driver_keys.push(canon_trimmed.to_owned());
    }
    if let Some(drv) = resolve_delete_storage_driver(state, driver_name) {
        let acct = drv.account_name().trim();
        if !acct.is_empty() && !driver_keys.iter().any(|k| k == acct) {
            driver_keys.push(acct.to_owned());
        }
    }
    if driver_keys.is_empty() {
        driver_keys.push(String::new());
    }

    let norm_path = normalize_cloud_path(remote_path);
    if !norm_path.is_empty() && norm_path != "/" {
        let _ = state.store.delete_path_pickcode_by_path(&norm_path).await;
        state.invalidate_path_pickcode_cache(Some(&norm_path));
        if let Some(trimmed) = norm_path.strip_prefix('/')
            && !trimmed.is_empty()
        {
            let _ = state.store.delete_path_pickcode_by_path(trimmed).await;
        }
        for key in &driver_keys {
            let _ = state
                .store
                .delete_remote_file_by_path(key, &norm_path)
                .await;
        }
        let _ = state.store.delete_file_by_path(&norm_path).await;
        let _ = state.pool115.evict_direct_cache_key(&norm_path);
    }
    let pc = pick_code.trim();
    if !pc.is_empty() {
        let _ = state.store.delete_path_pickcode_by_pick_code(pc).await;
        let _ = state.pool115.evict_direct_cache_by_pickcode(pc);
    }
    let fid = remote_file_id.trim();
    if !fid.is_empty() {
        let _ = state.store.delete_file_by_fid(fid).await;
        for key in &driver_keys {
            let _ = state.store.delete_remote_file_by_remote_id(key, fid).await;
        }
    }
    for key in &driver_keys {
        if !key.trim().is_empty() {
            let _ = state.services.filemanager.clear_remote_cache(key).await;
        }
    }
    if !drv_trimmed.is_empty() && !is_generic_115_driver_alias(drv_trimmed) {
        let _ = state.evict_non115_url_cache(Some(drv_trimmed));
        if !canon_trimmed.is_empty() && canon_trimmed != drv_trimmed {
            let _ = state.evict_non115_url_cache(Some(canon_trimmed));
        }
    }
}

fn emby_url_for_prefix_mode(
    base_url: &str,
    path_with_query: &str,
    use_emby_prefix: bool,
) -> String {
    let trimmed_base = base_url.trim().trim_end_matches('/');
    let root = if trimmed_base.len() >= 5
        && trimmed_base.as_bytes()[trimmed_base.len() - 5..].eq_ignore_ascii_case(b"/emby")
    {
        &trimmed_base[..trimmed_base.len() - 5]
    } else {
        trimmed_base
    };
    let clean_path = if path_with_query.starts_with('/') {
        path_with_query
    } else {
        path_with_query.trim_start_matches('/')
    };
    let normalized_path = if clean_path.starts_with('/') {
        clean_path.to_owned()
    } else {
        format!("/{clean_path}")
    };
    let without_emby = if normalized_path.len() >= 6
        && normalized_path.as_bytes()[..6].eq_ignore_ascii_case(b"/emby/")
    {
        &normalized_path[5..]
    } else {
        &normalized_path
    };
    if use_emby_prefix {
        format!("{root}/emby{without_emby}")
    } else {
        format!("{root}{without_emby}")
    }
}

async fn emby_get_json_with_fallback(
    http: &reqwest::Client,
    emby_cfg: &EmbyConfig,
    preferred_prefix: Option<bool>,
    path_with_query: &str,
) -> Option<Value> {
    let base = emby_cfg.url.trim();
    let api_key = emby_cfg.api_key.trim();
    if base.is_empty() || api_key.is_empty() {
        return None;
    }
    let try_emby_first = preferred_prefix.unwrap_or_else(|| {
        let clean = base.trim_end_matches('/');
        clean.len() >= 5 && clean.as_bytes()[clean.len() - 5..].eq_ignore_ascii_case(b"/emby")
    });
    let primary_url = emby_url_for_prefix_mode(base, path_with_query, try_emby_first);
    let resp = match http
        .get(&primary_url)
        .header("X-Emby-Token", api_key)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return None,
    };
    let final_resp = if resp.status().as_u16() == 404 {
        let fallback_url = emby_url_for_prefix_mode(base, path_with_query, !try_emby_first);
        match http
            .get(&fallback_url)
            .header("X-Emby-Token", api_key)
            .send()
            .await
        {
            Ok(fb) => fb,
            Err(_) => return None,
        }
    } else {
        resp
    };
    if !final_resp.status().is_success() {
        return None;
    }
    final_resp.json::<Value>().await.ok()
}

fn episode_item_position(item: &Value) -> Option<(i64, i64)> {
    let ep = first_nested_opt_i64(item, &["/IndexNumber", "/index_number"])?;
    let season =
        first_nested_opt_i64(item, &["/ParentIndexNumber", "/parent_index_number"]).unwrap_or(0);
    Some((season, ep))
}

fn episode_is_after(cur: (i64, i64), cand: (i64, i64)) -> bool {
    if cand.0 != cur.0 {
        cand.0 > cur.0
    } else {
        cand.1 > cur.1
    }
}

/// Select the closest episode strictly after `current_item_id` using `(ParentIndexNumber, IndexNumber)`
/// (matching Go `episodeAfter` semantics: same season `ep > cur_ep` first, then next higher season).
/// Never wraps around or falls back to S01E01.
fn select_next_episode_from_items<'a>(
    items: &'a [Value],
    current_item_id: &str,
    current_pos: Option<(i64, i64)>,
) -> Option<&'a Value> {
    let resolved_pos = current_pos.or_else(|| {
        items
            .iter()
            .find(|it| {
                it.get("Id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty() && id == current_item_id)
            })
            .and_then(episode_item_position)
    });

    if let Some(cur) = resolved_pos {
        return items
            .iter()
            .filter_map(|it| {
                let id = it.get("Id").and_then(Value::as_str).unwrap_or("").trim();
                if id.is_empty() || id == current_item_id {
                    return None;
                }
                let pos = episode_item_position(it)?;
                episode_is_after(cur, pos).then_some((pos, it))
            })
            .min_by_key(|(pos, _)| *pos)
            .map(|(_, it)| it);
    }

    // Fallback ONLY if current episode exists in the list by ID; never default to items[0] (S01E01).
    let cur_idx = items.iter().position(|it| {
        it.get("Id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty() && id == current_item_id)
    })?;
    items.get(cur_idx + 1).filter(|it| {
        it.get("Id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty() && id != current_item_id)
    })
}

async fn resolve_prewarm_target_from_episode(
    emby_cfg: &EmbyConfig,
    next: &Value,
) -> Option<ParsedStrmTarget> {
    let next_path = next
        .get("Path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !next_path.is_empty() {
        let local_strm = emby_path_to_hexgate(emby_cfg, next_path);
        if let Ok(txt) = tokio::fs::read_to_string(&local_strm).await
            && let Some(parsed) = parse_strm_cloud_target(&txt)
        {
            return Some(parsed);
        }
        if let Some(parsed) = parse_strm_cloud_target(next_path) {
            return Some(parsed);
        }
    }
    if let Some(sources) = next.get("MediaSources").and_then(Value::as_array) {
        for src in sources {
            let sp = src.get("Path").and_then(Value::as_str).unwrap_or("").trim();
            if sp.is_empty() {
                continue;
            }
            let local_strm = emby_path_to_hexgate(emby_cfg, sp);
            if let Ok(txt) = tokio::fs::read_to_string(&local_strm).await
                && let Some(parsed) = parse_strm_cloud_target(&txt)
            {
                return Some(parsed);
            }
            if let Some(parsed) = parse_strm_cloud_target(sp) {
                return Some(parsed);
            }
        }
    }
    None
}

async fn prewarm_next_episode_task(
    state: AppState,
    emby_cfg: EmbyConfig,
    user_id: String,
    mut series_id: String,
    current_item_id: String,
    current_pos: Option<(i64, i64)>,
    client_ip: String,
) {
    let Some(emby_client) = state.shared_emby_client_for(&emby_cfg) else {
        return;
    };
    let mut effective_pos = current_pos;
    if (series_id.trim().is_empty() || (user_id.trim().is_empty() && effective_pos.is_none()))
        && let Ok(Some(detail)) = emby_client.get_item_detail(&current_item_id).await
    {
        if series_id.trim().is_empty() && !detail.series_id.trim().is_empty() {
            series_id = detail.series_id.trim().to_owned();
        }
        if effective_pos.is_none() && (detail.parent_index_number > 0 || detail.index_number > 0) {
            effective_pos = Some((detail.parent_index_number, detail.index_number));
        }
    }
    if series_id.trim().is_empty() {
        return;
    }

    let http = emby_http_client();
    let preferred_prefix = emby_client.use_emby_prefix();

    let mut next_item_owned: Option<Value> = None;
    if !user_id.trim().is_empty() {
        let nextup_path = format!(
            "/Shows/NextUp?SeriesId={}&UserId={}&Limit=2&Fields=Path,MediaSources",
            urlencoding::encode(series_id.trim()),
            urlencoding::encode(user_id.trim())
        );
        if let Some(body) =
            emby_get_json_with_fallback(&http, &emby_cfg, preferred_prefix, &nextup_path).await
            && let Some(items) = body.get("Items").and_then(Value::as_array)
        {
            next_item_owned = items
                .iter()
                .find(|it| {
                    it.get("Id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.trim().is_empty() && id != current_item_id)
                })
                .cloned();
        }
    }

    if next_item_owned.is_none() {
        let episodes_path = format!(
            "/Shows/{}/Episodes?Fields=Path,MediaSources",
            urlencoding::encode(series_id.trim())
        );
        if let Some(body) =
            emby_get_json_with_fallback(&http, &emby_cfg, preferred_prefix, &episodes_path).await
            && let Some(items) = body.get("Items").and_then(Value::as_array)
        {
            next_item_owned =
                select_next_episode_from_items(items, &current_item_id, effective_pos).cloned();
        }
    }

    let Some(next) = next_item_owned else {
        return;
    };
    let next_id = next.get("Id").and_then(Value::as_str).unwrap_or("").trim();
    if next_id.is_empty() {
        return;
    }

    let Some(sf_key) =
        state
            .services
            .playbackstate
            .try_begin_detail_preheat(next_id, "Mozilla/5.0", &user_id)
    else {
        return;
    };

    if let Some(parsed) = resolve_prewarm_target_from_episode(&emby_cfg, &next).await {
        let storage = if parsed.storage.eq_ignore_ascii_case("p115") {
            "115"
        } else {
            parsed.storage.trim()
        };
        let is_115 = storage.is_empty() || storage.eq_ignore_ascii_case("115");
        let resolved_pc = if is_115 {
            if parsed.pick_code.is_some() {
                parsed.pick_code.clone()
            } else if let Some(ref p) = parsed.cloud_path {
                resolve_pickcode_from_cloud_path_readonly(&state, storage, p).await
            } else {
                None
            }
        } else {
            None
        };

        let user_groups = if !user_id.trim().is_empty() {
            crate::redirect302::fetch_emby_user_group_ids(&state, &user_id).await
        } else {
            Vec::new()
        };
        let route_ctx = PlaybackRouteContext {
            emby_user_id: user_id.clone(),
            client_ip: client_ip.clone(),
            user_agent: "Mozilla/5.0".into(),
            ..Default::default()
        }
        .with_groups(&user_groups);

        let cloud_path = parsed.cloud_path.as_deref().unwrap_or("");
        if resolved_pc.is_some() || !cloud_path.is_empty() {
            match crate::redirect302::resolve_source_with_context(
                &state,
                storage,
                cloud_path,
                resolved_pc,
                &route_ctx,
                false,
            )
            .await
            {
                Ok(res) => {
                    info!(
                        next_item_id = %next_id,
                        storage = %storage,
                        pick_code = %res.pick_code,
                        "next episode direct link preheated"
                    );
                    state.emit_system_log(
                        "info",
                        "playback",
                        format!("已预热下一集直链缓存 (item={next_id})"),
                        Some(json!({
                            "action": "emby.next_preheat",
                            "next_item_id": next_id,
                            "storage": storage,
                        })),
                    );
                }
                Err((status, msg)) => {
                    warn!(
                        next_item_id = %next_id,
                        storage = %storage,
                        status = %status,
                        error = %msg,
                        "next episode preheat resolve failed"
                    );
                }
            }
        }
    }
    state.services.playbackstate.finish_detail_preheat(&sf_key);
}

async fn emby_webhook_event(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WebhookKeyQuery>,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_emby_webhook_auth(&state, &headers, &q.api_key).await {
        return resp;
    }
    let val: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return api_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("invalid JSON body: {e}"),
            );
        }
    };

    let raw_event = {
        let from_body = first_nested_str(
            &val,
            &[
                "/Event",
                "/EventName",
                "/event",
                "/eventName",
                "/NotificationType",
                "/notificationType",
                "/Type",
            ],
        );
        if from_body.is_empty() {
            q.event.clone()
        } else {
            from_body
        }
    };
    let event_name = normalize_emby_event_name(&raw_event);

    let has_native_shape = !event_name.is_empty()
        || val.get("User").is_some()
        || val.get("Session").is_some()
        || val.get("Item").is_some()
        || val.get("NowPlayingItem").is_some()
        || val.get("NotificationType").is_some()
        || val.get("NotificationUsername").is_some()
        || val.get("ClientName").is_some()
        || val.get("ItemId").is_some()
        || val.get("ItemType").is_some()
        || val.get("UserId").is_some();

    let cfg_snapshot = state.config.read().clone();
    let emby_cfg = cfg_snapshot.emby.clone();

    let user_id = first_nested_str(
        &val,
        &[
            "/User/Id",
            "/User/ID",
            "/Session/UserId",
            "/Session/UserID",
            "/UserId",
            "/UserID",
            "/user_id",
        ],
    );
    let user_name = first_nested_str(
        &val,
        &[
            "/User/Name",
            "/User/Username",
            "/Session/UserName",
            "/NotificationUsername",
            "/UserName",
            "/Username",
            "/user_name",
        ],
    );
    let item_id = first_nested_str(
        &val,
        &[
            "/Item/Id",
            "/Item/ID",
            "/NowPlayingItem/Id",
            "/Session/NowPlayingItem/Id",
            "/ItemId",
            "/ItemID",
            "/item_id",
        ],
    );
    let item_type = first_nested_str(
        &val,
        &[
            "/Item/Type",
            "/NowPlayingItem/Type",
            "/Session/NowPlayingItem/Type",
            "/ItemType",
            "/item_type",
        ],
    );
    let item_name = first_nested_str(
        &val,
        &[
            "/Item/Name",
            "/Item/Title",
            "/NowPlayingItem/Name",
            "/Session/NowPlayingItem/Name",
            "/Name",
            "/ItemName",
            "/Title",
            "/item_name",
        ],
    );
    let series_id = first_nested_str(
        &val,
        &[
            "/Item/SeriesId",
            "/Item/SeriesID",
            "/NowPlayingItem/SeriesId",
            "/Session/NowPlayingItem/SeriesId",
            "/SeriesId",
            "/SeriesID",
        ],
    );
    let series_name = first_nested_str(
        &val,
        &[
            "/Item/SeriesName",
            "/NowPlayingItem/SeriesName",
            "/Session/NowPlayingItem/SeriesName",
            "/SeriesName",
        ],
    );
    let season_number_opt = first_nested_opt_i64(
        &val,
        &[
            "/Item/ParentIndexNumber",
            "/NowPlayingItem/ParentIndexNumber",
            "/Session/NowPlayingItem/ParentIndexNumber",
            "/SeasonNumber",
            "/ParentIndexNumber",
        ],
    );
    let episode_number_opt = first_nested_opt_i64(
        &val,
        &[
            "/Item/IndexNumber",
            "/NowPlayingItem/IndexNumber",
            "/Session/NowPlayingItem/IndexNumber",
            "/EpisodeNumber",
            "/IndexNumber",
        ],
    );
    let season_number = season_number_opt.unwrap_or(0);
    let episode_number = episode_number_opt.unwrap_or(0);
    let overview = first_nested_str(
        &val,
        &[
            "/Item/Overview",
            "/NowPlayingItem/Overview",
            "/Session/NowPlayingItem/Overview",
            "/Overview",
            "/overview",
        ],
    );
    let production_year = first_nested_i64(
        &val,
        &[
            "/Item/ProductionYear",
            "/NowPlayingItem/ProductionYear",
            "/Session/NowPlayingItem/ProductionYear",
            "/ProductionYear",
            "/Year",
            "/year",
        ],
    );
    let container = first_nested_str(
        &val,
        &[
            "/Item/Container",
            "/NowPlayingItem/Container",
            "/Session/NowPlayingItem/Container",
            "/MediaSource/Container",
            "/Container",
        ],
    );
    let client_ip = first_nested_str(
        &val,
        &[
            "/Session/RemoteEndPoint",
            "/RemoteEndPoint",
            "/RemoteIp",
            "/RemoteIP",
            "/client_ip",
        ],
    );
    let client_name = first_nested_str(
        &val,
        &[
            "/Session/Client",
            "/Client",
            "/ClientName",
            "/AppName",
            "/client_name",
        ],
    );
    let device_name = first_nested_str(
        &val,
        &["/Session/DeviceName", "/DeviceName", "/device_name"],
    );
    let play_method = first_nested_str(
        &val,
        &[
            "/Session/PlayState/PlayMethod",
            "/PlayState/PlayMethod",
            "/PlaybackInfo/PlayMethod",
            "/PlayMethod",
        ],
    );
    let emby_path = {
        let p = first_nested_str(
            &val,
            &[
                "/Item/Path",
                "/NowPlayingItem/Path",
                "/Session/NowPlayingItem/Path",
                "/Path",
                "/ItemPath",
                "/FilePath",
                "/path",
                "/item_path",
                "/file_path",
            ],
        );
        if p.is_empty() { q.path.clone() } else { p }
    };
    let position_ticks = first_nested_i64(
        &val,
        &[
            "/PlaybackInfo/PositionTicks",
            "/Session/PlayState/PositionTicks",
            "/PlayState/PositionTicks",
            "/PlaybackPositionTicks",
            "/PositionTicks",
            "/CurrentPositionTicks",
        ],
    );
    let runtime_ticks = first_nested_i64(
        &val,
        &[
            "/Item/RunTimeTicks",
            "/NowPlayingItem/RunTimeTicks",
            "/Session/NowPlayingItem/RunTimeTicks",
            "/RunTimeTicks",
            "/RuntimeTicks",
        ],
    );
    let played_to_completion = val
        .pointer("/PlaybackInfo/PlayedToCompletion")
        .or_else(|| val.get("PlayedToCompletion"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let progress_pct = if runtime_ticks > 0 && position_ticks > 0 {
        ((position_ticks as f64 / runtime_ticks as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    let session_id = {
        let sid = first_nested_str(
            &val,
            &[
                "/Session/Id",
                "/Session/ID",
                "/PlaybackInfo/PlaySessionId",
                "/PlaySessionId",
                "/SessionId",
                "/SessionID",
                "/session_id",
            ],
        );
        if sid.is_empty() {
            format!("{user_id}:{device_name}:{client_ip}")
        } else {
            sid
        }
    };

    // Track linkage outcomes for response telemetry
    let mut self_healed = false;
    let mut next_preheated = false;
    let mut segment_enqueued = false;
    let mut shadow_synced = false;
    let mut delete_action: Option<Value> = None;
    let mut notified = false;

    // -------------------------------------------------------------------------
    // Linkage 2: Progress >= 90% -> Next Episode Direct-Link Preheat
    // -------------------------------------------------------------------------
    if emby_cfg.playback_preheat_enabled
        && (!has_native_shape || is_playback_event(&event_name))
        && !item_id.is_empty()
        && progress_pct >= 90.0
        && !emby_cfg.url.trim().is_empty()
        && !emby_cfg.api_key.trim().is_empty()
    {
        let dedupe_key = format!("next|{user_id}|{item_id}");
        let should_preheat = claim_ttl_dedupe_slot(
            next_preheat_dedupe(),
            &dedupe_key,
            NEXT_PREHEAT_DEDUPE_TTL,
            MAX_PLAYBACK_DEDUPE_ENTRIES,
            Instant::now(),
        );
        if should_preheat {
            next_preheated = true;
            tokio::spawn(prewarm_next_episode_task(
                state.clone(),
                emby_cfg.clone(),
                user_id.clone(),
                series_id.clone(),
                item_id.clone(),
                season_number_opt.zip(episode_number_opt),
                client_ip.clone(),
            ));
        }
    }

    // -------------------------------------------------------------------------
    // Linkage 4: New Episode / Playback Start -> Enqueue Media Segment Backfill
    // -------------------------------------------------------------------------
    if emby_cfg.media_segments.enabled
        && (is_library_new_event(&event_name)
            || event_name == "playback.start"
            || event_name == "playback.progress")
        && let Some(mut meta) = extract_segment_meta_from_webhook(&val)
    {
        let worker = MediaSegmentBackfillWorker::new(state.services.segments.clone());
        let priority = if event_name == "playback.start" {
            10
        } else {
            5
        };
        let reason = if is_library_new_event(&event_name) {
            "webhook_library_new"
        } else {
            "webhook_playback"
        };
        let should_recheck_done = state
            .services
            .segments
            .resolve_for_item(&meta, &[])
            .await
            .map(|r| {
                r.has_expired_missing
                    && (r.needs_backfill || (!meta.can_fetch_external() && r.segments.is_empty()))
            })
            .unwrap_or(false);
        let enqueued_ok = if should_recheck_done {
            let _ = worker.enqueue(&meta, reason, priority, false).await;
            let prio = priority.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            state
                .store
                .enqueue_segment_backfill_recheck_done(&meta.item_id, prio)
                .await
                .is_ok()
        } else {
            worker.enqueue(&meta, reason, priority, false).await.is_ok()
        };
        if enqueued_ok {
            segment_enqueued = true;
            let bg_state = state.clone();
            let reason_owned = reason.to_owned();
            tokio::spawn(async move {
                if (!meta.series_id.trim().is_empty()
                    || meta.imdb_id.trim().is_empty()
                    || meta.tmdb_id <= 0)
                    && enrich_segment_meta_with_parent_ids(&bg_state, &mut meta).await
                {
                    let _ = worker.enqueue(&meta, &reason_owned, priority, false).await;
                    if should_recheck_done {
                        let prio = priority.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                        let _ = bg_state
                            .store
                            .enqueue_segment_backfill_recheck_done(&meta.item_id, prio)
                            .await;
                    }
                }
                let _ = worker.drain_once(2).await;
            });
        }
    }

    // -------------------------------------------------------------------------
    // Linkage 5: Shadow Library Incremental Sync on Library New / Scan
    // -------------------------------------------------------------------------
    if is_library_new_event(&event_name) {
        let mut recorded_inline = false;
        if let Some(meta) = extract_segment_meta_from_webhook(&val)
            && meta.season_number > 0
            && meta.episode_number > 0
        {
            let resolved_series_id = if !meta.series_id.trim().is_empty() {
                meta.series_id.trim().to_owned()
            } else {
                first_nested_str(
                    &val,
                    &[
                        "/Item/SeriesId",
                        "/NowPlayingItem/SeriesId",
                        "/Session/NowPlayingItem/SeriesId",
                        "/SeriesId",
                    ],
                )
            };
            let series_tmdb_id =
                resolve_parent_series_tmdb_id(&state, &emby_cfg, &resolved_series_id).await;
            if series_tmdb_id > 0 {
                let now_iso = Utc::now().to_rfc3339();
                let row = EmbyShadowEpisodeRow {
                    id: 0,
                    item_id: meta.item_id,
                    series_id: resolved_series_id,
                    series_name: meta.series_name,
                    tmdb_id: series_tmdb_id,
                    season_number: meta.season_number,
                    episode_number: meta.episode_number,
                    path: emby_path.clone(),
                    emby_date_created: Some(now_iso.clone()),
                    emby_date_last_saved: Some(now_iso.clone()),
                    seen_at: now_iso.clone(),
                    created_at: now_iso.clone(),
                    updated_at: now_iso,
                };
                if state
                    .store
                    .upsert_emby_shadow_episodes_batch(&[row])
                    .await
                    .is_ok()
                {
                    recorded_inline = true;
                }
            }
        } else if item_type.eq_ignore_ascii_case("movie") && !item_id.is_empty() {
            let movie_tmdb = first_nested_i64(
                &val,
                &[
                    "/Item/ProviderIds/Tmdb",
                    "/Item/ProviderIds/TMDB",
                    "/Item/ProviderIds/tmdb",
                    "/Provider_tmdb",
                    "/ProviderIds/Tmdb",
                ],
            );
            let movie_imdb = first_nested_str(
                &val,
                &[
                    "/Item/ProviderIds/Imdb",
                    "/Item/ProviderIds/IMDB",
                    "/Item/ProviderIds/imdb",
                    "/Provider_imdb",
                    "/ProviderIds/Imdb",
                ],
            );
            if movie_tmdb > 0 || !movie_imdb.is_empty() {
                let lookup = StoreEmbyShadowLookup::new(state.store.clone());
                if lookup
                    .record_movie_shadow(&item_id, movie_tmdb, &movie_imdb, &item_name, &emby_path)
                    .await
                    .is_ok()
                {
                    recorded_inline = true;
                }
            }
        }
        if recorded_inline {
            let recon_state = state.clone();
            tokio::spawn(reconcile_active_subscriptions_with_shadow(recon_state));
        }
        if !emby_cfg.url.trim().is_empty()
            && !emby_cfg.api_key.trim().is_empty()
            && let Some(guard) = ShadowSyncGuard::try_acquire()
        {
            shadow_synced = true;
            let bg_state = state.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let res = sync_emby_shadow_episodes_parity_locked(&bg_state, false).await;
                drop(_guard);
                match res {
                    Ok(_) => {
                        bg_state.emit_topic_event("emby", json!({ "shadow_synced": true }));
                    }
                    Err(e) => {
                        warn!(error = %e, "webhook incremental shadow sync failed");
                    }
                }
            });
        }
    }

    // -------------------------------------------------------------------------
    // Linkage 6: Rich Notification Push (Sanitized, Deduplicated, Event-Filtered)
    // -------------------------------------------------------------------------
    let notify_event_name = normalize_emby_playback_notify_event(&event_name, &val);
    let notify_event_type = if is_library_new_event(&notify_event_name) {
        "media_arrival"
    } else if is_playback_event(&notify_event_name) {
        "playback"
    } else {
        "emby"
    };
    if emby_cfg.event_notify_enabled
        && emby_event_allowed(&emby_cfg.event_notify_events, &notify_event_name)
        && is_notification_event_enabled(&cfg_snapshot.notification, notify_event_type)
    {
        let hexgate_notify_path = emby_path_to_hexgate(&emby_cfg, &emby_path);
        let dedupe_key = if is_library_new_event(&notify_event_name) {
            if !item_id.is_empty() {
                format!("arrival:id:{item_id}")
            } else {
                format!(
                    "arrival:meta:{series_name}|{season_number}|{episode_number}|{item_name}|{emby_path}"
                )
            }
        } else {
            let user_key = if !user_id.is_empty() {
                user_id.as_str()
            } else {
                user_name.as_str()
            };
            let item_key = if !item_id.is_empty() {
                item_id.as_str()
            } else if !item_name.is_empty() {
                item_name.as_str()
            } else {
                emby_path.as_str()
            };
            format!("playback|{user_key}|{item_key}|{session_id}|{device_name}")
        };
        let cross_path_suppressed = if is_library_new_event(&notify_event_name) {
            let cross_title = if !series_name.is_empty() {
                series_name.as_str()
            } else {
                item_name.as_str()
            };
            let cross_ep = if season_number > 0 && episode_number > 0 {
                format!("S{season_number:02}E{episode_number:02}")
            } else if episode_number > 0 {
                format!("E{episode_number:02}")
            } else {
                String::new()
            };
            hexgate_services::normalize_arrival_dedupe_key(cross_title, &cross_ep)
                .is_some_and(|key| state.services.notifications.should_suppress(&key, 180))
        } else {
            false
        };
        if !cross_path_suppressed
            && should_send_webhook_notification(&notify_event_name, &dedupe_key)
        {
            let mut media_title = if !series_name.is_empty()
                && (season_number > 0 || episode_number > 0 || !item_name.is_empty())
            {
                format_episode_display_title(
                    &series_name,
                    &item_name,
                    season_number,
                    episode_number,
                )
            } else if !item_name.is_empty() {
                item_name.clone()
            } else if !hexgate_notify_path.is_empty() {
                hexgate_notify_path.clone()
            } else {
                "未知媒体".into()
            };
            if production_year > 0 {
                let year_tag = format!("({production_year})");
                if !media_title.contains(&year_tag) {
                    media_title = format!("{media_title} {year_tag}");
                }
            }
            let who = if !user_name.is_empty() {
                user_name.clone()
            } else {
                user_id.clone()
            };
            let device_label = {
                let parts: Vec<&str> = [client_name.as_str(), device_name.as_str()]
                    .into_iter()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                parts.join(" / ")
            };
            let (title, content) = match notify_event_name.as_str() {
                "playback.start" | "playback.pause" | "playback.resume" | "playback.unpause"
                | "playback.stop" => {
                    let (icon, action_zh) = match notify_event_name.as_str() {
                        "playback.start" => ("▶️", "开始播放"),
                        "playback.pause" => ("⏸️", "暂停播放"),
                        "playback.resume" | "playback.unpause" => ("▶️", "恢复播放"),
                        "playback.stop" => ("⏹️", "停止播放"),
                        _ => ("▶️", "播放"),
                    };
                    let t = if !who.is_empty() {
                        format!("{icon} {who} {action_zh} · {media_title}")
                    } else {
                        format!("{icon} Emby {action_zh} · {media_title}")
                    };
                    let mut lines = Vec::new();
                    if runtime_ticks > 0 || position_ticks > 0 {
                        lines.push(format_playback_progress_bar(progress_pct));
                    }
                    let method_zh = playback_method_label_zh(&play_method);
                    if !container.is_empty() && !method_zh.is_empty() {
                        lines.push(format!("{} · {method_zh}", container.to_ascii_uppercase()));
                    } else if !method_zh.is_empty() {
                        lines.push(format!("方式：{method_zh}"));
                    }
                    if !device_label.is_empty() {
                        lines.push(format!("设备：{device_label}"));
                    }
                    if !client_ip.is_empty() {
                        lines.push(format!("IP：{client_ip}"));
                    }
                    if !overview.is_empty() {
                        lines.push(format!("简介：{}", truncate_overview(&overview, 160)));
                    }
                    if lines.is_empty() {
                        lines.push(format!("媒体：{media_title}"));
                    }
                    (t, lines.join("\n"))
                }
                "library.new" | "item.added" => {
                    let is_ep = item_type.eq_ignore_ascii_case("episode")
                        || (!series_name.is_empty() && episode_number > 0);
                    let is_movie = item_type.eq_ignore_ascii_case("movie");
                    let t = if is_ep {
                        let show = if !series_name.trim().is_empty() {
                            series_name.trim()
                        } else {
                            media_title.as_str()
                        };
                        format!("📺 新剧入库 · {show}")
                    } else if is_movie {
                        format!("🎬 新片入库 · {media_title}")
                    } else {
                        format!("✨ 媒体入库 · {media_title}")
                    };
                    let mut lines = Vec::new();
                    if is_ep {
                        if season_number > 0 || episode_number > 0 {
                            let ep_zh = if season_number == 0 {
                                format!("特别篇 第{episode_number}集（S00E{episode_number:02}）")
                            } else {
                                format!(
                                    "第{season_number}季 第{episode_number}集（S{season_number:02}E{episode_number:02}）"
                                )
                            };
                            if !item_name.trim().is_empty()
                                && item_name.trim() != series_name.trim()
                            {
                                lines.push(format!("{ep_zh} · {}", item_name.trim()));
                            } else {
                                lines.push(ep_zh);
                            }
                        } else if !item_name.trim().is_empty() {
                            lines.push(item_name.trim().to_owned());
                        }
                    }
                    let mut meta_parts: Vec<String> = Vec::new();
                    if is_ep {
                        meta_parts.push("剧集".into());
                    } else if is_movie {
                        meta_parts.push("电影".into());
                    } else if !item_type.trim().is_empty() {
                        meta_parts.push(item_type.trim().to_owned());
                    }
                    if production_year > 0 {
                        meta_parts.push(production_year.to_string());
                    }
                    if !meta_parts.is_empty() {
                        lines.push(meta_parts.join(" · "));
                    }
                    if !overview.is_empty() {
                        lines.push(format!("简介：{}", truncate_overview(&overview, 160)));
                    }
                    if lines.is_empty() {
                        lines.push(format!("新媒体已入库：{media_title}"));
                    }
                    (t, lines.join("\n"))
                }
                ev if is_delete_event(ev) => {
                    let mut lines = vec![format!("事件：{ev}"), format!("媒体：{media_title}")];
                    if !hexgate_notify_path.is_empty() {
                        lines.push(format!("路径：{hexgate_notify_path}"));
                    }
                    (format!("🗑️ 媒体已移除 · {media_title}"), lines.join("\n"))
                }
                other => (
                    format!("🔔 Emby 事件 ({other}) · {media_title}"),
                    format!("用户：{who}\n媒体：{media_title}"),
                ),
            };

            let poster_url = build_webhook_poster_url(
                &state,
                &cfg_snapshot,
                &val,
                &item_type,
                &item_id,
                &series_id,
                &hexgate_notify_path,
            );
            let mut rich_payload =
                RichNotificationPayload::new(title, content).with_event_type(notify_event_type);
            if let Some(img) = poster_url {
                rich_payload = rich_payload.with_image_url(img);
            }
            if let Some(base) = hexgate_public_base_url(&cfg_snapshot) {
                rich_payload = rich_payload.with_detail_url(base);
            }

            let notifications = state.services.notifications.clone();
            tokio::spawn(async move {
                let _ = notifications.send_rich_notification(&rich_payload).await;
            });
            notified = true;
        }
    }

    // -------------------------------------------------------------------------
    // Linkage 3: Media Delete Event -> Safe STRM & Cloud Delayed Deletion Queue
    // -------------------------------------------------------------------------
    if is_delete_event(&event_name) {
        let hexgate_path = emby_path_to_hexgate(&emby_cfg, &emby_path);

        // D1-P2-1: Clean matching movie IMDb shadow markers (`user_preferences`) on delete webhook,
        // covering both TMDB+IMDb movies and IMDb-only movies (`tmdb_id == 0`).
        let mut stale_movie_imdbs: HashSet<String> = HashSet::new();
        if !item_id.is_empty() {
            if let Ok(rows) = sqlx::query_as::<_, (String,)>(
                "SELECT series_id FROM emby_shadow_episodes WHERE season_number = 0 AND episode_number = 0 AND item_id = ?",
            )
            .bind(&item_id)
            .fetch_all(state.store.pool())
            .await
            {
                for (sid,) in rows {
                    let norm = normalize_imdb_id(&sid);
                    if !norm.is_empty() {
                        stale_movie_imdbs.insert(norm);
                    }
                }
            }
            let _ = state
                .store
                .delete_emby_shadow_episodes_by_item_id(&item_id)
                .await;
        }
        if !emby_path.is_empty() || !hexgate_path.is_empty() {
            if let Ok(rows) = sqlx::query_as::<_, (String,)>(
                "SELECT series_id FROM emby_shadow_episodes WHERE season_number = 0 AND episode_number = 0 AND (path = ? OR path = ?)",
            )
            .bind(&emby_path)
            .bind(&hexgate_path)
            .fetch_all(state.store.pool())
            .await
            {
                for (sid,) in rows {
                    let norm = normalize_imdb_id(&sid);
                    if !norm.is_empty() {
                        stale_movie_imdbs.insert(norm);
                    }
                }
            }
            let _ = sqlx::query("DELETE FROM emby_shadow_episodes WHERE path = ? OR path = ?")
                .bind(&emby_path)
                .bind(&hexgate_path)
                .execute(state.store.pool())
                .await;
        }
        if let Ok(pref_rows) = sqlx::query_as::<_, (String, String)>(
            "SELECT pref_key, value_json FROM user_preferences WHERE user_key = ?",
        )
        .bind(EMBY_SHADOW_MOVIE_IMDB_USER_KEY)
        .fetch_all(state.store.pool())
        .await
        {
            for (pref_key, pref_val) in pref_rows {
                let mut should_delete = stale_movie_imdbs.contains(&pref_key);
                if !should_delete && let Ok(val) = serde_json::from_str::<Value>(&pref_val) {
                    let pref_item_id = val
                        .get("item_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    let pref_path = val
                        .get("path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if (!item_id.is_empty() && pref_item_id == item_id)
                        || (!emby_path.is_empty() && pref_path == emby_path)
                        || (!hexgate_path.is_empty() && pref_path == hexgate_path)
                    {
                        should_delete = true;
                    }
                }
                if should_delete {
                    let _ = sqlx::query(
                        "DELETE FROM user_preferences WHERE user_key = ? AND pref_key = ?",
                    )
                    .bind(EMBY_SHADOW_MOVIE_IMDB_USER_KEY)
                    .bind(&pref_key)
                    .execute(state.store.pool())
                    .await;
                }
            }
        }

        if emby_cfg.delete_sync_enabled && !hexgate_path.is_empty() {
            let local_path = PathBuf::from(&hexgate_path);
            let allowed_strm_roots = collect_strm_allowed_roots(&state);
            let safe_local_opt =
                crate::state::resolve_safe_local_deletion_path(&local_path, &allowed_strm_roots);
            let safe_strm_path = safe_local_opt.filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
            });

            // Strictly require `delete_remote_115_enabled` BEFORE touching remote cloud files or
            // enqueuing `pending_deletions`, and ALWAYS resolve the real cloud target from the
            // canonical, symlink-rejected local `.strm` file (NEVER put Emby `item_id` into
            // `remote_file_id`!).
            if let Some(safe_local_path) = safe_strm_path {
                let safe_local_str = safe_local_path.to_string_lossy().into_owned();
                if emby_cfg.delete_remote_115_enabled {
                    if let Some(mut cloud) =
                        resolve_cloud_deletion_target_from_strm(&state, &safe_local_path).await
                    {
                        let driver_opt =
                            enrich_cloud_deletion_target_from_driver(&state, &mut cloud).await;
                        let remote_path_val = if !cloud.remote_path.is_empty() {
                            cloud.remote_path.clone()
                        } else if !cloud.pick_code.is_empty() {
                            format!("pickcode:{}", cloud.pick_code)
                        } else {
                            String::new()
                        };
                        if emby_cfg.delayed_delete_enabled {
                            let purge_after = (Utc::now()
                                + ChronoDuration::hours(
                                    emby_cfg.effective_delayed_delete_hours() as i64
                                ))
                            .to_rfc3339();
                            let row = PendingDeletionRow {
                                id: 0,
                                source: "emby_webhook".into(),
                                driver_name: cloud.driver_name.clone(),
                                remote_file_id: cloud.remote_file_id.clone(),
                                remote_path: remote_path_val.clone(),
                                local_path: safe_local_str.clone(),
                                size_bytes: cloud.size_bytes,
                                reason: format!("emby:{event_name}"),
                                status: "pending".into(),
                                purge_after: purge_after.clone(),
                                error_message: String::new(),
                                created_at: String::new(),
                                updated_at: String::new(),
                            };
                            if let Ok(id) = state.store.enqueue_pending_deletion(&row).await {
                                delete_action = Some(json!({
                                    "mode": "delayed",
                                    "pending_deletion_id": id,
                                    "purge_after": purge_after,
                                    "local_path": safe_local_str,
                                    "local_removed": false,
                                    "driver_name": cloud.driver_name,
                                    "remote_file_id": cloud.remote_file_id,
                                    "remote_path": remote_path_val,
                                }));
                                state.emit_system_log(
                                    "info",
                                    "emby",
                                    format!(
                                        "Emby 删片已加入云端清理队列 #{id}（到期 {purge_after}）"
                                    ),
                                    Some(json!({
                                        "pending_deletion_id": id,
                                        "item_id": item_id,
                                        "remote_file_id": cloud.remote_file_id,
                                        "remote_path": remote_path_val,
                                    })),
                                );
                            }
                        } else {
                            // Immediate remote deletion (`delete_remote_115_enabled=true` &
                            // `delayed_delete_enabled=false`): delete from cloud storage directly
                            // and ONLY remove local `.strm` after cloud deletion succeeds so we
                            // never leave orphaned cloud files.
                            if let Some(driver) = driver_opt {
                                let remote_fid = cloud.remote_file_id.trim().to_owned();
                                if remote_fid.is_empty() {
                                    let err_msg = "failed to resolve remote_file_id for immediate cloud deletion";
                                    warn!(
                                        item_id = %item_id,
                                        driver_name = %cloud.driver_name,
                                        local_path = %safe_local_str,
                                        "{err_msg}; keeping local STRM"
                                    );
                                    state.emit_system_log(
                                        "warn",
                                        "emby",
                                        format!(
                                            "Emby 立即删片跳过：无法解析云端文件 ID，保留本地 STRM: {safe_local_str}"
                                        ),
                                        Some(json!({
                                            "item_id": item_id,
                                            "driver_name": cloud.driver_name,
                                            "remote_path": remote_path_val,
                                            "error": err_msg,
                                        })),
                                    );
                                    delete_action = Some(json!({
                                        "mode": "delete_remote_failed",
                                        "remote_deleted": false,
                                        "local_path": safe_local_str,
                                        "local_removed": false,
                                        "driver_name": cloud.driver_name,
                                        "remote_file_id": remote_fid,
                                        "remote_path": remote_path_val,
                                        "error": err_msg,
                                    }));
                                } else {
                                    match driver
                                        .delete_files(std::slice::from_ref(&remote_fid))
                                        .await
                                    {
                                        Ok(()) => {
                                            cleanup_caches_after_immediate_delete(
                                                &state,
                                                &cloud.driver_name,
                                                &remote_fid,
                                                &cloud.remote_path,
                                                &cloud.pick_code,
                                            )
                                            .await;
                                            let local_removed =
                                                tokio::fs::remove_file(&safe_local_path)
                                                    .await
                                                    .is_ok();
                                            delete_action = Some(json!({
                                                "mode": "deleted_remote_immediately",
                                                "remote_deleted": true,
                                                "local_path": safe_local_str,
                                                "local_removed": local_removed,
                                                "driver_name": cloud.driver_name,
                                                "remote_file_id": remote_fid,
                                                "remote_path": remote_path_val,
                                            }));
                                            state.emit_system_log(
                                                "info",
                                                "emby",
                                                format!(
                                                    "Emby 删片已立即删除云端文件并清理本地 STRM: {safe_local_str}"
                                                ),
                                                Some(json!({
                                                    "item_id": item_id,
                                                    "driver_name": cloud.driver_name,
                                                    "remote_file_id": remote_fid,
                                                    "remote_path": remote_path_val,
                                                    "local_removed": local_removed,
                                                })),
                                            );
                                        }
                                        Err(e) => {
                                            let err_msg = e.to_string();
                                            warn!(
                                                item_id = %item_id,
                                                driver_name = %cloud.driver_name,
                                                remote_file_id = %remote_fid,
                                                error = %err_msg,
                                                "Emby immediate remote delete failed; keeping local STRM"
                                            );
                                            state.emit_system_log(
                                                "warn",
                                                "emby",
                                                format!(
                                                    "Emby 立即删片云端删除失败，已保留本地 STRM: {safe_local_str} ({err_msg})"
                                                ),
                                                Some(json!({
                                                    "item_id": item_id,
                                                    "driver_name": cloud.driver_name,
                                                    "remote_file_id": remote_fid,
                                                    "remote_path": remote_path_val,
                                                    "error": err_msg,
                                                })),
                                            );
                                            delete_action = Some(json!({
                                                "mode": "delete_remote_failed",
                                                "remote_deleted": false,
                                                "local_path": safe_local_str,
                                                "local_removed": false,
                                                "driver_name": cloud.driver_name,
                                                "remote_file_id": remote_fid,
                                                "remote_path": remote_path_val,
                                                "error": err_msg,
                                            }));
                                        }
                                    }
                                }
                            } else {
                                let err_msg = format!(
                                    "storage driver unavailable for immediate deletion: {}",
                                    cloud.driver_name
                                );
                                warn!(
                                    item_id = %item_id,
                                    driver_name = %cloud.driver_name,
                                    local_path = %safe_local_str,
                                    "{err_msg}; keeping local STRM"
                                );
                                state.emit_system_log(
                                    "warn",
                                    "emby",
                                    format!(
                                        "Emby 立即删片失败：存储驱动不可用（{}），已保留本地 STRM: {safe_local_str}",
                                        cloud.driver_name
                                    ),
                                    Some(json!({
                                        "item_id": item_id,
                                        "driver_name": cloud.driver_name,
                                        "remote_file_id": cloud.remote_file_id,
                                        "remote_path": remote_path_val,
                                        "error": err_msg,
                                    })),
                                );
                                delete_action = Some(json!({
                                    "mode": "delete_remote_failed",
                                    "remote_deleted": false,
                                    "local_path": safe_local_str,
                                    "local_removed": false,
                                    "driver_name": cloud.driver_name,
                                    "remote_file_id": cloud.remote_file_id,
                                    "remote_path": remote_path_val,
                                    "error": err_msg,
                                }));
                            }
                        }
                    } else {
                        warn!(
                            item_id = %item_id,
                            local_path = %safe_local_str,
                            "Emby delete webhook skipped remote deletion: failed to resolve cloud file from STRM"
                        );
                        if !emby_cfg.delayed_delete_enabled {
                            delete_action = Some(json!({
                                "mode": "delete_remote_failed",
                                "remote_deleted": false,
                                "local_path": safe_local_str,
                                "local_removed": false,
                                "error": "failed to resolve cloud file from STRM",
                            }));
                        }
                    }
                } else {
                    // Remote cloud deletion is disabled: clean up ONLY the local `.strm` file
                    // regardless of `delayed_delete_enabled`, NEVER touching `pending_deletions`.
                    let removed = tokio::fs::remove_file(&safe_local_path).await.is_ok();
                    delete_action = Some(json!({
                        "mode": "immediate_strm",
                        "local_path": safe_local_str,
                        "removed": removed,
                        "local_removed": removed,
                    }));
                    state.emit_system_log(
                        "info",
                        "emby",
                        format!("Emby 删片已同步清理本地 STRM: {safe_local_str}"),
                        Some(json!({ "item_id": item_id, "removed": removed })),
                    );
                }
            } else {
                warn!(
                    item_id = %item_id,
                    local_path = %hexgate_path,
                    "Emby delete webhook rejected local path by safe STRM deletion guardrail"
                );
            }
        }
        let recon_state = state.clone();
        tokio::spawn(reconcile_active_subscriptions_with_shadow(recon_state));
        state.emit_topic_event("emby", json!({ "event": event_name, "item_id": item_id }));
        return Json(json!({
            "ok": true,
            "event": event_name,
            "notified": notified,
            "delete_action": delete_action,
            "shadow_synced": shadow_synced,
        }))
        .into_response();
    }

    if is_library_new_event(&event_name) {
        state.emit_topic_event("emby", json!({ "event": event_name, "item_id": item_id }));
        return Json(json!({
            "ok": true,
            "event": event_name,
            "notified": notified,
            "segment_enqueued": segment_enqueued,
            "shadow_synced": shadow_synced,
        }))
        .into_response();
    }

    // -------------------------------------------------------------------------
    // Linkage 1: Playback Start / Progress / Stop + <5s Early-Stop Cache Self-Heal
    // -------------------------------------------------------------------------
    if is_playback_stop_event(&event_name) {
        // Compute elapsed session duration before removing active session
        let prev_started_at = state
            .store
            .get_active_playback_session(&session_id)
            .await
            .ok()
            .flatten()
            .map(|r| r.started_at);
        let elapsed_secs = prev_started_at
            .as_deref()
            .and_then(hexgate_db::parse_compat_timestamp)
            .map(|st| (Utc::now() - st).num_seconds().max(0))
            .unwrap_or(0);

        let stopped = state
            .services
            .monitor
            .stop_session_and_persist(&session_id)
            .await
            .unwrap_or_else(|_| state.services.monitor.stop_session(&session_id));

        if progress_pct > 0.0 {
            let _ = sqlx::query(
                "UPDATE emby_playback_sessions SET last_progress_percent = ? WHERE session_id = ?",
            )
            .bind(progress_pct)
            .bind(&session_id)
            .execute(state.store.pool())
            .await;
        }

        // <5s early-stop self-heal: evict ONLY live in-memory direct URL cache (NEVER delete
        // permanent `path_pickcode` SQLite rows!), handling `pc:`/`pickcode:` prefixes and
        // falling back to reading the local `.strm` file on cold cache.
        let early_stop_by_ticks = position_ticks > 0 && position_ticks < 50_000_000;
        let early_stop_by_elapsed = position_ticks == 0 && elapsed_secs < 5;
        let heal_key = if !item_id.is_empty() {
            item_id.clone()
        } else {
            emby_path.clone()
        };
        if !played_to_completion
            && !heal_key.is_empty()
            && (early_stop_by_ticks || early_stop_by_elapsed)
        {
            let allow_heal = claim_ttl_dedupe_slot(
                self_heal_dedupe(),
                &heal_key,
                SELF_HEAL_DEDUPE_TTL,
                MAX_PLAYBACK_DEDUPE_ENTRIES,
                Instant::now(),
            );
            if allow_heal {
                let mut cached_sources: Vec<String> = Vec::new();
                if !item_id.is_empty() {
                    let matching_keys: Vec<String> = state
                        .emby_source_cache
                        .iter()
                        .filter(|e| crate::emby_proxy::key_matches_emby_item_id(e.key(), &item_id))
                        .map(|e| e.key().clone())
                        .collect();
                    for k in matching_keys {
                        if let Some((_, (src, _))) = state.emby_source_cache.remove(&k) {
                            cached_sources.push(src);
                        }
                    }
                    let mut db_keys = vec![crate::emby_proxy::scoped_emby_item_key(
                        &emby_cfg.url,
                        &item_id,
                    )];
                    if !db_keys.iter().any(|k| k == &item_id) {
                        db_keys.push(item_id.clone());
                    }
                    for srv in &emby_cfg.additional_servers {
                        let sk = crate::emby_proxy::scoped_emby_item_key(&srv.url, &item_id);
                        if !db_keys.iter().any(|k| k == &sk) {
                            db_keys.push(sk);
                        }
                    }
                    for dk in db_keys {
                        if let Ok(Some(db_cached)) = state.store.get_emby_path_cache(&dk).await {
                            cached_sources.push(db_cached);
                        }
                        let _ = state.store.delete_emby_path_cache(&dk).await;
                    }
                }

                let mut resolved_pick_code: Option<String> = None;
                let mut resolved_cloud_path: Option<String> = None;
                let mut resolved_storage = String::new();
                for raw_src in &cached_sources {
                    if let Some(parsed) = parse_cached_emby_source(raw_src) {
                        if resolved_storage.is_empty() && !parsed.storage.is_empty() {
                            resolved_storage = parsed.storage;
                        }
                        if resolved_pick_code.is_none() && parsed.pick_code.is_some() {
                            resolved_pick_code = parsed.pick_code;
                        }
                        if resolved_cloud_path.is_none() && parsed.cloud_path.is_some() {
                            resolved_cloud_path = parsed.cloud_path;
                        }
                        if resolved_pick_code.is_some() {
                            break;
                        }
                    }
                }

                // Cold-cache fallback: read the local `.strm` file when cache had no pick_code
                if resolved_pick_code.is_none() && !emby_path.is_empty() {
                    let hexgate_strm = emby_path_to_hexgate(&emby_cfg, &emby_path);
                    let strm_path = PathBuf::from(&hexgate_strm);
                    let is_strm = strm_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"));
                    if is_strm
                        && is_path_within_strm_dirs(&state, &strm_path)
                        && strm_path.is_file()
                        && let Ok(content) = tokio::fs::read_to_string(&strm_path).await
                        && let Some(parsed) = parse_strm_cloud_target(&content)
                    {
                        if resolved_storage.is_empty() && !parsed.storage.is_empty() {
                            resolved_storage = parsed.storage;
                        }
                        if parsed.pick_code.is_some() {
                            resolved_pick_code = parsed.pick_code;
                        }
                        if resolved_cloud_path.is_none() && parsed.cloud_path.is_some() {
                            resolved_cloud_path = parsed.cloud_path;
                        }
                    }
                }

                // Read-only lookup of pick_code from cloud_path (NEVER delete `path_pickcode`!)
                if resolved_pick_code.is_none()
                    && let Some(ref cpath) = resolved_cloud_path
                {
                    resolved_pick_code =
                        resolve_pickcode_from_cloud_path_readonly(&state, &resolved_storage, cpath)
                            .await;
                }

                let mut evicted_direct_urls = 0usize;
                if let Some(ref pc) = resolved_pick_code {
                    evicted_direct_urls = state.pool115.evict_direct_cache_by_pickcode(pc);
                }
                if let Some(ref cpath) = resolved_cloud_path
                    && state.pool115.evict_direct_cache_key(cpath)
                {
                    evicted_direct_urls += 1;
                }
                let storage_trimmed = resolved_storage.trim();
                let is_115_storage = storage_trimmed.eq_ignore_ascii_case("115")
                    || storage_trimmed.eq_ignore_ascii_case("p115");
                if !storage_trimmed.is_empty() && !is_115_storage {
                    evicted_direct_urls += state.evict_non115_url_cache(Some(storage_trimmed));
                } else if storage_trimmed.is_empty() && resolved_pick_code.is_none() {
                    evicted_direct_urls += state.evict_non115_url_cache(None);
                }

                self_healed = true;
                state.emit_system_log(
                    "warn",
                    "playback",
                    format!(
                        "检测到播放 <5s 早退，已自愈驱逐条目 {heal_key} 的内存直链缓存（清除 {evicted_direct_urls} 条直链）"
                    ),
                    Some(json!({
                        "action": "playback.early_stop_self_heal",
                        "item_id": item_id,
                        "session_id": session_id,
                        "elapsed_secs": elapsed_secs,
                        "pick_code": resolved_pick_code,
                        "evicted_direct_urls": evicted_direct_urls,
                    })),
                );
            }
        }

        state.emit_topic_event(
            "playback",
            json!({ "event": "playback.stop", "session_id": session_id, "self_healed": self_healed }),
        );
        return Json(json!({
            "stopped": stopped,
            "session_id": session_id,
            "event": event_name,
            "self_healed": self_healed,
            "next_preheated": next_preheated,
            "notified": notified,
        }))
        .into_response();
    }

    // Guard native non-playback events (e.g. `system.webhooktest`, `user.authenticated`,
    // `item.markplayed`, `item.rate`, `session.start`) so they return 200 OK without fabricating
    // playback sessions or triggering risk alerts.
    if has_native_shape && !is_playback_event(&event_name) {
        return Json(json!({
            "ok": true,
            "recorded": false,
            "event": event_name,
            "notified": notified,
        }))
        .into_response();
    }

    // Play / Progress / Flat ActivePlaybackSession payload
    let session = if has_native_shape {
        if user_id.is_empty() && session_id.trim_matches(':').is_empty() {
            return api_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "native Emby webhook missing User.Id and Session.Id",
            );
        }
        let display_item_name = if !series_name.is_empty() {
            format_episode_display_title(&series_name, &item_name, season_number, episode_number)
        } else {
            item_name.clone()
        };
        ActivePlaybackSession {
            session_id: session_id.clone(),
            user_id: user_id.clone(),
            user_name: user_name.clone(),
            item_id: item_id.clone(),
            item_name: display_item_name,
            series_name: series_name.clone(),
            client_ip: client_ip.clone(),
            device_name: device_name.clone(),
            client_name: client_name.clone(),
            play_method: play_method.clone(),
            progress: progress_pct,
            position_ticks,
            runtime_ticks,
            ..Default::default()
        }
    } else {
        match serde_json::from_value::<ActivePlaybackSession>(val.clone()) {
            Ok(s) => s,
            Err(e) => {
                return api_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("invalid session payload: {e}"),
                );
            }
        }
    };

    if event_name == "playback.start" || !has_native_shape {
        let _ = state
            .store
            .record_playback_stat(&PlaybackStatEvent {
                at: None,
                source: "emby_webhook".into(),
                session_id: session.session_id.clone(),
                user_id: session.user_id.clone(),
                item_id: session.item_id.clone(),
                media_key: if !emby_path.is_empty() {
                    emby_path_to_hexgate(&emby_cfg, &emby_path)
                } else {
                    session.item_name.clone()
                },
                client_ip: session.client_ip.clone(),
                ttl_seconds: None,
            })
            .await;
    }

    let monitor_enabled = state.config.read().emby_monitor.enabled;
    let threshold = effective_ip_threshold(&state, &session.user_id).await;
    match state
        .services
        .monitor
        .record_playback_all(session.clone(), threshold)
        .await
    {
        Ok(alerts) => {
            if progress_pct > 0.0 {
                let _ = sqlx::query(
                    "UPDATE emby_playback_sessions SET last_progress_percent = ? WHERE session_id = ? AND ended_at IS NULL",
                )
                .bind(progress_pct)
                .bind(&session.session_id)
                .execute(state.store.pool())
                .await;
            }
            // D1-P1-4: When `emby_monitor.enabled == false`, keep recording session/playback state
            // but skip emitting risk alerts and `notify_risk_alert` notifications.
            let alerts = if monitor_enabled { alerts } else { Vec::new() };
            let primary_alert = alerts.first().cloned();
            if monitor_enabled {
                for a in &alerts {
                    notify_risk_alert(&state, &session, a).await;
                }
            }
            state.emit_topic_event(
                "playback",
                json!({
                    "event": if event_name.is_empty() { "playback.start" } else { &event_name },
                    "session_id": session.session_id,
                    "user_id": session.user_id,
                }),
            );
            Json(json!({
                "recorded": true,
                "risk_alert": primary_alert,
                "risk_alerts": alerts,
                "event": event_name,
                "next_preheated": next_preheated,
                "segment_enqueued": segment_enqueued,
                "notified": notified,
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Emby Ops: Libraries, Fanart, Avatars, Posters & Shadow Library Sync
// =============================================================================

async fn list_emby_libraries(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    if let Some(host) = state.host_users() {
        let libs = match host.list_libraries().await {
            Ok(l) => l,
            Err(e) => {
                return api_err(StatusCode::BAD_GATEWAY, format!("获取 Lux 媒体库失败: {e}"));
            }
        };
        let items: Vec<Value> = libs
            .into_iter()
            .filter(|f| !f.id.trim().is_empty())
            .map(|f| {
                let first_path = f.root_paths.first().cloned().unwrap_or_default();
                json!({
                    "id": f.id,
                    "name": f.name,
                    "path": first_path,
                    "paths": f.root_paths,
                    "collection_type": f.collection_type,
                })
            })
            .collect();
        return Json(json!({ "items": &items, "data": &items })).into_response();
    }
    let emby_cfg = state.config.read().emby.clone();
    let Some(client) = state.shared_emby_client_for(&emby_cfg) else {
        return api_err(StatusCode::BAD_REQUEST, "Emby 未配置");
    };
    let folders = match client.get_media_folders().await {
        Ok(f) => f,
        Err(e) => {
            return api_err(
                StatusCode::BAD_GATEWAY,
                format!("获取 Emby 媒体库失败: {e}"),
            );
        }
    };
    let items: Vec<Value> = folders
        .into_iter()
        .filter(|f| !f.id.trim().is_empty())
        .map(|f| {
            json!({
                "id": f.id,
                "name": f.name,
                "path": f.path,
                "paths": f.paths,
                "collection_type": f.collection_type,
            })
        })
        .collect();
    Json(json!({ "items": &items, "data": &items })).into_response()
}

const MAX_PROXY_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_SHADOW_MULTI_EPISODE_SPAN: i64 = 50;
const SHADOW_SYNC_STATE_NAME: &str = "emby_shadow_episodes";

#[derive(Deserialize, Default)]
struct FanartQuery {
    #[serde(default)]
    path: String,
}

#[derive(Deserialize, Default)]
struct EmbyImageProxyQuery {
    #[serde(default)]
    tag: String,
}

/// Public local fanart/poster file proxy (no `AdminAuth` so `<img>` and notification cards never 401).
/// Strictly allowlists filenames, validates canonical containment inside configured STRM dirs,
/// and enforces a 10 MiB max size limit.
async fn serve_emby_fanart(
    State(state): State<AppState>,
    Query(q): Query<FanartQuery>,
) -> Response {
    let raw = q.path.trim();
    if raw.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "path is required");
    }
    let path = PathBuf::from(raw);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(
        file_name.as_str(),
        "fanart.jpg" | "fanart.png" | "poster.jpg" | "poster.png" | "backdrop.jpg"
    ) {
        return api_err(
            StatusCode::FORBIDDEN,
            "only fanart/poster image files are allowed",
        );
    }
    let canonical = match path.canonicalize() {
        Ok(p) if p.is_file() => p,
        _ => return api_err(StatusCode::NOT_FOUND, "fanart not found"),
    };
    if !is_path_within_strm_dirs(&state, &canonical) {
        return api_err(
            StatusCode::FORBIDDEN,
            "path outside STRM output directories",
        );
    }
    if let Ok(meta) = tokio::fs::metadata(&canonical).await
        && meta.len() > MAX_PROXY_IMAGE_BYTES as u64
    {
        return api_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "fanart image exceeds 10 MiB limit",
        );
    }
    match tokio::fs::read(&canonical).await {
        Ok(bytes) => {
            if bytes.len() > MAX_PROXY_IMAGE_BYTES {
                return api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "fanart image exceeds 10 MiB limit",
                );
            }
            let ct = if file_name.ends_with(".png") {
                "image/png"
            } else {
                "image/jpeg"
            };
            (
                StatusCode::OK,
                [
                    (CONTENT_TYPE, HeaderValue::from_static(ct)),
                    (
                        CACHE_CONTROL,
                        HeaderValue::from_static("public, max-age=86400"),
                    ),
                    (
                        HeaderName::from_static("x-content-type-options"),
                        HeaderValue::from_static("nosniff"),
                    ),
                ],
                bytes,
            )
                .into_response()
        }
        Err(_) => api_err(StatusCode::NOT_FOUND, "fanart not found"),
    }
}

async fn fetch_emby_image_same_host(
    http: &reqwest::Client,
    initial_url: &str,
    allowed_host: Option<&str>,
    token: &str,
) -> std::result::Result<reqwest::Response, reqwest::Error> {
    let mut current = Url::parse(initial_url);
    let mut current_str = initial_url.to_owned();
    for hop in 0..=3usize {
        let resp = http
            .get(&current_str)
            .header("X-Emby-Token", token)
            .timeout(Duration::from_secs(12))
            .send()
            .await?;
        if resp.status().is_redirection()
            && hop < 3
            && let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
        {
            let next_url = match current {
                Ok(ref base) => base.join(loc.trim()).ok(),
                Err(_) => Url::parse(loc.trim()).ok(),
            };
            if let Some(next) = next_url {
                let next_host = next.host_str().map(|h| h.to_ascii_lowercase());
                if allowed_host.is_some() && next_host.as_deref() == allowed_host {
                    current_str = next.to_string();
                    current = Ok(next);
                    continue;
                }
            }
        }
        return Ok(resp);
    }
    http.get(&current_str)
        .header("X-Emby-Token", token)
        .timeout(Duration::from_secs(12))
        .send()
        .await
}

async fn proxy_emby_image(
    state: &AppState,
    primary_url: &str,
    fallback_emby_url: Option<&str>,
    cache_control: &'static str,
) -> Response {
    let (base, api_key) = {
        let cfg = state.config.read();
        (cfg.emby.url.clone(), cfg.emby.api_key.clone())
    };
    if base.trim().is_empty() || api_key.trim().is_empty() || primary_url.trim().is_empty() {
        return api_err(StatusCode::NOT_FOUND, "Emby not configured");
    }
    let allowed_host = Url::parse(base.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
    let token = api_key.trim();

    let mut resp = match fetch_emby_image_same_host(
        &state.proxy_http,
        primary_url,
        allowed_host.as_deref(),
        token,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    };
    if resp.status() == reqwest::StatusCode::NOT_FOUND
        && let Some(fb_url) = fallback_emby_url
        && let Ok(fb_resp) =
            fetch_emby_image_same_host(&state.proxy_http, fb_url, allowed_host.as_deref(), token)
                .await
    {
        resp = fb_resp;
    }

    if !resp.status().is_success() {
        return api_err(
            StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::NOT_FOUND),
            "emby image not found",
        );
    }

    let raw_ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let ct_mime = raw_ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !ct_mime.starts_with("image/") {
        return api_err(
            StatusCode::BAD_GATEWAY,
            "upstream response Content-Type is not an image",
        );
    }

    if resp
        .content_length()
        .is_some_and(|len| len > MAX_PROXY_IMAGE_BYTES as u64)
    {
        return api_err(
            StatusCode::BAD_GATEWAY,
            "upstream image exceeds 10 MiB limit",
        );
    }

    let mut buf = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > MAX_PROXY_IMAGE_BYTES {
                    return api_err(
                        StatusCode::BAD_GATEWAY,
                        "upstream image exceeds 10 MiB limit",
                    );
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        }
    }

    let ct_val =
        HeaderValue::from_str(&raw_ct).unwrap_or_else(|_| HeaderValue::from_static("image/jpeg"));
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, ct_val),
            (CACHE_CONTROL, HeaderValue::from_static(cache_control)),
            (
                HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            ),
        ],
        buf,
    )
        .into_response()
}

fn append_image_query_params(base_url: String, max_width: u32, quality: u32) -> String {
    let sep = if base_url.contains('?') { '&' } else { '?' };
    format!("{base_url}{sep}maxWidth={max_width}&quality={quality}")
}

/// Public Emby user avatar proxy (no `AdminAuth`, forwards `?tag=`, authenticates upstream via
/// `X-Emby-Token` header only, validates `image/*` Content-Type & 10 MiB max body limit).
async fn proxy_emby_user_avatar(
    State(state): State<AppState>,
    AxumPath(user_id): AxumPath<String>,
    Query(q): Query<EmbyImageProxyQuery>,
) -> Response {
    let uid = user_id.trim();
    if uid.is_empty() {
        return api_err(StatusCode::NOT_FOUND, "user_id is required");
    }
    if let Some(host) = state.host_users() {
        return match host.get_user_avatar(uid).await {
            Ok(Some(img)) if img.bytes.len() <= MAX_PROXY_IMAGE_BYTES => {
                let ct = HeaderValue::from_str(&img.content_type)
                    .unwrap_or_else(|_| HeaderValue::from_static("image/jpeg"));
                (
                    StatusCode::OK,
                    [
                        (CONTENT_TYPE, ct),
                        (
                            CACHE_CONTROL,
                            HeaderValue::from_static("public, max-age=300"),
                        ),
                        (
                            HeaderName::from_static("x-content-type-options"),
                            HeaderValue::from_static("nosniff"),
                        ),
                    ],
                    Bytes::from(img.bytes),
                )
                    .into_response()
            }
            Ok(_) => api_err(StatusCode::NOT_FOUND, "user avatar not found"),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, format!("avatar error: {e}")),
        };
    }
    let emby_cfg = state.config.read().emby.clone();
    let Some(client) = state.shared_emby_client_for(&emby_cfg) else {
        return api_err(StatusCode::NOT_FOUND, "Emby not configured");
    };
    let tag_opt = (!q.tag.trim().is_empty()).then_some(q.tag.trim());
    let primary = append_image_query_params(client.user_primary_image_url(uid, tag_opt), 160, 90);
    let fallback = (!client.base_url().to_ascii_lowercase().ends_with("/emby")).then(|| {
        let mut fb = format!(
            "{}/emby/Users/{}/Images/Primary",
            client.base_url(),
            urlencoding::encode(uid)
        );
        if let Some(tag) = tag_opt {
            fb.push_str("?tag=");
            fb.push_str(&urlencoding::encode(tag));
        }
        append_image_query_params(fb, 160, 90)
    });
    proxy_emby_image(&state, &primary, fallback.as_deref(), "public, max-age=300").await
}

/// Public Emby item poster proxy (no `AdminAuth`, forwards `?tag=`, authenticates upstream via
/// `X-Emby-Token` header only, validates `image/*` Content-Type & 10 MiB max body limit).
async fn proxy_emby_item_poster(
    State(state): State<AppState>,
    AxumPath(item_id): AxumPath<String>,
    Query(q): Query<EmbyImageProxyQuery>,
) -> Response {
    let iid = item_id.trim();
    if iid.is_empty() {
        return api_err(StatusCode::NOT_FOUND, "item_id is required");
    }
    if let Some(host) = state.host_users() {
        return match host.get_item_poster(iid).await {
            Ok(Some(img)) if img.bytes.len() <= MAX_PROXY_IMAGE_BYTES => {
                let ct = HeaderValue::from_str(&img.content_type)
                    .unwrap_or_else(|_| HeaderValue::from_static("image/jpeg"));
                (
                    StatusCode::OK,
                    [
                        (CONTENT_TYPE, ct),
                        (
                            CACHE_CONTROL,
                            HeaderValue::from_static("public, max-age=600"),
                        ),
                        (
                            HeaderName::from_static("x-content-type-options"),
                            HeaderValue::from_static("nosniff"),
                        ),
                    ],
                    Bytes::from(img.bytes),
                )
                    .into_response()
            }
            Ok(_) => api_err(StatusCode::NOT_FOUND, "item poster not found"),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, format!("poster error: {e}")),
        };
    }
    let emby_cfg = state.config.read().emby.clone();
    let Some(client) = state.shared_emby_client_for(&emby_cfg) else {
        return api_err(StatusCode::NOT_FOUND, "Emby not configured");
    };
    let tag_opt = (!q.tag.trim().is_empty()).then_some(q.tag.trim());
    let primary = append_image_query_params(client.primary_image_url(iid, tag_opt), 400, 90);
    let fallback = (!client.base_url().to_ascii_lowercase().ends_with("/emby")).then(|| {
        let mut fb = format!(
            "{}/emby/Items/{}/Images/Primary",
            client.base_url(),
            urlencoding::encode(iid)
        );
        if let Some(tag) = tag_opt {
            fb.push_str("?tag=");
            fb.push_str(&urlencoding::encode(tag));
        }
        append_image_query_params(fb, 400, 90)
    });
    proxy_emby_image(&state, &primary, fallback.as_deref(), "public, max-age=600").await
}

#[derive(Deserialize, Default)]
struct ShadowSyncReq {
    #[serde(default)]
    full: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub(crate) struct ShadowSyncParityResult {
    pub(crate) total: usize,
    pub(crate) saved: usize,
    pub(crate) stale: u64,
    pub(crate) full: bool,
    pub(crate) skipped_no_tmdb: usize,
    pub(crate) series_count: usize,
    pub(crate) episodes_upserted: usize,
    pub(crate) movies_upserted: usize,
    pub(crate) path_cache_updated: usize,
    pub(crate) synced_at: String,
}

#[derive(Debug, Clone)]
struct RawShadowEpisodeItem {
    id: String,
    series_id: String,
    series_name: String,
    season_number: i64,
    index_number: i64,
    index_number_end: i64,
    path: String,
    media_source_paths: Vec<String>,
    date_created: Option<String>,
    date_last_saved: Option<String>,
}

#[derive(Debug, Clone)]
struct RawShadowMovieItem {
    id: String,
    name: String,
    path: String,
    media_source_paths: Vec<String>,
    provider_ids: HashMap<String, String>,
    date_created: Option<String>,
    date_last_saved: Option<String>,
}

fn normalize_emby_iso_opt(raw: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    hexgate_db::parse_compat_timestamp(trimmed)
        .map(|dt| dt.to_rfc3339())
        .or_else(|| Some(trimmed.to_owned()))
}

fn extract_media_source_paths(item: &Value) -> Vec<String> {
    item.get("MediaSources")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|ms| ms.get("Path").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parsed_target_to_path_cache_value(parsed: &ParsedStrmTarget) -> Option<String> {
    let storage = if parsed.storage.trim().is_empty() {
        "115"
    } else {
        parsed.storage.trim()
    };
    if let Some(ref pc) = parsed.pick_code
        && !pc.trim().is_empty()
    {
        return Some(format!("pc:{storage}:{}", pc.trim()));
    }
    if let Some(ref cp) = parsed.cloud_path
        && !cp.trim().is_empty()
    {
        return Some(format!("path:{storage}:{}", normalize_cloud_path(cp)));
    }
    None
}

async fn resolve_shadow_item_path_cache_value(
    state: &AppState,
    emby_cfg: &EmbyConfig,
    item_path: &str,
    media_source_paths: &[String],
) -> Option<String> {
    for candidate in media_source_paths
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(item_path))
    {
        let raw = candidate.trim();
        if raw.is_empty() {
            continue;
        }
        // Direct cloud/302 URL or prefixed cache string (`pc:`, `path:`, `pickcode:`)
        if (raw.starts_with("http://")
            || raw.starts_with("https://")
            || raw.starts_with("/strm/api/302")
            || raw.starts_with("/d/")
            || raw.starts_with("pc:")
            || raw.starts_with("path:")
            || raw.starts_with("pickcode:"))
            && let Some(parsed) = parse_cached_emby_source(raw)
            && let Some(val) = parsed_target_to_path_cache_value(&parsed)
        {
            return Some(val);
        }
        // Local `.strm` file inside configured STRM dirs: read target URL and convert to `pc:`/`path:`
        let hexgate_path = emby_path_to_hexgate(emby_cfg, raw);
        let path_buf = PathBuf::from(&hexgate_path);
        let is_strm = path_buf
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"));
        if is_strm
            && is_path_within_strm_dirs(state, &path_buf)
            && path_buf.is_file()
            && let Ok(content) = tokio::fs::read_to_string(&path_buf).await
            && let Some(parsed) = parse_strm_cloud_target(&content)
            && let Some(val) = parsed_target_to_path_cache_value(&parsed)
        {
            return Some(val);
        }
    }
    None
}

fn parse_shadow_episode_value(it: &Value) -> Option<RawShadowEpisodeItem> {
    let id = it
        .get("Id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let index_number = it.get("IndexNumber").and_then(Value::as_i64).unwrap_or(0);
    if id.is_empty() || index_number <= 0 {
        return None;
    }
    // Single-season TV shows where Emby/Jellyfin omits `ParentIndexNumber` (None/null) default to
    // season 1; explicit `<= 0` (Specials) is skipped.
    let season_number = match it.get("ParentIndexNumber") {
        None | Some(Value::Null) => 1,
        Some(v) => match v.as_i64() {
            Some(s) if s > 0 => s,
            Some(_) => return None,
            None => 1,
        },
    };
    Some(RawShadowEpisodeItem {
        id,
        series_id: it
            .get("SeriesId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
        series_name: it
            .get("SeriesName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
        season_number,
        index_number,
        index_number_end: it
            .get("IndexNumberEnd")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        path: it
            .get("Path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
        media_source_paths: extract_media_source_paths(it),
        date_created: normalize_emby_iso_opt(it.get("DateCreated").and_then(Value::as_str)),
        date_last_saved: normalize_emby_iso_opt(it.get("DateLastSaved").and_then(Value::as_str)),
    })
}

/// Fetch Emby/Jellyfin TV episodes using `EmbyHttpClient::get_items_paged` (60s `long_http`,
/// Jellyfin-safe prefix fallback, `X-Emby-Token` header auth, Go-parity single-season handling).
async fn fetch_emby_shadow_episodes_paged(
    client: &EmbyHttpClient,
    parent_id: Option<&str>,
    min_date_last_saved: Option<&str>,
) -> Result<Vec<RawShadowEpisodeItem>, String> {
    let mut out = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut start_index = 0usize;
    let limit = 500usize;
    const FIELDS: &str = "ProviderIds,Path,DateCreated,DateLastSaved,MediaSources";

    loop {
        let (items, total) = client
            .get_items_paged(
                "Episode",
                parent_id,
                FIELDS,
                start_index,
                limit,
                min_date_last_saved,
            )
            .await
            .map_err(|e| format!("拉取 Emby 分集失败: {e}"))?;
        let batch_len = items.len();
        for it in &items {
            if let Some(ep) = parse_shadow_episode_value(it)
                && seen_ids.insert(ep.id.clone())
            {
                out.push(ep);
            }
        }
        start_index += batch_len;
        if batch_len < limit || (total > 0 && start_index >= total) {
            break;
        }
    }
    Ok(out)
}

/// Fetch Emby/Jellyfin movies using `EmbyHttpClient::get_items_paged` (60s `long_http`,
/// Jellyfin-safe prefix fallback) so subscription movie dedupe & `seven_days_added` stay complete.
async fn fetch_emby_shadow_movies_paged(
    client: &EmbyHttpClient,
    min_date_last_saved: Option<&str>,
) -> Result<Vec<RawShadowMovieItem>, String> {
    let mut out = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut start_index = 0usize;
    let limit = 500usize;
    const FIELDS: &str = "ProviderIds,Path,DateCreated,DateLastSaved,MediaSources";

    loop {
        let (items, total) = client
            .get_items_paged(
                "Movie",
                None,
                FIELDS,
                start_index,
                limit,
                min_date_last_saved,
            )
            .await
            .map_err(|e| format!("拉取 Emby 电影失败: {e}"))?;
        let batch_len = items.len();
        for it in &items {
            let id = it
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if id.is_empty() || !seen_ids.insert(id.clone()) {
                continue;
            }
            out.push(RawShadowMovieItem {
                id,
                name: it
                    .get("Name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                path: it
                    .get("Path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                media_source_paths: extract_media_source_paths(it),
                provider_ids: extract_provider_ids(it),
                date_created: normalize_emby_iso_opt(it.get("DateCreated").and_then(Value::as_str)),
                date_last_saved: normalize_emby_iso_opt(
                    it.get("DateLastSaved").and_then(Value::as_str),
                ),
            });
        }
        start_index += batch_len;
        if batch_len < limit || (total > 0 && start_index >= total) {
            break;
        }
    }
    Ok(out)
}

/// Resolve the parent Series TMDB ID for an Episode webhook without ever falling back to the
/// episode's own `ProviderIds.Tmdb`.
async fn resolve_parent_series_tmdb_id(
    state: &AppState,
    emby_cfg: &EmbyConfig,
    series_id: &str,
) -> i64 {
    let sid = series_id.trim();
    if sid.is_empty() {
        return 0;
    }
    if let Ok(Some(tmdb_id)) = sqlx::query_scalar::<_, i64>(
        "SELECT tmdb_id FROM emby_shadow_episodes WHERE series_id = ? AND tmdb_id > 0 LIMIT 1",
    )
    .bind(sid)
    .fetch_optional(state.store.pool())
    .await
        && tmdb_id > 0
    {
        return tmdb_id;
    }
    if !emby_cfg.url.trim().is_empty()
        && !emby_cfg.api_key.trim().is_empty()
        && let Some(client) = state.shared_emby_client_for(emby_cfg)
        && let Ok(fetched) = client.fetch_items_provider_ids(&[sid.to_owned()]).await
        && let Some(pids) = fetched.get(sid)
    {
        return parse_i64_safe(&provider_id_ignore_case(pids, "Tmdb"));
    }
    0
}

pub(crate) async fn sync_emby_shadow_episodes_parity(
    state: &AppState,
    full: bool,
) -> std::result::Result<ShadowSyncParityResult, String> {
    let Some(_guard) = ShadowSyncGuard::try_acquire() else {
        return Err("Emby 影子库正在同步中，请稍后再试".into());
    };
    sync_emby_shadow_episodes_parity_locked(state, full).await
}

async fn sync_emby_shadow_episodes_parity_locked(
    state: &AppState,
    full: bool,
) -> std::result::Result<ShadowSyncParityResult, String> {
    let emby_cfg = state.config.read().emby.clone();
    let Some(client) = state.shared_emby_client_for(&emby_cfg) else {
        return Err("Emby 未配置".into());
    };
    let sync_started = Utc::now();
    let sync_started_iso = sync_started.to_rfc3339();

    let mut effective_full = full;
    let mut min_date_saved: Option<String> = None;
    if !effective_full {
        let existing_count = state.store.count_emby_shadow_episodes().await.unwrap_or(0);
        let last_synced = state
            .store
            .get_emby_shadow_sync_state(SHADOW_SYNC_STATE_NAME)
            .await
            .ok()
            .flatten()
            .and_then(|s| s.last_synced)
            .filter(|s| !s.trim().is_empty());
        if existing_count == 0 || last_synced.is_none() {
            effective_full = true;
        } else if let Some(ref ts) = last_synced {
            let lookback = hexgate_db::parse_compat_timestamp(ts)
                .map(|dt| (dt - ChronoDuration::hours(24)).to_rfc3339())
                .unwrap_or_else(|| ts.clone());
            min_date_saved = Some(lookback);
        }
    }

    let mut series_tmdb: HashMap<String, (i64, String)> = HashMap::new();
    let series_count: usize;
    let mut episodes: Vec<RawShadowEpisodeItem>;

    if effective_full {
        let series_list = client
            .list_series(None)
            .await
            .map_err(|e| format!("拉取 Emby 剧集列表失败: {e}"))?;
        series_count = series_list.len();
        for s in &series_list {
            let tmdb = parse_i64_safe(&provider_id_ignore_case(&s.provider_ids, "Tmdb"));
            if !s.id.trim().is_empty() {
                series_tmdb.insert(s.id.trim().to_owned(), (tmdb, s.name.clone()));
            }
        }
        episodes = fetch_emby_shadow_episodes_paged(&client, None, None).await?;
    } else {
        episodes =
            fetch_emby_shadow_episodes_paged(&client, None, min_date_saved.as_deref()).await?;
        let updated_series = client
            .list_series(min_date_saved.as_deref())
            .await
            .map_err(|e| format!("拉取 Emby 近期变更剧集失败: {e}"))?;
        series_count = updated_series.len();
        let mut seen_ep_ids: HashSet<String> = episodes.iter().map(|e| e.id.clone()).collect();
        for s in &updated_series {
            let sid = s.id.trim();
            if sid.is_empty() {
                continue;
            }
            let tmdb = parse_i64_safe(&provider_id_ignore_case(&s.provider_ids, "Tmdb"));
            series_tmdb.insert(sid.to_owned(), (tmdb, s.name.clone()));
            if tmdb > 0 {
                let series_eps = fetch_emby_shadow_episodes_paged(&client, Some(sid), None).await?;
                for ep in series_eps {
                    if seen_ep_ids.insert(ep.id.clone()) {
                        episodes.push(ep);
                    }
                }
            }
        }
    }

    // Also fetch Movies (full or incremental) via Jellyfin-safe `get_items_paged`
    let movies = fetch_emby_shadow_movies_paged(&client, min_date_saved.as_deref()).await?;

    // Batch-resolve TMDB IDs for any series_id missing from the Series map
    let mut missing_series_ids: Vec<String> = Vec::new();
    let mut missing_seen: HashSet<String> = HashSet::new();
    for ep in &episodes {
        let sid = ep.series_id.trim();
        if !sid.is_empty() && !series_tmdb.contains_key(sid) && missing_seen.insert(sid.to_owned())
        {
            missing_series_ids.push(sid.to_owned());
        }
    }
    if !missing_series_ids.is_empty() {
        let fetched = client
            .fetch_items_provider_ids(&missing_series_ids)
            .await
            .map_err(|e| format!("批量查询剧集 TMDB ID 失败: {e}"))?;
        for sid in missing_series_ids {
            let tmdb = fetched
                .get(&sid)
                .map(|pids| parse_i64_safe(&provider_id_ignore_case(pids, "Tmdb")))
                .unwrap_or(0);
            series_tmdb.insert(sid, (tmdb, String::new()));
        }
    }

    let mut total_scanned = 0usize;
    let mut skipped_no_tmdb = 0usize;
    let mut path_cache_updated = 0usize;
    let mut deduped_map: HashMap<(i64, i64, i64), usize> = HashMap::new();
    let mut batch: Vec<EmbyShadowEpisodeRow> = Vec::with_capacity(episodes.len() + movies.len());

    // Process TV Episodes
    for ep in episodes {
        if let Some(cache_val) =
            resolve_shadow_item_path_cache_value(state, &emby_cfg, &ep.path, &ep.media_source_paths)
                .await
        {
            let scoped_key = crate::emby_proxy::scoped_emby_item_key(&emby_cfg.url, &ep.id);
            if state
                .store
                .upsert_emby_path_cache(&scoped_key, &cache_val)
                .await
                .is_ok()
            {
                path_cache_updated += 1;
            }
        }

        let ep_start = ep.index_number;
        let ep_end = ep
            .index_number_end
            .max(ep_start)
            .min(ep_start + MAX_SHADOW_MULTI_EPISODE_SPAN - 1);
        let span = (ep_end - ep_start + 1) as usize;
        total_scanned += span;

        let (series_tmdb_id, fallback_series_name) = series_tmdb
            .get(ep.series_id.trim())
            .cloned()
            .unwrap_or((0, String::new()));
        if series_tmdb_id <= 0 {
            skipped_no_tmdb += span;
            continue;
        }
        let tmdb_id = series_tmdb_id;
        let series_name = if !ep.series_name.trim().is_empty() {
            ep.series_name.clone()
        } else {
            fallback_series_name
        };

        for ep_num in ep_start..=ep_end {
            let row = EmbyShadowEpisodeRow {
                id: 0,
                item_id: ep.id.clone(),
                series_id: ep.series_id.clone(),
                series_name: series_name.clone(),
                tmdb_id,
                season_number: ep.season_number,
                episode_number: ep_num,
                path: ep.path.clone(),
                emby_date_created: ep.date_created.clone(),
                emby_date_last_saved: ep.date_last_saved.clone(),
                seen_at: sync_started_iso.clone(),
                created_at: sync_started_iso.clone(),
                updated_at: sync_started_iso.clone(),
            };
            let key = (tmdb_id, ep.season_number, ep_num);
            if let Some(&idx) = deduped_map.get(&key) {
                batch[idx] = row;
            } else {
                deduped_map.insert(key, batch.len());
                batch.push(row);
            }
        }
    }

    // Process Movies (season_number = 0, episode_number = 0 for StoreEmbyShadowLookup movie dedupe)
    let mut movies_synced = 0usize;
    let mut seen_movie_imdbs: HashSet<String> = HashSet::new();
    for mv in movies {
        if let Some(cache_val) =
            resolve_shadow_item_path_cache_value(state, &emby_cfg, &mv.path, &mv.media_source_paths)
                .await
        {
            let scoped_key = crate::emby_proxy::scoped_emby_item_key(&emby_cfg.url, &mv.id);
            if state
                .store
                .upsert_emby_path_cache(&scoped_key, &cache_val)
                .await
                .is_ok()
            {
                path_cache_updated += 1;
            }
        }

        total_scanned += 1;
        let movie_tmdb = parse_i64_safe(&provider_id_ignore_case(&mv.provider_ids, "Tmdb"));
        let movie_imdb = normalize_imdb_id(&provider_id_ignore_case(&mv.provider_ids, "Imdb"));
        if movie_tmdb <= 0 && movie_imdb.is_empty() {
            skipped_no_tmdb += 1;
            continue;
        }
        movies_synced += 1;
        if !movie_imdb.is_empty() {
            seen_movie_imdbs.insert(movie_imdb.clone());
            let payload = json!({
                "item_id": mv.id,
                "tmdb_id": movie_tmdb,
                "path": mv.path,
            })
            .to_string();
            let _ = state
                .store
                .put_user_preference(EMBY_SHADOW_MOVIE_IMDB_USER_KEY, &movie_imdb, &payload)
                .await;
        }
        if movie_tmdb > 0 {
            let row = EmbyShadowEpisodeRow {
                id: 0,
                item_id: mv.id.clone(),
                series_id: movie_imdb,
                series_name: mv.name.clone(),
                tmdb_id: movie_tmdb,
                season_number: 0,
                episode_number: 0,
                path: mv.path.clone(),
                emby_date_created: mv.date_created.clone(),
                emby_date_last_saved: mv.date_last_saved.clone(),
                seen_at: sync_started_iso.clone(),
                created_at: sync_started_iso.clone(),
                updated_at: sync_started_iso.clone(),
            };
            let key = (movie_tmdb, 0, 0);
            if let Some(&idx) = deduped_map.get(&key) {
                batch[idx] = row;
            } else {
                deduped_map.insert(key, batch.len());
                batch.push(row);
            }
        }
    }

    let existing_keys: HashSet<(i64, i64, i64)> = sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT tmdb_id, season_number, episode_number FROM emby_shadow_episodes",
    )
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let new_saved = batch
        .iter()
        .filter(|r| !existing_keys.contains(&(r.tmdb_id, r.season_number, r.episode_number)))
        .count();

    let total_upserted = state
        .store
        .upsert_emby_shadow_episodes_batch(&batch)
        .await
        .map_err(|e| e.to_string())?;

    let stale = if effective_full {
        let stale_ep = state
            .store
            .delete_stale_emby_shadow_episodes(&sync_started_iso)
            .await
            .map_err(|e| e.to_string())?;
        // D1-P2-1: Prune stale movie IMDb shadow markers in `user_preferences` on full sync.
        if let Ok(existing_imdbs) = sqlx::query_as::<_, (String,)>(
            "SELECT pref_key FROM user_preferences WHERE user_key = ?",
        )
        .bind(EMBY_SHADOW_MOVIE_IMDB_USER_KEY)
        .fetch_all(state.store.pool())
        .await
        {
            for (imdb_key,) in existing_imdbs {
                if !seen_movie_imdbs.contains(&imdb_key) {
                    let _ = sqlx::query(
                        "DELETE FROM user_preferences WHERE user_key = ? AND pref_key = ?",
                    )
                    .bind(EMBY_SHADOW_MOVIE_IMDB_USER_KEY)
                    .bind(&imdb_key)
                    .execute(state.store.pool())
                    .await;
                }
            }
        }
        stale_ep
    } else {
        0
    };
    state
        .store
        .set_emby_shadow_sync_state(SHADOW_SYNC_STATE_NAME, &sync_started_iso)
        .await
        .map_err(|e| e.to_string())?;

    if total_upserted > 0 || movies_synced > 0 || new_saved > 0 || stale > 0 {
        reconcile_active_subscriptions_with_shadow(state.clone()).await;
    }

    Ok(ShadowSyncParityResult {
        total: total_scanned,
        saved: new_saved,
        stale,
        full: effective_full,
        skipped_no_tmdb,
        series_count,
        episodes_upserted: total_upserted,
        movies_upserted: movies_synced,
        path_cache_updated,
        synced_at: sync_started_iso,
    })
}

// =============================================================================
// Emby Stats (`seven_days_added` via `emby_date_created`) & Real `watch_calendar`
// =============================================================================

#[derive(Default)]
struct CachedRemoteEmbyStats {
    key: String,
    available: bool,
    movies: i64,
    series: i64,
    users: i64,
    expires_at: Option<Instant>,
}

static REMOTE_EMBY_STATS_CACHE: OnceLock<Mutex<CachedRemoteEmbyStats>> = OnceLock::new();
const REMOTE_EMBY_STATS_TTL: Duration = Duration::from_secs(45);
const REMOTE_EMBY_STATS_FAIL_TTL: Duration = Duration::from_secs(30);

/// Count shadow library items added within the past 7 days strictly using `emby_date_created`
/// (falling back to `created_at` ONLY when `emby_date_created` is NULL or empty).
pub(crate) async fn compute_seven_days_added(state: &AppState) -> i64 {
    if let Some(catalog) = state.host_catalog()
        && let Ok(stats) = catalog.library_stats().await
    {
        return stats.added_last_7_days;
    }
    let cutoff = Utc::now() - ChronoDuration::days(7);
    let rows: Vec<(Option<String>, String)> =
        sqlx::query_as("SELECT emby_date_created, created_at FROM emby_shadow_episodes")
            .fetch_all(state.store.pool())
            .await
            .unwrap_or_default();

    let mut count = 0i64;
    for (emby_created, created_at) in rows {
        let effective = emby_created
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| created_at.trim());
        if let Some(dt) = hexgate_db::parse_compat_timestamp(effective)
            && dt >= cutoff
        {
            count += 1;
        }
    }
    count
}

async fn fetch_remote_emby_stats_jellyfin_safe(
    state: &AppState,
    emby_cfg: &EmbyConfig,
    force_refresh: bool,
) -> (bool, i64, i64, i64) {
    let Some(client) = state.shared_emby_client_for(emby_cfg) else {
        return (false, 0, 0, 0);
    };
    let cache_key = format!("{}\0{}", emby_cfg.url.trim(), emby_cfg.api_key.trim());
    let cache =
        REMOTE_EMBY_STATS_CACHE.get_or_init(|| Mutex::new(CachedRemoteEmbyStats::default()));
    if !force_refresh {
        let guard = cache.lock();
        if guard.key == cache_key && guard.expires_at.is_some_and(|exp| Instant::now() < exp) {
            return (guard.available, guard.movies, guard.series, guard.users);
        }
    }

    let base = emby_cfg.url.trim().trim_end_matches('/');
    let token = emby_cfg.api_key.trim();
    let http = emby_http_client();
    let counts_fut = async {
        let primary = join_emby_endpoint(base, "/Items/Counts");
        let mut resp = http
            .get(&primary)
            .header("X-Emby-Token", token)
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .ok()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND
            && !base.to_ascii_lowercase().ends_with("/emby")
        {
            let fb = format!("{base}/emby/Items/Counts");
            resp = http
                .get(&fb)
                .header("X-Emby-Token", token)
                .timeout(Duration::from_secs(6))
                .send()
                .await
                .ok()?;
        }
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<Value>().await.ok()
    };

    let (counts_opt, users_res) = tokio::join!(counts_fut, client.list_users());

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
    if let Ok(list) = users_res {
        users = list.len() as i64;
        available = true;
        users_ok = true;
    }

    let ttl = if counts_ok && users_ok {
        REMOTE_EMBY_STATS_TTL
    } else {
        REMOTE_EMBY_STATS_FAIL_TTL
    };
    *cache.lock() = CachedRemoteEmbyStats {
        key: cache_key,
        available,
        movies,
        series,
        users,
        expires_at: Some(Instant::now() + ttl),
    };
    (available, movies, series, users)
}

fn format_unix_rfc3339(ts: i64) -> String {
    chrono::DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default()
}

/// Queries playback sessions preferring the embedded host's canonical playback store (Lux
/// `playback_sessions`) and transparently falling back to Hexgate's local
/// `emby_playback_sessions` table in standalone mode or when the bridge returns `None`.
async fn query_playback_sessions_preferring_host(
    state: &AppState,
    q: &EmbyPlaybackSessionQuery,
) -> hexgate_core::Result<(Vec<hexgate_db::EmbyPlaybackSessionRow>, i64)> {
    if let Some(host_users) = state.host_users() {
        let page = q.page.unwrap_or(1).max(1);
        let page_size = q.page_size.unwrap_or(50).clamp(1, 500);
        let host_q = hexgate_core::HostPlaybackSessionQuery {
            user: q.user.clone(),
            media: q.media.clone(),
            client: q.client.clone(),
            ip: q.ip.clone(),
            from_unix: q
                .from
                .as_deref()
                .and_then(hexgate_db::parse_compat_timestamp)
                .map(|dt| dt.timestamp()),
            to_unix: q
                .to
                .as_deref()
                .and_then(hexgate_db::parse_compat_timestamp)
                .map(|dt| dt.timestamp()),
            active_only: q.active_only,
            page,
            page_size,
        };
        if let Some((records, total)) = host_users.query_playback_sessions(&host_q).await? {
            let offset = (page - 1).saturating_mul(page_size);
            let rows = records
                .into_iter()
                .enumerate()
                .map(|(idx, rec)| {
                    let started_at = format_unix_rfc3339(rec.started_at_unix);
                    let ended_at = rec.ended_at_unix.map(format_unix_rfc3339);
                    let updated_at = format_unix_rfc3339(rec.updated_at_unix);
                    hexgate_db::EmbyPlaybackSessionRow {
                        id: offset.saturating_add(idx as i64).saturating_add(1),
                        session_id: rec.session_id,
                        emby_user_id: rec.user_id,
                        emby_user_name: rec.user_name,
                        item_id: rec.item_id,
                        media: rec.media,
                        source: rec.source,
                        driver: rec.driver,
                        ip: rec.ip,
                        network: String::new(),
                        location: String::new(),
                        client: rec.client,
                        device: rec.device,
                        started_at: started_at.clone(),
                        ended_at,
                        duration_seconds: rec.duration_seconds,
                        last_progress_percent: rec.progress_percent,
                        created_at: started_at,
                        updated_at,
                    }
                })
                .collect();
            return Ok((rows, total));
        }
    }
    state.store.query_playback_sessions(q).await
}

/// Build real `watch_calendar` events from host playback sessions (or `emby_playback_sessions`
/// in standalone mode) (Audit 6.12).
pub(crate) async fn build_watch_calendar_data(
    state: &AppState,
    days: i64,
    from_override: Option<String>,
    to_override: Option<String>,
    user_filter: Option<String>,
    limit: i64,
) -> (Vec<Value>, i64) {
    let from = from_override.or_else(|| {
        let clamped_days = days.clamp(1, 365);
        Some((Utc::now() - ChronoDuration::days(clamped_days)).to_rfc3339())
    });
    let q = EmbyPlaybackSessionQuery {
        user: user_filter,
        from,
        to: to_override,
        active_only: false,
        page: Some(1),
        page_size: Some(limit.clamp(1, 500)),
        ..Default::default()
    };
    match query_playback_sessions_preferring_host(state, &q).await {
        Ok((rows, total)) => {
            let events: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    let date = hexgate_db::parse_compat_timestamp(&r.started_at)
                        .map(|dt| dt.format("%Y-%m-%d").to_string())
                        .unwrap_or_else(|| r.started_at.chars().take(10).collect());
                    let poster_url = if !r.item_id.trim().is_empty() {
                        format!("/api/emby/poster/{}", urlencoding::encode(r.item_id.trim()))
                    } else {
                        String::new()
                    };
                    json!({
                        "id": r.id,
                        "session_id": r.session_id,
                        "date": date,
                        "started_at": r.started_at,
                        "ended_at": r.ended_at,
                        "duration_seconds": r.duration_seconds,
                        "progress_percent": r.last_progress_percent,
                        "user_id": r.emby_user_id,
                        "user_name": r.emby_user_name,
                        "item_id": r.item_id,
                        "title": r.media,
                        "media": r.media,
                        "client": r.client,
                        "device": r.device,
                        "ip": r.ip,
                        "poster_url": poster_url,
                    })
                })
                .collect();
            (events, total)
        }
        Err(_) => (Vec::new(), 0),
    }
}

#[derive(Deserialize, Default)]
struct EmbyStatsQuery {
    #[serde(default)]
    refresh: Option<String>,
    #[serde(default)]
    days: Option<i64>,
}

async fn emby_stats(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<EmbyStatsQuery>,
) -> Response {
    let emby_cfg = state.config.read().emby.clone();
    let force_refresh = q
        .refresh
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let (available, movies, series, users) =
        fetch_remote_emby_stats_jellyfin_safe(&state, &emby_cfg, force_refresh).await;
    let seven_days_added = compute_seven_days_added(&state).await;
    let days = q.days.unwrap_or(30).clamp(1, 365);
    let (events, total_events) =
        build_watch_calendar_data(&state, days, None, None, None, 200).await;

    Json(json!({
        "available": available,
        "movies": movies,
        "series": series,
        "users": users,
        "seven_days_added": seven_days_added,
        "watch_calendar": {
            "calendar": {
                "events": &events,
            },
            "events": &events,
            "total": total_events,
        },
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct WatchCalendarQuery {
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

async fn emby_watch_calendar(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<WatchCalendarQuery>,
) -> Response {
    let days = q.days.unwrap_or(30).clamp(1, 365);
    let limit = q.limit.unwrap_or(200).clamp(1, 500);
    let (events, total) =
        build_watch_calendar_data(&state, days, q.from, q.to, q.user, limit).await;
    Json(json!({
        "calendar": {
            "events": &events,
        },
        "events": &events,
        "total": total,
    }))
    .into_response()
}

async fn reconcile_active_subscriptions_with_shadow(state: AppState) {
    let subs = match state.store.list_subscriptions().await {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "failed to list subscriptions for shadow reconciliation");
            return;
        }
    };
    let mut reconciled = 0usize;
    for sub in subs {
        if matches!(
            sub.status.trim().to_ascii_lowercase().as_str(),
            "paused" | "disabled" | "cancelled"
        ) {
            continue;
        }
        if let Err(e) = state
            .subscription
            .reconcile_subscription_with_shadow(sub.id)
            .await
        {
            warn!(
                subscription_id = sub.id,
                error = %e,
                "shadow subscription reconciliation failed"
            );
        } else {
            reconciled += 1;
        }
    }
    if reconciled > 0 {
        state.emit_topic_event(
            "subscription",
            json!({ "reconciled_from_shadow": reconciled }),
        );
    }
}

async fn trigger_emby_shadow_sync(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ShadowSyncReq>,
    body: Bytes,
) -> Response {
    let body_req: ShadowSyncReq = if body.is_empty() {
        ShadowSyncReq::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid shadow sync payload: {e}"),
                );
            }
        }
    };
    // Empty POST body / omitted `full` defaults to `true` (full sync, matching Go & frontend).
    let full = body_req.full.or(q.full).unwrap_or(true);

    let Some(_guard) = ShadowSyncGuard::try_acquire() else {
        return api_err(StatusCode::CONFLICT, "Emby 影子库正在同步中，请稍后再试");
    };

    let result = sync_emby_shadow_episodes_parity_locked(&state, full).await;
    drop(_guard);

    match result {
        Ok(sync_res) => {
            let total_episodes = state.store.count_emby_shadow_episodes().await.unwrap_or(0);
            state.emit_system_log(
                "info",
                "emby",
                format!(
                    "Emby 影子库{}同步完成：读取 {} 集，新增 {} 集（更新 {} 集），清理过期 {} 集",
                    if sync_res.full { "全量" } else { "增量" },
                    sync_res.total,
                    sync_res.saved,
                    sync_res.episodes_upserted,
                    sync_res.stale
                ),
                Some(json!({
                    "action": "emby.shadow_sync",
                    "full": sync_res.full,
                    "total": sync_res.total,
                    "saved": sync_res.saved,
                    "stale": sync_res.stale,
                    "skipped_no_tmdb": sync_res.skipped_no_tmdb,
                })),
            );
            state.emit_topic_event("emby", json!({ "shadow_synced": true }));
            Json(json!({
                "ok": true,
                "result": &sync_res,
                "full": sync_res.full,
                "series_count": sync_res.series_count,
                "episodes_upserted": sync_res.episodes_upserted,
                "movies_upserted": sync_res.movies_upserted,
                "path_cache_updated": sync_res.path_cache_updated,
                "stale_deleted": sync_res.stale,
                "synced_at": &sync_res.synced_at,
                "total_episodes": total_episodes,
                "summary": {
                    "full": sync_res.full,
                    "series_count": sync_res.series_count,
                    "episodes_upserted": sync_res.episodes_upserted,
                    "movies_upserted": sync_res.movies_upserted,
                    "path_cache_updated": sync_res.path_cache_updated,
                    "stale_deleted": sync_res.stale,
                    "synced_at": &sync_res.synced_at,
                },
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e),
    }
}

async fn emby_shadow_status(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    if let Some(catalog) = state.host_catalog()
        && let Ok(stats) = catalog.library_stats().await
    {
        return Json(json!({
            "syncing": false,
            "mode": "lux_direct",
            "total_episodes": stats.episode_count + stats.movie_count,
            "movies": stats.movie_count,
            "series": stats.series_count,
            "episodes": stats.episode_count,
            "last_synced": Utc::now().to_rfc3339(),
            "state": null,
        }))
        .into_response();
    }
    let total_episodes = state.store.count_emby_shadow_episodes().await.unwrap_or(0);
    let sync_state = state
        .store
        .get_emby_shadow_sync_state("emby_shadow_episodes")
        .await
        .ok()
        .flatten();
    let last_synced = sync_state.as_ref().and_then(|s| s.last_synced.clone());
    Json(json!({
        "syncing": SHADOW_SYNC_RUNNING.load(Ordering::SeqCst),
        "total_episodes": total_episodes,
        "last_synced": last_synced,
        "state": sync_state,
    }))
    .into_response()
}

// =============================================================================
// Monitor Status, Paginated Risk Events & Playback Sessions
// =============================================================================

async fn emby_monitor_status(_auth: AdminAuth, State(state): State<AppState>) -> Json<Value> {
    let st = state.services.monitor.status();
    let snapshots = state.services.monitor.active_session_snapshots();
    let embedded = state.is_embedded_in_lux();
    let (mon_cfg, emby_configured) = {
        let cfg = state.config.read();
        (
            cfg.emby_monitor.clone(),
            embedded || (!cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty()),
        )
    };
    let sessions: Vec<Value> = snapshots
        .iter()
        .map(|snap| {
            let mut val = serde_json::to_value(snap).unwrap_or(Value::Null);
            if let Some(obj) = val.as_object_mut() {
                let poster_url = if !snap.item_id.trim().is_empty() {
                    if embedded {
                        format!(
                            "/api/v1/items/{}/images/primary",
                            urlencoding::encode(snap.item_id.trim())
                        )
                    } else {
                        format!(
                            "/api/emby/monitor/poster/{}",
                            urlencoding::encode(snap.item_id.trim())
                        )
                    }
                } else {
                    String::new()
                };
                obj.insert("media".into(), json!(snap.item_name));
                obj.insert("device".into(), json!(snap.device_name));
                obj.insert("client_ip".into(), json!(snap.ip));
                obj.insert("client_name".into(), json!(snap.client));
                obj.insert("progress_percent".into(), json!(snap.progress));
                obj.insert("poster_url".into(), json!(poster_url));
            }
            val
        })
        .collect();
    Json(json!({
        "enabled": mon_cfg.enabled,
        "running": state.services.monitor.is_running(),
        "emby_configured": emby_configured,
        "action": mon_cfg.action,
        "risk_action": mon_cfg.normalized_risk_action(),
        "max_concurrent_ips": mon_cfg.max_concurrent_ips,
        "alert_threshold": mon_cfg.max_concurrent_ips,
        "active_sessions": st.active_sessions,
        "active_users": st.active_users,
        "sessions": sessions,
        "snapshots": snapshots,
    }))
}

#[derive(Deserialize, Default)]
struct RiskEventsParams {
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    rule_type: Option<String>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default, alias = "limit")]
    page_size: Option<i64>,
}

async fn emby_risk_events(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(p): Query<RiskEventsParams>,
) -> Response {
    let page = p.page.unwrap_or(1).max(1);
    let page_size = p.page_size.unwrap_or(50).clamp(1, 200);
    let q = EmbyRiskEventQuery {
        user: p.user,
        rule_type: p.rule_type,
        result: p.result,
        action: p.action,
        from: p.from,
        to: p.to,
        page: Some(page),
        page_size: Some(page_size),
    };
    match state.store.query_risk_events(&q).await {
        Ok((rows, total)) => Json(json!({
            "data": rows,
            "items": rows,
            "total": total,
            "page": page,
            "page_size": page_size,
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct PlaybackSessionsParams {
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    media: Option<String>,
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    ip: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    active_only: bool,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default, alias = "limit")]
    page_size: Option<i64>,
}

async fn emby_playback_sessions(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(p): Query<PlaybackSessionsParams>,
) -> Response {
    let page = p.page.unwrap_or(1).max(1);
    let page_size = p.page_size.unwrap_or(50).clamp(1, 200);
    let q = EmbyPlaybackSessionQuery {
        user: p.user,
        media: p.media,
        client: p.client,
        ip: p.ip,
        from: p.from,
        to: p.to,
        active_only: p.active_only,
        page: Some(page),
        page_size: Some(page_size),
    };
    match query_playback_sessions_preferring_host(&state, &q).await {
        Ok((rows, total)) => Json(json!({
            "data": rows,
            "items": rows,
            "total": total,
            "page": page,
            "page_size": page_size,
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn emby_client_candidate_id(client: &str, device: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(client.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(device.trim().to_ascii_lowercase().as_bytes());
    hex::encode(hasher.finalize())
}

fn candidate_matches_enabled_client_rules(
    client: &str,
    device: &str,
    rules: &[ClientControlRule],
) -> bool {
    let haystack = format!("{} {}", client.trim(), device.trim()).to_ascii_lowercase();
    for rule in rules {
        if !rule.enabled {
            continue;
        }
        for pat in &rule.match_patterns {
            let p = pat.trim().to_ascii_lowercase();
            if p.is_empty() {
                continue;
            }
            if p.contains('*') {
                let parts: Vec<&str> = p.split('*').filter(|s| !s.is_empty()).collect();
                let mut rest = haystack.as_str();
                let mut matched = true;
                for part in parts {
                    if let Some(pos) = rest.find(part) {
                        rest = &rest[pos + part.len()..];
                    } else {
                        matched = false;
                        break;
                    }
                }
                if matched {
                    return true;
                }
            } else if haystack.contains(&p) {
                return true;
            }
        }
    }
    false
}

async fn emby_client_candidates(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let rules = state
        .config
        .read()
        .emby_monitor
        .client_control
        .rules
        .clone();

    let ignored_rows: Vec<(String, String, String)> =
        match sqlx::query_as("SELECT id, client, device FROM emby_client_candidate_ignores")
            .fetch_all(state.store.pool())
            .await
        {
            Ok(r) => r,
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    let mut ignored_ids: HashSet<String> = HashSet::with_capacity(ignored_rows.len());
    let mut ignored_pairs: HashSet<(String, String)> = HashSet::with_capacity(ignored_rows.len());
    for (id, c, d) in ignored_rows {
        if !id.trim().is_empty() {
            ignored_ids.insert(id.trim().to_owned());
        }
        let lc = c.trim().to_ascii_lowercase();
        let ld = d.trim().to_ascii_lowercase();
        if !lc.is_empty() || !ld.is_empty() {
            ignored_pairs.insert((lc, ld));
        }
    }

    let sessions: Vec<(String, String, String, String, String)> = {
        let host_rows = if let Some(host_users) = state.host_users() {
            let host_q = hexgate_core::HostPlaybackSessionQuery {
                page: 1,
                page_size: 500,
                ..Default::default()
            };
            match host_users.query_playback_sessions(&host_q).await {
                Ok(Some((records, _))) => Some(
                    records
                        .into_iter()
                        .filter(|r| !r.client.trim().is_empty() || !r.device.trim().is_empty())
                        .map(|r| {
                            (
                                r.client,
                                r.device,
                                format_unix_rfc3339(r.started_at_unix),
                                r.media,
                                r.user_id,
                            )
                        })
                        .collect(),
                ),
                Ok(None) => None,
                Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            }
        } else {
            None
        };
        if let Some(rows) = host_rows {
            rows
        } else {
            match sqlx::query_as(
                r#"SELECT client, device, started_at, media, emby_user_id
                   FROM emby_playback_sessions
                   WHERE client <> '' OR device <> ''
                   ORDER BY started_at DESC
                   LIMIT 1000"#,
            )
            .fetch_all(state.store.pool())
            .await
            {
                Ok(r) => r,
                Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            }
        }
    };

    struct CandidateAgg {
        client: String,
        device: String,
        count: i64,
        last_seen: String,
        recent_media: String,
        users: HashSet<String>,
    }

    let mut by_id: HashMap<String, CandidateAgg> = HashMap::new();
    for (raw_client, raw_device, started_at, media, uid) in sessions {
        let client = raw_client.trim();
        let device = raw_device.trim();
        if client.is_empty() && device.is_empty() {
            continue;
        }
        if candidate_matches_enabled_client_rules(client, device, &rules) {
            continue;
        }
        let cid = emby_client_candidate_id(client, device);
        let legacy_id = format!("{client}|{device}");
        let pair_key = (client.to_ascii_lowercase(), device.to_ascii_lowercase());
        if ignored_ids.contains(&cid)
            || ignored_ids.contains(&legacy_id)
            || ignored_pairs.contains(&pair_key)
        {
            continue;
        }
        let entry = by_id.entry(cid).or_insert_with(|| CandidateAgg {
            client: client.to_owned(),
            device: device.to_owned(),
            count: 0,
            last_seen: started_at.clone(),
            recent_media: media.clone(),
            users: HashSet::new(),
        });
        entry.count += 1;
        if started_at > entry.last_seen {
            entry.last_seen = started_at;
            if !media.trim().is_empty() {
                entry.recent_media = media;
            }
        }
        if !uid.trim().is_empty() {
            entry.users.insert(uid.trim().to_owned());
        }
    }

    let mut items_vec: Vec<(String, CandidateAgg)> = by_id.into_iter().collect();
    items_vec.sort_by(|a, b| {
        b.1.last_seen
            .cmp(&a.1.last_seen)
            .then_with(|| b.1.count.cmp(&a.1.count))
            .then_with(|| a.1.client.cmp(&b.1.client))
    });

    let candidates: Vec<Value> = items_vec
        .into_iter()
        .map(|(id, agg)| {
            json!({
                "id": id,
                "client": agg.client,
                "device": agg.device,
                "count": agg.count,
                "last_seen": agg.last_seen,
                "user_count": agg.users.len(),
                "recent_media": agg.recent_media,
            })
        })
        .collect();
    Json(json!({
        "data": candidates,
        "candidates": candidates,
        "items": candidates,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct IgnoreCandidateReq {
    #[serde(default)]
    client: String,
    #[serde(default)]
    device: String,
}

async fn ignore_client_candidate(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let cid = id.trim();
    if cid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "缺少候选词 ID");
    }
    let req: IgnoreCandidateReq = if body.is_empty() {
        IgnoreCandidateReq::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    match state
        .services
        .monitor
        .ignore_client_candidate(cid, req.client.trim(), req.device.trim())
        .await
    {
        Ok(()) => Json(json!({ "ignored": true, "message": "候选词已忽略" })).into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Emby Users & Groups (P0-01 REDLINE: DELETE is strictly LOCAL-ONLY!)
// =============================================================================

fn compute_is_expired(
    expires_at: Option<&str>,
    never_expires: bool,
    now: chrono::DateTime<Utc>,
) -> bool {
    crate::auth::is_emby_account_expired(
        expires_at,
        never_expires,
        now.with_timezone(&chrono::Local),
    )
}

fn emby_user_avatar_proxy_url(user_id: &str, primary_image_tag: &str) -> String {
    let uid = user_id.trim();
    let tag = primary_image_tag.trim();
    if uid.is_empty() || tag.is_empty() {
        return String::new();
    }
    format!(
        "/api/emby/user-avatar/{}?tag={}",
        urlencoding::encode(uid),
        urlencoding::encode(tag)
    )
}

fn is_custom_local_avatar(avatar_url: &str) -> bool {
    let trimmed = avatar_url.trim();
    !trimmed.is_empty() && !trimmed.starts_with("/api/emby/user-avatar/")
}

/// Ensure a local metadata row exists in `emby_user_accounts` before updating expiry / IP threshold
/// / never-expire / disabled status so Emby users without prior local rows are upserted cleanly.
async fn ensure_local_emby_user_row(state: &AppState, user_id: &str) -> Result<(), String> {
    let uid = user_id.trim();
    if uid.is_empty() {
        return Ok(());
    }
    let exists: Option<(i64,)> =
        sqlx::query_as("SELECT id FROM emby_user_accounts WHERE emby_user_id = ? LIMIT 1")
            .bind(uid)
            .fetch_optional(state.store.pool())
            .await
            .map_err(|e| e.to_string())?;
    if exists.is_some() {
        return Ok(());
    }

    let (mut user_name, mut enabled) = (uid.to_owned(), true);
    if let Some(host) = state.host_users() {
        if let Ok(Some(remote)) = host.get_user(uid).await {
            if !remote.username.trim().is_empty() {
                user_name = remote.username.trim().to_owned();
            }
            enabled = !remote.is_disabled;
        }
    } else {
        let emby_cfg = state.config.read().emby.clone();
        if let Some(client) = state.shared_emby_client_for(&emby_cfg)
            && let Ok(remote) = client.get_user(uid).await
        {
            if !remote.name.trim().is_empty() {
                user_name = remote.name.trim().to_owned();
            }
            enabled = !remote.is_disabled;
        }
    }

    let now_iso = Utc::now().to_rfc3339();
    sqlx::query(
        r#"INSERT OR IGNORE INTO emby_user_accounts
           (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at)
           VALUES (?, ?, ?, ?, ?, ?)"#,
    )
    .bind(uid)
    .bind(&user_name)
    .bind(&user_name)
    .bind(enabled)
    .bind(&now_iso)
    .bind(&now_iso)
    .execute(state.store.pool())
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Batch version of `ensure_local_emby_user_row` (fetches live Emby user list at most once).
async fn ensure_local_emby_user_rows_batch(
    state: &AppState,
    user_ids: &[String],
) -> Result<(), String> {
    let existing: HashSet<String> =
        sqlx::query_as::<_, (String,)>("SELECT emby_user_id FROM emby_user_accounts")
            .fetch_all(state.store.pool())
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(id,)| id)
            .collect();

    let missing: Vec<String> = user_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !existing.contains(*s))
        .map(str::to_owned)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }

    let mut remote_map: HashMap<String, EmbyUser> = HashMap::new();
    if let Some(host) = state.host_users() {
        if let Ok(users) = host.list_users().await {
            for u in users {
                remote_map.insert(
                    u.id.trim().to_owned(),
                    EmbyUser {
                        id: u.id,
                        name: u.username,
                        is_disabled: u.is_disabled,
                        primary_image_tag: String::new(),
                    },
                );
            }
        }
    } else {
        let emby_cfg = state.config.read().emby.clone();
        if let Some(client) = state.shared_emby_client_for(&emby_cfg)
            && let Ok(users) = client.list_users().await
        {
            for u in users {
                remote_map.insert(u.id.trim().to_owned(), u);
            }
        }
    }

    let now_iso = Utc::now().to_rfc3339();
    for uid in missing {
        let (user_name, enabled) = match remote_map.get(&uid) {
            Some(r) => (
                if r.name.trim().is_empty() {
                    uid.clone()
                } else {
                    r.name.trim().to_owned()
                },
                !r.is_disabled,
            ),
            None => (uid.clone(), true),
        };
        sqlx::query(
            r#"INSERT OR IGNORE INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&uid)
        .bind(&user_name)
        .bind(&user_name)
        .bind(enabled)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(state.store.pool())
        .await
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn list_emby_users(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let local_users = match state.services.monitor.list_users().await {
        Ok(u) => u,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let extra_meta: HashMap<String, (String, Option<String>)> =
        sqlx::query_as::<_, (String, String, Option<String>)>(
            "SELECT emby_user_id, avatar_url, last_login_at FROM emby_user_accounts",
        )
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(uid, av, login)| (uid, (av, login)))
        .collect();

    let group_names_by_id: HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>("SELECT id, name FROM emby_user_groups")
            .fetch_all(state.store.pool())
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();

    let memberships: Vec<(String, String)> = sqlx::query_as(
        "SELECT user_id, group_id FROM emby_user_group_members ORDER BY created_at ASC",
    )
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let mut group_ids_by_user: HashMap<String, Vec<String>> = HashMap::new();
    let mut group_names_by_user: HashMap<String, Vec<String>> = HashMap::new();
    for (uid, gid) in memberships {
        let gname = group_names_by_id
            .get(&gid)
            .map(|n| n.trim())
            .filter(|n| !n.is_empty())
            .unwrap_or(&gid)
            .to_owned();
        group_ids_by_user.entry(uid.clone()).or_default().push(gid);
        group_names_by_user.entry(uid).or_default().push(gname);
    }

    let (emby_cfg, default_ip_threshold) = {
        let cfg = state.config.read();
        let default_ip = if cfg.emby_monitor.max_concurrent_ips > 0 {
            cfg.emby_monitor.max_concurrent_ips as i64
        } else {
            2
        };
        (cfg.emby.clone(), default_ip)
    };

    let mut emby_connected = false;
    let mut remote_users_map: HashMap<String, EmbyUser> = HashMap::new();
    let mut remote_order: Vec<String> = Vec::new();
    let mut bans: HashMap<String, (String, String)> = HashMap::new();
    if let Some(host) = state.host_users() {
        match host.list_users().await {
            Ok(users) => {
                emby_connected = true;
                for u in users {
                    let uid = u.id.trim().to_owned();
                    if uid.is_empty() {
                        continue;
                    }
                    if !remote_users_map.contains_key(&uid) {
                        remote_order.push(uid.clone());
                    }
                    if u.is_disabled
                        && (!u.disabled_reason.trim().is_empty()
                            || !u.disabled_message.trim().is_empty())
                    {
                        bans.insert(
                            uid.clone(),
                            (u.disabled_reason.clone(), u.disabled_message.clone()),
                        );
                    }
                    remote_users_map.insert(
                        uid,
                        EmbyUser {
                            id: u.id,
                            name: u.username,
                            is_disabled: u.is_disabled,
                            primary_image_tag: String::new(),
                        },
                    );
                }
            }
            Err(e) => {
                warn!(error = %e, "failed to fetch Lux host users; falling back to local DB rows");
            }
        }
    } else {
        bans = sqlx::query_as::<_, (String, String, String)>(
            "SELECT emby_user_id, reason, message FROM emby_user_ban_states WHERE active = 1",
        )
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(uid, reason, message)| (uid, (reason, message)))
        .collect();
        if let Some(client) = state.shared_emby_client_for(&emby_cfg) {
            match client.list_users().await {
                Ok(users) => {
                    emby_connected = true;
                    for u in users {
                        let uid = u.id.trim().to_owned();
                        if uid.is_empty() {
                            continue;
                        }
                        if !remote_users_map.contains_key(&uid) {
                            remote_order.push(uid.clone());
                        }
                        remote_users_map.insert(uid, u);
                    }
                }
                Err(e) => {
                    warn!(error = %e, "failed to fetch live Emby users; falling back to local DB rows");
                }
            }
        }
    }

    let now = Utc::now();
    let mut merged_by_id: HashMap<String, Value> = HashMap::new();
    let mut ordered_ids: Vec<String> = Vec::new();

    // 1. Seed from local SQLite `emby_user_accounts`
    for u in local_users {
        let uid = u.emby_user_id.trim().to_owned();
        if uid.is_empty() {
            continue;
        }
        let remote_opt = remote_users_map.get(&uid);
        let is_current = remote_opt.is_some();
        let (ban_reason, ban_message) = bans.get(&uid).cloned().unwrap_or_default();
        let is_banned = !ban_reason.is_empty();
        let is_disabled = match remote_opt {
            Some(r) => r.is_disabled || is_banned,
            None => !u.enabled || is_banned,
        };
        let is_expired = compute_is_expired(u.expires_at.as_deref(), u.never_expires, now);
        let gids = group_ids_by_user.get(&uid).cloned().unwrap_or_default();
        let gnames = group_names_by_user.get(&uid).cloned().unwrap_or_default();
        let (local_avatar, last_login_at) = extra_meta
            .get(&uid)
            .cloned()
            .unwrap_or_else(|| (String::new(), None));
        let primary_image_tag = remote_opt
            .map(|r| r.primary_image_tag.trim().to_owned())
            .unwrap_or_default();
        let avatar_url = if is_custom_local_avatar(&local_avatar) {
            local_avatar
        } else if !primary_image_tag.is_empty() {
            emby_user_avatar_proxy_url(&uid, &primary_image_tag)
        } else {
            local_avatar
        };
        let emby_user_name = remote_opt
            .map(|r| r.name.trim())
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if u.emby_user_name.trim().is_empty() {
                    uid.clone()
                } else {
                    u.emby_user_name.clone()
                }
            });
        let display_name = {
            let d = u.display_name.trim();
            if d.is_empty() || d == uid {
                emby_user_name.clone()
            } else {
                d.to_owned()
            }
        };
        let effective_ip = if u.ip_threshold > 0 {
            u.ip_threshold
        } else {
            default_ip_threshold
        };

        let mut val = serde_json::to_value(&u).unwrap_or(Value::Null);
        if let Some(obj) = val.as_object_mut() {
            obj.insert("id".into(), json!(uid));
            obj.insert("name".into(), json!(emby_user_name));
            obj.insert("emby_user_id".into(), json!(uid));
            obj.insert("emby_user_name".into(), json!(emby_user_name));
            obj.insert("display_name".into(), json!(display_name));
            obj.insert("is_current_emby_user".into(), json!(is_current));
            obj.insert("is_disabled".into(), json!(is_disabled));
            obj.insert("disabled".into(), json!(is_disabled));
            obj.insert("enabled".into(), json!(!is_disabled));
            obj.insert("is_expired".into(), json!(is_expired));
            obj.insert("effective_ip_threshold".into(), json!(effective_ip));
            obj.insert("groups".into(), json!(gnames));
            obj.insert("group_ids".into(), json!(gids));
            obj.insert("avatar_url".into(), json!(avatar_url));
            obj.insert("primary_image_tag".into(), json!(primary_image_tag));
            obj.insert("banned".into(), json!(is_banned));
            obj.insert("ban_reason".into(), json!(ban_reason));
            obj.insert("ban_message".into(), json!(ban_message));
            if let Some(login_ts) = last_login_at {
                obj.insert("last_login_at".into(), json!(login_ts));
            }
        }
        ordered_ids.push(uid.clone());
        merged_by_id.insert(uid, val);
    }

    // 2. Append live Emby users that do not yet have a local `emby_user_accounts` row
    for uid in remote_order {
        if merged_by_id.contains_key(&uid) {
            continue;
        }
        let Some(remote) = remote_users_map.get(&uid) else {
            continue;
        };
        let (ban_reason, ban_message) = bans.get(&uid).cloned().unwrap_or_default();
        let is_banned = !ban_reason.is_empty();
        let is_disabled = remote.is_disabled || is_banned;
        let gids = group_ids_by_user.get(&uid).cloned().unwrap_or_default();
        let gnames = group_names_by_user.get(&uid).cloned().unwrap_or_default();
        let primary_image_tag = remote.primary_image_tag.trim().to_owned();
        let avatar_url = if !primary_image_tag.is_empty() {
            emby_user_avatar_proxy_url(&uid, &primary_image_tag)
        } else {
            String::new()
        };
        let uname = if remote.name.trim().is_empty() {
            uid.clone()
        } else {
            remote.name.trim().to_owned()
        };
        let val = json!({
            "id": uid,
            "name": uname,
            "emby_user_id": uid,
            "emby_user_name": uname,
            "display_name": uname,
            "email": "",
            "role": "user",
            "enabled": !is_disabled,
            "disabled": is_disabled,
            "is_current_emby_user": true,
            "is_disabled": is_disabled,
            "expires_at": Value::Null,
            "never_expires": false,
            "is_expired": false,
            "ip_threshold": 0,
            "effective_ip_threshold": default_ip_threshold,
            "groups": gnames,
            "group_ids": gids,
            "avatar_url": avatar_url,
            "primary_image_tag": primary_image_tag,
            "banned": is_banned,
            "ban_reason": ban_reason,
            "ban_message": ban_message,
        });
        ordered_ids.push(uid.clone());
        merged_by_id.insert(uid, val);
    }

    let enriched: Vec<Value> = ordered_ids
        .into_iter()
        .filter_map(|uid| merged_by_id.remove(&uid))
        .collect();

    Json(json!({
        "data": enriched,
        "items": enriched,
        "total": enriched.len(),
        "emby_connected": emby_connected,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct DisabledReq {
    disabled: bool,
}

async fn set_emby_user_disabled(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(user_id): AxumPath<String>,
    Json(req): Json<DisabledReq>,
) -> Response {
    let uid = user_id.trim();
    if uid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "user_id is required");
    }
    let _ = ensure_local_emby_user_row(&state, uid).await;
    match state
        .services
        .monitor
        .set_user_disabled(uid, req.disabled)
        .await
    {
        Ok(()) => {
            state.invalidate_emby_user_access_cache(Some(uid));
            state.emit_topic_event("emby", json!({ "user_id": uid, "disabled": req.disabled }));
            Json(json!({ "ok": true, "disabled": req.disabled })).into_response()
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

/// **P0-01 REDLINE**: Delete an Emby user record ONLY from local SQLite (and local config guest bindings).
/// **STRICTLY FORBIDDEN** from ever calling any remote Emby `DELETE /Users/{id}` API!
async fn delete_emby_user(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let uid = user_id.trim();
    if uid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "user_id is required");
    }

    match state.services.monitor.delete_user_local(uid).await {
        Ok(deleted) => {
            state.invalidate_emby_user_access_cache(Some(uid));
            // Also remove personal guest cookies owned by this user and prune any local config
            // bindings referencing `uid` (NEVER touches remote Emby!).
            let mut cfg_changed = false;
            let mut next_cfg = state.config.read().clone();
            let before_direct = next_cfg.cookies.direct_main_emby_users.len();
            next_cfg
                .cookies
                .direct_main_emby_users
                .retain(|u| u.id.trim() != uid);
            if next_cfg.cookies.direct_main_emby_users.len() != before_direct {
                cfg_changed = true;
            }
            let before_guests = next_cfg.cookies.guest_cookies.len();
            next_cfg
                .cookies
                .guest_cookies
                .retain(|guest| guest.owner_emby_user_id.trim() != uid);
            if next_cfg.cookies.guest_cookies.len() != before_guests {
                cfg_changed = true;
            }
            for guest in &mut next_cfg.cookies.guest_cookies {
                let before = guest.bound_emby_users.len();
                guest.bound_emby_users.retain(|u| u.id.trim() != uid);
                if guest.bound_emby_users.len() != before {
                    cfg_changed = true;
                    if guest.bound_emby_users.is_empty() && guest.personal_transfer_enabled {
                        guest.personal_transfer_enabled = false;
                    }
                }
            }
            if cfg_changed && let Err(e) = state.persist_config(None, next_cfg) {
                warn!(user_id = %uid, error = %e, "failed to persist config after pruning guest cookie bindings");
            }

            state.emit_system_log(
                "info",
                "emby",
                format!("已从本地数据库移除 Emby 用户记录 {uid}（未删除远端 Emby 账号）"),
                Some(json!({ "action": "emby.user.delete_local", "user_id": uid, "deleted": deleted })),
            );
            state.emit_topic_event("emby", json!({ "user_deleted_local": uid }));
            Json(json!({
                "ok": true,
                "deleted": deleted,
                "local_only": true,
                "message": "本地用户记录已删除",
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ExpiryReq {
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default, alias = "never_expire")]
    never_expires: bool,
}

async fn set_emby_user_expiry(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(user_id): AxumPath<String>,
    Json(req): Json<ExpiryReq>,
) -> Response {
    let uid = user_id.trim();
    if uid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "user_id is required");
    }
    let clean_expiry = if req.never_expires {
        None
    } else {
        match req.expires_at.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(raw) => {
                if hexgate_db::parse_compat_timestamp(raw).is_none() {
                    return api_err(
                        StatusCode::BAD_REQUEST,
                        "日期格式错误，应为 YYYY-MM-DD 或 RFC3339",
                    );
                }
                Some(raw.to_owned())
            }
        }
    };
    if let Err(e) = ensure_local_emby_user_row(&state, uid).await {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match state
        .services
        .monitor
        .set_user_expiry(uid, clean_expiry.as_deref(), req.never_expires)
        .await
    {
        Ok(()) => {
            state.invalidate_emby_user_access_cache(Some(uid));
            state.emit_topic_event("emby", json!({ "user_expiry_updated": uid }));
            Json(json!({ "ok": true, "message": "用户到期设置已更新" })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct IpThresholdReq {
    #[serde(alias = "max_concurrent_ips", alias = "threshold")]
    ip_threshold: i64,
}

async fn set_emby_user_ip_threshold(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(user_id): AxumPath<String>,
    Json(req): Json<IpThresholdReq>,
) -> Response {
    let uid = user_id.trim();
    if uid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "user_id is required");
    }
    if req.ip_threshold < 0 {
        return api_err(StatusCode::BAD_REQUEST, "IP 阈值不能小于 0");
    }
    if req.ip_threshold == 1 {
        return api_err(
            StatusCode::BAD_REQUEST,
            "IP 阈值至少为 2；填 0 表示使用默认阈值",
        );
    }
    if let Err(e) = ensure_local_emby_user_row(&state, uid).await {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match state
        .services
        .monitor
        .set_user_ip_threshold(uid, req.ip_threshold)
        .await
    {
        Ok(()) => Json(json!({
            "ok": true,
            "ip_threshold": req.ip_threshold,
            "message": "IP 阈值已更新",
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct BatchExpiryReq {
    user_ids: Vec<String>,
    #[serde(default = "default_30")]
    days: i64,
}
fn default_30() -> i64 {
    30
}

fn default_true() -> bool {
    true
}

async fn batch_add_expiry(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<BatchExpiryReq>,
) -> Response {
    if let Err(e) = ensure_local_emby_user_rows_batch(&state, &req.user_ids).await {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match state
        .services
        .monitor
        .batch_add_expiry(&req.user_ids, req.days)
        .await
    {
        Ok(updated) => {
            state.emit_topic_event("emby", json!({ "batch_expiry_updated": updated }));
            Json(json!({ "updated": updated, "success_count": updated })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct BatchUsersReq {
    user_ids: Vec<String>,
}

#[derive(Deserialize)]
struct BatchNeverExpireReq {
    user_ids: Vec<String>,
    #[serde(default = "default_true", alias = "never_expire")]
    never_expires: bool,
}

async fn batch_clear_expiry(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<BatchUsersReq>,
) -> Response {
    if let Err(e) = ensure_local_emby_user_rows_batch(&state, &req.user_ids).await {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match state
        .services
        .monitor
        .batch_clear_expiry(&req.user_ids)
        .await
    {
        Ok(updated) => {
            for uid in &req.user_ids {
                state.invalidate_emby_user_access_cache(Some(uid));
            }
            Json(json!({ "updated": updated, "success_count": updated })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn batch_set_never_expire(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<BatchNeverExpireReq>,
) -> Response {
    if let Err(e) = ensure_local_emby_user_rows_batch(&state, &req.user_ids).await {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match state
        .services
        .monitor
        .batch_set_never_expire(&req.user_ids, req.never_expires)
        .await
    {
        Ok(updated) => {
            for uid in &req.user_ids {
                state.invalidate_emby_user_access_cache(Some(uid));
            }
            if req.never_expires {
                let now = Utc::now().to_rfc3339();
                for uid in &req.user_ids {
                    let clean = uid.trim();
                    if !clean.is_empty() {
                        let _ = sqlx::query(
                            "UPDATE emby_user_accounts SET expires_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                        )
                        .bind(&now)
                        .bind(clean)
                        .execute(state.store.pool())
                        .await;
                    }
                }
            }
            Json(json!({
                "updated": updated,
                "success_count": updated,
                "never_expires": req.never_expires,
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn list_user_groups(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let groups = match state.services.monitor.list_groups().await {
        Ok(g) => g,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let memberships: Vec<(String, String)> = sqlx::query_as(
        "SELECT group_id, user_id FROM emby_user_group_members ORDER BY created_at ASC",
    )
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let mut members_by_group: HashMap<String, Vec<String>> = HashMap::new();
    for (gid, uid) in memberships {
        members_by_group.entry(gid).or_default().push(uid);
    }

    let views: Vec<Value> = groups
        .into_iter()
        .map(|g| {
            let members = members_by_group.remove(&g.id).unwrap_or_default();
            json!({
                "id": g.id,
                "name": g.name,
                "members": members,
                "member_count": members.len(),
                "created_at": g.created_at,
                "updated_at": g.updated_at,
            })
        })
        .collect();
    Json(json!({ "data": views, "items": views })).into_response()
}

#[derive(Deserialize)]
struct CreateGroupReq {
    name: String,
}

async fn create_user_group(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<CreateGroupReq>,
) -> Response {
    match state.services.monitor.create_group(&req.name).await {
        Ok(g) => {
            state.emit_topic_event("emby", json!({ "group_created": g.id }));
            Json(g).into_response()
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

fn prune_group_id_from_yaml_value(val: &mut serde_yaml_ng::Value, group_id: &str) -> bool {
    match val {
        serde_yaml_ng::Value::Sequence(seq) => {
            let before = seq.len();
            seq.retain(|item| match item {
                serde_yaml_ng::Value::String(s) => s.trim() != group_id,
                serde_yaml_ng::Value::Mapping(map) => {
                    let matches_id = ["id", "group_id", "emby_group_id"].iter().any(|k| {
                        map.get(serde_yaml_ng::Value::String((*k).to_owned()))
                            .and_then(serde_yaml_ng::Value::as_str)
                            .is_some_and(|s| s.trim() == group_id)
                    });
                    !matches_id
                }
                _ => true,
            });
            seq.len() != before
        }
        serde_yaml_ng::Value::Mapping(map) => {
            let keys_to_remove: Vec<serde_yaml_ng::Value> = map
                .keys()
                .filter(|k| k.as_str().is_some_and(|s| s.trim() == group_id))
                .cloned()
                .collect();
            let mut changed = !keys_to_remove.is_empty();
            for k in keys_to_remove {
                map.remove(&k);
            }
            for (_, v) in map.iter_mut() {
                if prune_group_id_from_yaml_value(v, group_id) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

fn prune_group_id_from_extra_map(
    extra: &mut std::collections::BTreeMap<String, serde_yaml_ng::Value>,
    group_id: &str,
) -> bool {
    const GROUP_EXTRA_KEYS: &[&str] = &[
        "emby_group_bindings",
        "guest_route_group_rules",
        "direct_main_emby_groups",
        "bound_emby_groups",
        "public_pool_groups",
        "group_fallback_policies",
    ];
    let mut changed = false;
    for key in GROUP_EXTRA_KEYS {
        if let Some(val) = extra.get_mut(*key)
            && prune_group_id_from_yaml_value(val, group_id)
        {
            changed = true;
        }
    }
    changed
}

/// Remove all references to a deleted Emby user group ID from `HexgateConfig` (`config.yaml`):
/// `direct_main_emby_groups`, `group_fallback_policies`, `guest_cookies`/`main_cookies`
/// (`bound_emby_groups`, `public_pool_groups`), and any legacy `extra` maps
/// (`emby_group_bindings`, `guest_route_group_rules`, etc.).
fn prune_group_references_from_config(cfg: &mut HexgateConfig, group_id: &str) -> bool {
    let gid = group_id.trim();
    if gid.is_empty() {
        return false;
    }
    let mut changed = false;

    let before_direct = cfg.cookies.direct_main_emby_groups.len();
    cfg.cookies
        .direct_main_emby_groups
        .retain(|g| g.id.trim() != gid);
    if cfg.cookies.direct_main_emby_groups.len() != before_direct {
        changed = true;
    }

    let policy_keys: Vec<String> = cfg
        .cookies
        .group_fallback_policies
        .keys()
        .filter(|k| k.trim() == gid)
        .cloned()
        .collect();
    for k in policy_keys {
        cfg.cookies.group_fallback_policies.remove(&k);
        changed = true;
    }

    for acc in cfg
        .cookies
        .guest_cookies
        .iter_mut()
        .chain(cfg.cookies.main_cookies.iter_mut())
    {
        let b1 = acc.bound_emby_groups.len();
        acc.bound_emby_groups.retain(|g| g.id.trim() != gid);
        if acc.bound_emby_groups.len() != b1 {
            changed = true;
        }
        let b2 = acc.public_pool_groups.len();
        acc.public_pool_groups.retain(|g| g.id.trim() != gid);
        if acc.public_pool_groups.len() != b2 {
            changed = true;
        }
        if prune_group_id_from_extra_map(&mut acc.extra, gid) {
            changed = true;
        }
    }

    if prune_group_id_from_extra_map(&mut cfg.cookies.extra, gid) {
        changed = true;
    }
    if prune_group_id_from_extra_map(&mut cfg.emby.extra, gid) {
        changed = true;
    }
    for inst in &mut cfg.plugins.instances {
        if prune_group_id_from_extra_map(&mut inst.host_policy.extra, gid) {
            changed = true;
        }
        if prune_group_id_from_extra_map(&mut inst.extra, gid) {
            changed = true;
        }
    }

    changed
}

async fn delete_user_group(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
) -> Response {
    let gid = group_id.trim();
    if gid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "缺少用户组 ID");
    }
    let group_label = state
        .services
        .monitor
        .list_groups()
        .await
        .ok()
        .and_then(|gs| gs.into_iter().find(|g| g.id == gid))
        .map(|g| g.name)
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| gid.to_owned());

    match state.services.monitor.delete_group(gid).await {
        Ok(n) => {
            state.invalidate_emby_user_access_cache(None);
            let mut next_cfg = state.config.read().clone();
            let config_pruned = prune_group_references_from_config(&mut next_cfg, gid);
            if config_pruned {
                if let Err(e) = state.persist_config(None, next_cfg) {
                    warn!(group_id = %gid, error = %e, "failed to persist config after pruning deleted group");
                    let _ = state.sync_runtime_from_config();
                }
            } else if let Err(e) = state.sync_runtime_from_config() {
                warn!(group_id = %gid, error = %e, "failed to sync pool115 after deleting group");
            }

            state.emit_system_log(
                "info",
                "emby",
                format!("已删除 Emby 用户组「{group_label}」并同步路由池"),
                Some(json!({
                    "action": "emby.group.delete",
                    "group_id": gid,
                    "deleted": n,
                    "config_pruned": config_pruned,
                })),
            );
            state.emit_topic_event("emby", json!({ "group_deleted": gid }));
            Json(json!({
                "ok": true,
                "deleted": n,
                "config_pruned": config_pruned,
                "message": "用户组已删除",
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct AddMemberReq {
    user_id: String,
}

async fn add_group_member(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Json(req): Json<AddMemberReq>,
) -> Response {
    match state
        .services
        .monitor
        .add_group_member(&group_id, &req.user_id)
        .await
    {
        Ok(()) => {
            state.invalidate_emby_user_access_cache(Some(&req.user_id));
            Json(json!({ "added": true })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn remove_group_member(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath((group_id, user_id)): AxumPath<(String, String)>,
) -> Response {
    match state
        .services
        .monitor
        .remove_group_member(&group_id, &user_id)
        .await
    {
        Ok(n) => {
            state.invalidate_emby_user_access_cache(Some(&user_id));
            Json(json!({ "removed": n })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Enable or disable all members of a group, synchronously updating Emby
/// `POST /Users/{id}/Policy` (`IsDisabled`) AND local SQLite per member,
/// and returning accurate `success_count` and `fail_count` (Audit 6.5).
async fn set_group_disabled(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Json(req): Json<DisabledReq>,
) -> Response {
    let gid = group_id.trim();
    if gid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "缺少用户组 ID");
    }

    let members: Vec<String> = match sqlx::query_as::<_, (String,)>(
        "SELECT user_id FROM emby_user_group_members WHERE group_id = ? ORDER BY created_at ASC",
    )
    .bind(gid)
    .fetch_all(state.store.pool())
    .await
    {
        Ok(rows) => rows
            .into_iter()
            .map(|(u,)| u.trim().to_owned())
            .filter(|u| !u.is_empty())
            .collect(),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    if members.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "用户组没有成员");
    }

    let host_users = state.host_users();
    let emby_cfg = state.config.read().emby.clone();
    let emby_client = if host_users.is_none() {
        state.shared_emby_client_for(&emby_cfg)
    } else {
        None
    };
    let now_iso = Utc::now().to_rfc3339();
    let ban_message = format!("disabled by admin group: {gid}");

    let mut success_count: usize = 0;
    let mut fail_count: usize = 0;
    let mut failed_user_ids: Vec<String> = Vec::new();

    for uid in &members {
        if let Some(ref host) = host_users {
            let (reason, message) = if req.disabled {
                ("admin_manual", ban_message.as_str())
            } else {
                ("", "")
            };
            if let Err(err) = host
                .set_user_disabled_state(uid, req.disabled, reason, message)
                .await
            {
                warn!(
                    user_id = %uid,
                    group_id = %gid,
                    error = %err,
                    "failed to sync Lux host user enabled state for group member"
                );
                fail_count += 1;
                failed_user_ids.push(uid.clone());
                continue;
            }
            success_count += 1;
            continue;
        } else if let Some(ref client) = emby_client
            && let Err(err) = client.set_user_disabled(uid, req.disabled).await
        {
            warn!(
                user_id = %uid,
                group_id = %gid,
                error = %err,
                "failed to sync Emby Policy IsDisabled for group member"
            );
            fail_count += 1;
            failed_user_ids.push(uid.clone());
            continue;
        }

        if let Err(e) = ensure_local_emby_user_row(&state, uid).await {
            warn!(user_id = %uid, group_id = %gid, error = %e, "failed to ensure local user row during group toggle");
            fail_count += 1;
            failed_user_ids.push(uid.clone());
            continue;
        }

        let db_res: std::result::Result<(), String> = async {
            let mut tx = state
                .store
                .begin_immediate()
                .await
                .map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE emby_user_accounts SET enabled = ?, updated_at = ? WHERE emby_user_id = ?",
            )
            .bind(!req.disabled)
            .bind(&now_iso)
            .bind(uid)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;

            if req.disabled {
                let user_name: String = sqlx::query_scalar(
                    "SELECT emby_user_name FROM emby_user_accounts WHERE emby_user_id = ?",
                )
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
                sqlx::query(
                    r#"INSERT INTO emby_user_ban_states
                       (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at)
                       VALUES (?, ?, 'admin_manual', 1, ?, ?, ?, NULL)
                       ON CONFLICT(emby_user_id) DO UPDATE SET
                         emby_user_name = CASE
                           WHEN excluded.emby_user_name != '' THEN excluded.emby_user_name
                           ELSE emby_user_ban_states.emby_user_name
                         END,
                         reason = 'admin_manual',
                         active = 1,
                         message = excluded.message,
                         updated_at = excluded.updated_at,
                         cleared_at = NULL"#,
                )
                .bind(uid)
                .bind(&user_name)
                .bind(&ban_message)
                .bind(&now_iso)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            } else {
                sqlx::query(
                    "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1",
                )
                .bind(&now_iso)
                .bind(&now_iso)
                .bind(uid)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }

            tx.commit().await.map_err(|e| e.to_string())
        }
        .await;

        match db_res {
            Ok(()) => {
                state.invalidate_emby_user_access_cache(Some(uid));
                success_count += 1;
            }
            Err(e) => {
                warn!(user_id = %uid, group_id = %gid, error = %e, "failed to update local enabled/ban state for group member");
                fail_count += 1;
                failed_user_ids.push(uid.clone());
            }
        }
    }

    let action_zh = if req.disabled { "停用" } else { "启用" };
    state.emit_system_log(
        "info",
        "emby",
        format!("已批量{action_zh}用户组 {gid}：成功 {success_count} 人、失败 {fail_count} 人"),
        Some(json!({
            "group_id": gid,
            "disabled": req.disabled,
            "success_count": success_count,
            "fail_count": fail_count,
        })),
    );
    state.emit_topic_event(
        "emby",
        json!({
            "group_id": gid,
            "disabled": req.disabled,
            "success_count": success_count,
            "fail_count": fail_count,
        }),
    );

    Json(json!({
        "ok": true,
        "group_id": gid,
        "disabled": req.disabled,
        "updated": success_count,
        "success_count": success_count,
        "fail_count": fail_count,
        "total_members": members.len(),
        "failed_user_ids": failed_user_ids,
        "message": "用户组状态已更新",
    }))
    .into_response()
}

// =============================================================================
// Emby Invites (Admin + Public — P0-02 Password & Library Policy Enforced!)
// =============================================================================

#[derive(sqlx::FromRow)]
struct FullEmbyInviteRow {
    code: String,
    token_prefix: String,
    expires_at: String,
    max_uses: i64,
    used_count: i64,
    group_id: String,
    library_scope: String,
    allowed_library_ids_json: String,
    allowed_library_names_json: String,
    account_valid_days: i64,
    account_expiry_date: Option<String>,
    inviter_emby_user_id: String,
    invitee_emby_user_id: String,
    invitee_emby_user_name: String,
    note: String,
    is_active: bool,
    created_by: String,
    created_at: String,
    used_at: Option<String>,
}

fn compute_invite_status(inv: &FullEmbyInviteRow) -> &'static str {
    if inv.max_uses > 0 && inv.used_count >= inv.max_uses {
        return "used";
    }
    if !inv.is_active {
        return "revoked";
    }
    if !inv.expires_at.trim().is_empty()
        && hexgate_db::is_timestamp_due(&inv.expires_at, Utc::now())
    {
        return "expired";
    }
    "active"
}

fn parse_string_vec_json(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw.trim()).unwrap_or_default()
}

fn invite_row_to_view(inv: &FullEmbyInviteRow) -> Value {
    let status = compute_invite_status(inv);
    let remaining = (inv.max_uses - inv.used_count).max(0);
    let scope = if inv.library_scope.trim().eq_ignore_ascii_case("selected") {
        "selected"
    } else {
        "all"
    };
    let lib_ids = parse_string_vec_json(&inv.allowed_library_ids_json);
    let lib_names = parse_string_vec_json(&inv.allowed_library_names_json);
    json!({
        "code": inv.code,
        "token_prefix": inv.token_prefix,
        "status": status,
        "valid": status == "active",
        "expires_at": inv.expires_at,
        "max_uses": inv.max_uses,
        "used_count": inv.used_count,
        "remaining_uses": remaining,
        "group_id": inv.group_id,
        "library_scope": scope,
        "allowed_library_ids": lib_ids,
        "allowed_library_names": lib_names,
        "account_valid_days": inv.account_valid_days,
        "account_expiry_date": inv.account_expiry_date,
        "inviter_emby_user_id": inv.inviter_emby_user_id,
        "invitee_emby_user_id": inv.invitee_emby_user_id,
        "invitee_emby_user_name": inv.invitee_emby_user_name,
        "note": inv.note,
        "is_active": inv.is_active,
        "created_by": inv.created_by,
        "created_at": inv.created_at,
        "used_at": inv.used_at,
    })
}

/// Admin-only lookup by non-secret display identifier `code`.
async fn load_invite_by_code(
    state: &AppState,
    code: &str,
) -> Result<Option<FullEmbyInviteRow>, String> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    sqlx::query_as::<_, FullEmbyInviteRow>(
        r#"SELECT code, token_prefix, expires_at, max_uses, used_count, group_id,
                  library_scope, allowed_library_ids_json, allowed_library_names_json,
                  account_valid_days, account_expiry_date, inviter_emby_user_id,
                  invitee_emby_user_id, invitee_emby_user_name, note, is_active,
                  created_by, created_at, used_at
           FROM emby_invites
           WHERE code = ?
           LIMIT 1"#,
    )
    .bind(trimmed)
    .fetch_optional(state.store.pool())
    .await
    .map_err(|e| e.to_string())
}

/// Public-only lookup strictly by SHA-256 `token_hash` (P0-7: requires `raw_token.len() >= 8`
/// and NEVER accepts plaintext display `code`).
async fn load_invite_by_token_hash(
    state: &AppState,
    raw_token: &str,
) -> Result<Option<FullEmbyInviteRow>, String> {
    let trimmed = raw_token.trim();
    if trimmed.len() < 8 {
        return Ok(None);
    }
    let token_hash = hash_invite_token(trimmed);
    sqlx::query_as::<_, FullEmbyInviteRow>(
        r#"SELECT code, token_prefix, expires_at, max_uses, used_count, group_id,
                  library_scope, allowed_library_ids_json, allowed_library_names_json,
                  account_valid_days, account_expiry_date, inviter_emby_user_id,
                  invitee_emby_user_id, invitee_emby_user_name, note, is_active,
                  created_by, created_at, used_at
           FROM emby_invites
           WHERE token_hash <> '' AND token_hash = ?
           LIMIT 1"#,
    )
    .bind(&token_hash)
    .fetch_optional(state.store.pool())
    .await
    .map_err(|e| e.to_string())
}

async fn list_invites(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let rows = sqlx::query_as::<_, FullEmbyInviteRow>(
        r#"SELECT code, token_prefix, expires_at, max_uses, used_count, group_id,
                  library_scope, allowed_library_ids_json, allowed_library_names_json,
                  account_valid_days, account_expiry_date, inviter_emby_user_id,
                  invitee_emby_user_id, invitee_emby_user_name, note, is_active,
                  created_by, created_at, used_at
           FROM emby_invites
           ORDER BY created_at DESC
           LIMIT 200"#,
    )
    .fetch_all(state.store.pool())
    .await;

    match rows {
        Ok(list) => {
            let views: Vec<Value> = list.iter().map(invite_row_to_view).collect();
            Json(json!({ "items": views, "total": views.len() })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct CreateInviteReq {
    #[serde(default = "default_one")]
    max_uses: i64,
    #[serde(default = "default_24", alias = "expires_in_hours")]
    valid_hours: i64,
    #[serde(default)]
    account_valid_days: i64,
    #[serde(default)]
    account_expiry_date: Option<String>,
    #[serde(default)]
    group_id: String,
    #[serde(default)]
    library_scope: String,
    #[serde(default)]
    allowed_library_ids: Vec<String>,
    #[serde(default)]
    allowed_library_names: Vec<String>,
    #[serde(default)]
    note: String,
}

fn default_one() -> i64 {
    1
}
fn default_24() -> i64 {
    24
}

async fn create_invite(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<CreateInviteReq>,
) -> Response {
    let expires_hours = req.valid_hours.clamp(1, 720);
    let max_uses = req.max_uses.clamp(1, 50);
    let scope = {
        let s = req.library_scope.trim().to_ascii_lowercase();
        if s.is_empty() { "all".to_owned() } else { s }
    };
    if scope != "all" && scope != "selected" {
        return api_err(
            StatusCode::BAD_REQUEST,
            "library_scope 仅支持 all 或 selected",
        );
    }

    let mut clean_ids = Vec::new();
    let mut clean_names = Vec::new();
    let mut seen = HashSet::new();
    for (idx, raw_id) in req.allowed_library_ids.iter().enumerate() {
        let id = raw_id.trim();
        if id.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        clean_ids.push(id.to_owned());
        let name = req
            .allowed_library_names
            .get(idx)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        clean_names.push(name.to_owned());
    }
    if scope == "selected" && clean_ids.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "指定媒体库模式必须至少选择一个媒体库",
        );
    }

    let raw_token = generate_invite_token();
    let code = generate_invite_code();
    let token_hash = hash_invite_token(&raw_token);
    let token_prefix: String = raw_token.chars().take(8).collect();
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let expires_at = (now + ChronoDuration::hours(expires_hours)).to_rfc3339();
    let ids_json = serde_json::to_string(&clean_ids).unwrap_or_else(|_| "[]".into());
    let names_json = serde_json::to_string(&clean_names).unwrap_or_else(|_| "[]".into());
    let account_expiry_date = match req
        .account_expiry_date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw_date) => {
            if raw_date.len() != 10
                || chrono::NaiveDate::parse_from_str(raw_date, "%Y-%m-%d").is_err()
            {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    "账号到期日期格式错误，应为 YYYY-MM-DD",
                );
            }
            Some(raw_date.to_owned())
        }
        None => None,
    };

    let insert_res = sqlx::query(
        r#"INSERT INTO emby_invites
           (code, token_hash, token_prefix, expires_at, max_uses, used_count, group_id,
            library_scope, allowed_library_ids_json, allowed_library_names_json,
            account_valid_days, account_expiry_date, inviter_emby_user_id, note,
            is_active, created_by, created_at, updated_at)
           VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, '', ?, 1, ?, ?, ?)"#,
    )
    .bind(&code)
    .bind(&token_hash)
    .bind(&token_prefix)
    .bind(&expires_at)
    .bind(max_uses)
    .bind(req.group_id.trim())
    .bind(&scope)
    .bind(&ids_json)
    .bind(&names_json)
    .bind(req.account_valid_days.max(0))
    .bind(&account_expiry_date)
    .bind(req.note.trim())
    .bind(&claims.sub)
    .bind(&now_iso)
    .bind(&now_iso)
    .execute(state.store.pool())
    .await;

    if let Err(e) = insert_res {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let view = match load_invite_by_code(&state, &code).await {
        Ok(Some(row)) => invite_row_to_view(&row),
        _ => json!({ "code": code, "status": "active" }),
    };

    let invite_path = format!("/invite/{raw_token}");
    let public_base = {
        let cfg = state.config.read();
        let host = if !cfg.system.public_host.trim().is_empty() {
            cfg.system.public_host.trim().to_owned()
        } else {
            cfg.system.host.trim().to_owned()
        };
        if host.is_empty() {
            String::new()
        } else if host.starts_with("http://") || host.starts_with("https://") {
            host.trim_end_matches('/').to_owned()
        } else {
            format!("http://{}", host.trim_end_matches('/'))
        }
    };
    let invite_url = if public_base.is_empty() {
        invite_path.clone()
    } else {
        format!("{public_base}{invite_path}")
    };

    state.emit_topic_event("emby", json!({ "invite_created": code }));
    Json(json!({
        "code": code,
        "data": view,
        "invite_token": raw_token,
        "invite_path": invite_path,
        "invite_url": invite_url,
        "message": "邀请链接已生成",
    }))
    .into_response()
}

async fn delete_invite(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(code): AxumPath<String>,
) -> Response {
    match state.services.monitor.delete_invite(&code).await {
        Ok(n) => {
            state.emit_topic_event("emby", json!({ "invite_deleted": code }));
            Json(json!({ "deleted": n })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn inspect_public_invite(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AxumPath(token): AxumPath<String>,
) -> Response {
    let client_ip = extract_client_ip(&state.config.read(), &headers, peer);
    if let Err(rej) = state.rate_limiter.check_public(&client_ip, 30) {
        return rej.into_response();
    }

    let inv = match load_invite_by_token_hash(&state, &token).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "valid": false,
                    "status": "invalid",
                    "error": "邀请链接无效或不存在",
                })),
            )
                .into_response();
        }
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };

    let status = compute_invite_status(&inv);
    let remaining = (inv.max_uses - inv.used_count).max(0);
    let scope = if inv.library_scope.trim().eq_ignore_ascii_case("selected") {
        "selected"
    } else {
        "all"
    };
    let emby_url = state.config.read().emby.url.clone();

    // P0-7: NEVER expose internal invite `code` on public inspection endpoint.
    Json(json!({
        "valid": status == "active",
        "status": status,
        "expires_at": inv.expires_at,
        "remaining_uses": remaining,
        "max_uses": inv.max_uses,
        "library_scope": scope,
        "allowed_library_ids": parse_string_vec_json(&inv.allowed_library_ids_json),
        "allowed_library_names": parse_string_vec_json(&inv.allowed_library_names_json),
        "account_valid_days": inv.account_valid_days,
        "account_expiry_date": inv.account_expiry_date,
        "note": inv.note,
        "emby_url": emby_url,
    }))
    .into_response()
}

fn is_valid_invite_username(name: &str) -> bool {
    let count = name.chars().count();
    if !(2..=40).contains(&count) {
        return false;
    }
    name.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '.' | '_' | '-')
            || ('\u{4E00}'..='\u{9FFF}').contains(&c)
    })
}

#[derive(Deserialize)]
struct RegisterInviteReq {
    username: String,
    #[serde(default)]
    password: String,
}

fn allow_local_test_invite_provisioning(cfg: &EmbyConfig) -> bool {
    let explicit = cfg
        .extra
        .get("allow_local_test_invite")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    #[cfg(test)]
    {
        if explicit {
            return true;
        }
        let u = cfg.url.trim().to_ascii_lowercase();
        !u.is_empty()
            && cfg.api_key.trim().is_empty()
            && (u.starts_with("http://127.0.0.1:") || u.starts_with("http://localhost:"))
    }
    #[cfg(not(test))]
    {
        explicit
    }
}

async fn release_claimed_invite_slot(state: &AppState, code: &str) {
    let now_iso = Utc::now().to_rfc3339();
    let _ = sqlx::query(
        r#"UPDATE emby_invites
           SET used_count = CASE WHEN used_count > 0 THEN used_count - 1 ELSE 0 END,
               is_active = 1,
               updated_at = ?
           WHERE code = ?"#,
    )
    .bind(&now_iso)
    .bind(code)
    .execute(state.store.pool())
    .await;
}

/// **P0-02 & Audit 6.6 FIX**:
/// - Enforce non-empty password (6..=128 chars).
/// - Reject registration with `503 Service Unavailable` when Emby server is not configured.
/// - Atomically claim an invite use slot (`UPDATE emby_invites SET used_count = used_count + 1
///   WHERE code = ? AND is_active = 1 AND (max_uses <= 0 OR used_count < max_uses)`) BEFORE
///   remote Emby provisioning so concurrent registrations can NEVER exceed `max_uses`, and
///   release the slot + roll back the remote Emby user if any provisioning step fails!
async fn register_public_invite(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AxumPath(token): AxumPath<String>,
    Json(req): Json<RegisterInviteReq>,
) -> Response {
    let client_ip = extract_client_ip(&state.config.read(), &headers, peer);
    if let Err(rej) = state.rate_limiter.check_public(&client_ip, 15) {
        return rej.into_response();
    }

    let username = req.username.trim();
    if !is_valid_invite_username(username) {
        return api_err(
            StatusCode::BAD_REQUEST,
            "用户名需为 2-40 位字母、数字、汉字或 ._-".to_owned(),
        );
    }
    let password = req.password.trim();
    if password.len() < 6 || password.len() > 128 {
        return api_err(
            StatusCode::BAD_REQUEST,
            "密码不能为空且长度须在 6-128 位之间",
        );
    }

    let (emby_cfg, reserved_names) = {
        let cfg = state.config.read();
        let mut reserved = Vec::new();
        let admin_u = cfg.server.admin_username.trim();
        if !admin_u.is_empty() {
            reserved.push(admin_u.to_owned());
        }
        if let Some(ref admin) = cfg.admin {
            let u = admin.user.trim();
            if !u.is_empty() && !reserved.iter().any(|x| x.eq_ignore_ascii_case(u)) {
                reserved.push(u.to_owned());
            }
        }
        (cfg.emby.clone(), reserved)
    };
    let host_users = state.host_users();
    let emby_client = if host_users.is_none() {
        state.shared_emby_client_for(&emby_cfg)
    } else {
        None
    };
    if host_users.is_none()
        && emby_client.is_none()
        && !allow_local_test_invite_provisioning(&emby_cfg)
    {
        return api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "管理员尚未配置 Emby 服务器",
        );
    }

    // P0-7: Strictly require raw_token >= 8 chars and look up ONLY by `token_hash`.
    let inv = match load_invite_by_token_hash(&state, &token).await {
        Ok(Some(r)) => r,
        Ok(None) => return api_err(StatusCode::NOT_FOUND, "邀请链接无效或不存在"),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let status = compute_invite_status(&inv);
    if status != "active" {
        return api_err(StatusCode::GONE, format!("邀请链接不可用 ({status})"));
    }

    // P0-7: Reject built-in and configured admin reserved usernames (case-insensitive).
    if hexgate_services::is_reserved_username(username, &reserved_names) {
        return api_err(StatusCode::CONFLICT, "该用户名已被占用，请更换用户名");
    }

    // Reject duplicate local username before claiming slot
    let local_dup: Option<(i64,)> = match sqlx::query_as(
        "SELECT id FROM emby_user_accounts WHERE LOWER(TRIM(emby_user_name)) = LOWER(?) LIMIT 1",
    )
    .bind(username)
    .fetch_optional(state.store.pool())
    .await
    {
        Ok(row) => row,
        Err(e) => {
            return api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("检查本地账户记录失败: {e}"),
            );
        }
    };
    if local_dup.is_some() {
        return api_err(StatusCode::CONFLICT, "该用户名已被占用，请更换用户名");
    }

    // P0-7: Fail closed with 502 Bad Gateway when host/Emby lookup fails (NEVER silently pass).
    if let Some(ref host) = host_users {
        match host.find_user_by_name(username).await {
            Ok(Some(_)) => {
                return api_err(StatusCode::CONFLICT, "该用户名已存在，请更换用户名");
            }
            Ok(None) => {}
            Err(e) => {
                return api_err(
                    StatusCode::BAD_GATEWAY,
                    format!("检查用户名可用性失败: {e}"),
                );
            }
        }
    } else if let Some(ref client) = emby_client {
        let existing_users = match client.list_users().await {
            Ok(users) => users,
            Err(e) => {
                return api_err(
                    StatusCode::BAD_GATEWAY,
                    format!("检查 Emby 用户名可用性失败: {e}"),
                );
            }
        };
        if existing_users
            .iter()
            .any(|u| u.name.trim().eq_ignore_ascii_case(username))
        {
            return api_err(StatusCode::CONFLICT, "该 Emby 用户名已存在，请更换用户名");
        }
    }

    // Atomically validate expiry (via compat parser for Go/GORM timestamps) and increment
    // `used_count` inside an IMMEDIATE transaction BEFORE remote provisioning (Audit 6.6 & D5-P2-7).
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let claim_res: Result<u64, String> = async {
        let mut tx = state
            .store
            .begin_immediate()
            .await
            .map_err(|e| e.to_string())?;
        let current_exp: Option<(String,)> =
            sqlx::query_as("SELECT expires_at FROM emby_invites WHERE code = ? LIMIT 1")
                .bind(&inv.code)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        let Some((raw_expires_at,)) = current_exp else {
            return Ok(0);
        };
        let trimmed_exp = raw_expires_at.trim();
        if !trimmed_exp.is_empty()
            && hexgate_db::parse_compat_timestamp(trimmed_exp).is_some_and(|dt| dt <= now)
        {
            return Ok(0);
        }
        let r = sqlx::query(
            r#"UPDATE emby_invites
               SET used_count = used_count + 1,
                   is_active = CASE WHEN max_uses > 0 AND used_count + 1 >= max_uses THEN 0 ELSE is_active END,
                   used_at = ?,
                   updated_at = ?
               WHERE code = ?
                 AND is_active = 1
                 AND (max_uses <= 0 OR used_count < max_uses)"#,
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .bind(&inv.code)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(r.rows_affected())
    }
    .await;
    let claimed = match claim_res {
        Ok(n) => n,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    if claimed == 0 {
        return api_err(StatusCode::GONE, "该邀请链接已用完、过期或已失效");
    }

    let enable_all_folders = !inv.library_scope.trim().eq_ignore_ascii_case("selected");
    let allowed_lib_ids = parse_string_vec_json(&inv.allowed_library_ids_json);
    let allowed_lib_names = parse_string_vec_json(&inv.allowed_library_names_json);

    let created_remote_id = if let Some(ref host) = host_users {
        match host
            .create_user(HostProvisionUserRequest {
                username: username.to_owned(),
                password: password.to_owned(),
                display_name: Some(username.to_owned()),
                is_admin: false,
                all_libraries_allowed: enable_all_folders,
                allowed_library_ids: allowed_lib_ids.clone(),
            })
            .await
        {
            Ok(u) => Some(u.id),
            Err(e) => {
                release_claimed_invite_slot(&state, &inv.code).await;
                return api_err(StatusCode::BAD_GATEWAY, format!("创建账号失败: {e}"));
            }
        }
    } else if let Some(ref client) = emby_client {
        // Step 1 & 2: `/Users/New` + `/Users/{id}/Password` (auto-rolls back on password error)
        let emby_user = match client.create_user(username, password).await {
            Ok(u) => u,
            Err(e) => {
                release_claimed_invite_slot(&state, &inv.code).await;
                return api_err(StatusCode::BAD_GATEWAY, format!("创建 Emby 账号失败: {e}"));
            }
        };

        // Step 3: Apply invite library policy `/Users/{id}/Policy` (auto-rollback on error!)
        if let Err(e) = client
            .set_user_library_policy(&emby_user.id, enable_all_folders, &allowed_lib_ids)
            .await
        {
            rollback_provisioned_emby_user(&emby_cfg, &emby_user.id).await;
            release_claimed_invite_slot(&state, &inv.code).await;
            return api_err(
                StatusCode::BAD_GATEWAY,
                format!("设置 Emby 媒体库权限失败，已回滚: {e}"),
            );
        }
        Some(emby_user.id)
    } else {
        None
    };

    let emby_user_id = created_remote_id
        .clone()
        .unwrap_or_else(|| format!("usr_{}", &Uuid::now_v7().simple().to_string()[..12]));
    let final_expiry = if let Some(ref explicit_exp) = inv.account_expiry_date
        && !explicit_exp.trim().is_empty()
    {
        Some(explicit_exp.trim().to_owned())
    } else if inv.account_valid_days > 0 {
        Some((now + ChronoDuration::days(inv.account_valid_days)).to_rfc3339())
    } else {
        None
    };

    let persist_res: Result<(), String> = async {
        let mut tx = state
            .store
            .begin_immediate()
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(
            r#"INSERT INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, expires_at, inviter_emby_user_id, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&emby_user_id)
        .bind(username)
        .bind(username)
        .bind(&final_expiry)
        .bind(&inv.inviter_emby_user_id)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        if !inv.group_id.trim().is_empty() {
            sqlx::query(
                "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
            )
            .bind(inv.group_id.trim())
            .bind(&emby_user_id)
            .bind(&now_iso)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }

        sqlx::query(
            "UPDATE emby_invites SET invitee_emby_user_id = ?, invitee_emby_user_name = ?, updated_at = ? WHERE code = ?",
        )
        .bind(&emby_user_id)
        .bind(username)
        .bind(&now_iso)
        .bind(&inv.code)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;

    if let Err(e) = persist_res {
        if let Some(ref rid) = created_remote_id {
            if let Some(ref host) = host_users {
                let _ = host.rollback_provisioned_user(rid).await;
            } else {
                rollback_provisioned_emby_user(&emby_cfg, rid).await;
            }
        }
        release_claimed_invite_slot(&state, &inv.code).await;
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }

    state.emit_system_log(
        "info",
        "emby",
        format!("用户「{username}」通过邀请链接 {} 完成注册", inv.code),
        Some(json!({
            "action": "emby.invite.register",
            "invite_code": inv.code,
            "user_id": emby_user_id,
            "client_ip": client_ip,
        })),
    );
    state.emit_topic_event("emby", json!({ "invite_registered": emby_user_id }));

    Json(json!({
        "message": "Emby 账号注册成功",
        "user_id": emby_user_id,
        "username": username,
        "emby_user_id": emby_user_id,
        "emby_user_name": username,
        "emby_url": emby_cfg.url,
        "library_scope": if enable_all_folders { "all" } else { "selected" },
        "allowed_library_names": allowed_lib_names,
        "account_expiry_date": final_expiry,
    }))
    .into_response()
}

// =============================================================================
// Media Segments, Config, Recheck, Circuit Breakers & Season Intro Marks
// =============================================================================

/// Enrich an episode's `SegmentItemMeta` with parent-series `ProviderIds` via
/// `MediaSegmentsService::resolve_episode_external_ids` whenever direct IMDb/TMDB IDs are absent.
async fn enrich_segment_meta_with_parent_ids(state: &AppState, meta: &mut SegmentItemMeta) -> bool {
    if let Some(catalog) = state.host_catalog()
        && !meta.item_id.trim().is_empty()
        && let Ok(Some(host_meta)) = catalog.get_item_segment_metadata(meta.item_id.trim()).await
    {
        if meta.series_id.trim().is_empty()
            && let Some(sid) = host_meta.series_id
        {
            meta.series_id = sid;
        }
        if meta.series_name.trim().is_empty()
            && let Some(sname) = host_meta.series_name
        {
            meta.series_name = sname;
        }
        if meta.season_number <= 0
            && let Some(sn) = host_meta.season_number
        {
            meta.season_number = i64::from(sn);
        }
        if meta.episode_number <= 0
            && let Some(en) = host_meta.episode_number
        {
            meta.episode_number = i64::from(en);
        }
        if meta.imdb_id.trim().is_empty()
            && let Some(imdb) = host_meta.series_imdb_id.or(host_meta.imdb_id)
        {
            meta.imdb_id = normalize_imdb_id(&imdb);
        }
        if meta.tmdb_id <= 0
            && let Some(tmdb) = host_meta.series_tmdb_id.or(host_meta.tmdb_id)
        {
            meta.tmdb_id = tmdb;
        }
        if meta.run_time_ms <= 0
            && let Some(ticks) = host_meta.runtime_ticks
        {
            meta.run_time_ms = ticks / 10_000;
        }
        return !meta.imdb_id.is_empty() || meta.tmdb_id > 0 || meta.tvdb_id > 0;
    }
    let emby_cfg = state.config.read().emby.clone();
    let Some(client) = state.shared_emby_client_for(&emby_cfg) else {
        return false;
    };
    if !emby_cfg.url.trim().is_empty() && !emby_cfg.api_key.trim().is_empty() {
        state.services.segments.update_emby_config(emby_cfg);
    }

    let mut detail = if !meta.item_id.trim().is_empty() {
        match client.get_item_detail(meta.item_id.trim()).await {
            Ok(Some(d)) => d,
            _ => {
                let mut pids = HashMap::new();
                if !meta.imdb_id.trim().is_empty() {
                    pids.insert("Imdb".into(), meta.imdb_id.trim().to_owned());
                }
                if meta.tmdb_id > 0 {
                    pids.insert("Tmdb".into(), meta.tmdb_id.to_string());
                }
                if meta.tvdb_id > 0 {
                    pids.insert("Tvdb".into(), meta.tvdb_id.to_string());
                }
                EmbyItemDetail {
                    id: meta.item_id.clone(),
                    name: meta.episode_name.clone(),
                    item_type: if meta.item_type.is_empty() {
                        "Episode".into()
                    } else {
                        meta.item_type.clone()
                    },
                    series_id: meta.series_id.clone(),
                    series_name: meta.series_name.clone(),
                    parent_index_number: meta.season_number,
                    index_number: meta.episode_number,
                    provider_ids: pids,
                    run_time_ticks: meta.run_time_ms.saturating_mul(10_000),
                    ..Default::default()
                }
            }
        }
    } else if !meta.series_id.trim().is_empty() {
        EmbyItemDetail {
            series_id: meta.series_id.clone(),
            series_name: meta.series_name.clone(),
            item_type: "Episode".into(),
            ..Default::default()
        }
    } else {
        return false;
    };
    if detail.series_id.trim().is_empty() && !meta.series_id.trim().is_empty() {
        detail.series_id = meta.series_id.trim().to_owned();
    }

    let mut changed = false;
    if meta.series_id.trim().is_empty() && !detail.series_id.trim().is_empty() {
        meta.series_id = detail.series_id.trim().to_owned();
        changed = true;
    }
    if meta.series_name.trim().is_empty() && !detail.series_name.trim().is_empty() {
        meta.series_name = detail.series_name.trim().to_owned();
        changed = true;
    }
    if meta.episode_name.trim().is_empty() && !detail.name.trim().is_empty() {
        meta.episode_name = detail.name.trim().to_owned();
        changed = true;
    }
    if meta.season_number <= 0 && detail.parent_index_number > 0 {
        meta.season_number = detail.parent_index_number;
        changed = true;
    }
    if meta.episode_number <= 0 && detail.index_number > 0 {
        meta.episode_number = detail.index_number;
        changed = true;
    }
    if meta.run_time_ms <= 0 && detail.run_time_ticks > 0 {
        meta.run_time_ms = detail.run_time_ticks / 10_000;
        changed = true;
    }

    if let Ok(resolved) = state
        .services
        .segments
        .resolve_episode_external_ids(&detail)
        .await
    {
        if !resolved.imdb_id.is_empty() && meta.imdb_id != resolved.imdb_id {
            meta.imdb_id = resolved.imdb_id;
            changed = true;
        }
        if resolved.tmdb_id > 0 && meta.tmdb_id != resolved.tmdb_id {
            meta.tmdb_id = resolved.tmdb_id;
            changed = true;
        }
        if resolved.tvdb_id > 0 && meta.tvdb_id != resolved.tvdb_id {
            meta.tvdb_id = resolved.tvdb_id;
            changed = true;
        }
    }

    if changed {
        meta.series_key.clear();
        meta.series_key = meta.canonical_series_key();
    }
    changed
}

#[derive(Deserialize, Default)]
struct SegmentsGetQuery {
    #[serde(default)]
    item_id: String,
    #[serde(default)]
    item_ids: String,
    #[serde(default)]
    series_id: String,
    #[serde(default)]
    series_name: String,
    #[serde(default)]
    episode_name: String,
    #[serde(default)]
    imdb_id: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    season_number: i64,
    #[serde(default)]
    episode_number: i64,
    #[serde(default)]
    status: Option<String>,
    #[serde(default, alias = "query")]
    q: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

async fn emby_segments_get(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<SegmentsGetQuery>,
) -> Response {
    if !q.item_ids.trim().is_empty() {
        let ids: Vec<String> = q
            .item_ids
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        return match state.services.segments.get_segments_batch(&ids).await {
            Ok(map) => Json(json!({
                "items": map,
                "total_items": map.len(),
                "requested": ids.len(),
            }))
            .into_response(),
            Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    if !q.item_id.trim().is_empty() {
        let lookup = SegmentLookupQuery {
            item_id: q.item_id.trim().to_owned(),
            series_id: q.series_id,
            series_name: q.series_name,
            episode_name: q.episode_name,
            imdb_id: q.imdb_id,
            tmdb_id: q.tmdb_id,
            season_number: q.season_number,
            episode_number: q.episode_number,
        };
        return match state.services.segments.get_or_fetch(&lookup).await {
            Ok(segs) => Json(json!({
                "items": segs,
                "total": segs.len(),
                "item_id": lookup.item_id,
            }))
            .into_response(),
            Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    let limit = q.limit.unwrap_or(80).clamp(1, 200);
    let offset = q.offset.unwrap_or(0).max(0);
    let db_q = MediaSegmentQuery {
        status: q.status,
        query: q.q,
        limit: Some(limit),
        offset: Some(offset),
    };
    match state.store.query_media_segments(&db_q).await {
        Ok((items, total)) => Json(json!({
            "items": items,
            "total": total,
            "limit": limit,
            "offset": offset,
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct SegmentsBatchReq {
    #[serde(default, alias = "ids")]
    item_ids: Vec<String>,
}

/// Batch segment lookup (`POST /api/segments/batch` & `POST /api/emby/segments/batch`)
/// backed by `MediaSegmentsService::get_segments_batch` (L1 TTL cache + chunked SQL batching).
async fn emby_segments_batch(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<SegmentsBatchReq>,
) -> Response {
    let clean_ids: Vec<String> = req
        .item_ids
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if clean_ids.is_empty() {
        return Json(json!({
            "items": {},
            "total_items": 0,
            "requested": 0,
        }))
        .into_response();
    }
    match state.services.segments.get_segments_batch(&clean_ids).await {
        Ok(map) => Json(json!({
            "items": map,
            "total_items": map.len(),
            "requested": clean_ids.len(),
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn emby_segments_save(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(row): Json<MediaSegmentRow>,
) -> Response {
    match state.services.segments.save_manual_segment(&row).await {
        Ok(()) => {
            state.emit_topic_event("emby", json!({ "segment_saved": row.item_id }));
            Json(json!({ "saved": true })).into_response()
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn build_circuit_views(state: &AppState) -> Vec<Value> {
    let seg_cfg = state.config.read().emby.media_segments.clone();
    let db_states: HashMap<String, hexgate_db::SegmentSourceCircuitStateRow> = state
        .services
        .segments
        .list_circuit_states()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.source.to_ascii_lowercase(), s))
        .collect();
    let now = Utc::now();

    let sources = [
        ("introdb", seg_cfg.enabled && seg_cfg.introdb_enabled),
        ("todb", seg_cfg.is_todb_enabled()),
    ];
    let mut views = Vec::with_capacity(sources.len());
    for (src, enabled) in sources {
        if let Some(st) = db_states.get(src) {
            let open_dt = st
                .open_until
                .as_deref()
                .and_then(hexgate_db::parse_compat_timestamp);
            let rem_secs = open_dt
                .map(|dt| (dt - now).num_seconds().max(0))
                .unwrap_or(0);
            views.push(json!({
                "source": src,
                "enabled": enabled,
                "is_open": rem_secs > 0,
                "category": st.category,
                "consecutive_failures": st.consecutive_failures,
                "open_until": st.open_until,
                "remaining_seconds": rem_secs,
                "last_error": st.last_error,
                "last_status_code": st.last_status_code,
                "last_failure_at": st.last_failure_at,
                "last_success_at": st.last_success_at,
            }));
        } else {
            views.push(json!({
                "source": src,
                "enabled": enabled,
                "is_open": false,
                "category": "",
                "consecutive_failures": 0,
                "open_until": Value::Null,
                "remaining_seconds": 0,
                "last_error": "",
                "last_status_code": 0,
            }));
        }
    }
    views
}

fn segment_config_view(cfg: &hexgate_core::MediaSegmentsConfig) -> Value {
    json!({
        "enabled": cfg.enabled,
        "introdb_enabled": cfg.enabled && cfg.introdb_enabled,
        "introdb_base_url": cfg.effective_introdb_base_url(),
        "todb_enabled": cfg.is_todb_enabled(),
        "todb_base_url": cfg.effective_theintrodb_base_url(),
        "todb_api_key_set": !cfg.todb_api_key.trim().is_empty(),
        "merge_chapters": cfg.enabled && cfg.merge_chapters,
        "use_proxy": cfg.use_proxy,
    })
}

async fn emby_segments_status(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let stats = match state.store.get_media_segment_stats().await {
        Ok(s) => s,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let circuits = build_circuit_views(&state).await;
    let queue = state
        .store
        .list_segment_backfill_queue(30)
        .await
        .unwrap_or_default();
    let seg_cfg = state.config.read().emby.media_segments.clone();
    let open_circuits: Vec<String> = circuits
        .iter()
        .filter(|c| c.get("is_open").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|c| c.get("source").and_then(Value::as_str).map(str::to_owned))
        .collect();
    Json(json!({
        "stats": stats,
        "circuits": circuits,
        "queue": queue,
        "config": segment_config_view(&seg_cfg),
        "total_segments": stats.total_segments,
        "total_season_marks": stats.manual_marks,
        "open_circuits": open_circuits,
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct SegmentConfigPatchReq {
    enabled: Option<bool>,
    introdb_enabled: Option<bool>,
    introdb_base_url: Option<String>,
    todb_enabled: Option<bool>,
    todb_base_url: Option<String>,
    todb_api_key: Option<String>,
    merge_chapters: Option<bool>,
    use_proxy: Option<bool>,
}

async fn emby_segments_config_put(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<SegmentConfigPatchReq>,
) -> Response {
    let mut next = state.config.read().clone();
    if let Some(v) = req.enabled {
        next.emby.media_segments.enabled = v;
    }
    if let Some(v) = req.introdb_enabled {
        next.emby.media_segments.introdb_enabled = v;
    }
    if let Some(v) = req.introdb_base_url {
        next.emby.media_segments.introdb_base_url = v.trim().to_owned();
    }
    if let Some(v) = req.todb_enabled {
        next.emby.media_segments.todb_enabled = v;
    }
    if let Some(v) = req.todb_base_url {
        next.emby.media_segments.theintrodb_base_url = v.trim().to_owned();
    }
    if let Some(v) = req.todb_api_key {
        let trimmed = v.trim();
        if !trimmed.contains("***") {
            next.emby.media_segments.todb_api_key = trimmed.to_owned();
        }
    }
    if let Some(v) = req.merge_chapters {
        next.emby.media_segments.merge_chapters = v;
    }
    if let Some(v) = req.use_proxy {
        next.emby.media_segments.use_proxy = v;
    }
    let view = segment_config_view(&next.emby.media_segments);
    match state.persist_config(None, next) {
        Ok(rev) => {
            state.emit_topic_event("emby", json!({ "segments_config_updated": true }));
            Json(json!({ "ok": true, "config": view, "revision": rev })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct SegmentItemsParams {
    #[serde(default)]
    status: Option<String>,
    #[serde(default, alias = "query")]
    q: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

async fn emby_segments_items(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(p): Query<SegmentItemsParams>,
) -> Response {
    let limit = p.limit.unwrap_or(80).clamp(1, 200);
    let offset = p.offset.unwrap_or(0).max(0);
    let q = MediaSegmentQuery {
        status: p.status,
        query: p.q,
        limit: Some(limit),
        offset: Some(offset),
    };
    match state.store.query_media_segments(&q).await {
        Ok((items, total)) => Json(json!({
            "items": items,
            "total": total,
            "limit": limit,
            "offset": offset,
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct RecheckReq {
    #[serde(default)]
    item_id: String,
    #[serde(default)]
    item_ids: Vec<String>,
    #[serde(default)]
    anomalies_only: bool,
    #[serde(default)]
    missing_only: bool,
    #[serde(default)]
    series_id: String,
    #[serde(default)]
    series_name: String,
    #[serde(default)]
    episode_name: String,
    #[serde(default)]
    imdb_id: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    tvdb_id: i64,
    #[serde(default)]
    season_number: i64,
    #[serde(default)]
    episode_number: i64,
    #[serde(default)]
    run_time_ms: i64,
}

fn map_recheck_error(err: HexError) -> Response {
    match err {
        HexError::InvalidInput(msg) => api_err(StatusCode::BAD_REQUEST, msg),
        HexError::Upstream { code: 503, message } => {
            api_err(StatusCode::SERVICE_UNAVAILABLE, message)
        }
        other => api_err(StatusCode::BAD_GATEWAY, other.to_string()),
    }
}

/// Safe segment manual recheck wired to `MediaSegmentsService::manual_recheck(&meta)`:
/// fetches upstream FIRST before touching any DB rows so upstream errors or open circuits
/// NEVER destroy existing segment marks!
async fn emby_segments_recheck(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: RecheckReq = if body.is_empty() {
        RecheckReq::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid recheck payload: {e}"),
                );
            }
        }
    };

    let mut targets: Vec<SegmentItemMeta> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut explicit_ids: Vec<String> = Vec::new();
    if !req.item_id.trim().is_empty() && seen_ids.insert(req.item_id.trim().to_owned()) {
        explicit_ids.push(req.item_id.trim().to_owned());
    }
    for raw in &req.item_ids {
        let id = raw.trim();
        if !id.is_empty() && seen_ids.insert(id.to_owned()) {
            explicit_ids.push(id.to_owned());
        }
    }

    let is_explicit = !explicit_ids.is_empty();
    if is_explicit {
        let existing_map = state
            .store
            .list_media_segments_by_item_ids(&explicit_ids)
            .await
            .unwrap_or_default();
        for id in explicit_ids {
            let mut meta = if let Some(first) = existing_map.get(&id).and_then(|v| v.first()) {
                SegmentItemMeta {
                    item_id: id.clone(),
                    item_type: "Episode".into(),
                    series_id: first.series_id.clone(),
                    series_key: first.series_key.clone(),
                    series_name: first.series_name.clone(),
                    episode_name: first.episode_name.clone(),
                    imdb_id: first.imdb_id.clone(),
                    tmdb_id: first.tmdb_id,
                    tvdb_id: 0,
                    season_number: first.season_number,
                    episode_number: first.episode_number,
                    run_time_ms: 0,
                }
            } else {
                SegmentItemMeta {
                    item_id: id.clone(),
                    item_type: "Episode".into(),
                    ..Default::default()
                }
            };
            if !req.series_id.trim().is_empty() {
                meta.series_id = req.series_id.trim().to_owned();
            }
            if !req.series_name.trim().is_empty() {
                meta.series_name = req.series_name.trim().to_owned();
            }
            if !req.episode_name.trim().is_empty() {
                meta.episode_name = req.episode_name.trim().to_owned();
            }
            if !req.imdb_id.trim().is_empty() {
                meta.imdb_id = req.imdb_id.trim().to_owned();
            }
            if req.tmdb_id > 0 {
                meta.tmdb_id = req.tmdb_id;
            }
            if req.tvdb_id > 0 {
                meta.tvdb_id = req.tvdb_id;
            }
            if req.season_number > 0 {
                meta.season_number = req.season_number;
            }
            if req.episode_number > 0 {
                meta.episode_number = req.episode_number;
            }
            if req.run_time_ms > 0 {
                meta.run_time_ms = req.run_time_ms;
            }
            meta.series_key = meta.canonical_series_key();
            targets.push(meta);
        }
    } else {
        let mut status_filters: Vec<&'static str> = Vec::new();
        if req.missing_only {
            status_filters.push("missing");
        }
        if req.anomalies_only || !req.missing_only {
            status_filters.push("anomaly");
        }
        for st_filter in status_filters {
            let (rows, _) = state
                .store
                .query_media_segments(&MediaSegmentQuery {
                    status: Some(st_filter.into()),
                    query: None,
                    limit: Some(200),
                    offset: Some(0),
                })
                .await
                .unwrap_or_default();
            for row in rows {
                if !seen_ids.insert(row.item_id.clone()) {
                    continue;
                }
                targets.push(SegmentItemMeta {
                    item_id: row.item_id,
                    item_type: "Episode".into(),
                    series_id: row.series_id,
                    series_key: row.series_key,
                    series_name: row.series_name,
                    episode_name: row.episode_name,
                    imdb_id: row.imdb_id,
                    tmdb_id: row.tmdb_id,
                    tvdb_id: 0,
                    season_number: row.season_number,
                    episode_number: row.episode_number,
                    run_time_ms: 0,
                });
            }
        }
    }

    if targets.is_empty() {
        return Json(json!({
            "ok": true,
            "rechecked": 0,
            "enqueued": 0,
            "item_ids": [],
            "outcomes": [],
            "message": "暂无需要重检的条目",
        }))
        .into_response();
    }

    // Single explicit item: invalidate L1 cache, resolve missing parent-series ProviderIds,
    // and run `manual_recheck(&meta)` synchronously without destroying existing DB marks on error.
    if is_explicit && targets.len() == 1 {
        let meta = &mut targets[0];
        state.services.segments.invalidate_item_cache(&meta.item_id);
        if !meta.series_id.trim().is_empty() || meta.imdb_id.trim().is_empty() || meta.tmdb_id <= 0
        {
            enrich_segment_meta_with_parent_ids(&state, meta).await;
        }
        return match state.services.segments.manual_recheck(meta).await {
            Ok(outcome) => {
                state.services.segments.invalidate_item_cache(&meta.item_id);
                state.emit_topic_event("emby", json!({ "segments_rechecked": 1 }));
                Json(json!({
                    "ok": true,
                    "rechecked": 1,
                    "enqueued": 1,
                    "item_ids": [&outcome.item_id],
                    "resolved_imdb_id": &meta.imdb_id,
                    "resolved_tmdb_id": meta.tmdb_id,
                    "outcome": &outcome,
                    "outcomes": [&outcome],
                    "message": format!("条目 {} 已完成安全重检（保存 {} 段）", outcome.item_id, outcome.saved_segments),
                }))
                .into_response()
            }
            Err(e) => map_recheck_error(e),
        };
    }

    // Small batch (<= 5): execute `manual_recheck` inline with L1 invalidation + parent ID resolution.
    if targets.len() <= 5 {
        let mut outcomes = Vec::new();
        let mut errors: Vec<Value> = Vec::new();
        let mut rechecked_ids = Vec::new();
        for meta in &mut targets {
            state.services.segments.invalidate_item_cache(&meta.item_id);
            if !meta.series_id.trim().is_empty()
                || meta.imdb_id.trim().is_empty()
                || meta.tmdb_id <= 0
            {
                enrich_segment_meta_with_parent_ids(&state, meta).await;
            }
            match state.services.segments.manual_recheck(meta).await {
                Ok(outcome) => {
                    state.services.segments.invalidate_item_cache(&meta.item_id);
                    rechecked_ids.push(outcome.item_id.clone());
                    outcomes.push(outcome);
                }
                Err(e) => {
                    errors.push(json!({ "item_id": meta.item_id, "error": e.to_string() }));
                }
            }
        }
        if outcomes.is_empty() && !errors.is_empty() {
            let first_err = errors[0]["error"]
                .as_str()
                .unwrap_or("segment recheck failed");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": first_err,
                    "errors": errors,
                })),
            )
                .into_response();
        }
        if !outcomes.is_empty() {
            state.emit_topic_event("emby", json!({ "segments_rechecked": outcomes.len() }));
        }
        return Json(json!({
            "ok": true,
            "rechecked": outcomes.len(),
            "enqueued": outcomes.len(),
            "item_ids": rechecked_ids,
            "outcomes": outcomes,
            "errors": errors,
            "message": format!("已完成 {} 个条目的安全重检", outcomes.len()),
        }))
        .into_response();
    }

    // Larger bulk batch (> 5): run `manual_recheck` asynchronously without pre-clearing DB rows.
    let total_queued = targets.len();
    let queued_ids: Vec<String> = targets.iter().map(|m| m.item_id.clone()).collect();
    let bg_state = state.clone();
    tokio::spawn(async move {
        let mut succeeded = 0usize;
        for mut meta in targets {
            bg_state
                .services
                .segments
                .invalidate_item_cache(&meta.item_id);
            if !meta.series_id.trim().is_empty()
                || meta.imdb_id.trim().is_empty()
                || meta.tmdb_id <= 0
            {
                enrich_segment_meta_with_parent_ids(&bg_state, &mut meta).await;
            }
            match bg_state.services.segments.manual_recheck(&meta).await {
                Ok(_) => {
                    bg_state
                        .services
                        .segments
                        .invalidate_item_cache(&meta.item_id);
                    succeeded += 1;
                }
                Err(e) => {
                    warn!(item_id = %meta.item_id, error = %e, "background safe segment recheck failed (existing rows preserved)");
                }
            }
        }
        if succeeded > 0 {
            bg_state.emit_topic_event("emby", json!({ "segments_rechecked": succeeded }));
        }
    });

    Json(json!({
        "ok": true,
        "enqueued": total_queued,
        "item_ids": queued_ids,
        "message": format!("已提交 {total_queued} 个条目在后台安全重检片头片尾"),
    }))
    .into_response()
}

async fn emby_segments_circuits(_auth: AdminAuth, State(state): State<AppState>) -> Json<Value> {
    let circuits = build_circuit_views(&state).await;
    Json(json!({ "circuits": circuits }))
}

async fn emby_segments_circuit_reset(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(source): AxumPath<String>,
) -> Response {
    let src = source.trim().to_ascii_lowercase();
    if src.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "source is required");
    }
    if let Err(e) = state.services.segments.reset_circuit_persistent(&src).await {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    // Wake backfill worker immediately after resetting a circuit breaker
    let worker = MediaSegmentBackfillWorker::new(state.services.segments.clone());
    tokio::spawn(async move {
        let _ = worker.drain_once(5).await;
    });
    state.emit_topic_event("emby", json!({ "segment_circuit_reset": src }));
    Json(json!({ "ok": true, "reset": src })).into_response()
}

async fn list_season_marks(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.services.segments.list_season_intro_marks().await {
        Ok(marks) => Json(json!({
            "items": marks,
            "total": marks.len(),
        }))
        .into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct ManualItemSegmentInput {
    #[serde(default, alias = "type")]
    segment_type: String,
    #[serde(default)]
    start_ms: i64,
    #[serde(default)]
    end_ms: i64,
}

#[derive(Deserialize, Default)]
struct UpsertSeasonMarkReq {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    item_id: String,
    #[serde(default)]
    series_id: String,
    #[serde(default)]
    series_key: String,
    #[serde(default)]
    series_name: String,
    #[serde(default)]
    episode_name: String,
    #[serde(default)]
    imdb_id: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default = "default_one")]
    season_number: i64,
    #[serde(default = "default_one")]
    from_episode: i64,
    #[serde(default)]
    episode_number: i64,
    #[serde(default)]
    intro_start_ms: i64,
    #[serde(default)]
    intro_end_ms: i64,
    #[serde(default)]
    segment_type: String,
    #[serde(default)]
    start_ms: i64,
    #[serde(default)]
    end_ms: i64,
    #[serde(default)]
    segments: Vec<ManualItemSegmentInput>,
    #[serde(default)]
    note: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

async fn upsert_season_mark(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<UpsertSeasonMarkReq>,
) -> Response {
    // Support per-item manual marks (`item_id` + `segments` or `start_ms`/`end_ms`) via
    // `MediaSegmentsService::save_manual_marks`, resolving parent-series ProviderIds when missing
    // and invalidating L1 cache immediately (Audit 6.14).
    let trimmed_item_id = req.item_id.trim();
    if !trimmed_item_id.is_empty() && (!req.segments.is_empty() || req.end_ms > 0) {
        let mut meta = SegmentItemMeta {
            item_id: trimmed_item_id.to_owned(),
            item_type: "Episode".into(),
            series_id: req.series_id.trim().to_owned(),
            series_key: req.series_key.trim().to_owned(),
            series_name: req.series_name.trim().to_owned(),
            episode_name: req.episode_name.trim().to_owned(),
            imdb_id: req.imdb_id.trim().to_owned(),
            tmdb_id: req.tmdb_id,
            tvdb_id: 0,
            season_number: req.season_number.max(0),
            episode_number: req.episode_number.max(0),
            run_time_ms: 0,
        };
        if meta.imdb_id.is_empty() || meta.tmdb_id <= 0 {
            enrich_segment_meta_with_parent_ids(&state, &mut meta).await;
        }
        let series_key = meta.canonical_series_key();
        let now_iso = Utc::now().to_rfc3339();
        let inputs: Vec<ManualItemSegmentInput> = if !req.segments.is_empty() {
            req.segments
        } else {
            vec![ManualItemSegmentInput {
                segment_type: if req.segment_type.trim().is_empty() {
                    "intro".into()
                } else {
                    req.segment_type.clone()
                },
                start_ms: req.start_ms.max(0),
                end_ms: req.end_ms,
            }]
        };
        let rows: Vec<MediaSegmentRow> = inputs
            .into_iter()
            .map(|seg| MediaSegmentRow {
                id: 0,
                item_id: trimmed_item_id.to_owned(),
                segment_type: if seg.segment_type.trim().is_empty() {
                    "intro".into()
                } else {
                    seg.segment_type.trim().to_ascii_lowercase()
                },
                series_id: meta.series_id.clone(),
                series_key: series_key.clone(),
                series_name: meta.series_name.clone(),
                episode_name: meta.episode_name.clone(),
                imdb_id: meta.imdb_id.clone(),
                tmdb_id: meta.tmdb_id,
                season_number: meta.season_number,
                episode_number: meta.episode_number,
                start_ms: seg.start_ms.max(0),
                end_ms: seg.end_ms,
                source: "manual".into(),
                confidence: 1.0,
                status: "ok".into(),
                anomaly_reason: String::new(),
                checked_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            })
            .collect();
        return match state
            .services
            .segments
            .save_manual_marks(trimmed_item_id, &rows)
            .await
        {
            Ok(()) => {
                state
                    .services
                    .segments
                    .invalidate_item_cache(trimmed_item_id);
                state.emit_topic_event("emby", json!({ "segment_marks_saved": trimmed_item_id }));
                Json(json!({
                    "ok": true,
                    "saved": true,
                    "item_id": trimmed_item_id,
                    "count": rows.len(),
                    "imdb_id": meta.imdb_id,
                    "tmdb_id": meta.tmdb_id,
                    "message": "手工分集片段已保存",
                }))
                .into_response()
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    if req.season_number <= 0 {
        return api_err(StatusCode::BAD_REQUEST, "季号必须大于 0");
    }
    let from_episode = req.from_episode.max(1);
    let intro_start_ms = req.intro_start_ms.max(0);
    if req.intro_end_ms <= intro_start_ms {
        return api_err(StatusCode::BAD_REQUEST, "片头结束时间必须大于开始时间");
    }

    let mut tmdb_id = req.tmdb_id;
    let mut series_key = req.series_key.trim().to_owned();
    let mut series_name = req.series_name.trim().to_owned();
    if tmdb_id <= 0
        && (!trimmed_item_id.is_empty()
            || !req.series_id.trim().is_empty()
            || series_key.starts_with("emby:"))
    {
        let inferred_series_id = if !req.series_id.trim().is_empty() {
            req.series_id.trim().to_owned()
        } else {
            series_key
                .strip_prefix("emby:")
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        let mut meta = SegmentItemMeta {
            item_id: trimmed_item_id.to_owned(),
            item_type: "Episode".into(),
            series_id: inferred_series_id,
            series_key: series_key.clone(),
            series_name: series_name.clone(),
            imdb_id: req.imdb_id.trim().to_owned(),
            tmdb_id,
            season_number: req.season_number,
            episode_number: from_episode,
            ..Default::default()
        };
        if enrich_segment_meta_with_parent_ids(&state, &mut meta).await {
            if tmdb_id <= 0 && meta.tmdb_id > 0 {
                tmdb_id = meta.tmdb_id;
            }
            if series_key.is_empty() {
                series_key = meta.canonical_series_key();
            }
            if series_name.is_empty() && !meta.series_name.is_empty() {
                series_name = meta.series_name;
            }
        }
    }

    if series_key.is_empty() && tmdb_id > 0 {
        series_key = format!("tmdb:{tmdb_id}");
    }
    if series_key.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "请提供剧集标识（SeriesKey 或 TMDB ID）",
        );
    }
    let mut mark = SeasonIntroMarkRow {
        id: req.id,
        series_key,
        series_name,
        tmdb_id,
        season_number: req.season_number,
        from_episode,
        intro_start_ms,
        intro_end_ms: req.intro_end_ms,
        note: req.note.trim().to_owned(),
        created_at: req.created_at,
        updated_at: req.updated_at,
    };
    match state
        .services
        .segments
        .upsert_season_intro_mark(&mark)
        .await
    {
        Ok(id) => {
            state.services.segments.clear_segment_cache();
            mark.id = id;
            state.emit_topic_event("emby", json!({ "season_mark_saved": id }));
            Json(json!({
                "id": id,
                "saved": true,
                "data": mark,
                "message": "手工片头季标已保存",
            }))
            .into_response()
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn delete_season_mark(
    _auth: AdminAuth,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    match state.services.segments.delete_season_intro_mark(id).await {
        Ok(deleted) => {
            state.services.segments.clear_segment_cache();
            state.emit_topic_event("emby", json!({ "season_mark_deleted": id }));
            Json(json!({ "deleted": deleted })).into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::{Request, header};
    use hexgate_core::config::{BoundEmbyGroup, CookieAccount, WebhookNotificationConfig};
    use hexgate_db::Database;
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    use crate::routes::build_router;

    async fn setup_test_app() -> (tempfile::TempDir, AppState, Router, String) {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();
        let app = build_router(state.clone());
        let (_, login) = send_json(
            &app,
            "POST",
            "/api/login",
            None,
            Some(json!({"username": "admin", "password": "admin123"})),
        )
        .await;
        let token = login["token"].as_str().unwrap().to_owned();
        (dir, state, app, token)
    }

    async fn send_json(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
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
        let bytes = axum::body::to_bytes(resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }));
        (status, json)
    }

    #[tokio::test]
    async fn jellyfin_flat_webhook_rich_notification_poster_url_dedupe_and_event_filter() {
        let (_dir, state, app, _tok) = setup_test_app().await;

        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let notify_signal = Arc::new(tokio::sync::Notify::new());
        let cap_clone = captured.clone();
        let sig_clone = notify_signal.clone();

        let hook_router = Router::new().route(
            "/notify",
            post(move |Json(payload): Json<Value>| {
                let cap = cap_clone.clone();
                let sig = sig_clone.clone();
                async move {
                    cap.lock().push(payload);
                    sig.notify_waiters();
                    StatusCode::OK
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hook_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, hook_router).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "jf-hook-key".into();
            cfg.system.public_host = "https://media.example.com".into();
            cfg.emby.event_notify_enabled = true;
            cfg.emby.event_notify_events = vec!["library.new".into(), "playback.start".into()];
            cfg.notification.enabled = true;
            cfg.notification.channel_type = "webhook".into();
            cfg.notification.events = vec!["organizer".into(), "playback".into(), "emby".into()];
            cfg.notification.webhooks = vec![WebhookNotificationConfig {
                name: "test-hook".into(),
                enabled: true,
                url: format!("http://{hook_addr}/notify"),
                body: String::new(),
                extra: Default::default(),
            }];
        }
        state.sync_runtime_from_config().unwrap();

        // 1. Jellyfin flat ItemAdded webhook -> rich media_arrival notification with public poster URL
        let item_added_body = json!({
            "NotificationType": "ItemAdded",
            "ItemId": "jf-ep-1001",
            "Name": "Good News About Hell",
            "ItemType": "Episode",
            "SeriesId": "jf-series-95396",
            "SeriesName": "Severance",
            "SeasonNumber": 1,
            "EpisodeNumber": 1,
            "Year": 2022,
            "Overview": "Mark leads a team of office workers whose memories have been surgically divided."
        });
        let (st, res1) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=jf-hook-key",
            None,
            Some(item_added_body.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res1["event"], "library.new");
        assert_eq!(res1["notified"], true);

        // Wait for async rich webhook delivery
        let deadline = Instant::now() + Duration::from_secs(3);
        while captured.lock().is_empty() && Instant::now() < deadline {
            let _ = tokio::time::timeout(Duration::from_millis(50), notify_signal.notified()).await;
        }
        assert_eq!(captured.lock().len(), 1);
        let msg1 = captured.lock()[0].clone();
        assert_eq!(
            msg1["title"].as_str().unwrap_or(""),
            "📺 新剧入库 · Severance",
            "unexpected arrival title: {msg1}"
        );
        assert!(
            msg1["content"].as_str().unwrap_or("").contains("S01E01")
                && msg1["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Good News About Hell"),
            "unexpected arrival content: {msg1}"
        );
        assert_eq!(
            msg1["image_url"].as_str().unwrap_or(""),
            "https://media.example.com/api/emby/poster/jf-series-95396"
        );

        // 2. Rapid duplicate ItemAdded for the same ItemId must be deduplicated cleanly
        let (st, res_dup) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=jf-hook-key",
            None,
            Some(item_added_body),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res_dup["notified"], false);

        // 3. Jellyfin flat PlaybackStart webhook -> rich playback notification + session recorded
        let pb_body = json!({
            "NotificationType": "PlaybackStart",
            "ItemId": "jf-movie-777",
            "Name": "Dune: Part Two",
            "ItemType": "Movie",
            "Year": 2024,
            "Overview": "Paul Atreides unites with the Fremen.",
            "UserId": "jf-u-bob",
            "NotificationUsername": "Bob",
            "RemoteEndPoint": "203.0.113.10",
            "ClientName": "Infuse",
            "DeviceName": "Apple TV",
            "PlaySessionId": "jf-sess-bob-1",
            "PlaybackPositionTicks": 1_000_000_000_i64,
            "RunTimeTicks": 10_000_000_000_i64
        });
        let (st, res_pb) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=jf-hook-key",
            None,
            Some(pb_body),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res_pb["event"], "playback.start");
        assert_eq!(res_pb["notified"], true);

        let deadline2 = Instant::now() + Duration::from_secs(3);
        while captured.lock().len() < 2 && Instant::now() < deadline2 {
            let _ = tokio::time::timeout(Duration::from_millis(50), notify_signal.notified()).await;
        }
        assert_eq!(captured.lock().len(), 2);
        let msg2 = captured.lock()[1].clone();
        assert!(
            msg2["title"].as_str().unwrap_or("").contains("Bob")
                && msg2["title"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Dune: Part Two"),
            "unexpected playback title: {msg2}"
        );
        assert!(
            msg2["content"]
                .as_str()
                .unwrap_or("")
                .contains("Infuse / Apple TV"),
            "unexpected playback content: {msg2}"
        );
        assert_eq!(
            msg2["image_url"].as_str().unwrap_or(""),
            "https://media.example.com/api/emby/poster/jf-movie-777"
        );

        // 4. Honor `is_notification_event_enabled`: disable organizer/media_arrival -> must NOT send
        {
            let mut cfg = state.config.write();
            cfg.notification.events = vec!["playback".into()];
        }
        state.sync_runtime_from_config().unwrap();

        let (st, res_filtered) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=jf-hook-key",
            None,
            Some(json!({
                "NotificationType": "ItemAdded",
                "ItemId": "jf-movie-filtered-999",
                "Name": "Filtered Film",
                "ItemType": "Movie",
                "Year": 2025
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res_filtered["notified"], false);
    }

    #[tokio::test]
    async fn shadow_sync_movies_path_cache_seven_days_added_and_real_watch_calendar() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let recent_iso = (Utc::now() - ChronoDuration::days(2)).to_rfc3339();
        let old_iso = (Utc::now() - ChronoDuration::days(40)).to_rfc3339();
        let recent_clone = recent_iso.clone();
        let old_clone = old_iso.clone();

        // Mock Jellyfin-style server (root paths without `/emby` prefix!)
        let mock_jellyfin = Router::new()
            .route(
                "/Items",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let recent = recent_clone.clone();
                    let old = old_clone.clone();
                    async move {
                        let types = params.get("IncludeItemTypes").cloned().unwrap_or_default();
                        if types.eq_ignore_ascii_case("Series") {
                            Json(json!({
                                "TotalRecordCount": 1,
                                "Items": [{
                                    "Id": "ser-1",
                                    "Name": "Severance",
                                    "ProviderIds": { "Tmdb": "95396" }
                                }]
                            }))
                        } else if types.eq_ignore_ascii_case("Episode") {
                            Json(json!({
                                "TotalRecordCount": 2,
                                "Items": [
                                    {
                                        "Id": "ep-recent-1",
                                        "SeriesId": "ser-1",
                                        "SeriesName": "Severance",
                                        "IndexNumber": 1,
                                        "Path": "http://127.0.0.1:2083/strm/api/302?storage=115&pickcode=pcep001",
                                        "DateCreated": recent,
                                        "DateLastSaved": recent
                                    },
                                    {
                                        "Id": "ep-old-2",
                                        "SeriesId": "ser-1",
                                        "SeriesName": "Severance",
                                        "ParentIndexNumber": 1,
                                        "IndexNumber": 2,
                                        "Path": "/mnt/local/local_video.mkv",
                                        "DateCreated": old,
                                        "DateLastSaved": old
                                    }
                                ]
                            }))
                        } else if types.eq_ignore_ascii_case("Movie") {
                            Json(json!({
                                "TotalRecordCount": 2,
                                "Items": [
                                    {
                                        "Id": "mov-recent-1",
                                        "Name": "Dune: Part Two",
                                        "ProviderIds": { "Tmdb": "693134", "Imdb": "tt15239678" },
                                        "Path": "http://127.0.0.1:2083/d/115/Movies/Dune2.mkv",
                                        "DateCreated": recent,
                                        "DateLastSaved": recent
                                    },
                                    {
                                        "Id": "mov-old-2",
                                        "Name": "The Matrix",
                                        "ProviderIds": { "Tmdb": "603", "Imdb": "tt0133093" },
                                        "Path": "/mnt/local/Matrix.mkv",
                                        "DateCreated": old,
                                        "DateLastSaved": old
                                    }
                                ]
                            }))
                        } else {
                            Json(json!({ "TotalRecordCount": 0, "Items": [] }))
                        }
                    }
                }),
            )
            .route(
                "/Items/Counts",
                get(|| async { Json(json!({ "MovieCount": 2, "SeriesCount": 1 })) }),
            )
            .route(
                "/Users",
                get(|| async {
                    Json(json!([
                        { "Id": "u1", "Name": "Alice", "Policy": { "IsDisabled": false } }
                    ]))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_jellyfin).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "jf-key".into();
        }
        state.sync_runtime_from_config().unwrap();

        // 1. Trigger full shadow sync -> syncs BOTH Episodes and Movies + persists cloud paths to emby_path_cache
        let (st, sync_res) = send_json(
            &app,
            "POST",
            "/api/emby/shadow/sync",
            Some(&tok),
            Some(json!({ "full": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "shadow sync failed: {sync_res}");
        assert_eq!(sync_res["movies_upserted"], 2);
        assert_eq!(sync_res["episodes_upserted"], 4); // 2 episodes + 2 movies
        assert_eq!(sync_res["path_cache_updated"], 2);

        // Verify cloud paths written to `emby_path_cache` (scoped by upstream URL) and local non-STRM video was NOT written
        let emby_base = state.config.read().emby.url.clone();
        assert_eq!(
            state
                .store
                .get_emby_path_cache(&crate::emby_proxy::scoped_emby_item_key(
                    &emby_base,
                    "ep-recent-1"
                ))
                .await
                .unwrap()
                .as_deref(),
            Some("pc:115:pcep001")
        );
        assert_eq!(
            state
                .store
                .get_emby_path_cache(&crate::emby_proxy::scoped_emby_item_key(
                    &emby_base,
                    "mov-recent-1"
                ))
                .await
                .unwrap()
                .as_deref(),
            Some("path:115:/Movies/Dune2.mkv")
        );
        assert!(
            state
                .store
                .get_emby_path_cache(&crate::emby_proxy::scoped_emby_item_key(
                    &emby_base, "ep-old-2"
                ))
                .await
                .unwrap()
                .is_none()
        );

        // Verify StoreEmbyShadowLookup finds synced movies by TMDB ID and IMDb ID
        use hexgate_subscription::EmbyLibraryLookup as _;
        let lookup = StoreEmbyShadowLookup::new(state.store.clone());
        assert!(lookup.movie_in_emby_library(693134).await.unwrap());
        assert!(
            lookup
                .find_movie_in_emby(0, "tt15239678")
                .await
                .unwrap()
                .is_some()
        );

        // 2. Seed a real playback session in `emby_playback_sessions`
        state
            .services
            .monitor
            .record_playback_all(
                ActivePlaybackSession {
                    session_id: "cal-sess-1".into(),
                    user_id: "u1".into(),
                    user_name: "Alice".into(),
                    item_id: "mov-recent-1".into(),
                    item_name: "Dune: Part Two".into(),
                    client_ip: "198.51.100.5".into(),
                    client_name: "Infuse".into(),
                    device_name: "Apple TV".into(),
                    progress: 42.5,
                    ..Default::default()
                },
                5,
            )
            .await
            .unwrap();

        // 3. Call GET /api/emby/stats -> `seven_days_added` MUST be 2 (ONLY recent ep + recent movie,
        //    ignoring the 2 old items even though their local `created_at` is today!)
        //    AND `watch_calendar` MUST return the real playback event!
        let (st, stats) =
            send_json(&app, "GET", "/api/emby/stats?refresh=1", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "stats failed: {stats}");
        assert_eq!(stats["available"], true);
        assert_eq!(stats["movies"], 2);
        assert_eq!(stats["series"], 1);
        assert_eq!(stats["users"], 1);
        assert_eq!(
            stats["seven_days_added"], 2,
            "seven_days_added must use emby_date_created rather than local sync created_at"
        );
        let cal_events = stats["watch_calendar"]["calendar"]["events"]
            .as_array()
            .expect("watch_calendar.calendar.events should be array");
        assert_eq!(cal_events.len(), 1);
        assert_eq!(cal_events[0]["session_id"], "cal-sess-1");
        assert_eq!(cal_events[0]["media"], "Dune: Part Two");
        assert_eq!(cal_events[0]["user_name"], "Alice");

        // Dedicated watch-calendar endpoint also returns real playback events
        let (st, cal) = send_json(
            &app,
            "GET",
            "/api/emby/watch-calendar?days=7",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(cal["calendar"]["events"].as_array().unwrap().len(), 1);
        assert_eq!(
            cal["events"][0]["poster_url"],
            "/api/emby/poster/mov-recent-1"
        );
    }

    #[tokio::test]
    async fn group_deletion_prunes_config_and_syncs_pool115_and_group_disabled_counts() {
        let (_dir, state, app, tok) = setup_test_app().await;

        // 1. Create a user group and attach references across config.yaml & extra maps
        let (st, grp) = send_json(
            &app,
            "POST",
            "/api/users/emby/groups",
            Some(&tok),
            Some(json!({ "name": "VIP" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let gid = grp["id"].as_str().unwrap().to_owned();

        {
            let mut next = state.config.read().clone();
            next.cookies.direct_main_emby_groups.push(BoundEmbyGroup {
                id: gid.clone(),
                name: "VIP".into(),
                extra: Default::default(),
            });
            next.cookies
                .group_fallback_policies
                .insert(gid.clone(), "strict_no_main".into());
            next.cookies.guest_cookies.push(CookieAccount {
                name: "guest-vip".into(),
                enabled: true,
                cookie: "UID=12345_A1_1; CID=abc; SEID=def".into(),
                load_balance_enabled: true,
                public_pool_scope: "groups".into(),
                public_pool_groups: vec![BoundEmbyGroup {
                    id: gid.clone(),
                    name: "VIP".into(),
                    extra: Default::default(),
                }],
                bound_emby_groups: vec![BoundEmbyGroup {
                    id: gid.clone(),
                    name: "VIP".into(),
                    extra: Default::default(),
                }],
                ..Default::default()
            });
            next.cookies.extra.insert(
                "emby_group_bindings".into(),
                serde_yaml_ng::Value::Sequence(vec![serde_yaml_ng::Value::String(gid.clone())]),
            );
            let mut rule_map = serde_yaml_ng::Mapping::new();
            rule_map.insert(
                serde_yaml_ng::Value::String(gid.clone()),
                serde_yaml_ng::Value::String("strict".into()),
            );
            next.cookies.extra.insert(
                "guest_route_group_rules".into(),
                serde_yaml_ng::Value::Mapping(rule_map),
            );
            state.persist_config(None, next).unwrap();
        }

        // Delete the group -> must prune ALL config references & sync pool115!
        let (st, del_res) = send_json(
            &app,
            "DELETE",
            &format!("/api/users/emby/groups/{gid}"),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(del_res["deleted"], 1);
        assert_eq!(del_res["config_pruned"], true);

        {
            let cfg = state.config.read();
            assert!(cfg.cookies.direct_main_emby_groups.is_empty());
            assert!(!cfg.cookies.group_fallback_policies.contains_key(&gid));
            assert!(cfg.cookies.guest_cookies[0].bound_emby_groups.is_empty());
            assert!(cfg.cookies.guest_cookies[0].public_pool_groups.is_empty());
            assert_eq!(
                cfg.cookies
                    .extra
                    .get("emby_group_bindings")
                    .and_then(|v| v.as_sequence())
                    .map(Vec::len),
                Some(0)
            );
            assert!(
                cfg.cookies
                    .extra
                    .get("guest_route_group_rules")
                    .and_then(|v| v.as_mapping())
                    .is_some_and(|m| m.is_empty())
            );
        }

        // Verify pool115 was synced (no strict_no_main override left for deleted group)
        let route_plan = state.pool115.plan_playback_route(&PlaybackRouteContext {
            emby_user_id: "u-check".into(),
            emby_group_id: gid.clone(),
            ..Default::default()
        });
        assert!(!route_plan.strict_no_main);

        // 2. Whole-group disable returning accurate `success_count` & `fail_count`
        let mock_emby = Router::new()
            .route(
                "/Users/{uid}",
                get(|AxumPath(uid): AxumPath<String>| async move {
                    Json(json!({
                        "Id": uid,
                        "Name": format!("User-{uid}"),
                        "Policy": { "IsDisabled": false }
                    }))
                }),
            )
            .route(
                "/Users/{uid}/Policy",
                post(|AxumPath(uid): AxumPath<String>| async move {
                    if uid == "u-fail" {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-k".into();
        }
        state.sync_runtime_from_config().unwrap();

        let (_, grp2) = send_json(
            &app,
            "POST",
            "/api/users/emby/groups",
            Some(&tok),
            Some(json!({ "name": "BatchGroup" })),
        )
        .await;
        let gid2 = grp2["id"].as_str().unwrap().to_owned();
        for (uid, uname) in [("u-ok", "OkUser"), ("u-fail", "FailUser")] {
            sqlx::query(
                "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, created_at, updated_at) VALUES (?, ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            )
            .bind(uid)
            .bind(uname)
            .execute(state.store.pool())
            .await
            .unwrap();
        }
        state
            .services
            .monitor
            .add_group_member(&gid2, "u-ok")
            .await
            .unwrap();
        state
            .services
            .monitor
            .add_group_member(&gid2, "u-fail")
            .await
            .unwrap();

        let (st, toggle_res) = send_json(
            &app,
            "PUT",
            &format!("/api/users/emby/groups/{gid2}/disabled"),
            Some(&tok),
            Some(json!({ "disabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "group toggle failed: {toggle_res}");
        assert_eq!(toggle_res["success_count"], 1);
        assert_eq!(toggle_res["fail_count"], 1);
        assert_eq!(toggle_res["total_members"], 2);
        assert_eq!(toggle_res["disabled"], true);

        // Verify local SQLite reflected ONLY the successful user
        assert!(
            !state
                .services
                .monitor
                .get_user_by_id("u-ok")
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(
            state
                .services
                .monitor
                .get_user_by_id("u-fail")
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
    }

    #[tokio::test]
    async fn invite_requires_emby_503_and_enforces_atomic_max_uses_under_concurrency() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let (st, inv) = send_json(
            &app,
            "POST",
            "/api/emby/invites",
            Some(&tok),
            Some(json!({ "max_uses": 2, "valid_hours": 24, "account_valid_days": 30 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let invite_token = inv["invite_token"].as_str().unwrap().to_owned();
        let invite_code = inv["code"].as_str().unwrap().to_owned();

        // 1. Unconfigured Emby MUST reject public invite registration with 503 Service Unavailable
        let (st_unconfigured, _) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{invite_token}/register"),
            None,
            Some(json!({ "username": "orphan_user", "password": "Password123!" })),
        )
        .await;
        assert_eq!(st_unconfigured, StatusCode::SERVICE_UNAVAILABLE);
        let inv_after_503 = load_invite_by_code(&state, &invite_code)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inv_after_503.used_count, 0);

        // 2. Configure mock Emby provisioning server & race 6 concurrent registrations against max_uses=2
        let created_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter_clone = created_counter.clone();
        let mock_emby = Router::new()
            .route("/Users", get(|| async { Json(json!([])) }))
            .route(
                "/Users/New",
                post(move |Json(body): Json<Value>| {
                    let c = counter_clone.clone();
                    async move {
                        let idx = c.fetch_add(1, Ordering::SeqCst) + 1;
                        let name = body["Name"].as_str().unwrap_or("user");
                        Json(json!({ "Id": format!("emby-new-{idx}"), "Name": name }))
                    }
                }),
            )
            .route(
                "/Users/{uid}",
                get(|AxumPath(uid): AxumPath<String>| async move {
                    Json(json!({
                        "Id": uid,
                        "Name": "newuser",
                        "Policy": { "IsDisabled": false, "EnableAllFolders": true }
                    }))
                }),
            )
            .route(
                "/Users/{uid}/Password",
                post(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/Users/{uid}/Policy",
                post(|| async { StatusCode::NO_CONTENT }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-key".into();
        }
        state.sync_runtime_from_config().unwrap();

        let mut tasks = Vec::new();
        for i in 0..6 {
            let app_clone = app.clone();
            let tok_clone = invite_token.clone();
            tasks.push(tokio::spawn(async move {
                let (st, _) = send_json(
                    &app_clone,
                    "POST",
                    &format!("/api/public/emby-invites/{tok_clone}/register"),
                    None,
                    Some(json!({
                        "username": format!("racer_{i}"),
                        "password": "StrongPassword123!"
                    })),
                )
                .await;
                st
            }));
        }

        let mut ok_count = 0usize;
        let mut gone_count = 0usize;
        for t in tasks {
            match t.await.unwrap() {
                StatusCode::OK => ok_count += 1,
                StatusCode::GONE => gone_count += 1,
                other => panic!("unexpected invite registration status: {other}"),
            }
        }
        assert_eq!(
            ok_count, 2,
            "exactly max_uses=2 concurrent registrations may succeed"
        );
        assert_eq!(
            gone_count, 4,
            "remaining 4 concurrent registrations must get 410 Gone"
        );
        assert_eq!(
            created_counter.load(Ordering::SeqCst),
            2,
            "remote Emby /Users/New must NEVER be called more than max_uses times"
        );

        let final_inv = load_invite_by_code(&state, &invite_code)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(final_inv.used_count, 2);
        assert!(!final_inv.is_active);
    }

    #[tokio::test]
    async fn media_segments_batch_l1_cache_invalidation_and_parent_provider_id_resolution() {
        let (_dir, state, app, tok) = setup_test_app().await;

        // Mock Emby server where episode lacks IMDb/TMDB, while parent Series owns them;
        // plus mock IntroDB returning intro segment for resolved IMDb ID.
        let mock_server = Router::new()
            .route(
                "/Items",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let ids = q.get("Ids").cloned().unwrap_or_default();
                    if ids.contains("ser-parent-99") {
                        Json(json!({
                            "Items": [{
                                "Id": "ser-parent-99",
                                "Type": "Series",
                                "Name": "Severance",
                                "ProviderIds": { "Imdb": "tt11280740", "Tmdb": "95396" }
                            }]
                        }))
                    } else {
                        Json(json!({
                            "Items": [{
                                "Id": ids,
                                "Type": "Episode",
                                "Name": "Episode One",
                                "SeriesId": "ser-parent-99",
                                "SeriesName": "Severance",
                                "ParentIndexNumber": 2,
                                "IndexNumber": 1,
                                "RunTimeTicks": 30_000_000_000_i64,
                                "ProviderIds": {}
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/segments",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    if q.get("imdb_id").map(String::as_str) == Some("tt11280740") {
                        Json(json!({
                            "intro": { "start_ms": 12000, "end_ms": 88000, "confidence": 0.95 }
                        }))
                    } else {
                        Json(json!({}))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_server).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-seg-key".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.introdb_enabled = true;
            cfg.emby.media_segments.introdb_base_url = format!("http://{addr}");
            cfg.emby.media_segments.todb_enabled = false;
        }
        state.sync_runtime_from_config().unwrap();

        // 1. Seed initial segment for ep-b1 and query via POST /api/segments/batch (warms L1 cache)
        let now_iso = Utc::now().to_rfc3339();
        state
            .services
            .segments
            .save_manual_segment(&MediaSegmentRow {
                id: 0,
                item_id: "ep-b1".into(),
                segment_type: "intro".into(),
                series_id: "ser-parent-99".into(),
                series_key: "emby:ser-parent-99".into(),
                series_name: "Severance".into(),
                episode_name: "Ep 1".into(),
                imdb_id: String::new(),
                tmdb_id: 0,
                season_number: 2,
                episode_number: 1,
                start_ms: 5_000,
                end_ms: 45_000,
                source: "manual".into(),
                confidence: 1.0,
                status: "ok".into(),
                anomaly_reason: String::new(),
                checked_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            })
            .await
            .unwrap();

        let (st, batch1) = send_json(
            &app,
            "POST",
            "/api/segments/batch",
            Some(&tok),
            Some(json!({ "item_ids": ["ep-b1", "ep-b2"] })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(batch1["total_items"], 1);
        assert_eq!(batch1["items"]["ep-b1"][0]["start_ms"], 5_000);

        // Query param batch lookup on GET /api/emby/segments?item_ids=... also works
        let (st, batch_get) = send_json(
            &app,
            "GET",
            "/api/emby/segments?item_ids=ep-b1,ep-b2",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(batch_get["items"]["ep-b1"][0]["end_ms"], 45_000);

        // 2. POST /api/segments/marks for ep-b1 (without imdb_id/tmdb_id) -> resolves parent series
        //    ProviderIds AND invalidates L1 cache so subsequent batch fetch sees new timestamps!
        let (st, mark_res) = send_json(
            &app,
            "POST",
            "/api/segments/marks",
            Some(&tok),
            Some(json!({
                "item_id": "ep-b1",
                "series_id": "ser-parent-99",
                "segments": [
                    { "segment_type": "intro", "start_ms": 15000, "end_ms": 92000 }
                ]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "save marks failed: {mark_res}");
        assert_eq!(mark_res["imdb_id"], "tt11280740");
        assert_eq!(mark_res["tmdb_id"], 95396);

        let (st, batch2) = send_json(
            &app,
            "POST",
            "/api/segments/batch",
            Some(&tok),
            Some(json!({ "item_ids": ["ep-b1"] })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(batch2["items"]["ep-b1"][0]["start_ms"], 15_000);
        assert_eq!(batch2["items"]["ep-b1"][0]["end_ms"], 92_000);

        // 3. POST /api/emby/segments/recheck on ep-b2 (lacking direct IMDb/TMDB) -> resolves parent
        //    Series ProviderIds via `resolve_episode_external_ids`, fetches IntroDB, invalidates L1!
        let (st, recheck_res) = send_json(
            &app,
            "POST",
            "/api/emby/segments/recheck",
            Some(&tok),
            Some(json!({ "item_id": "ep-b2" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "recheck failed: {recheck_res}");
        assert_eq!(recheck_res["resolved_imdb_id"], "tt11280740");
        assert_eq!(recheck_res["resolved_tmdb_id"], 95396);
        assert_eq!(recheck_res["outcome"]["saved_segments"], 1);

        let (st, batch3) = send_json(
            &app,
            "POST",
            "/api/segments/batch",
            Some(&tok),
            Some(json!({ "item_ids": ["ep-b2"] })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(batch3["items"]["ep-b2"][0]["start_ms"], 12_000);
        assert_eq!(batch3["items"]["ep-b2"][0]["end_ms"], 88_000);
    }

    #[tokio::test]
    async fn p0_7_public_invite_rejects_short_token_and_plaintext_code_and_strips_code() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let (st, created) = send_json(
            &app,
            "POST",
            "/api/emby/invites",
            Some(&tok),
            Some(json!({ "max_uses": 3, "valid_hours": 24 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let raw_token = created["invite_token"].as_str().unwrap().to_owned();
        let code = created["code"].as_str().unwrap().to_owned();
        assert!(code.starts_with("inv_"));
        assert!(raw_token.len() >= 8);

        // 1. Admin helper loads by `code`, while public helper strictly rejects `code` and short tokens.
        assert!(load_invite_by_code(&state, &code).await.unwrap().is_some());
        assert!(
            load_invite_by_token_hash(&state, &code)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            load_invite_by_token_hash(&state, "short77")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            load_invite_by_token_hash(&state, &raw_token)
                .await
                .unwrap()
                .is_some()
        );

        // 2. Public inspect with plaintext `code` or <8-char token MUST return 404.
        let (st_code, _) = send_json(
            &app,
            "GET",
            &format!("/api/public/emby-invites/{code}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_code, StatusCode::NOT_FOUND);

        let (st_short, _) =
            send_json(&app, "GET", "/api/public/emby-invites/abc1234", None, None).await;
        assert_eq!(st_short, StatusCode::NOT_FOUND);

        // 3. Public inspect with valid `raw_token` succeeds AND strips `code` from response.
        let (st_ok, inspected) = send_json(
            &app,
            "GET",
            &format!("/api/public/emby-invites/{raw_token}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK);
        assert_eq!(inspected["valid"], true);
        assert!(
            inspected.get("code").is_none(),
            "public invite inspect must NOT leak `code`: {inspected}"
        );

        // 4. Public register using plaintext `code` MUST return 404 even when Emby is configured.
        {
            let mut cfg = state.config.write();
            cfg.emby.url = "http://127.0.0.1:1".into();
            cfg.emby.api_key = "k".into();
        }
        let (st_reg_code, _) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{code}/register"),
            None,
            Some(json!({ "username": "valid_user", "password": "Password123!" })),
        )
        .await;
        assert_eq!(st_reg_code, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn p0_7_register_invite_blocks_reserved_username_inflight_plan_new_emby_502_and_expired_sql()
     {
        let (_dir, state, app, tok) = setup_test_app().await;

        // Mock Emby server where `/Users` fails with 500 when header/query fails or toggle is set
        let fail_list_users = Arc::new(AtomicBool::new(false));
        let fail_flag = fail_list_users.clone();
        let mock_emby = Router::new()
            .route(
                "/Users",
                get(move || {
                    let f = fail_flag.clone();
                    async move {
                        if f.load(Ordering::SeqCst) {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": "emby down" })),
                            )
                                .into_response()
                        } else {
                            Json(json!([])).into_response()
                        }
                    }
                }),
            )
            .route(
                "/Users/New",
                post(|Json(body): Json<Value>| async move {
                    let name = body["Name"].as_str().unwrap_or("u");
                    Json(json!({ "Id": "emby-created-1", "Name": name }))
                }),
            )
            .route(
                "/Users/{uid}",
                get(|AxumPath(uid): AxumPath<String>| async move {
                    Json(json!({
                        "Id": uid,
                        "Name": "u",
                        "Policy": { "IsDisabled": false, "EnableAllFolders": true }
                    }))
                }),
            )
            .route(
                "/Users/{uid}/Password",
                post(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/Users/{uid}/Policy",
                post(|| async { StatusCode::NO_CONTENT }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-key".into();
            cfg.server.admin_username = "bossman".into();
        }
        state.sync_runtime_from_config().unwrap();

        let (st, created) = send_json(
            &app,
            "POST",
            "/api/emby/invites",
            Some(&tok),
            Some(json!({ "max_uses": 5, "valid_hours": 24 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let raw_token = created["invite_token"].as_str().unwrap().to_owned();
        let code = created["code"].as_str().unwrap().to_owned();

        // 1. Reserved usernames (built-in "root" and configured admin "bossman") -> 409 Conflict
        for reserved in ["root", "Admin", "bossman"] {
            let (st, _) = send_json(
                &app,
                "POST",
                &format!("/api/public/emby-invites/{raw_token}/register"),
                None,
                Some(json!({ "username": reserved, "password": "Password123!" })),
            )
            .await;
            assert_eq!(
                st,
                StatusCode::CONFLICT,
                "reserved username {reserved} must be rejected with 409"
            );
        }

        // 2. When Emby `list_users()` fails -> MUST return 502 Bad Gateway (never silently allow!)
        fail_list_users.store(true, Ordering::SeqCst);
        let (st_502, _) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{raw_token}/register"),
            None,
            Some(json!({ "username": "fresh_user", "password": "Password123!" })),
        )
        .await;
        assert_eq!(st_502, StatusCode::BAD_GATEWAY);
        assert_eq!(
            load_invite_by_code(&state, &code)
                .await
                .unwrap()
                .unwrap()
                .used_count,
            0
        );
        fail_list_users.store(false, Ordering::SeqCst);

        // 4. Expired invite SQL guard: expire the invite directly in DB -> atomic UPDATE matches 0 rows (410 Gone)
        let past_exp = (Utc::now() - ChronoDuration::seconds(10)).to_rfc3339();
        sqlx::query("UPDATE emby_invites SET expires_at = ? WHERE code = ?")
            .bind(&past_exp)
            .bind(&code)
            .execute(state.store.pool())
            .await
            .unwrap();

        let now_sql = Utc::now().to_rfc3339();
        let rows_affected = sqlx::query(
            r#"UPDATE emby_invites
               SET used_count = used_count + 1
               WHERE code = ?
                 AND is_active = 1
                 AND (max_uses <= 0 OR used_count < max_uses)
                 AND (expires_at = '' OR expires_at > ?)"#,
        )
        .bind(&code)
        .bind(&now_sql)
        .execute(state.store.pool())
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(
            rows_affected, 0,
            "expired invite must NOT be consumable by SQL"
        );

        let (st_expired, _) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{raw_token}/register"),
            None,
            Some(json!({ "username": "fresh_user", "password": "Password123!" })),
        )
        .await;
        assert_eq!(st_expired, StatusCode::GONE);
    }

    #[tokio::test]
    async fn p2_create_invite_validates_account_expiry_date_and_early_stop_evicts_non115_cache() {
        let (_dir, state, app, tok) = setup_test_app().await;

        // 1. Invalid `account_expiry_date` formats MUST return 400 Bad Request
        for bad_date in ["2026-02-30", "2026/12/31", "2026-1-5", "not-a-date"] {
            let (st, _) = send_json(
                &app,
                "POST",
                "/api/emby/invites",
                Some(&tok),
                Some(json!({ "account_expiry_date": bad_date })),
            )
            .await;
            assert_eq!(
                st,
                StatusCode::BAD_REQUEST,
                "invalid account_expiry_date '{bad_date}' must return 400"
            );
        }

        // Valid YYYY-MM-DD succeeds
        let (st_ok, created) = send_json(
            &app,
            "POST",
            "/api/emby/invites",
            Some(&tok),
            Some(json!({ "account_expiry_date": "2027-06-15" })),
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK);
        assert_eq!(created["data"]["account_expiry_date"], "2027-06-15");

        // 2. <5s early-stop Emby webhook MUST evict non-115 URL cache for the resolved storage
        state.config.write().system.webhook_api_key = "wk-early-stop".into();
        state.emby_source_cache.insert(
            "item-non115-early".into(),
            (
                "path:alist1:/Movies/Test.mkv".into(),
                Instant::now() + Duration::from_secs(300),
            ),
        );
        state.non115_url_cache.insert(
            "alist1|/Movies/Test.mkv|Infuse".into(),
            crate::state::CachedNon115Url {
                resolution: hexgate_core::StreamResolution {
                    url: "https://stale.example/test.mkv".into(),
                    ..Default::default()
                },
                created_at: Instant::now(),
                expires_at: Instant::now() + Duration::from_secs(300),
            },
        );
        state.non115_url_cache.insert(
            "dav_other|/Movies/Keep.mkv|Infuse".into(),
            crate::state::CachedNon115Url {
                resolution: hexgate_core::StreamResolution {
                    url: "https://keep.example/keep.mkv".into(),
                    ..Default::default()
                },
                created_at: Instant::now(),
                expires_at: Instant::now() + Duration::from_secs(300),
            },
        );

        let (st_stop, stop_resp) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-early-stop",
            None,
            Some(json!({
                "Event": "playback.stop",
                "Session": {
                    "Id": "sess-early-non115",
                    "PlayState": { "PositionTicks": 10_000_000 }
                },
                "Item": {
                    "Id": "item-non115-early",
                    "Name": "Test Movie",
                    "Type": "Movie"
                },
                "PlaybackInfo": {
                    "PositionTicks": 10_000_000,
                    "PlayedToCompletion": false
                }
            })),
        )
        .await;
        assert_eq!(st_stop, StatusCode::OK);
        assert_eq!(stop_resp["self_healed"], true);
        assert!(
            !state
                .non115_url_cache
                .contains_key("alist1|/Movies/Test.mkv|Infuse"),
            "early-stop self-heal must evict non115_url_cache for alist1"
        );
        assert!(
            state
                .non115_url_cache
                .contains_key("dav_other|/Movies/Keep.mkv|Infuse"),
            "early-stop self-heal must NOT evict unrelated non-115 storage entries"
        );
    }

    #[tokio::test]
    async fn d6_p1_4_emby_libraries_returns_both_items_and_data() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let mock_emby = Router::new().route(
            "/Library/VirtualFolders",
            get(|| async {
                Json(json!([
                    {
                        "ItemId": "lib-movies",
                        "Name": "Movies",
                        "Locations": ["/media/movies"],
                        "CollectionType": "movies"
                    },
                    {
                        "ItemId": "lib-tv",
                        "Name": "TV Shows",
                        "Locations": ["/media/tv"],
                        "CollectionType": "tvshows"
                    }
                ]))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "lib-key".into();
        }

        let (st, resp) = send_json(&app, "GET", "/api/emby/libraries", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "libraries response: {resp}");
        assert_eq!(resp["items"].as_array().unwrap().len(), 2);
        assert_eq!(resp["data"], resp["items"]);
        assert_eq!(resp["data"][0]["id"], "lib-movies");
        assert_eq!(resp["data"][0]["name"], "Movies");
        assert_eq!(resp["data"][1]["id"], "lib-tv");
    }

    #[tokio::test]
    async fn d1_p1_6_webhook_and_enrich_override_episode_ids_with_parent_series_ids() {
        let (_dir, state, app, _tok) = setup_test_app().await;

        let mock_server = Router::new()
            .route(
                "/Items",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let ids = q.get("Ids").cloned().unwrap_or_default();
                    if ids.contains("ser-parent-bb") {
                        Json(json!({
                            "Items": [{
                                "Id": "ser-parent-bb",
                                "Type": "Series",
                                "Name": "Breaking Bad",
                                "ProviderIds": {
                                    "Imdb": "tt0903747",
                                    "Tmdb": "1396",
                                    "Tvdb": "81189"
                                }
                            }]
                        }))
                    } else {
                        Json(json!({
                            "Items": [{
                                "Id": ids,
                                "Type": "Episode",
                                "Name": "Pilot",
                                "SeriesId": "ser-parent-bb",
                                "SeriesName": "Breaking Bad",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 1,
                                "RunTimeTicks": 35_000_000_000_i64,
                                "ProviderIds": {
                                    "Imdb": "tt9999999",
                                    "Tmdb": "99999",
                                    "Tvdb": "77777"
                                }
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/segments",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    if q.get("imdb_id").map(String::as_str) == Some("tt0903747") {
                        Json(json!({
                            "intro": { "start_ms": 10_000, "end_ms": 42_000, "confidence": 0.99 }
                        }))
                    } else {
                        Json(json!({}))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_server).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-d1-p1-6".into();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-seg-key".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.introdb_enabled = true;
            cfg.emby.media_segments.introdb_base_url = format!("http://{addr}");
            cfg.emby.media_segments.todb_enabled = false;
        }
        state.sync_runtime_from_config().unwrap();

        // 1. Direct `enrich_segment_meta_with_parent_ids` must overwrite episode-level IDs
        let mut meta = SegmentItemMeta {
            item_id: "ep-bb-direct".into(),
            item_type: "Episode".into(),
            series_id: "ser-parent-bb".into(),
            series_key: "tmdb:99999".into(),
            series_name: "Breaking Bad".into(),
            episode_name: "Pilot".into(),
            imdb_id: "tt9999999".into(),
            tmdb_id: 99999,
            tvdb_id: 77777,
            season_number: 1,
            episode_number: 1,
            run_time_ms: 0,
        };
        assert!(enrich_segment_meta_with_parent_ids(&state, &mut meta).await);
        assert_eq!(meta.imdb_id, "tt0903747");
        assert_eq!(meta.tmdb_id, 1396);
        assert_eq!(meta.tvdb_id, 81189);
        assert_eq!(meta.series_key, "tmdb:1396");

        // 2. Episode webhook carrying episode-level IMDb/TMDB must still enrich with parent Series IDs
        let (st, resp) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-d1-p1-6",
            None,
            Some(json!({
                "Event": "playback.start",
                "User": { "Id": "u-bb", "Name": "tester" },
                "Session": { "Id": "sess-bb" },
                "Item": {
                    "Id": "ep-bb-webhook",
                    "Name": "Pilot",
                    "Type": "Episode",
                    "SeriesId": "ser-parent-bb",
                    "SeriesName": "Breaking Bad",
                    "ParentIndexNumber": 1,
                    "IndexNumber": 1,
                    "ProviderIds": {
                        "Imdb": "tt9999999",
                        "Tmdb": "99999"
                    }
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "webhook failed: {resp}");
        assert_eq!(resp["segment_enqueued"], true);

        let mut resolved_row: Option<(String, i64)> = None;
        for _ in 0..80 {
            let row: Option<(String, i64)> = sqlx::query_as(
                "SELECT imdb_id, tmdb_id FROM segment_backfill_queue WHERE item_id = 'ep-bb-webhook'",
            )
            .fetch_optional(state.store.pool())
            .await
            .unwrap();
            if let Some((imdb, tmdb)) = row
                && imdb == "tt0903747"
                && tmdb == 1396
            {
                resolved_row = Some((imdb, tmdb));
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            resolved_row,
            Some(("tt0903747".into(), 1396)),
            "webhook backfill must override episode-level IDs with parent Series IDs"
        );
    }

    #[tokio::test]
    async fn d1_p2_4_segment_config_view_reports_effective_enabled_flags() {
        let (_dir, state, app, tok) = setup_test_app().await;

        {
            let mut cfg = state.config.write();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.introdb_enabled = true;
            cfg.emby.media_segments.todb_enabled = false;
            cfg.emby.media_segments.todb_api_key = "todb-secret-key".into();
            cfg.emby.media_segments.merge_chapters = true;
        }

        let (st, resp) =
            send_json(&app, "GET", "/api/emby/segments/status", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(resp["config"]["enabled"], true);
        assert_eq!(resp["config"]["introdb_enabled"], true);
        assert_eq!(resp["config"]["todb_enabled"], true);
        assert_eq!(resp["config"]["todb_api_key_set"], true);
        assert_eq!(resp["config"]["merge_chapters"], true);

        let todb_circuit = resp["circuits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["source"] == "todb")
            .unwrap();
        assert_eq!(todb_circuit["enabled"], resp["config"]["todb_enabled"]);

        // When master switch `enabled` is false, all effective flags must report false
        let disabled_cfg = hexgate_core::MediaSegmentsConfig {
            enabled: false,
            introdb_enabled: true,
            todb_enabled: true,
            todb_api_key: "todb-secret-key".into(),
            merge_chapters: true,
            ..Default::default()
        };
        let view = segment_config_view(&disabled_cfg);
        assert_eq!(view["enabled"], false);
        assert_eq!(view["introdb_enabled"], false);
        assert_eq!(view["todb_enabled"], false);
        assert_eq!(view["merge_chapters"], false);
    }

    #[tokio::test]
    async fn d5_p2_7_register_invite_accepts_go_format_same_day_future_timestamp() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let mock_emby = Router::new()
            .route("/Users", get(|| async { Json(json!([])) }))
            .route(
                "/Users/New",
                post(|Json(body): Json<Value>| async move {
                    let name = body["Name"].as_str().unwrap_or("u");
                    Json(json!({ "Id": format!("emby-{name}"), "Name": name }))
                }),
            )
            .route(
                "/Users/{uid}",
                get(|AxumPath(uid): AxumPath<String>| async move {
                    Json(json!({
                        "Id": uid,
                        "Name": "u",
                        "Policy": { "IsDisabled": false, "EnableAllFolders": true }
                    }))
                }),
            )
            .route(
                "/Users/{uid}/Password",
                post(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/Users/{uid}/Policy",
                post(|| async { StatusCode::NO_CONTENT }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-key".into();
        }
        state.sync_runtime_from_config().unwrap();

        let (st, created) = send_json(
            &app,
            "POST",
            "/api/emby/invites",
            Some(&tok),
            Some(json!({ "max_uses": 5, "valid_hours": 24 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let raw_token = created["invite_token"].as_str().unwrap().to_owned();
        let code = created["code"].as_str().unwrap().to_owned();

        // 1. Go/GORM `+08:00` space-separated future timestamp must be accepted
        let tz8 = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        let go_cst_future = (Utc::now() + ChronoDuration::hours(1))
            .with_timezone(&tz8)
            .format("%Y-%m-%d %H:%M:%S+08:00")
            .to_string();
        sqlx::query("UPDATE emby_invites SET expires_at = ? WHERE code = ?")
            .bind(&go_cst_future)
            .bind(&code)
            .execute(state.store.pool())
            .await
            .unwrap();

        let (st_cst, res_cst) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{raw_token}/register"),
            None,
            Some(json!({ "username": "go_cst_user", "password": "Password123!" })),
        )
        .await;
        assert_eq!(
            st_cst,
            StatusCode::OK,
            "Go +08:00 future timestamp failed: {res_cst}"
        );

        // 2. Same-day space-separated future timestamp whose string is lexicographically < UTC RFC3339
        let now_utc = Utc::now();
        let future_utc = now_utc + ChronoDuration::minutes(30);
        let go_same_day_future = if future_utc.date_naive() == now_utc.date_naive() {
            future_utc.format("%Y-%m-%d %H:%M:%S+00:00").to_string()
        } else {
            let tz_minus2 = chrono::FixedOffset::west_opt(2 * 3600).unwrap();
            future_utc
                .with_timezone(&tz_minus2)
                .format("%Y-%m-%d %H:%M:%S-02:00")
                .to_string()
        };
        assert!(
            go_same_day_future < now_utc.to_rfc3339(),
            "test fixture must trigger the old lexicographical bug"
        );
        sqlx::query("UPDATE emby_invites SET expires_at = ? WHERE code = ?")
            .bind(&go_same_day_future)
            .bind(&code)
            .execute(state.store.pool())
            .await
            .unwrap();

        let (st_same_day, res_same_day) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{raw_token}/register"),
            None,
            Some(json!({ "username": "go_same_day_user", "password": "Password123!" })),
        )
        .await;
        assert_eq!(
            st_same_day,
            StatusCode::OK,
            "same-day Go-format future timestamp must NOT be rejected: {res_same_day}"
        );

        // 3. Go/GORM `+08:00` past timestamp must still be rejected with 410 Gone
        let go_cst_past = (Utc::now() - ChronoDuration::minutes(5))
            .with_timezone(&tz8)
            .format("%Y-%m-%d %H:%M:%S+08:00")
            .to_string();
        sqlx::query("UPDATE emby_invites SET expires_at = ? WHERE code = ?")
            .bind(&go_cst_past)
            .bind(&code)
            .execute(state.store.pool())
            .await
            .unwrap();

        let (st_past, _) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{raw_token}/register"),
            None,
            Some(json!({ "username": "go_past_user", "password": "Password123!" })),
        )
        .await;
        assert_eq!(st_past, StatusCode::GONE);
    }

    #[tokio::test]
    async fn d1_p1_4_webhook_skips_risk_notification_when_emby_monitor_disabled() {
        let (_dir, state, app, _tok) = setup_test_app().await;

        let risk_notify_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_bg = risk_notify_hits.clone();
        let hook_router = Router::new().route(
            "/risk-hook",
            post(move || {
                let h = hits_bg.clone();
                async move {
                    h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hook_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, hook_router).await;
        });

        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "risk-disabled-key".into();
            cfg.emby_monitor.enabled = false;
            cfg.emby_monitor.max_concurrent_ips = 2;
            cfg.notification.enabled = true;
            cfg.notification.channel_type = "webhook".into();
            cfg.notification.events = vec!["risk".into()];
            cfg.notification.webhooks = vec![WebhookNotificationConfig {
                name: "risk-test-hook".into(),
                enabled: true,
                url: format!("http://{hook_addr}/risk-hook"),
                body: String::new(),
                extra: Default::default(),
            }];
        }
        state.sync_runtime_from_config().unwrap();

        // Send 2 concurrent playback sessions from distinct IPs for the same user while
        // `emby_monitor.enabled == false`.
        let sess1 = json!({
            "session_id": "sess-disabled-1",
            "user_id": "u-risk-disabled",
            "user_name": "RiskDisabledUser",
            "item_id": "item-1",
            "item_name": "Movie A",
            "client_ip": "1.1.1.1",
            "client_name": "Infuse"
        });
        let sess2 = json!({
            "session_id": "sess-disabled-2",
            "user_id": "u-risk-disabled",
            "user_name": "RiskDisabledUser",
            "item_id": "item-2",
            "item_name": "Movie B",
            "client_ip": "2.2.2.2",
            "client_name": "Infuse"
        });

        let (st1, res1) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=risk-disabled-key",
            None,
            Some(sess1),
        )
        .await;
        assert_eq!(st1, StatusCode::OK);
        assert_eq!(res1["recorded"], true);

        let (st2, res2) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=risk-disabled-key",
            None,
            Some(sess2),
        )
        .await;
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(res2["recorded"], true);
        assert!(
            res2["risk_alert"].is_null(),
            "risk_alert must be null when emby_monitor.enabled == false: {res2}"
        );
        assert_eq!(
            res2["risk_alerts"].as_array().map(Vec::len),
            Some(0),
            "risk_alerts must be empty when emby_monitor.enabled == false: {res2}"
        );

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            risk_notify_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "notify_risk_alert must NOT send notifications when emby_monitor.enabled == false"
        );
        // Active sessions must still have been recorded in monitor state
        assert_eq!(state.services.monitor.status().active_sessions, 2);
    }

    #[tokio::test]
    async fn d1_p1_1_non_playback_native_events_return_200_without_recording_or_risk_alert() {
        // Verify `is_playback_event` covers dot/case/separator variants and rejects non-playback events
        for ev in [
            "playback.start",
            "Playback.Start",
            "PlaybackStart",
            "playbackstart",
            "playback.progress",
            "PlaybackProgress",
            "playbackprogress",
            "playback.pause",
            "playbackpause",
            "playback.resume",
            "playback.unpause",
            "playbackunpause",
            "playback.stop",
        ] {
            assert!(
                is_playback_event(ev),
                "{ev} must be treated as playback event"
            );
        }
        for ev in [
            "system.webhooktest",
            "user.authenticated",
            "item.markplayed",
            "item.rate",
            "session.start",
            "",
        ] {
            assert!(
                !is_playback_event(ev),
                "{ev} must NOT be treated as playback event"
            );
        }

        let (_dir, state, app, _tok) = setup_test_app().await;
        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-d1-p1-1".into();
            cfg.emby_monitor.enabled = true;
            cfg.emby_monitor.max_concurrent_ips = 2;
            cfg.emby_monitor.action = "audit".into();
        }
        state.sync_runtime_from_config().unwrap();

        // 1. Official Emby Test Notification MUST return 200 OK with recorded=false and 0 active sessions
        let (st_test, res_test) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-d1-p1-1",
            None,
            Some(json!({
                "Title": "Test Notification",
                "Event": "system.webhooktest"
            })),
        )
        .await;
        assert_eq!(st_test, StatusCode::OK, "webhooktest failed: {res_test}");
        assert_eq!(res_test["ok"], true);
        assert_eq!(res_test["recorded"], false);
        assert_eq!(res_test["event"], "system.webhooktest");
        assert_eq!(state.services.monitor.status().active_sessions, 0);

        // 2. Seed a real active playback session for user `u-guard` at IP1
        let (st_play, res_play) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-d1-p1-1",
            None,
            Some(json!({
                "Event": "playback.start",
                "User": { "Id": "u-guard", "Name": "GuardUser" },
                "Session": {
                    "Id": "sess-ip1",
                    "RemoteEndPoint": "10.0.0.1",
                    "Client": "Infuse",
                    "DeviceName": "Apple TV"
                },
                "Item": { "Id": "mov-1", "Name": "Arrival", "Type": "Movie" }
            })),
        )
        .await;
        assert_eq!(st_play, StatusCode::OK);
        assert_eq!(res_play["recorded"], true);
        assert_eq!(state.services.monitor.status().active_sessions, 1);

        // 3. Send non-playback native events from IP2 for the same user -> MUST return 200 OK,
        //    NOT add an active session, and NOT trigger any risk_alert!
        for (ev_name, sess_id) in [
            ("user.authenticated", "sess-auth-ip2"),
            ("item.markplayed", "sess-mark-ip2"),
            ("item.rate", "sess-rate-ip2"),
            ("session.start", "sess-start-ip2"),
        ] {
            let (st, res) = send_json(
                &app,
                "POST",
                "/api/emby/event?api_key=wk-d1-p1-1",
                None,
                Some(json!({
                    "Event": ev_name,
                    "User": { "Id": "u-guard", "Name": "GuardUser" },
                    "Session": {
                        "Id": sess_id,
                        "RemoteEndPoint": "10.0.0.2",
                        "Client": "Emby Web",
                        "DeviceName": "Chrome"
                    },
                    "Item": { "Id": "mov-1", "Name": "Arrival", "Type": "Movie" }
                })),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{ev_name} must return 200: {res}");
            assert_eq!(res["ok"], true);
            assert_eq!(res["recorded"], false);
            assert!(
                res.get("risk_alert").is_none() || res["risk_alert"].is_null(),
                "{ev_name} must not emit risk_alert: {res}"
            );
        }

        assert_eq!(
            state.services.monitor.status().active_sessions,
            1,
            "non-playback events must not fabricate active playback sessions"
        );
        let (risk_rows, _) = state
            .store
            .query_risk_events(&EmbyRiskEventQuery {
                user: Some("u-guard".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            risk_rows.is_empty(),
            "non-playback events must not persist risk alerts: {risk_rows:?}"
        );
    }

    #[tokio::test]
    async fn d1_p1_2_delete_sync_immediate_remote_and_local_strm_combinations() {
        struct MockDeleteDriver {
            deleted_ids: Arc<Mutex<Vec<String>>>,
            should_fail: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl StorageDriver for MockDeleteDriver {
            fn kind(&self) -> hexgate_core::VfsKind {
                hexgate_core::VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(
                &self,
                path: &str,
            ) -> hexgate_core::Result<hexgate_core::VfsFile> {
                Ok(hexgate_core::VfsFile {
                    id: "dir-1".into(),
                    name: path.to_owned(),
                    path: path.to_owned(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(
                &self,
                _dir_id: &str,
            ) -> hexgate_core::Result<Vec<hexgate_core::VfsFile>> {
                Ok(Vec::new())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> hexgate_core::Result<Vec<hexgate_core::VfsFile>> {
                Ok(Vec::new())
            }
            async fn resolve_download(
                &self,
                _pick_code: &str,
                _user_agent: &str,
            ) -> hexgate_core::Result<hexgate_core::DownloadInfo> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn move_files(
                &self,
                _dst_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn delete_files(&self, file_ids: &[String]) -> hexgate_core::Result<()> {
                if self.should_fail.load(Ordering::SeqCst) {
                    return Err(HexError::Upstream {
                        code: 500,
                        message: "mock remote delete error".into(),
                    });
                }
                self.deleted_ids.lock().extend(file_ids.iter().cloned());
                Ok(())
            }
            async fn upload_file(
                &self,
                _local_path: &Path,
                _target_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn space_info(&self) -> hexgate_core::Result<hexgate_core::SpaceInfo> {
                Ok(hexgate_core::SpaceInfo::default())
            }
        }

        let (dir, state, app, _tok) = setup_test_app().await;
        let strm_root = dir.path().join("strm");
        std::fs::create_dir_all(&strm_root).unwrap();

        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-d1-p1-2".into();
            cfg.strm.output_dir = strm_root.to_string_lossy().into_owned();
            cfg.emby.emby_strm_path = "/media/strm".into();
            cfg.emby.hexgate_strm_path = strm_root.to_string_lossy().into_owned();
            cfg.emby.delete_sync_enabled = true;
            cfg.emby.delete_remote_115_enabled = true;
            cfg.emby.delayed_delete_enabled = false;
        }
        state.sync_runtime_from_config().unwrap();

        let deleted_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let should_fail = Arc::new(AtomicBool::new(false));
        state.drivers.register(
            "115",
            Arc::new(MockDeleteDriver {
                deleted_ids: deleted_ids.clone(),
                should_fail: should_fail.clone(),
            }),
        );

        // Seed remote_file_cache so STRM -> remote_file_id resolves to "fid-115-a"
        state
            .store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                id: 0,
                driver_name: "115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/ImmediateDel.mkv".into(),
                file_id: "fid-115-a".into(),
                parent_id: "dir-movies".into(),
                name: "ImmediateDel.mkv".into(),
                is_dir: false,
                size: 1024,
                modified_at: 0,
                pick_code: "pc-imm-a".into(),
                sha1: String::new(),
                updated_at: Utc::now().to_rfc3339(),
            })
            .await
            .unwrap();

        // Combo A (success): delete_sync=true, delete_remote_115=true, delayed_delete=false
        let strm_a = strm_root.join("ImmediateDel.strm");
        std::fs::write(
            &strm_a,
            "http://127.0.0.1:2083/strm/api/302?storage=115&path=/Movies/ImmediateDel.mkv",
        )
        .unwrap();

        let (st_a, res_a) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-d1-p1-2",
            None,
            Some(json!({
                "Event": "library.deleted",
                "Item": {
                    "Id": "emby-del-a",
                    "Name": "ImmediateDel",
                    "Path": "/media/strm/ImmediateDel.strm"
                }
            })),
        )
        .await;
        assert_eq!(st_a, StatusCode::OK, "combo A failed: {res_a}");
        assert_eq!(
            res_a["delete_action"]["mode"], "deleted_remote_immediately",
            "unexpected combo A delete_action: {res_a}"
        );
        assert_eq!(res_a["delete_action"]["remote_deleted"], true);
        assert_eq!(res_a["delete_action"]["local_removed"], true);
        assert_eq!(*deleted_ids.lock(), vec!["fid-115-a".to_owned()]);
        assert!(
            !strm_a.exists(),
            "local STRM must be removed after immediate cloud delete"
        );
        assert!(
            state
                .store
                .list_pending_deletions(50)
                .await
                .unwrap()
                .is_empty(),
            "immediate remote delete must NOT leave orphaned pending_deletions rows"
        );

        // Combo A (failure): if remote delete fails, local `.strm` MUST be preserved!
        should_fail.store(true, Ordering::SeqCst);
        let strm_a_fail = strm_root.join("ImmediateFail.strm");
        std::fs::write(
            &strm_a_fail,
            "http://127.0.0.1:2083/strm/api/302?storage=115&path=/Movies/ImmediateFail.mkv",
        )
        .unwrap();
        state
            .store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                id: 0,
                driver_name: "115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/ImmediateFail.mkv".into(),
                file_id: "fid-115-fail".into(),
                parent_id: "dir-movies".into(),
                name: "ImmediateFail.mkv".into(),
                is_dir: false,
                size: 1024,
                modified_at: 0,
                pick_code: "pc-imm-fail".into(),
                sha1: String::new(),
                updated_at: Utc::now().to_rfc3339(),
            })
            .await
            .unwrap();

        let (st_fail, res_fail) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-d1-p1-2",
            None,
            Some(json!({
                "Event": "library.deleted",
                "Item": {
                    "Id": "emby-del-fail",
                    "Name": "ImmediateFail",
                    "Path": "/media/strm/ImmediateFail.strm"
                }
            })),
        )
        .await;
        assert_eq!(st_fail, StatusCode::OK);
        assert_eq!(res_fail["delete_action"]["mode"], "delete_remote_failed");
        assert_eq!(res_fail["delete_action"]["remote_deleted"], false);
        assert_eq!(res_fail["delete_action"]["local_removed"], false);
        assert!(
            strm_a_fail.exists(),
            "local STRM MUST be preserved when remote cloud deletion fails"
        );
        should_fail.store(false, Ordering::SeqCst);

        // Combo B: delete_sync=true, delete_remote_115=false, delayed_delete=true ->
        // local `.strm` MUST still be deleted directly without enqueuing pending_deletions!
        {
            let mut cfg = state.config.write();
            cfg.emby.delete_remote_115_enabled = false;
            cfg.emby.delayed_delete_enabled = true;
        }
        state.sync_runtime_from_config().unwrap();
        state.drivers.register(
            "115",
            Arc::new(MockDeleteDriver {
                deleted_ids: deleted_ids.clone(),
                should_fail: should_fail.clone(),
            }),
        );

        let strm_b = strm_root.join("LocalOnly.strm");
        std::fs::write(
            &strm_b,
            "http://127.0.0.1:2083/strm/api/302?storage=115&path=/Movies/LocalOnly.mkv",
        )
        .unwrap();

        let (st_b, res_b) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-d1-p1-2",
            None,
            Some(json!({
                "Event": "library.deleted",
                "Item": {
                    "Id": "emby-del-b",
                    "Name": "LocalOnly",
                    "Path": "/media/strm/LocalOnly.strm"
                }
            })),
        )
        .await;
        assert_eq!(st_b, StatusCode::OK, "combo B failed: {res_b}");
        assert_eq!(res_b["delete_action"]["mode"], "immediate_strm");
        assert_eq!(res_b["delete_action"]["removed"], true);
        assert!(
            !strm_b.exists(),
            "Combo B must delete local STRM even when delayed_delete_enabled=true"
        );
        assert_eq!(
            deleted_ids.lock().len(),
            1,
            "Combo B must NOT invoke remote cloud delete"
        );
        assert!(
            state
                .store
                .list_pending_deletions(50)
                .await
                .unwrap()
                .is_empty(),
            "Combo B must NOT enqueue pending_deletions"
        );
    }

    #[tokio::test]
    async fn d1_p2_2_prewarm_next_episode_jellyfin_no_userid_picks_s01e03_not_s01e01() {
        // Pure unit checks for `select_next_episode_from_items`
        let unsorted = vec![
            json!({ "Id": "ep-1", "ParentIndexNumber": 1, "IndexNumber": 1 }),
            json!({ "Id": "ep-s2-1", "ParentIndexNumber": 2, "IndexNumber": 1 }),
            json!({ "Id": "ep-3", "ParentIndexNumber": 1, "IndexNumber": 3 }),
            json!({ "Id": "ep-2", "ParentIndexNumber": 1, "IndexNumber": 2 }),
        ];
        assert_eq!(
            select_next_episode_from_items(&unsorted, "ep-2", Some((1, 2)))
                .and_then(|v| v["Id"].as_str()),
            Some("ep-3"),
            "S01E02 must select S01E03 even in unsorted list"
        );
        assert_eq!(
            select_next_episode_from_items(&unsorted, "ep-3", Some((1, 3)))
                .and_then(|v| v["Id"].as_str()),
            Some("ep-s2-1"),
            "season finale S01E03 must select S02E01"
        );
        assert_eq!(
            select_next_episode_from_items(&unsorted, "ep-s2-1", Some((2, 1))),
            None,
            "series finale must return None and NEVER wrap back to S01E01"
        );

        struct MockNon115PreheatDriver {
            resolved_keys: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl StorageDriver for MockNon115PreheatDriver {
            fn kind(&self) -> hexgate_core::VfsKind {
                hexgate_core::VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "alist-jf"
            }
            async fn get_dir_by_path(
                &self,
                path: &str,
            ) -> hexgate_core::Result<hexgate_core::VfsFile> {
                Ok(hexgate_core::VfsFile {
                    id: format!("dir:{path}"),
                    name: path.to_owned(),
                    path: path.to_owned(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(
                &self,
                _dir_id: &str,
            ) -> hexgate_core::Result<Vec<hexgate_core::VfsFile>> {
                Ok(vec![
                    hexgate_core::VfsFile {
                        id: "f-e1".into(),
                        name: "S01E01.mkv".into(),
                        path: "/TV/Show/S01E01.mkv".into(),
                        pick_code: "/TV/Show/S01E01.mkv".into(),
                        size: 100,
                        ..Default::default()
                    },
                    hexgate_core::VfsFile {
                        id: "f-e3".into(),
                        name: "S01E03.mkv".into(),
                        path: "/TV/Show/S01E03.mkv".into(),
                        pick_code: "/TV/Show/S01E03.mkv".into(),
                        size: 300,
                        ..Default::default()
                    },
                ])
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> hexgate_core::Result<Vec<hexgate_core::VfsFile>> {
                Ok(Vec::new())
            }
            async fn resolve_download(
                &self,
                pick_code: &str,
                _user_agent: &str,
            ) -> hexgate_core::Result<hexgate_core::DownloadInfo> {
                self.resolved_keys.lock().push(pick_code.to_owned());
                Ok(hexgate_core::DownloadInfo {
                    url: format!("https://cdn.example.com{pick_code}"),
                    file_name: "ep.mkv".into(),
                    file_size: 300,
                    pick_code: pick_code.to_owned(),
                    headers: HashMap::new(),
                })
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn move_files(
                &self,
                _dst_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn upload_file(
                &self,
                _local_path: &Path,
                _target_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn space_info(&self) -> hexgate_core::Result<hexgate_core::SpaceInfo> {
                Ok(hexgate_core::SpaceInfo::default())
            }
        }

        let (dir, state, _app, _tok) = setup_test_app().await;
        let strm_root = dir.path().join("strm_jf");
        std::fs::create_dir_all(&strm_root).unwrap();
        let e1_strm = strm_root.join("S01E01.strm");
        let e2_strm = strm_root.join("S01E02.strm");
        let e3_strm = strm_root.join("S01E03.strm");
        std::fs::write(
            &e1_strm,
            "http://127.0.0.1:2083/strm/api/302?storage=alist-jf&path=/TV/Show/S01E01.mkv",
        )
        .unwrap();
        std::fs::write(
            &e2_strm,
            "http://127.0.0.1:2083/strm/api/302?storage=alist-jf&path=/TV/Show/S01E02.mkv",
        )
        .unwrap();
        std::fs::write(
            &e3_strm,
            "http://127.0.0.1:2083/strm/api/302?storage=alist-jf&path=/TV/Show/S01E03.mkv",
        )
        .unwrap();

        let resolved_keys = Arc::new(Mutex::new(Vec::<String>::new()));
        state.drivers.register(
            "alist-jf",
            Arc::new(MockNon115PreheatDriver {
                resolved_keys: resolved_keys.clone(),
            }),
        );

        let e1_str = e1_strm.to_string_lossy().into_owned();
        let e2_str = e2_strm.to_string_lossy().into_owned();
        let e3_str = e3_strm.to_string_lossy().into_owned();

        // Mock Jellyfin server (root paths WITHOUT `/emby` prefix!)
        let mock_jellyfin = Router::new()
            .route(
                "/Items",
                get(move || {
                    let e2p = e2_str.clone();
                    async move {
                        Json(json!({
                            "Items": [{
                                "Id": "jf-ep-2",
                                "Type": "Episode",
                                "Name": "Episode 2",
                                "SeriesId": "jf-ser-1",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 2,
                                "Path": e2p
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/Shows/jf-ser-1/Episodes",
                get(move || {
                    let e1p = e1_str.clone();
                    let e3p = e3_str.clone();
                    async move {
                        Json(json!({
                            "Items": [
                                {
                                    "Id": "jf-ep-1",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 1,
                                    "Path": e1p
                                },
                                {
                                    "Id": "jf-ep-2",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 2
                                },
                                {
                                    "Id": "jf-ep-3",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 3,
                                    "Path": e3p
                                }
                            ]
                        }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_jellyfin).await;
        });

        let emby_cfg = EmbyConfig {
            url: format!("http://{addr}"),
            api_key: "jf-preheat-key".into(),
            ..Default::default()
        };

        // Invoke with empty user_id AND empty series_id so it must:
        // 1) auto-resolve Jellyfin root `/Items?Ids=jf-ep-2` without `/emby`,
        // 2) query `/Shows/jf-ser-1/Episodes` without `/emby`,
        // 3) pick S01E03 (NOT S01E01),
        // 4) preheat non-115 driver `alist-jf`!
        prewarm_next_episode_task(
            state.clone(),
            emby_cfg,
            String::new(),
            String::new(),
            "jf-ep-2".into(),
            None,
            "127.0.0.1".into(),
        )
        .await;

        assert_eq!(
            *resolved_keys.lock(),
            vec!["/TV/Show/S01E03.mkv".to_owned()],
            "Jellyfin no-user_id preheat playing S01E02 must preheat S01E03 and NOT S01E01"
        );
        assert!(
            state
                .non115_url_cache
                .contains_key("alist-jf|/TV/Show/S01E03.mkv|Mozilla/5.0"),
            "non-115 preheat must populate non115_url_cache for S01E03"
        );
        assert!(
            !state
                .non115_url_cache
                .contains_key("alist-jf|/TV/Show/S01E01.mkv|Mozilla/5.0"),
            "S01E01 must NOT be preheated"
        );
    }

    #[test]
    fn d6_p2_3_preheat_and_self_heal_dedupe_prunes_expired_and_caps_4096() {
        let map: DashMap<String, Instant> = DashMap::new();
        let t0 = Instant::now();

        // 1. Duplicate suppression within TTL and re-claim after expiration
        assert!(claim_ttl_dedupe_slot(
            &map,
            "k1",
            Duration::from_secs(30),
            MAX_PLAYBACK_DEDUPE_ENTRIES,
            t0
        ));
        assert!(!claim_ttl_dedupe_slot(
            &map,
            "k1",
            Duration::from_secs(30),
            MAX_PLAYBACK_DEDUPE_ENTRIES,
            t0 + Duration::from_secs(10)
        ));
        assert!(claim_ttl_dedupe_slot(
            &map,
            "k1",
            Duration::from_secs(30),
            MAX_PLAYBACK_DEDUPE_ENTRIES,
            t0 + Duration::from_secs(31)
        ));

        // 2. Expired entries are pruned on subsequent claim
        let t_base = t0 + Duration::from_secs(100);
        for i in 0..50 {
            map.insert(format!("expired-{i}"), t_base - Duration::from_secs(1));
        }
        assert!(claim_ttl_dedupe_slot(
            &map,
            "fresh",
            Duration::from_secs(600),
            MAX_PLAYBACK_DEDUPE_ENTRIES,
            t_base
        ));
        assert_eq!(
            map.len(),
            1,
            "all expired entries must be pruned via retain"
        );
        assert!(map.contains_key("fresh"));

        // 3. Capacity cap of 4096 enforced when inserting more than 4096 live entries
        map.clear();
        for i in 0..(MAX_PLAYBACK_DEDUPE_ENTRIES + 25) {
            let now = t_base + Duration::from_millis(i as u64);
            assert!(claim_ttl_dedupe_slot(
                &map,
                &format!("live-{i}"),
                Duration::from_secs(600),
                MAX_PLAYBACK_DEDUPE_ENTRIES,
                now
            ));
            assert!(
                map.len() <= MAX_PLAYBACK_DEDUPE_ENTRIES,
                "dedupe map must never exceed {MAX_PLAYBACK_DEDUPE_ENTRIES} entries (got {})",
                map.len()
            );
        }
        assert_eq!(map.len(), MAX_PLAYBACK_DEDUPE_ENTRIES);
        assert!(
            !map.contains_key("live-0"),
            "oldest entries must be evicted once cap is reached"
        );
        assert!(map.contains_key(&format!("live-{}", MAX_PLAYBACK_DEDUPE_ENTRIES + 24)));
    }

    #[tokio::test]
    async fn wave21_b1_d1_p1_1_delayed_delete_enriches_missing_remote_file_id_from_driver() {
        struct MockDelayedLookupDriver;

        #[async_trait::async_trait]
        impl StorageDriver for MockDelayedLookupDriver {
            fn kind(&self) -> hexgate_core::VfsKind {
                hexgate_core::VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(
                &self,
                path: &str,
            ) -> hexgate_core::Result<hexgate_core::VfsFile> {
                Ok(hexgate_core::VfsFile {
                    id: "dir-movies-delayed".into(),
                    name: path.to_owned(),
                    path: path.to_owned(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(
                &self,
                _dir_id: &str,
            ) -> hexgate_core::Result<Vec<hexgate_core::VfsFile>> {
                Ok(vec![hexgate_core::VfsFile {
                    id: "fid-driver-resolved-99".into(),
                    parent_id: "dir-movies-delayed".into(),
                    name: "UncachedDelayed.mkv".into(),
                    path: "/Movies/UncachedDelayed.mkv".into(),
                    size: 4_294_967_296,
                    is_dir: false,
                    pick_code: "pc-driver-99".into(),
                    ..Default::default()
                }])
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> hexgate_core::Result<Vec<hexgate_core::VfsFile>> {
                Ok(Vec::new())
            }
            async fn resolve_download(
                &self,
                _pick_code: &str,
                _user_agent: &str,
            ) -> hexgate_core::Result<hexgate_core::DownloadInfo> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn move_files(
                &self,
                _dst_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn upload_file(
                &self,
                _local_path: &Path,
                _target_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn space_info(&self) -> hexgate_core::Result<hexgate_core::SpaceInfo> {
                Ok(hexgate_core::SpaceInfo::default())
            }
        }

        let (dir, state, app, _tok) = setup_test_app().await;
        let strm_root = dir.path().join("strm_delayed");
        std::fs::create_dir_all(&strm_root).unwrap();

        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-wave21-b1-del".into();
            cfg.strm.output_dir = strm_root.to_string_lossy().into_owned();
            cfg.emby.emby_strm_path = "/media/strm".into();
            cfg.emby.hexgate_strm_path = strm_root.to_string_lossy().into_owned();
            cfg.emby.delete_sync_enabled = true;
            cfg.emby.delete_remote_115_enabled = true;
            cfg.emby.delayed_delete_enabled = true;
        }
        state.sync_runtime_from_config().unwrap();
        state
            .drivers
            .register("115", Arc::new(MockDelayedLookupDriver));

        // Do NOT seed `remote_file_cache` or `files`: delayed branch must fall back to driver lookup
        let strm_path = strm_root.join("UncachedDelayed.strm");
        std::fs::write(
            &strm_path,
            "http://127.0.0.1:2083/strm/api/302?storage=115&path=/Movies/UncachedDelayed.mkv",
        )
        .unwrap();

        let (st, res) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-wave21-b1-del",
            None,
            Some(json!({
                "Event": "library.deleted",
                "Item": {
                    "Id": "emby-del-delayed-1",
                    "Name": "UncachedDelayed",
                    "Path": "/media/strm/UncachedDelayed.strm"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "delayed delete webhook failed: {res}");
        assert_eq!(res["delete_action"]["mode"], "delayed");
        assert_eq!(
            res["delete_action"]["remote_file_id"],
            "fid-driver-resolved-99"
        );
        assert!(
            strm_path.exists(),
            "delayed delete must preserve local STRM until purge"
        );

        let rows = state.store.list_pending_deletions(20).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].remote_file_id, "fid-driver-resolved-99");
        assert_eq!(rows[0].remote_path, "/Movies/UncachedDelayed.mkv");
        assert_eq!(rows[0].size_bytes, 4_294_967_296);

        // Also verify path-like pick_code enrichment when remote_path is empty
        let mut target_by_pick = ResolvedCloudDeletionTarget {
            driver_name: "115".into(),
            remote_file_id: String::new(),
            remote_path: String::new(),
            pick_code: "/Movies/UncachedDelayed.mkv".into(),
            size_bytes: 0,
        };
        let _ = enrich_cloud_deletion_target_from_driver(&state, &mut target_by_pick).await;
        assert_eq!(target_by_pick.remote_file_id, "fid-driver-resolved-99");
        assert_eq!(target_by_pick.remote_path, "/Movies/UncachedDelayed.mkv");
        assert_eq!(target_by_pick.size_bytes, 4_294_967_296);
    }

    #[tokio::test]
    async fn wave21_b1_d1_p1_2_webhook_expired_missing_rechecks_done_queue() {
        let introdb_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_cl = introdb_hits.clone();
        let mock_introdb = axum::Router::new().route(
            "/segments",
            get(move || {
                let h = hits_cl.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "intro": {
                            "start_ms": 15000,
                            "end_ms": 95000,
                            "confidence": 0.96
                        }
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let introdb_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_introdb).await;
        });

        let (_dir, state, app, _tok) = setup_test_app().await;
        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-wave21-b1-seg".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.introdb_enabled = true;
            cfg.emby.media_segments.introdb_base_url = format!("http://{introdb_addr}");
            cfg.emby.media_segments.todb_enabled = false;
        }
        state.sync_runtime_from_config().unwrap();

        let expired_ts = (Utc::now() - ChronoDuration::days(10)).to_rfc3339();
        let fresh_ts = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        let now_ts = Utc::now().to_rfc3339();

        for (item_id, ep_num, checked_at, queue_status) in [
            ("ep-wh-exp", 1_i64, expired_ts.clone(), "done"),
            ("ep-wh-fresh", 2_i64, fresh_ts.clone(), "done"),
            ("ep-wh-proc", 3_i64, expired_ts.clone(), "processing"),
        ] {
            state
                .store
                .replace_item_media_segments(
                    item_id,
                    &[hexgate_db::MediaSegmentRow {
                        id: 0,
                        item_id: item_id.into(),
                        segment_type: "Intro".into(),
                        series_id: "ser-wh-1".into(),
                        series_key: "imdb:tt7654321".into(),
                        series_name: "WebhookShow".into(),
                        episode_name: item_id.into(),
                        imdb_id: "tt7654321".into(),
                        tmdb_id: 0,
                        season_number: 1,
                        episode_number: ep_num,
                        start_ms: 0,
                        end_ms: 0,
                        source: "introdb".into(),
                        confidence: 0.0,
                        status: "missing".into(),
                        anomaly_reason: String::new(),
                        checked_at,
                        created_at: now_ts.clone(),
                        updated_at: now_ts.clone(),
                    }],
                )
                .await
                .unwrap();

            state
                .store
                .enqueue_segment_backfill(
                    &hexgate_db::SegmentBackfillQueueRow {
                        item_id: item_id.into(),
                        series_id: "ser-wh-1".into(),
                        series_key: "imdb:tt7654321".into(),
                        series_name: "WebhookShow".into(),
                        episode_name: item_id.into(),
                        imdb_id: "tt7654321".into(),
                        tmdb_id: 0,
                        season_number: 1,
                        episode_number: ep_num,
                        reason: "initial".into(),
                        priority: 5,
                        status: queue_status.into(),
                        attempts: 1,
                        next_retry_at: now_ts.clone(),
                        last_error: String::new(),
                        created_at: now_ts.clone(),
                        updated_at: now_ts.clone(),
                    },
                    false,
                )
                .await
                .unwrap();
        }

        // 1. Fresh (<7d) missing + 'done' must stay 'done' and NOT hit IntroDB
        let (st_fresh, _) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-wave21-b1-seg",
            None,
            Some(json!({
                "Event": "playback.start",
                "User": { "Id": "u1", "Name": "alice" },
                "Item": {
                    "Id": "ep-wh-fresh",
                    "Type": "Episode",
                    "SeriesId": "ser-wh-1",
                    "ParentIndexNumber": 1,
                    "IndexNumber": 2,
                    "ProviderIds": { "Imdb": "tt7654321" }
                }
            })),
        )
        .await;
        assert_eq!(st_fresh, StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            introdb_hits.load(Ordering::SeqCst),
            0,
            "fresh missing row with 'done' queue must NOT be rechecked"
        );

        // 2. Expired (>7d) missing + 'processing' must NOT overwrite 'processing'
        let (st_proc, _) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-wave21-b1-seg",
            None,
            Some(json!({
                "Event": "playback.start",
                "User": { "Id": "u1", "Name": "alice" },
                "Item": {
                    "Id": "ep-wh-proc",
                    "Type": "Episode",
                    "SeriesId": "ser-wh-1",
                    "ParentIndexNumber": 1,
                    "IndexNumber": 3,
                    "ProviderIds": { "Imdb": "tt7654321" }
                }
            })),
        )
        .await;
        assert_eq!(st_proc, StatusCode::OK);
        let proc_row = state
            .store
            .list_segment_backfill_queue(20)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.item_id == "ep-wh-proc")
            .unwrap();
        assert_eq!(proc_row.status, "processing");

        // 3. Expired (>7d) missing + 'done' MUST reset 'done' -> 'pending' and drain_once fetches Intro!
        let (st_exp, _) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-wave21-b1-seg",
            None,
            Some(json!({
                "Event": "playback.start",
                "User": { "Id": "u1", "Name": "alice" },
                "Item": {
                    "Id": "ep-wh-exp",
                    "Type": "Episode",
                    "SeriesId": "ser-wh-1",
                    "ParentIndexNumber": 1,
                    "IndexNumber": 1,
                    "ProviderIds": { "Imdb": "tt7654321" }
                }
            })),
        )
        .await;
        assert_eq!(st_exp, StatusCode::OK);

        let mut persisted_intro = false;
        for _ in 0..40 {
            let segs = state
                .store
                .list_media_segments_for_items(&["ep-wh-exp".into()])
                .await
                .unwrap();
            if segs.get("ep-wh-exp").is_some_and(|rows| {
                rows.iter()
                    .any(|s| s.status == "ok" && s.start_ms == 15000 && s.end_ms == 95000)
            }) {
                persisted_intro = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            persisted_intro,
            "expired missing webhook must break 'done' deadlock and re-fetch Intro segment"
        );
        assert!(introdb_hits.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn wave24_b2_group_disabled_route_syncs_admin_manual_ban_state() {
        let mock_emby = Router::new()
            .route(
                "/Users/{uid}",
                get(|AxumPath(uid): AxumPath<String>| async move {
                    Json(json!({
                        "Id": uid,
                        "Name": format!("User-{uid}"),
                        "Policy": { "IsDisabled": false }
                    }))
                }),
            )
            .route(
                "/Users/{uid}/Policy",
                post(|AxumPath(_uid): AxumPath<String>| async move { StatusCode::NO_CONTENT }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let (_dir, state, app, tok) = setup_test_app().await;
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-wave24-b2".into();
        }
        state.sync_runtime_from_config().unwrap();

        let (_, grp) = send_json(
            &app,
            "POST",
            "/api/users/emby/groups",
            Some(&tok),
            Some(json!({ "name": "Wave24BanGroup" })),
        )
        .await;
        let gid = grp["id"].as_str().unwrap().to_owned();

        for (uid, uname) in [
            ("u-w24-new", "Alice"),
            ("u-w24-grace", "Bob"),
            ("u-w24-outside", "Carol"),
        ] {
            sqlx::query(
                "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, created_at, updated_at) VALUES (?, ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            )
            .bind(uid)
            .bind(uname)
            .execute(state.store.pool())
            .await
            .unwrap();
        }
        state
            .services
            .monitor
            .add_group_member(&gid, "u-w24-new")
            .await
            .unwrap();
        state
            .services
            .monitor
            .add_group_member(&gid, "u-w24-grace")
            .await
            .unwrap();

        let old_ts = "2026-01-01T00:00:00Z";
        for (uid, uname) in [("u-w24-grace", "Bob"), ("u-w24-outside", "Carol")] {
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, 'expired_grace_exhausted', 1, 'grace exhausted', ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uname)
            .bind(old_ts)
            .bind(old_ts)
            .execute(state.store.pool())
            .await
            .unwrap();
        }

        // 1. Disable group -> writes `admin_manual` for new member and overwrites `expired_grace_exhausted`
        let (st_dis, res_dis) = send_json(
            &app,
            "PUT",
            &format!("/api/users/emby/groups/{gid}/disabled"),
            Some(&tok),
            Some(json!({ "disabled": true })),
        )
        .await;
        assert_eq!(st_dis, StatusCode::OK, "group disable failed: {res_dis}");
        assert_eq!(res_dis["success_count"], 2);
        assert_eq!(res_dis["fail_count"], 0);

        let expected_msg = format!("disabled by admin group: {gid}");
        for (uid, expected_name) in [("u-w24-new", "Alice"), ("u-w24-grace", "Bob")] {
            assert!(
                !state
                    .services
                    .monitor
                    .get_user_by_id(uid)
                    .await
                    .unwrap()
                    .unwrap()
                    .enabled
            );
            let (uname, reason, active, message, cleared_at): (
                String,
                String,
                i64,
                String,
                Option<String>,
            ) = sqlx::query_as(
                "SELECT emby_user_name, reason, active, message, cleared_at FROM emby_user_ban_states WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_one(state.store.pool())
            .await
            .unwrap();
            assert_eq!(uname, expected_name);
            assert_eq!(reason, "admin_manual");
            assert_eq!(active, 1);
            assert_eq!(message, expected_msg);
            assert!(cleared_at.is_none());
        }

        // Outside user remains untouched
        let (out_reason, out_active, out_cleared): (String, i64, Option<String>) = sqlx::query_as(
            "SELECT reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = 'u-w24-outside'",
        )
        .fetch_one(state.store.pool())
        .await
        .unwrap();
        assert_eq!(out_reason, "expired_grace_exhausted");
        assert_eq!(out_active, 1);
        assert!(out_cleared.is_none());

        // 2. Re-enable group -> preserves audit row with `active = 0` and non-NULL `cleared_at`
        let (st_en, res_en) = send_json(
            &app,
            "PUT",
            &format!("/api/users/emby/groups/{gid}/disabled"),
            Some(&tok),
            Some(json!({ "disabled": false })),
        )
        .await;
        assert_eq!(st_en, StatusCode::OK, "group enable failed: {res_en}");
        assert_eq!(res_en["success_count"], 2);
        assert_eq!(res_en["fail_count"], 0);

        for uid in ["u-w24-new", "u-w24-grace"] {
            assert!(
                state
                    .services
                    .monitor
                    .get_user_by_id(uid)
                    .await
                    .unwrap()
                    .unwrap()
                    .enabled
            );
            let (reason, active, cleared_at): (String, i64, Option<String>) = sqlx::query_as(
                "SELECT reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_one(state.store.pool())
            .await
            .unwrap();
            assert_eq!(reason, "admin_manual");
            assert_eq!(active, 0);
            assert!(
                cleared_at.as_deref().is_some_and(|s| !s.trim().is_empty()),
                "group enable must set cleared_at instead of deleting audit row"
            );
        }

        // 3. Re-disable group -> reactivates `admin_manual` and clears `cleared_at` back to NULL
        let (st_re, _) = send_json(
            &app,
            "PUT",
            &format!("/api/users/emby/groups/{gid}/disabled"),
            Some(&tok),
            Some(json!({ "disabled": true })),
        )
        .await;
        assert_eq!(st_re, StatusCode::OK);
        for uid in ["u-w24-new", "u-w24-grace"] {
            let (reason, active, cleared_at): (String, i64, Option<String>) = sqlx::query_as(
                "SELECT reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_one(state.store.pool())
            .await
            .unwrap();
            assert_eq!(reason, "admin_manual");
            assert_eq!(active, 1);
            assert!(cleared_at.is_none());
        }
    }

    #[tokio::test]
    async fn wave24_b2_immediate_delete_p115open_offline_pickcode_decode_and_canonical_cache_cleanup()
     {
        struct MockP115OpenImmediateDeleteDriver {
            dir_lookups: Arc<std::sync::atomic::AtomicUsize>,
            list_calls: Arc<std::sync::atomic::AtomicUsize>,
            deleted_ids: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl StorageDriver for MockP115OpenImmediateDeleteDriver {
            fn kind(&self) -> hexgate_core::VfsKind {
                hexgate_core::VfsKind::P115Open
            }
            fn account_name(&self) -> &str {
                "open_primary"
            }
            async fn get_dir_by_path(
                &self,
                _path: &str,
            ) -> hexgate_core::Result<hexgate_core::VfsFile> {
                self.dir_lookups.fetch_add(1, Ordering::SeqCst);
                Err(HexError::Unsupported(
                    "must not call get_dir_by_path".into(),
                ))
            }
            async fn list_dir(
                &self,
                _dir_id: &str,
            ) -> hexgate_core::Result<Vec<hexgate_core::VfsFile>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Err(HexError::Unsupported("must not call list_dir".into()))
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> hexgate_core::Result<Vec<hexgate_core::VfsFile>> {
                Ok(Vec::new())
            }
            async fn resolve_download(
                &self,
                _pick_code: &str,
                _user_agent: &str,
            ) -> hexgate_core::Result<hexgate_core::DownloadInfo> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn move_files(
                &self,
                _dst_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn delete_files(&self, file_ids: &[String]) -> hexgate_core::Result<()> {
                self.deleted_ids.lock().extend(file_ids.iter().cloned());
                Ok(())
            }
            async fn upload_file(
                &self,
                _local_path: &Path,
                _target_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn space_info(&self) -> hexgate_core::Result<hexgate_core::SpaceInfo> {
                Ok(hexgate_core::SpaceInfo::default())
            }
        }

        let (dir, state, app, _tok) = setup_test_app().await;
        let strm_root = dir.path().join("strm_open115_imm");
        std::fs::create_dir_all(&strm_root).unwrap();

        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-wave24-b2-open".into();
            cfg.strm.output_dir = strm_root.to_string_lossy().into_owned();
            cfg.emby.emby_strm_path = "/media/strm".into();
            cfg.emby.hexgate_strm_path = strm_root.to_string_lossy().into_owned();
            cfg.emby.delete_sync_enabled = true;
            cfg.emby.delete_remote_115_enabled = true;
            cfg.emby.delayed_delete_enabled = false;
        }
        state.sync_runtime_from_config().unwrap();

        // Pure P115Open setup: NO Cookie driver in pool115
        assert!(state.pool115.primary_driver().is_none());
        let dir_lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let deleted_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        state.drivers.register(
            "115open",
            Arc::new(MockP115OpenImmediateDeleteDriver {
                dir_lookups: dir_lookups.clone(),
                list_calls: list_calls.clone(),
                deleted_ids: deleted_ids.clone(),
            }),
        );

        // 1. Zero-request offline pick_code decode ("a0xxxx" -> "15") + canonical & raw remote_file_cache cleanup by remote_id
        state
            .store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                driver_name: "open_primary".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/OpenByCanonId.mkv".into(),
                file_id: "15".into(),
                name: "OpenByCanonId.mkv".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        state
            .store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                driver_name: "115open".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/OpenByRawId.mkv".into(),
                file_id: "15".into(),
                name: "OpenByRawId.mkv".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let strm_1 = strm_root.join("OpenZeroReq.strm");
        std::fs::write(
            &strm_1,
            "http://127.0.0.1:2083/strm/api/302?storage=115open&pickcode=a0xxxx",
        )
        .unwrap();

        let (st1, res1) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-wave24-b2-open",
            None,
            Some(json!({
                "Event": "library.deleted",
                "Item": {
                    "Id": "emby-open-imm-1",
                    "Name": "OpenZeroReq",
                    "Path": "/media/strm/OpenZeroReq.strm"
                }
            })),
        )
        .await;
        assert_eq!(
            st1,
            StatusCode::OK,
            "immediate delete webhook 1 failed: {res1}"
        );
        assert_eq!(res1["delete_action"]["mode"], "deleted_remote_immediately");
        assert_eq!(res1["delete_action"]["remote_file_id"], "15");
        assert_eq!(res1["delete_action"]["local_removed"], true);
        assert!(!strm_1.exists());
        assert_eq!(
            dir_lookups.load(Ordering::SeqCst),
            0,
            "P115Open offline pick_code decode must issue zero get_dir_by_path calls"
        );
        assert_eq!(
            list_calls.load(Ordering::SeqCst),
            0,
            "P115Open offline pick_code decode must issue zero list_dir calls"
        );
        assert_eq!(*deleted_ids.lock(), vec!["15".to_owned()]);
        assert!(
            state
                .store
                .get_remote_file_by_path("open_primary", "/Movies/OpenByCanonId.mkv")
                .await
                .unwrap()
                .is_none(),
            "canonical remote_file_cache entry must be cleaned after immediate delete"
        );
        assert!(
            state
                .store
                .get_remote_file_by_path("115open", "/Movies/OpenByRawId.mkv")
                .await
                .unwrap()
                .is_none(),
            "raw driver remote_file_cache entry must be cleaned after immediate delete"
        );

        // 2. Verify `dual115` alias zero-request offline decode even when remote_path is populated,
        // plus canonical remote_file_cache & `files` table cleanup by path
        let mut dual_target = ResolvedCloudDeletionTarget {
            driver_name: "dual115".into(),
            remote_file_id: String::new(),
            remote_path: "/Movies/DualAliasUncached.mkv".into(),
            pick_code: "fa0xxxx".into(),
            size_bytes: 0,
        };
        let dual_drv = enrich_cloud_deletion_target_from_driver(&state, &mut dual_target).await;
        assert!(
            dual_drv.is_some(),
            "dual115 alias must resolve to registered P115Open driver"
        );
        assert_eq!(dual_target.remote_file_id, "15");
        assert_eq!(dir_lookups.load(Ordering::SeqCst), 0);
        assert_eq!(list_calls.load(Ordering::SeqCst), 0);

        state
            .store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                driver_name: "open_primary".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/OpenPathClean.mkv".into(),
                file_id: String::new(),
                name: "OpenPathClean.mkv".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        state
            .store
            .upsert_remote_file(&hexgate_db::RemoteFileCacheRow {
                driver_name: "115open".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/OpenPathClean.mkv".into(),
                file_id: String::new(),
                name: "OpenPathClean.mkv".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        state
            .store
            .upsert_file(&hexgate_db::FileRow {
                fid: "15".into(),
                name: "OpenPathClean.mkv".into(),
                path: "/Movies/OpenPathClean.mkv".into(),
                pick_code: "fa0xxxx".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let strm_2 = strm_root.join("OpenPathClean.strm");
        std::fs::write(
            &strm_2,
            "http://127.0.0.1:2083/strm/api/302?storage=115open&pickcode=fa0xxxx&path=/Movies/OpenPathClean.mkv",
        )
        .unwrap();

        let (st2, res2) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-wave24-b2-open",
            None,
            Some(json!({
                "Event": "library.deleted",
                "Item": {
                    "Id": "emby-open-imm-2",
                    "Name": "OpenPathClean",
                    "Path": "/media/strm/OpenPathClean.strm"
                }
            })),
        )
        .await;
        assert_eq!(
            st2,
            StatusCode::OK,
            "immediate delete webhook 2 failed: {res2}"
        );
        assert_eq!(res2["delete_action"]["mode"], "deleted_remote_immediately");
        assert_eq!(res2["delete_action"]["remote_file_id"], "15");
        assert!(!strm_2.exists());
        assert_eq!(dir_lookups.load(Ordering::SeqCst), 0);
        assert_eq!(list_calls.load(Ordering::SeqCst), 0);
        assert!(
            state
                .store
                .get_remote_file_by_path("open_primary", "/Movies/OpenPathClean.mkv")
                .await
                .unwrap()
                .is_none(),
            "canonical remote_file_cache row by path must be cleaned"
        );
        assert!(
            state
                .store
                .get_remote_file_by_path("115open", "/Movies/OpenPathClean.mkv")
                .await
                .unwrap()
                .is_none(),
            "raw remote_file_cache row by path must be cleaned"
        );
        assert!(
            state
                .store
                .get_file_by_path("/Movies/OpenPathClean.mkv")
                .await
                .unwrap()
                .is_none(),
            "files table row must be cleaned by delete_file_by_path"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave25_d1_webhook_delete_guardrails_reject_symlinks_traversal_and_root() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let strm_root = dir.path().join("strm");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&strm_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let real_strm = strm_root.join("RealMovie.strm");
        std::fs::write(
            &real_strm,
            "http://127.0.0.1:2083/strm/api/302?pickcode=a0xxxx",
        )
        .unwrap();
        let outside_secret = outside_dir.join("Secret.strm");
        std::fs::write(
            &outside_secret,
            "http://127.0.0.1:2083/strm/api/302?pickcode=a0xxxx",
        )
        .unwrap();

        // 1. Symlink inside STRM root pointing to outside file
        let link_to_outside = strm_root.join("EscapeLink.strm");
        std::os::unix::fs::symlink(&outside_secret, &link_to_outside).unwrap();

        // 2. Symlink inside STRM root pointing to real STRM file inside STRM root
        let link_inside = strm_root.join("AliasLink.strm");
        std::os::unix::fs::symlink(&real_strm, &link_inside).unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-w25-guard".into();
            cfg.emby.delete_sync_enabled = true;
            cfg.emby.delete_remote_115_enabled = false;
            cfg.emby.emby_strm_path = "/media/strm".into();
            cfg.emby.hexgate_strm_path = strm_root.to_string_lossy().into_owned();
            cfg.strm.output_dir = strm_root.to_string_lossy().into_owned();
        }
        let app = build_router(state.clone());

        for (item_id, emby_path) in [
            ("id-escape", "/media/strm/EscapeLink.strm"),
            ("id-alias", "/media/strm/AliasLink.strm"),
            ("id-trav", "/media/strm/sub/../RealMovie.strm"),
        ] {
            let (st, res) = send_json(
                &app,
                "POST",
                "/api/emby/event?api_key=wk-w25-guard",
                None,
                Some(json!({
                    "Event": "library.deleted",
                    "Item": { "Id": item_id, "Name": "Test", "Path": emby_path }
                })),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "res={res}");
            assert!(
                res["delete_action"].is_null(),
                "guardrail must block {emby_path}, got: {res}"
            );
        }

        // All target files and symlinks must remain untouched
        assert!(real_strm.exists());
        assert!(outside_secret.exists());
        assert!(std::fs::symlink_metadata(&link_to_outside).is_ok());
        assert!(std::fs::symlink_metadata(&link_inside).is_ok());

        // Root `/` configured as STRM output dir must NEVER allow deleting files outside real roots
        {
            let mut cfg = state.config.write();
            cfg.emby.emby_strm_path = String::new();
            cfg.emby.hexgate_strm_path = "/".into();
            cfg.strm.output_dir = "/".into();
        }
        let (st_root, res_root) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-w25-guard",
            None,
            Some(json!({
                "Event": "library.deleted",
                "Item": {
                    "Id": "id-root-slash",
                    "Name": "Secret",
                    "Path": outside_secret.to_string_lossy()
                }
            })),
        )
        .await;
        assert_eq!(st_root, StatusCode::OK, "res_root={res_root}");
        assert!(
            res_root["delete_action"].is_null(),
            "root '/' must be rejected as allowed deletion root, got: {res_root}"
        );
        assert!(outside_secret.exists());
    }

    #[tokio::test]
    async fn wave25_d1_shadow_movie_imdb_cleanup_on_full_sync_and_delete_webhook() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // Seed two IMDb movie shadow markers: one TMDB+IMDb and one IMDb-only (`tmdb_id == 0`)
        state
            .store
            .put_user_preference(
                EMBY_SHADOW_MOVIE_IMDB_USER_KEY,
                "tt1111111",
                &json!({"item_id": "mv-1", "tmdb_id": 1001, "path": "/media/Movies/Keep.mkv"})
                    .to_string(),
            )
            .await
            .unwrap();
        state
            .store
            .put_user_preference(
                EMBY_SHADOW_MOVIE_IMDB_USER_KEY,
                "tt2222222",
                &json!({"item_id": "mv-imdb-only", "tmdb_id": 0, "path": "/media/Movies/ImdbOnly.mkv"})
                    .to_string(),
            )
            .await
            .unwrap();
        state
            .store
            .put_user_preference(
                EMBY_SHADOW_MOVIE_IMDB_USER_KEY,
                "tt3333333",
                &json!({"item_id": "mv-stale", "tmdb_id": 1003, "path": "/media/Movies/Stale.mkv"})
                    .to_string(),
            )
            .await
            .unwrap();

        // 1. Delete webhook removes IMDb-only movie marker cleanly
        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-w25-imdb".into();
            cfg.emby.delete_sync_enabled = false;
        }
        let app = build_router(state.clone());
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-w25-imdb",
            None,
            Some(json!({
                "Event": "library.deleted",
                "Item": {
                    "Id": "mv-imdb-only",
                    "Name": "ImdbOnly",
                    "Path": "/media/Movies/ImdbOnly.mkv"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            state
                .store
                .get_user_preference(EMBY_SHADOW_MOVIE_IMDB_USER_KEY, "tt2222222")
                .await
                .unwrap()
                .is_none(),
            "delete webhook must clean IMDb-only movie shadow preference"
        );
        assert!(
            state
                .store
                .get_user_preference(EMBY_SHADOW_MOVIE_IMDB_USER_KEY, "tt1111111")
                .await
                .unwrap()
                .is_some()
        );

        // 2. Full shadow sync retains active tt1111111 and prunes stale tt3333333
        let items_handler = |Query(q): Query<HashMap<String, String>>| async move {
            let types = q.get("IncludeItemTypes").cloned().unwrap_or_default();
            if types.eq_ignore_ascii_case("Movie") {
                Json(json!({
                    "TotalRecordCount": 1,
                    "Items": [{
                        "Id": "mv-1",
                        "Name": "Keep Movie",
                        "ProviderIds": { "Tmdb": "1001", "Imdb": "tt1111111" },
                        "Path": "/media/Movies/Keep.mkv",
                        "DateCreated": "2026-12-26T00:00:00Z",
                        "DateLastSaved": "2026-12-26T00:00:00Z"
                    }]
                }))
            } else {
                Json(json!({ "TotalRecordCount": 0, "Items": [] }))
            }
        };
        let mock_emby = Router::new()
            .route("/Items", get(items_handler))
            .route("/emby/Items", get(items_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-k".into();
        }
        let res = sync_emby_shadow_episodes_parity(&state, true)
            .await
            .unwrap();
        assert_eq!(res.movies_upserted, 1);
        assert!(
            state
                .store
                .get_user_preference(EMBY_SHADOW_MOVIE_IMDB_USER_KEY, "tt1111111")
                .await
                .unwrap()
                .is_some(),
            "active movie IMDb marker must remain after full sync"
        );
        assert!(
            state
                .store
                .get_user_preference(EMBY_SHADOW_MOVIE_IMDB_USER_KEY, "tt3333333")
                .await
                .unwrap()
                .is_none(),
            "stale movie IMDb marker must be pruned on full sync"
        );
    }

    #[tokio::test]
    async fn wave25_d1_immediate_delete_cleans_files_by_fid_and_filemanager_cache() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // Seed `files` table row (pure pickcode delete where remote_path is empty)
        state
            .store
            .upsert_file(&hexgate_db::FileRow {
                fid: "fid-pure-pc-1".into(),
                name: "PurePickCode.mkv".into(),
                path: "/Movies/PurePickCode.mkv".into(),
                pick_code: "pc_pure_1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        state
            .store
            .upsert_remote_dir_cache("open_primary", "p115open", "/Movies", "cid-movies")
            .await
            .unwrap();

        cleanup_caches_after_immediate_delete(
            &state,
            "open_primary",
            "fid-pure-pc-1",
            "",
            "pc_pure_1",
        )
        .await;

        assert!(
            state
                .store
                .get_file_by_path("/Movies/PurePickCode.mkv")
                .await
                .unwrap()
                .is_none(),
            "pure pickcode immediate delete must clean `files` row via delete_file_by_fid"
        );
        assert!(
            state
                .store
                .get_remote_dir_cache("open_primary", "/Movies")
                .await
                .unwrap()
                .is_none(),
            "immediate delete must invalidate filemanager remote_dir_cache"
        );
    }

    #[tokio::test]
    async fn wave26_d1_shadow_episodes_never_polluted_with_episode_tmdb_id() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "wk-w26-shadow".into();
        }
        let app = build_router(state.clone());

        // 1. Webhook inline resolution via existing shadow row (Emby not configured):
        //    must reuse parent Series TMDB 1396 and NEVER insert episode TMDB 999888.
        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .upsert_emby_shadow_episodes_batch(&[EmbyShadowEpisodeRow {
                id: 0,
                item_id: "ep-cached-s01e01".into(),
                series_id: "ser-cached".into(),
                series_name: "Cached Show".into(),
                tmdb_id: 1396,
                season_number: 1,
                episode_number: 1,
                path: "/media/TV/Cached/S01E01.mkv".into(),
                emby_date_created: Some(now_iso.clone()),
                emby_date_last_saved: Some(now_iso.clone()),
                seen_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
            }])
            .await
            .unwrap();

        let (st1, _) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-w26-shadow",
            None,
            Some(json!({
                "Event": "library.new",
                "Item": {
                    "Id": "ep-cached-s01e02",
                    "Name": "Episode 2",
                    "Type": "Episode",
                    "SeriesId": "ser-cached",
                    "SeriesName": "Cached Show",
                    "ParentIndexNumber": 1,
                    "IndexNumber": 2,
                    "Path": "/media/TV/Cached/S01E02.mkv",
                    "ProviderIds": { "Tmdb": "999888" }
                }
            })),
        )
        .await;
        assert_eq!(st1, StatusCode::OK);

        let polluted_cached: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM emby_shadow_episodes WHERE tmdb_id = 999888")
                .fetch_one(state.store.pool())
                .await
                .unwrap();
        assert_eq!(
            polluted_cached.0, 0,
            "episode-level TMDB ID 999888 must never be inserted into emby_shadow_episodes"
        );
        let cached_ep2: Option<(i64,)> = sqlx::query_as(
            "SELECT tmdb_id FROM emby_shadow_episodes WHERE item_id = 'ep-cached-s01e02'",
        )
        .fetch_optional(state.store.pool())
        .await
        .unwrap();
        assert_eq!(
            cached_ep2,
            Some((1396,)),
            "webhook must resolve parent Series TMDB ID from existing shadow row"
        );

        // 2. Webhook inline resolution via mock Emby `/Items?Ids=ser-1&Fields=ProviderIds`
        //    and full shadow sync skipping an episode whose parent Series has no TMDB ID.
        let items_handler = |Query(q): Query<HashMap<String, String>>| async move {
            let ids = q.get("Ids").cloned().unwrap_or_default();
            if !ids.is_empty() {
                let mut items = Vec::new();
                for raw_id in ids.split(',').map(str::trim) {
                    if raw_id == "ser-1" {
                        items.push(json!({
                            "Id": "ser-1",
                            "Type": "Series",
                            "Name": "Parent Series One",
                            "ProviderIds": { "Tmdb": "2468" }
                        }));
                    } else if raw_id == "ser-notmdb" {
                        items.push(json!({
                            "Id": "ser-notmdb",
                            "Type": "Series",
                            "Name": "No TMDB Series",
                            "ProviderIds": {}
                        }));
                    }
                }
                return Json(json!({
                    "TotalRecordCount": items.len(),
                    "Items": items
                }));
            }
            let types = q.get("IncludeItemTypes").cloned().unwrap_or_default();
            if types.eq_ignore_ascii_case("Series") {
                Json(json!({
                    "TotalRecordCount": 2,
                    "Items": [
                        {
                            "Id": "ser-1",
                            "Name": "Parent Series One",
                            "ProviderIds": { "Tmdb": "2468" }
                        },
                        {
                            "Id": "ser-notmdb",
                            "Name": "No TMDB Series",
                            "ProviderIds": {}
                        }
                    ]
                }))
            } else if types.eq_ignore_ascii_case("Episode") {
                Json(json!({
                    "TotalRecordCount": 2,
                    "Items": [
                        {
                            "Id": "ep-sync-ser1",
                            "Name": "S01E01",
                            "SeriesId": "ser-1",
                            "SeriesName": "Parent Series One",
                            "ParentIndexNumber": 1,
                            "IndexNumber": 1,
                            "Path": "/media/TV/Ser1/S01E01.mkv",
                            "ProviderIds": { "Tmdb": "777666" },
                            "DateCreated": "2026-12-26T00:00:00Z",
                            "DateLastSaved": "2026-12-26T00:00:00Z"
                        },
                        {
                            "Id": "ep-sync-notmdb",
                            "Name": "Orphan Ep",
                            "SeriesId": "ser-notmdb",
                            "SeriesName": "No TMDB Series",
                            "ParentIndexNumber": 1,
                            "IndexNumber": 1,
                            "Path": "/media/TV/NoTmdb/S01E01.mkv",
                            "ProviderIds": { "Tmdb": "888777" },
                            "DateCreated": "2026-12-26T00:00:00Z",
                            "DateLastSaved": "2026-12-26T00:00:00Z"
                        }
                    ]
                }))
            } else {
                Json(json!({ "TotalRecordCount": 0, "Items": [] }))
            }
        };
        let mock_emby = Router::new()
            .route("/Items", get(items_handler))
            .route("/emby/Items", get(items_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        // Mark shadow sync state as previously synced so the webhook's spawned incremental sync
        // does not trigger a full prune before our inline assertions complete.
        state
            .store
            .set_emby_shadow_sync_state(SHADOW_SYNC_STATE_NAME, &now_iso)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "emby-k".into();
        }

        let (st2, _) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=wk-w26-shadow",
            None,
            Some(json!({
                "Event": "library.new",
                "Item": {
                    "Id": "ep-ser1-s01e05",
                    "Name": "Episode 5",
                    "Type": "Episode",
                    "SeriesId": "ser-1",
                    "SeriesName": "Parent Series One",
                    "ParentIndexNumber": 1,
                    "IndexNumber": 5,
                    "Path": "/media/TV/Ser1/S01E05.mkv",
                    "ProviderIds": { "Tmdb": "999888" }
                }
            })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK);

        let polluted_wh: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM emby_shadow_episodes WHERE tmdb_id = 999888")
                .fetch_one(state.store.pool())
                .await
                .unwrap();
        assert_eq!(
            polluted_wh.0, 0,
            "webhook must NOT insert episode TMDB ID 999888 into emby_shadow_episodes"
        );
        let resolved_ep5: Option<(i64,)> = sqlx::query_as(
            "SELECT tmdb_id FROM emby_shadow_episodes WHERE item_id = 'ep-ser1-s01e05'",
        )
        .fetch_optional(state.store.pool())
        .await
        .unwrap();
        assert_eq!(
            resolved_ep5,
            Some((2468,)),
            "webhook must resolve parent Series TMDB ID 2468 via Emby /Items?Ids=ser-1"
        );

        // 3. Full shadow sync must skip `ep-sync-notmdb` even though it carries `ProviderIds.Tmdb = "888777"`.
        let mut sync_res = None;
        for _ in 0..100 {
            match sync_emby_shadow_episodes_parity(&state, true).await {
                Ok(res) => {
                    sync_res = Some(res);
                    break;
                }
                Err(e) if e.contains("正在同步中") => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("sync_emby_shadow_episodes_parity failed: {e}"),
            }
        }
        let res = sync_res.expect("shadow sync should complete within retry window");
        assert!(
            res.skipped_no_tmdb >= 1,
            "episode whose parent Series lacks TMDB ID must be skipped: {res:?}"
        );

        let ep_ser1_row: Option<(i64,)> = sqlx::query_as(
            "SELECT tmdb_id FROM emby_shadow_episodes WHERE item_id = 'ep-sync-ser1'",
        )
        .fetch_optional(state.store.pool())
        .await
        .unwrap();
        assert_eq!(
            ep_ser1_row,
            Some((2468,)),
            "full sync must store parent Series TMDB ID 2468 rather than episode TMDB 777666"
        );

        let ep_notmdb_count: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM emby_shadow_episodes WHERE item_id = 'ep-sync-notmdb' OR tmdb_id = 888777",
        )
        .fetch_one(state.store.pool())
        .await
        .unwrap();
        assert_eq!(
            ep_notmdb_count.0, 0,
            "full sync must NEVER fall back to episode-level TMDB ID 888777"
        );
    }

    #[tokio::test]
    async fn watch_calendar_and_playback_sessions_prefer_host_bridge_ssot() {
        struct PlaybackHostStub;

        #[async_trait::async_trait]
        impl hexgate_core::HostUserProvisioningBridge for PlaybackHostStub {
            async fn list_libraries(
                &self,
            ) -> hexgate_core::Result<Vec<hexgate_core::HostLibrarySummary>> {
                Ok(Vec::new())
            }
            async fn list_users(&self) -> hexgate_core::Result<Vec<hexgate_core::HostUserSummary>> {
                Ok(Vec::new())
            }
            async fn get_user(
                &self,
                _user_id: &str,
            ) -> hexgate_core::Result<Option<hexgate_core::HostUserSummary>> {
                Ok(None)
            }
            async fn find_user_by_name(
                &self,
                _username: &str,
            ) -> hexgate_core::Result<Option<hexgate_core::HostUserSummary>> {
                Ok(None)
            }
            async fn create_user(
                &self,
                _req: hexgate_core::HostProvisionUserRequest,
            ) -> hexgate_core::Result<hexgate_core::HostUserSummary> {
                Err(hexgate_core::HexError::Other("not implemented".into()))
            }
            async fn rollback_provisioned_user(&self, _user_id: &str) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn set_user_enabled(
                &self,
                _user_id: &str,
                _enabled: bool,
                _reason: &str,
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn update_user_library_scope(
                &self,
                _user_id: &str,
                _scope: hexgate_core::HostUserLibraryScope,
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn update_user_access_limits(
                &self,
                _user_id: &str,
                _limits: hexgate_core::HostUserAccessLimits,
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn list_active_playback_sessions(
                &self,
            ) -> hexgate_core::Result<Vec<hexgate_core::HostActivePlaybackSession>> {
                Ok(Vec::new())
            }
            async fn query_playback_sessions(
                &self,
                _query: &hexgate_core::HostPlaybackSessionQuery,
            ) -> hexgate_core::Result<Option<(Vec<hexgate_core::HostPlaybackSessionRecord>, i64)>>
            {
                Ok(Some((
                    vec![hexgate_core::HostPlaybackSessionRecord {
                        session_id: "lux-sess-1".into(),
                        user_id: "u-lux-1".into(),
                        user_name: "Alice".into(),
                        item_id: "item-42".into(),
                        media: "Interstellar".into(),
                        source: "strm".into(),
                        driver: String::new(),
                        ip: "192.168.1.10".into(),
                        client: "Infuse".into(),
                        device: "Apple TV".into(),
                        started_at_unix: 1_767_225_600,
                        ended_at_unix: Some(1_767_229_200),
                        duration_seconds: 3600,
                        progress_percent: 75.5,
                        updated_at_unix: 1_767_229_200,
                    }],
                    1,
                )))
            }
            async fn stop_playback_session(
                &self,
                _session_id: &str,
                _reason: &str,
            ) -> hexgate_core::Result<bool> {
                Ok(false)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = hexgate_db::Database::connect(&dir.path().join("hex.db"))
            .await
            .unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.set_host_users(Some(std::sync::Arc::new(PlaybackHostStub)));

        // Even with an empty local emby_playback_sessions table, watch calendar reads host SSOT.
        let (events, total) = build_watch_calendar_data(&state, 30, None, None, None, 50).await;
        assert_eq!(total, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["session_id"], "lux-sess-1");
        assert_eq!(events[0]["title"], "Interstellar");
        assert_eq!(events[0]["user_name"], "Alice");
        assert_eq!(events[0]["progress_percent"], 75.5);

        let (rows, rows_total) = query_playback_sessions_preferring_host(
            &state,
            &EmbyPlaybackSessionQuery {
                page: Some(1),
                page_size: Some(20),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rows_total, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "lux-sess-1");
        assert_eq!(rows[0].emby_user_name, "Alice");
        assert_eq!(rows[0].duration_seconds, 3600);
    }
}
