//! HexPool P2P rapid-upload pool (full federation + challenge + receive), PT keepalive /
//! 28-site catalog / browser extension & CookieCloud sync / custom adapters,
//! full qBittorrent & Transmission downloader management (15+ routes),
//! admin-protected OpenAPI 3.1, and MCP JSON-RPC.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path as FsPath;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use futures_util::future::join_all;
use hexgate_core::config::{
    DownloaderPathMapping, HexPoolConfig, PluginInstanceConfig, is_secret_mask_sentinel,
};
use hexgate_core::{HexError, StorageDriver, VfsKind};
use hexgate_db::{
    CustomPtAdapterRow, HexPoolPublishedFileRow, HexPoolPublishedStats, MediaItemRow,
    MediaPipelineJobRow, MediaSeasonRow, ShareTransferSnapshotRow, SystemLogQuery,
    binding_scope_for_strm_task,
};
use hexgate_organizer::MEDIA_ERROR_SNAPSHOT_MISSING;
use hexgate_services::hexpool::{ERR_CODE_ASSIST_DISABLED, HexPoolPurityFilter, HexPoolStats};
use hexgate_services::{
    ApplyNodeRequest, ApplyStatusRequest, BrowseQuery as HpBrowseQuery, ChallengeRequest,
    CookieCloudItem, CookieCloudPayload, HEXPOOL_HEADER_SIGNATURE, HEXPOOL_HEADER_TIMESTAMP,
    HexPoolGatewayClient, HexPoolScanReport, ReceiveBatchResult, ReceiveItemInput,
    RegisterNodeRequest, ResourceMetadata, build_ws_url, builtin_pt_site_catalog,
    fetch_cookiecloud, find_pt_preset_by_id, match_pt_preset_by_host, sync_cookies_to_pt_instances,
    verify_webhook_signature,
};
use hexgate_sources::anime::{AnimeRssConfig, AnimeRssSource, AnimeSite};
use hexgate_sources::bencode::{TorrentMetadata, extract_magnet_info_hash, parse_torrent_metadata};
use hexgate_sources::downloaders::{
    AddTorrentOptions, DownloaderClient, DownloaderLimits, DownloaderQueueAction,
    DownloaderShareLimits, DownloaderTaskLimits, DownloaderTaskOptions, PathDetectOptions,
    QBittorrentClient, SubmitTorrentResult, TagUpdateMode, TrackerAction, TransmissionClient,
    detect_path_mapping,
};
use hexgate_sources::pt::{PtRssFeedItem, PtSource, PtSourceConfig};
use hexgate_sources::ptadapter::{
    AI_GUIDE_MARKDOWN, AdapterCredentials, AdapterPackage, AdapterPreviewResult, ExecutionInput,
    RuntimeOptions, SettingField, execute_preview_with_http_client, parse_package_json,
};
use hexgate_sources::ptcatalog::{self, DRIVER_CUSTOM_SCRIPT, DRIVER_MTEAM_API};
use hexgate_sources::{SearchQuery, SourcePayload};
use hexgate_strm::{
    StrmRunOptions, resolve_account_key, resolve_effective_task_for_driver,
    scoped_baseline_task_key,
};
use hexgate_subscription::MediaIdentityMeta;
use hexgate_upload::TaskKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::{AdminAuth, constant_time_eq, extract_bearer_header};
use crate::pluginhost::{RemoteDownloaderClient, RemoteSourceClient, normalize_plugin_id};
use crate::routes::{api_err, api_ok};
use crate::state::{AppState, HexPoolReceiveTaskResult};

static LAST_PT_COOKIE_SYNC: LazyLock<parking_lot::RwLock<Option<Value>>> =
    LazyLock::new(|| parking_lot::RwLock::new(None));

pub fn routes() -> Router<AppState> {
    Router::new()
        // =====================================================================
        // HexPool P2P Rapid-Assist Pool (Webhook Challenge + Admin Federation)
        // =====================================================================
        .route("/api/hexpool/callback/challenge", post(hexpool_challenge))
        .route("/api/hexpool/status", get(hexpool_status))
        .route("/api/hexpool/stats", get(hexpool_stats))
        .route("/api/hexpool/config", put(hexpool_update_config))
        .route("/api/hexpool/connection", delete(hexpool_disconnect))
        .route("/api/hexpool/apply", post(hexpool_apply))
        .route(
            "/api/hexpool/apply/status",
            get(hexpool_apply_status_get).post(hexpool_apply_status_post),
        )
        .route("/api/hexpool/register", post(hexpool_register))
        .route("/api/hexpool/remote/browse", get(hexpool_remote_browse))
        .route("/api/hexpool/browse", get(hexpool_browse))
        .route("/api/hexpool/publish", post(hexpool_publish))
        .route("/api/hexpool/publish/sync", post(hexpool_publish_sync))
        .route("/api/hexpool/sync", post(hexpool_publish_sync))
        .route("/api/hexpool/publish/scan", post(hexpool_publish_sync))
        .route(
            "/api/hexpool/publish/paths",
            post(hexpool_publish_paths_locked),
        )
        .route("/api/hexpool/published", get(hexpool_published))
        .route(
            "/api/hexpool/published/{id}",
            put(hexpool_toggle_published).delete(hexpool_delete_published),
        )
        .route(
            "/api/hexpool/published/{id}/toggle",
            put(hexpool_toggle_published),
        )
        .route("/api/hexpool/receive", post(hexpool_receive))
        .route(
            "/api/hexpool/receive/{task_id}",
            get(hexpool_receive_status),
        )
        .route("/api/hexpool/tunnel/status", get(hexpool_tunnel_status))
        .route("/api/hexpool/logs", get(hexpool_logs))
        // =====================================================================
        // PT Keepalive, 28-Site Catalog, Extension/CookieCloud Sync & Adapters
        // =====================================================================
        .route("/api/pt/keepalive/status", get(pt_keepalive_status))
        .route("/api/pt/keepalive/run", post(pt_keepalive_run))
        .route("/api/pt/keepalive/run-all", post(pt_keepalive_run))
        .route(
            "/api/pt/keepalive/{instance_id}/run",
            post(pt_keepalive_run_single),
        )
        .route(
            "/api/pt/keepalive/{instance_id}/manual-login",
            post(pt_keepalive_manual_login),
        )
        .route("/api/pt/rss/status", get(pt_rss_status))
        .route("/api/pt/rss/run", post(pt_rss_run))
        .route("/api/pt/rss/discover", post(pt_rss_discover))
        .route("/api/pt/rss/autofill", post(pt_rss_discover))
        .route(
            "/api/pt/rss/config",
            get(get_pt_rss_config).put(put_pt_rss_config),
        )
        .route("/api/pt/extension/ping", get(pt_ext_ping))
        .route("/api/pt/extension/sites", get(pt_ext_sites))
        .route("/api/pt/extension/cookies", post(pt_ext_push_cookies))
        .route("/api/pt/catalog", get(pt_site_catalog))
        .route("/api/pt/sites/catalog", get(pt_site_catalog))
        .route(
            "/api/pt/cookie-sync/config",
            get(get_pt_cookie_sync_config).put(put_pt_cookie_sync_config),
        )
        .route(
            "/api/cookiesync/config",
            get(get_pt_cookie_sync_config).put(put_pt_cookie_sync_config),
        )
        .route("/api/pt/cookie-sync/run", post(run_pt_cookie_sync))
        .route(
            "/api/pt/cookie-sync/extension-token/rotate",
            post(rotate_pt_ext_token),
        )
        .route(
            "/api/pt/cookie-sync/extension-token",
            delete(revoke_pt_ext_token),
        )
        // Custom PT Adapters — both /api/pt/adapters/* and /api/pt/custom-adapters/*
        .route(
            "/api/pt/adapters",
            get(list_custom_pt_adapters).post(import_custom_pt_adapter),
        )
        .route("/api/pt/adapters/import", post(import_custom_pt_adapter))
        .route("/api/pt/adapters/ai-guide", get(custom_pt_adapter_ai_guide))
        .route(
            "/api/pt/adapters/ai-instructions",
            get(custom_pt_adapter_ai_guide),
        )
        .route(
            "/api/pt/adapters/preview",
            post(preview_custom_pt_adapter_inline),
        )
        .route(
            "/api/pt/adapters/{id}",
            get(get_custom_pt_adapter).delete(delete_custom_pt_adapter),
        )
        .route(
            "/api/pt/adapters/{id}/enabled",
            put(set_custom_pt_adapter_enabled),
        )
        .route(
            "/api/pt/adapters/{id}/settings",
            put(update_custom_pt_adapter_settings),
        )
        .route(
            "/api/pt/adapters/{id}/rollback",
            post(rollback_custom_pt_adapter),
        )
        .route(
            "/api/pt/adapters/{id}/export",
            get(export_custom_pt_adapter),
        )
        .route(
            "/api/pt/adapters/{id}/preview",
            post(preview_custom_pt_adapter_by_id),
        )
        .route(
            "/api/pt/custom-adapters",
            get(list_custom_pt_adapters).post(import_custom_pt_adapter),
        )
        .route(
            "/api/pt/custom-adapters/import",
            post(import_custom_pt_adapter),
        )
        .route(
            "/api/pt/custom-adapters/ai-guide",
            get(custom_pt_adapter_ai_guide),
        )
        .route(
            "/api/pt/custom-adapters/ai-instructions",
            get(custom_pt_adapter_ai_guide),
        )
        .route(
            "/api/pt/custom-adapters/preview",
            post(preview_custom_pt_adapter_inline),
        )
        .route(
            "/api/pt/custom-adapters/{id}",
            get(get_custom_pt_adapter).delete(delete_custom_pt_adapter),
        )
        .route(
            "/api/pt/custom-adapters/{id}/enabled",
            put(set_custom_pt_adapter_enabled),
        )
        .route(
            "/api/pt/custom-adapters/{id}/settings",
            put(update_custom_pt_adapter_settings),
        )
        .route(
            "/api/pt/custom-adapters/{id}/rollback",
            post(rollback_custom_pt_adapter),
        )
        .route(
            "/api/pt/custom-adapters/{id}/export",
            get(export_custom_pt_adapter),
        )
        .route(
            "/api/pt/custom-adapters/{id}/preview",
            post(preview_custom_pt_adapter_by_id),
        )
        // =====================================================================
        // Full Downloader Management (P0-15: qBittorrent & Transmission)
        // =====================================================================
        .route("/api/downloaders", get(list_downloaders))
        .route("/api/downloaders/tasks", get(list_all_downloader_tasks))
        .route(
            "/api/downloaders/landing-health",
            get(downloader_landing_health),
        )
        .route(
            "/api/downloaders/detect-path",
            post(downloader_detect_path_body),
        )
        .route("/api/downloaders/submit", post(downloader_submit_body))
        .route("/api/downloaders/{id}/status", get(downloader_status))
        .route(
            "/api/downloaders/{id}/free-space",
            get(downloader_free_space),
        )
        .route(
            "/api/downloaders/{id}/limits",
            get(downloader_get_limits)
                .post(downloader_set_limits)
                .put(downloader_set_limits),
        )
        .route(
            "/api/downloaders/{id}/detect-path",
            post(downloader_detect_path_by_id),
        )
        .route(
            "/api/downloaders/{id}/add-torrent",
            post(downloader_add_torrent),
        )
        .route("/api/downloaders/{id}/submit", post(downloader_add_torrent))
        .route(
            "/api/downloaders/{id}/tasks",
            get(list_single_downloader_tasks),
        )
        .route(
            "/api/downloaders/{id}/tasks/pause",
            post(downloader_pause_tasks),
        )
        .route(
            "/api/downloaders/{id}/tasks/resume",
            post(downloader_resume_tasks),
        )
        .route(
            "/api/downloaders/{id}/tasks/delete",
            post(downloader_delete_tasks),
        )
        .route(
            "/api/downloaders/{id}/tasks/recheck",
            post(downloader_recheck_tasks),
        )
        .route(
            "/api/downloaders/{id}/tasks/reannounce",
            post(downloader_reannounce_tasks),
        )
        .route(
            "/api/downloaders/{id}/tasks/move",
            post(downloader_move_tasks),
        )
        .route(
            "/api/downloaders/{id}/tasks/files",
            post(downloader_set_files_body),
        )
        .route(
            "/api/downloaders/{id}/tasks/category",
            post(downloader_set_category),
        )
        .route(
            "/api/downloaders/{id}/tasks/tags",
            post(downloader_update_tags),
        )
        .route(
            "/api/downloaders/{id}/tasks/limits",
            post(downloader_set_task_limits),
        )
        .route(
            "/api/downloaders/{id}/tasks/task-limits",
            post(downloader_set_task_limits),
        )
        .route(
            "/api/downloaders/{id}/tasks/options",
            post(downloader_set_task_options),
        )
        .route(
            "/api/downloaders/{id}/tasks/queue",
            post(downloader_queue_action),
        )
        .route(
            "/api/downloaders/{id}/tasks/share-limits",
            post(downloader_set_share_limits),
        )
        .route(
            "/api/downloaders/{id}/tasks/trackers",
            post(downloader_manage_trackers_body),
        )
        .route(
            "/api/downloaders/{id}/tasks/trackers/replace",
            post(downloader_replace_trackers),
        )
        .route(
            "/api/downloaders/{id}/trackers/replace",
            post(downloader_replace_trackers),
        )
        .route(
            "/api/downloaders/{id}/tasks/{hash}",
            get(downloader_task_detail),
        )
        .route(
            "/api/downloaders/{id}/tasks/{hash}/detail",
            get(downloader_task_detail),
        )
        .route(
            "/api/downloaders/{id}/tasks/{hash}/files",
            post(downloader_set_files_by_hash),
        )
        .route(
            "/api/downloaders/{id}/tasks/{hash}/trackers",
            post(downloader_manage_trackers_by_hash),
        )
        // =====================================================================
        // OpenAPI 3.1 (P2: AdminAuth protected) & MCP JSON-RPC
        // =====================================================================
        .route("/api/openapi.json", get(openapi_spec))
        .route("/api/mcp", post(mcp_rpc))
}

// =============================================================================
// HexPool P2P Rapid-Assist Handlers (P0-07 Strict Security Redlines)
// =============================================================================

/// Webhook challenge callback: strictly verifies HMAC-SHA256 using `hexpool.callback_secret`
/// (NEVER `system.webhook_api_key`), enforces 256 KiB Range cap & allowlist, and NEVER returns `pick_code`.
async fn hexpool_challenge(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let hp_cfg = state.config.read().hexpool.clone();
    if hp_cfg.callback_secret.trim().is_empty() {
        return api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "hexpool callback_secret is not configured",
        );
    }
    if !hp_cfg.enabled || !hp_cfg.assist_enabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "error_code": ERR_CODE_ASSIST_DISABLED,
                "error_msg": "node assist is disabled",
                "error": "node assist is disabled",
            })),
        )
            .into_response();
    }

    let ts_raw = headers
        .get(HEXPOOL_HEADER_TIMESTAMP)
        .or_else(|| headers.get("x-hexpool-timestamp"))
        .or_else(|| headers.get("x-timestamp"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();

    let sig_raw = headers
        .get(HEXPOOL_HEADER_SIGNATURE)
        .or_else(|| headers.get("x-hexpool-signature"))
        .or_else(|| headers.get("x-signature"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();

    let sig_normalized = if sig_raw.is_empty() || sig_raw.starts_with("sha256=") {
        sig_raw.to_owned()
    } else {
        format!("sha256={}", sig_raw.to_ascii_lowercase())
    };

    if let Err(e) = verify_webhook_signature(&hp_cfg, ts_raw, &sig_normalized, &body) {
        return api_err(StatusCode::UNAUTHORIZED, e.to_string());
    }

    let req: ChallengeRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("invalid challenge JSON: {e}"),
            );
        }
    };

    // `handle_challenge_protocol` returns `ChallengeResponse` which omits `pick_code` by design (P0-07).
    state.services.hexpool.update_config(hp_cfg).await;
    state.record_hexpool_ws_event();
    let resp = state.services.hexpool.handle_challenge_protocol(&req).await;
    Json(resp).into_response()
}

fn build_hexpool_accounts_115(state: &AppState, cfg: &hexgate_core::HexgateConfig) -> Vec<Value> {
    let mut accounts_115 = Vec::new();
    let mut seen_ids = HashSet::new();

    for (idx, c) in cfg.cookies.main_cookies.iter().enumerate() {
        if !c.enabled || c.cookie.trim().is_empty() {
            continue;
        }
        let name = if c.name.trim().is_empty() {
            format!("主账号 #{}", idx + 1)
        } else {
            c.name.trim().to_owned()
        };
        let uid = c.uid().map(|u| u.to_string()).unwrap_or_default();
        if !seen_ids.insert(name.to_ascii_lowercase()) {
            continue;
        }
        accounts_115.push(json!({
            "id": name,
            "name": name,
            "role": "admin",
            "uid": uid,
            "cookie_count": 1,
            "aliases": [name],
        }));
    }

    for (idx, c) in cfg.cookies.guest_cookies.iter().enumerate() {
        if !c.enabled || c.cookie.trim().is_empty() {
            continue;
        }
        let is_unnamed = c.name.trim().is_empty();
        let name = if is_unnamed {
            format!("客号 #{}", idx + 1)
        } else {
            c.name.trim().to_owned()
        };
        let uid = c.uid().map(|u| u.to_string()).unwrap_or_default();
        if !seen_ids.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let mut aliases = vec![name.clone()];
        if is_unnamed {
            aliases.push(format!("访客账号 #{}", idx + 1));
        }
        accounts_115.push(json!({
            "id": name,
            "name": name,
            "role": "guest",
            "uid": uid,
            "cookie_count": 1,
            "aliases": aliases,
        }));
    }

    for (idx, acc) in cfg.open_platform.accounts.iter().enumerate() {
        if !acc.enabled
            || (acc.access_token.trim().is_empty() && acc.refresh_token.trim().is_empty())
        {
            continue;
        }
        let name = if acc.name.trim().is_empty() {
            format!("Open115 #{}", idx + 1)
        } else {
            acc.name.trim().to_owned()
        };
        if !seen_ids.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let role = if acc.role.trim().is_empty() {
            "open"
        } else {
            acc.role.trim()
        };
        let uid = if !acc.user_id.trim().is_empty() {
            acc.user_id.trim().to_owned()
        } else {
            acc.extra
                .get("uid")
                .or_else(|| acc.extra.get("user_id"))
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default()
        };
        accounts_115.push(json!({
            "id": name,
            "name": name,
            "role": role,
            "uid": uid,
            "cookie_count": 0,
            "aliases": [name],
        }));
    }

    // Include any enabled 115 plugin instances or primary runtime pool account not yet represented
    for inst in cfg.plugins.instances.iter().filter(|i| {
        i.enabled
            && matches!(
                i.plugin_type.trim().to_ascii_lowercase().as_str(),
                "115" | "p115"
            )
    }) {
        let name = if !inst.name.trim().is_empty() {
            inst.name.trim().to_owned()
        } else {
            inst.id.trim().to_owned()
        };
        if !name.is_empty() && seen_ids.insert(name.to_ascii_lowercase()) {
            accounts_115.push(json!({
                "id": if inst.id.trim().is_empty() { name.clone() } else { inst.id.trim().to_owned() },
                "name": name,
                "role": "admin",
                "uid": "",
                "cookie_count": usize::from(!inst.token.trim().is_empty()),
                "aliases": [name],
            }));
        }
    }

    if let Some(primary) = state.pool115.primary_driver() {
        let name = primary.account_name().trim().to_owned();
        if !name.is_empty() && seen_ids.insert(name.to_ascii_lowercase()) {
            accounts_115.push(json!({
                "id": name,
                "name": name,
                "role": "admin",
                "uid": "",
                "cookie_count": 1,
                "aliases": [name],
            }));
        }
    }

    accounts_115
}

fn build_hexpool_share_scopes(cfg: &hexgate_core::HexgateConfig) -> (Vec<Value>, Vec<Value>) {
    let filter = HexPoolPurityFilter::from_config(&cfg.hexpool);

    let mut share_scopes = Vec::new();
    let mut excluded_scopes = Vec::new();
    for (idx, task) in cfg.strm.tasks.iter().enumerate() {
        let st = task.storage_type.trim();
        let sn = task.storage_name.trim();
        let is_115 = (st.is_empty()
            || st.eq_ignore_ascii_case("115")
            || st.eq_ignore_ascii_case("p115")
            || st.eq_ignore_ascii_case("dual115")
            || st.eq_ignore_ascii_case("115open"))
            && (sn.is_empty()
                || sn.eq_ignore_ascii_case("115")
                || sn.eq_ignore_ascii_case("p115")
                || sn.eq_ignore_ascii_case("dual115")
                || sn.eq_ignore_ascii_case("115open")
                || cfg
                    .cookies
                    .main_cookies
                    .iter()
                    .chain(cfg.cookies.guest_cookies.iter())
                    .any(|c| c.name.trim().eq_ignore_ascii_case(sn))
                || cfg
                    .open_platform
                    .accounts
                    .iter()
                    .any(|a| a.name.trim().eq_ignore_ascii_case(sn)));
        let norm_path = hexgate_core::normalize_cloud_path(&task.path);
        if !is_115 || task.path.trim().is_empty() {
            continue;
        }
        let is_excluded = task.hexpool_exclude || filter.is_excluded_dir(&norm_path);
        let driver_name = if !sn.is_empty() {
            sn.to_owned()
        } else {
            "115".to_owned()
        };
        let scope = json!({
            "task_index": idx,
            "task_name": task.name,
            "task_enabled": task.enabled,
            "excluded": is_excluded,
            "driver_name": driver_name,
            "path": norm_path,
        });
        if is_excluded {
            excluded_scopes.push(scope);
        } else {
            share_scopes.push(scope);
        }
    }
    (share_scopes, excluded_scopes)
}

fn normalize_hexpool_exclude_dirs(raw: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim().replace('\\', "/");
        if trimmed.is_empty() {
            continue;
        }
        let norm = if trimmed.contains('/') {
            let p = hexgate_core::normalize_cloud_path(&trimmed);
            if p == "/" { String::new() } else { p }
        } else {
            trimmed.trim_matches('/').to_owned()
        };
        if norm.is_empty() {
            continue;
        }
        if seen.insert(norm.to_ascii_lowercase()) {
            out.push(norm);
        }
    }
    out
}

fn spawn_hexpool_async_sync(state: AppState) {
    if !state.config.read().hexpool.enabled {
        return;
    }
    state.set_hexpool_sync_running(true);
    tokio::spawn(async move {
        match crate::scheduler::run_hexpool_sync_once(&state).await {
            Ok(summary) => {
                state.record_hexpool_sync_result(None, Some(summary));
            }
            Err(e) => {
                state.record_hexpool_sync_result(Some(&e.to_string()), None);
            }
        }
    });
}

const HEXPOOL_POOL_COUNTS_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolCountsFetchMode {
    Skip,
    CachedOrAsync,
    CachedOrColdBootSync,
    ForceSync,
}

async fn fetch_hexpool_remote_counts_once(
    raw_hp: &HexPoolConfig,
    timeout: Duration,
) -> (Option<i64>, Option<i64>) {
    let gateway = HexPoolGatewayClient::from_config(raw_hp);
    let total_q = HpBrowseQuery {
        page: 1,
        page_size: 1,
        ..Default::default()
    };
    let online_q = HpBrowseQuery {
        online_only: true,
        page: 1,
        page_size: 1,
        ..Default::default()
    };
    let total_fut = tokio::time::timeout(timeout, gateway.browse_remote(&total_q));
    let online_fut = tokio::time::timeout(timeout, gateway.browse_remote(&online_q));
    let (total_res, online_res) = tokio::join!(total_fut, online_fut);
    let fetched_total = total_res.ok().and_then(|r| r.ok()).map(|r| r.total);
    let fetched_online = online_res.ok().and_then(|r| r.ok()).map(|r| r.total);
    (fetched_total, fetched_online)
}

fn spawn_hexpool_pool_counts_refresh(state: AppState, raw_hp: HexPoolConfig) {
    tokio::spawn(async move {
        let (fetched_total, fetched_online) =
            fetch_hexpool_remote_counts_once(&raw_hp, Duration::from_millis(2500)).await;
        state.finish_hexpool_pool_counts_refresh(fetched_total, fetched_online);
    });
}

async fn build_hexpool_status_bundle(
    state: &AppState,
    fetch_mode: PoolCountsFetchMode,
) -> Result<(Value, Value, Vec<Value>, Value), String> {
    let cfg = state.config.read().clone();
    let mut masked_hp = cfg.masked_for_api().hexpool;
    masked_hp.assist_enabled = true;
    let raw_hp = &cfg.hexpool;
    let today_start = Utc::now().format("%Y-%m-%dT00:00:00").to_string();
    let db_stats = state
        .store
        .count_hexpool_status_db_stats(&today_start)
        .await
        .map_err(|e| e.to_string())?;
    let stats = HexPoolStats {
        published_total: db_stats.published_total,
        published_enabled: db_stats.published_enabled,
        assist_logs: db_stats.assist_logs,
        receive_logs: db_stats.receive_logs,
    };
    let pub_stats = Some(HexPoolPublishedStats {
        enabled_count: db_stats.published_enabled_raw,
        user_disabled_count: db_stats.user_disabled_count,
        total_count: db_stats.published_total,
    });
    let today_assists = db_stats.today_assists;
    let quota = state.services.hexpool.assist_quota_snapshot().await;
    let telemetry = state.hexpool_telemetry_snapshot();
    let ws_connected = state.services.hexpool.ws_connected() || telemetry.ws_connected;
    let has_node_token = !raw_hp.node_token.trim().is_empty();
    let has_callback_secret = !raw_hp.callback_secret.trim().is_empty();
    let has_apply_secret = !raw_hp.apply_secret.trim().is_empty();
    let ws_url = build_ws_url(&raw_hp.pool_url).unwrap_or_default();

    let mut pool_total_resources = telemetry.pool_total_resources;
    let mut pool_online_resources = telemetry.pool_online_resources;
    let can_fetch_remote = raw_hp.enabled
        && !raw_hp.pool_url.trim().is_empty()
        && has_node_token
        && fetch_mode != PoolCountsFetchMode::Skip;

    if can_fetch_remote {
        match fetch_mode {
            PoolCountsFetchMode::Skip => {}
            PoolCountsFetchMode::CachedOrAsync => {
                if state.try_begin_hexpool_pool_counts_refresh(HEXPOOL_POOL_COUNTS_TTL, false) {
                    spawn_hexpool_pool_counts_refresh(state.clone(), raw_hp.clone());
                }
            }
            PoolCountsFetchMode::CachedOrColdBootSync => {
                if telemetry.pool_counts_attempted_at.is_none() {
                    if state.try_begin_hexpool_pool_counts_refresh(HEXPOOL_POOL_COUNTS_TTL, true) {
                        let (fetched_total, fetched_online) =
                            fetch_hexpool_remote_counts_once(raw_hp, Duration::from_millis(800))
                                .await;
                        state.finish_hexpool_pool_counts_refresh(fetched_total, fetched_online);
                        pool_total_resources = fetched_total.or(pool_total_resources);
                        pool_online_resources = fetched_online.or(pool_online_resources);
                    }
                } else if state
                    .try_begin_hexpool_pool_counts_refresh(HEXPOOL_POOL_COUNTS_TTL, false)
                {
                    spawn_hexpool_pool_counts_refresh(state.clone(), raw_hp.clone());
                }
            }
            PoolCountsFetchMode::ForceSync => {
                if state.try_begin_hexpool_pool_counts_refresh(HEXPOOL_POOL_COUNTS_TTL, true) {
                    let (fetched_total, fetched_online) =
                        fetch_hexpool_remote_counts_once(raw_hp, Duration::from_millis(2500)).await;
                    state.finish_hexpool_pool_counts_refresh(fetched_total, fetched_online);
                    pool_total_resources = fetched_total.or(pool_total_resources);
                    pool_online_resources = fetched_online.or(pool_online_resources);
                }
            }
        }
    }

    let (share_scopes, excluded_scopes) = build_hexpool_share_scopes(&cfg);
    let accounts_115 = build_hexpool_accounts_115(state, &cfg);
    let auto_sync_interval_min = if raw_hp.auto_sync_interval_min == 0 {
        360
    } else {
        raw_hp.auto_sync_interval_min
    };
    let user_disabled_count = pub_stats
        .as_ref()
        .map(|s| s.user_disabled_count)
        .unwrap_or(0);

    let status_obj = json!({
        "enabled": raw_hp.enabled,
        "pool_url": masked_hp.pool_url,
        "node_id": masked_hp.node_id,
        "node_name": masked_hp.node_name,
        "approval_status": masked_hp.approval_status,
        "ws_connected": ws_connected,
        "connected": ws_connected,
        "ws_last_error": telemetry.ws_last_error,
        "ws_connected_at": telemetry.ws_connected_at,
        "ws_last_event_at": telemetry.ws_last_event_at,
        "published_count": stats.published_enabled,
        "user_disabled_count": user_disabled_count,
        "pool_total_resources": pool_total_resources,
        "pool_online_resources": pool_online_resources,
        "today_assists": today_assists,
        "assist_enabled": true,
        "assist_quota": quota,
        "auto_sync_interval_min": auto_sync_interval_min,
        "share_scopes": share_scopes,
        "excluded_scopes": excluded_scopes,
        "sync_running": telemetry.sync_running,
        "last_sync_at": telemetry.last_sync_at,
        "last_sync_error": telemetry.last_sync_error,
        "last_sync_summary": telemetry.last_sync_summary,
        "published_total": stats.published_total,
        "published_enabled": stats.published_enabled,
        "assist_logs": stats.assist_logs,
        "receive_logs": stats.receive_logs,
    });

    let config_val = serde_json::to_value(&masked_hp).unwrap_or_else(|_| json!({}));

    let mut legacy_data = json!({
        "enabled": raw_hp.enabled,
        "connected": ws_connected,
        "ws_connected": ws_connected,
        "pool_url": masked_hp.pool_url,
        "node_id": masked_hp.node_id,
        "node_name": masked_hp.node_name,
        "approval_status": masked_hp.approval_status,
        "callback_url": masked_hp.callback_url,
        "has_node_token": has_node_token,
        "has_callback_secret": has_callback_secret,
        "has_apply_secret": has_apply_secret,
        "publish_enabled": raw_hp.publish_enabled,
        "auto_sync": raw_hp.auto_sync,
        "publish_driver": raw_hp.publish_driver,
        "publish_mode": raw_hp.publish_mode,
        "publish_dirs": raw_hp.publish_dirs,
        "exclude_dirs": raw_hp.exclude_dirs,
        "min_file_size_mb": raw_hp.min_file_size_mb,
        "exclude_samples": raw_hp.exclude_samples,
        "only_recognized_media": raw_hp.only_recognized_media,
        "auto_sync_interval_min": auto_sync_interval_min,
        "assist_enabled": true,
        "assist_max_qps": raw_hp.assist_max_qps,
        "assist_max_per_hour": raw_hp.assist_max_per_hour,
        "assist_max_per_day": raw_hp.assist_max_per_day,
        "assist_max_concurrency": raw_hp.assist_max_concurrency,
        "receive_driver": raw_hp.receive_driver,
        "receive_dir": raw_hp.receive_dir,
        "auto_pipeline": raw_hp.auto_pipeline,
        "config": config_val,
        "stats": stats,
        "published_stats": pub_stats,
        "assist_quota": quota,
        "tunnel": {
            "ws_url": ws_url,
            "ws_connected": ws_connected,
            "ws_last_error": telemetry.ws_last_error,
            "ws_connected_at": telemetry.ws_connected_at,
            "ws_last_event_at": telemetry.ws_last_event_at,
            "configured": has_node_token && !raw_hp.pool_url.trim().is_empty() && raw_hp.enabled,
            "assist_enabled": true,
        },
        "published_total": stats.published_total,
        "published_enabled": stats.published_enabled,
        "assist_logs": stats.assist_logs,
        "receive_logs": stats.receive_logs,
    });
    if let Some(obj) = legacy_data.as_object_mut() {
        obj.insert("ws_last_error".into(), json!(telemetry.ws_last_error));
        obj.insert("ws_connected_at".into(), json!(telemetry.ws_connected_at));
        obj.insert("ws_last_event_at".into(), json!(telemetry.ws_last_event_at));
        obj.insert("pool_total_resources".into(), json!(pool_total_resources));
        obj.insert("pool_online_resources".into(), json!(pool_online_resources));
        obj.insert("sync_running".into(), json!(telemetry.sync_running));
        obj.insert("last_sync_at".into(), json!(telemetry.last_sync_at));
        obj.insert("last_sync_error".into(), json!(telemetry.last_sync_error));
        obj.insert(
            "last_sync_summary".into(),
            json!(telemetry.last_sync_summary),
        );
    }

    Ok((status_obj, config_val, accounts_115, legacy_data))
}

#[derive(Deserialize, Default)]
struct HexPoolStatusQuery {
    #[serde(default)]
    cached_only: Option<String>,
    #[serde(default)]
    fast: Option<String>,
    #[serde(default)]
    refresh: Option<String>,
}

fn query_flag_truthy(v: &Option<String>) -> bool {
    v.as_deref()
        .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

async fn hexpool_status(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<HexPoolStatusQuery>,
) -> Response {
    let fetch_mode = if query_flag_truthy(&q.refresh) {
        PoolCountsFetchMode::ForceSync
    } else if query_flag_truthy(&q.cached_only) || query_flag_truthy(&q.fast) {
        PoolCountsFetchMode::CachedOrAsync
    } else {
        PoolCountsFetchMode::CachedOrColdBootSync
    };
    match build_hexpool_status_bundle(&state, fetch_mode).await {
        Ok((status_obj, config_val, accounts_115, legacy_data)) => {
            let ws_connected = status_obj
                .get("ws_connected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let enabled = status_obj
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let published_total = status_obj
                .get("published_total")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let published_enabled = status_obj
                .get("published_enabled")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let assist_logs = status_obj
                .get("assist_logs")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let receive_logs = status_obj
                .get("receive_logs")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let pool_total_resources = status_obj
                .get("pool_total_resources")
                .cloned()
                .unwrap_or(Value::Null);
            let pool_online_resources = status_obj
                .get("pool_online_resources")
                .cloned()
                .unwrap_or(Value::Null);
            let sync_running = status_obj
                .get("sync_running")
                .cloned()
                .unwrap_or(json!(false));
            let last_sync_at = status_obj
                .get("last_sync_at")
                .cloned()
                .unwrap_or(Value::Null);
            let last_sync_error = status_obj
                .get("last_sync_error")
                .cloned()
                .unwrap_or(json!(""));
            let last_sync_summary = status_obj
                .get("last_sync_summary")
                .cloned()
                .unwrap_or(Value::Null);
            let ws_last_error = status_obj
                .get("ws_last_error")
                .cloned()
                .unwrap_or(json!(""));
            let ws_connected_at = status_obj
                .get("ws_connected_at")
                .cloned()
                .unwrap_or(Value::Null);
            let ws_last_event_at = status_obj
                .get("ws_last_event_at")
                .cloned()
                .unwrap_or(Value::Null);
            api_ok(json!({
                "status": status_obj,
                "config": config_val,
                "accounts_115": accounts_115,
                "data": legacy_data,
                "enabled": enabled,
                "ws_connected": ws_connected,
                "connected": ws_connected,
                "ws_last_error": ws_last_error,
                "ws_connected_at": ws_connected_at,
                "ws_last_event_at": ws_last_event_at,
                "pool_total_resources": pool_total_resources,
                "pool_online_resources": pool_online_resources,
                "sync_running": sync_running,
                "last_sync_at": last_sync_at,
                "last_sync_error": last_sync_error,
                "last_sync_summary": last_sync_summary,
                "published_total": published_total,
                "published_enabled": published_enabled,
                "assist_logs": assist_logs,
                "receive_logs": receive_logs,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn hexpool_stats(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.count_hexpool_status_db_stats("").await {
        Ok(st) => {
            let quota = state.services.hexpool.assist_quota_snapshot().await;
            let pub_stats = Some(HexPoolPublishedStats {
                enabled_count: st.published_enabled_raw,
                user_disabled_count: st.user_disabled_count,
                total_count: st.published_total,
            });
            api_ok(json!({
                "published_total": st.published_total,
                "published_enabled": st.published_enabled,
                "assist_logs": st.assist_logs,
                "receive_logs": st.receive_logs,
                "published_stats": pub_stats,
                "assist_quota": quota,
                "data": {
                    "published_total": st.published_total,
                    "published_enabled": st.published_enabled,
                    "assist_logs": st.assist_logs,
                    "receive_logs": st.receive_logs,
                    "published_stats": pub_stats,
                    "assist_quota": quota,
                },
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn hexpool_update_config(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let patch = match raw.get("data") {
        Some(inner) if inner.is_object() => inner.clone(),
        _ => raw,
    };
    let existing = state.config.read().clone();
    let patch_obj_ref = patch.as_object();
    let explicit_node_token =
        patch_obj_ref.and_then(|o| o.get("node_token").and_then(Value::as_str));
    let explicit_apply_secret =
        patch_obj_ref.and_then(|o| o.get("apply_secret").and_then(Value::as_str));
    let explicit_callback_secret =
        patch_obj_ref.and_then(|o| o.get("callback_secret").and_then(Value::as_str));

    let mut base_val = serde_json::to_value(&existing.hexpool).unwrap_or_else(|_| json!({}));
    if let (Some(base_obj), Some(patch_obj)) = (base_val.as_object_mut(), patch_obj_ref) {
        for (k, v) in patch_obj {
            if matches!(
                k.as_str(),
                "node_token" | "apply_secret" | "callback_secret"
            ) && v.as_str().is_some_and(is_secret_mask_sentinel)
            {
                continue;
            }
            base_obj.insert(k.clone(), v.clone());
        }
    }
    let mut next_hp: HexPoolConfig = match serde_json::from_value(base_val) {
        Ok(c) => c,
        Err(e) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("invalid hexpool config: {e}"),
            );
        }
    };

    let same_gateway_node = next_hp.pool_url.trim() == existing.hexpool.pool_url.trim()
        && next_hp.node_id.trim() == existing.hexpool.node_id.trim();

    // Preserve existing node_token only on unchanged pool_url + node_id when omitted/masked/empty;
    // clear stale node_token when pool_url or node_id changed without providing a new token (Go parity).
    match explicit_node_token {
        None => {
            if same_gateway_node {
                next_hp.node_token = existing.hexpool.node_token.clone();
            } else {
                next_hp.node_token.clear();
            }
        }
        Some(v) if v.trim().is_empty() || is_secret_mask_sentinel(v) => {
            if same_gateway_node {
                next_hp.node_token = existing.hexpool.node_token.clone();
            } else {
                next_hp.node_token.clear();
            }
        }
        Some(v) => {
            next_hp.node_token = v.trim().to_owned();
        }
    }

    match explicit_apply_secret {
        None => {
            if same_gateway_node {
                next_hp.apply_secret = existing.hexpool.apply_secret.clone();
            } else {
                next_hp.apply_secret.clear();
            }
        }
        Some(v) if v.trim().is_empty() || is_secret_mask_sentinel(v) => {
            if same_gateway_node {
                next_hp.apply_secret = existing.hexpool.apply_secret.clone();
            } else {
                next_hp.apply_secret.clear();
            }
        }
        Some(v) => {
            next_hp.apply_secret = v.trim().to_owned();
        }
    }

    match explicit_callback_secret {
        None => {
            next_hp.callback_secret = existing.hexpool.callback_secret.clone();
        }
        Some(v) if is_secret_mask_sentinel(v) => {
            next_hp.callback_secret = existing.hexpool.callback_secret.clone();
        }
        Some(v) => {
            next_hp.callback_secret = v.trim().to_owned();
        }
    }

    if !same_gateway_node && next_hp.node_token.is_empty() && explicit_apply_secret.is_none() {
        next_hp.approval_status.clear();
    }

    // Sharing scope is strictly locked to configured 115 STRM task paths and cannot be overridden (Go parity).
    next_hp.publish_driver.clear();
    next_hp.publish_mode.clear();
    next_hp.publish_dirs.clear();
    next_hp.exclude_dirs = normalize_hexpool_exclude_dirs(&next_hp.exclude_dirs);
    // Joining HexPool requires reciprocating challenge-signing assistance; cannot be disabled (Go parity).
    next_hp.assist_enabled = true;

    let mut next = existing.clone();
    next.hexpool = next_hp;
    let should_sync = next.hexpool.enabled;
    let hp_for_svc = next.hexpool.clone();
    let masked = next.masked_for_api().hexpool;
    match state.persist_config(None, next) {
        Ok(rev) => {
            state.services.hexpool.update_config(hp_for_svc).await;
            if should_sync {
                spawn_hexpool_async_sync(state.clone());
            }
            let status_obj = build_hexpool_status_bundle(&state, PoolCountsFetchMode::Skip)
                .await
                .map(|(st, _, _, _)| st)
                .unwrap_or_else(|_| json!({}));
            api_ok(json!({
                "saved": true,
                "revision": rev,
                "message": "HexPool 配置已保存",
                "config": masked,
                "status": status_obj,
                "data": masked,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn hexpool_disconnect(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let mut next = state.config.read().clone();
    next.hexpool.enabled = false;
    next.hexpool.pool_url.clear();
    next.hexpool.node_id.clear();
    next.hexpool.node_token.clear();
    next.hexpool.apply_secret.clear();
    next.hexpool.approval_status.clear();
    next.subscription.source_order.retain(|s| {
        let norm = s.trim().to_ascii_lowercase();
        !norm.is_empty() && norm != "hexpool" && norm != "hexpool_rapid"
    });
    let hp_for_svc = next.hexpool.clone();
    let masked = next.masked_for_api().hexpool;
    match state.persist_config(None, next) {
        Ok(rev) => {
            state.services.hexpool.update_config(hp_for_svc).await;
            state.set_hexpool_pool_counts(None, None);
            state.record_hexpool_ws_status(false, Some(""));
            let status_obj = build_hexpool_status_bundle(&state, PoolCountsFetchMode::Skip)
                .await
                .map(|(st, _, _, _)| st)
                .unwrap_or_else(|_| json!({}));
            api_ok(json!({
                "ok": true,
                "disconnected": true,
                "message": "已移除 HexPool 协作源",
                "revision": rev,
                "config": masked,
                "status": status_obj,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct HexPoolApplyInput {
    #[serde(default)]
    pool_url: String,
    #[serde(default)]
    node_name: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    callback_url: String,
    #[serde(default)]
    callback_secret: String,
}

async fn hexpool_apply(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(input): Json<HexPoolApplyInput>,
) -> Response {
    let existing = state.config.read().clone();
    let pool_url = if !input.pool_url.trim().is_empty() {
        input.pool_url.trim().to_owned()
    } else {
        existing.hexpool.pool_url.trim().to_owned()
    };
    if pool_url.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "pool_url is required");
    }
    let node_name = if !input.node_name.trim().is_empty() {
        input.node_name.trim().to_owned()
    } else if !existing.hexpool.node_name.trim().is_empty() {
        existing.hexpool.node_name.trim().to_owned()
    } else {
        "hexgate-node".to_owned()
    };
    let callback_url = if !input.callback_url.trim().is_empty() {
        input.callback_url.trim().to_owned()
    } else {
        existing.hexpool.callback_url.trim().to_owned()
    };
    let callback_secret = if !input.callback_secret.trim().is_empty()
        && !is_secret_mask_sentinel(&input.callback_secret)
    {
        input.callback_secret.trim().to_owned()
    } else if !existing.hexpool.callback_secret.trim().is_empty() {
        existing.hexpool.callback_secret.trim().to_owned()
    } else {
        format!("hxcs_{}", Uuid::new_v4().simple())
    };

    let gateway = HexPoolGatewayClient::new(&pool_url, "");
    let req = ApplyNodeRequest {
        node_name: node_name.clone(),
        note: input.note.trim().to_owned(),
        callback_url: callback_url.clone(),
        callback_secret: callback_secret.clone(),
    };
    match gateway.apply(&req).await {
        Ok(resp) => {
            let mut next = existing;
            next.hexpool.pool_url = pool_url;
            next.hexpool.node_name = node_name;
            next.hexpool.node_id = resp.node_id.clone();
            next.hexpool.apply_secret = resp.apply_secret.clone();
            next.hexpool.approval_status = resp.status.clone();
            // Clear stale node_token on re-apply (Go postHexPoolApplyHandler parity).
            next.hexpool.node_token.clear();
            next.hexpool.callback_url = callback_url;
            next.hexpool.callback_secret = callback_secret;
            let hp_for_svc = next.hexpool.clone();
            if let Err(e) = state.persist_config(None, next) {
                return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
            state.services.hexpool.update_config(hp_for_svc).await;
            api_ok(json!({
                "ok": true,
                "node_id": resp.node_id,
                "status": resp.status,
                "activated": false,
                "message": resp.message,
                "data": {
                    "node_id": resp.node_id,
                    "status": resp.status,
                    "activated": false,
                    "message": resp.message,
                },
            }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct HexPoolApplyStatusInput {
    #[serde(default)]
    pool_url: String,
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    apply_secret: String,
}

async fn hexpool_apply_status_get(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<HexPoolApplyStatusInput>,
) -> Response {
    hexpool_apply_status_impl(state, q).await
}

async fn hexpool_apply_status_post(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<HexPoolApplyStatusInput>>,
) -> Response {
    hexpool_apply_status_impl(state, body.map(|b| b.0).unwrap_or_default()).await
}

async fn hexpool_apply_status_impl(state: AppState, input: HexPoolApplyStatusInput) -> Response {
    let existing = state.config.read().clone();
    let pool_url = if !input.pool_url.trim().is_empty() {
        input.pool_url.trim().to_owned()
    } else {
        existing.hexpool.pool_url.trim().to_owned()
    };
    let node_id = if !input.node_id.trim().is_empty() {
        input.node_id.trim().to_owned()
    } else {
        existing.hexpool.node_id.trim().to_owned()
    };
    let apply_secret =
        if !input.apply_secret.trim().is_empty() && !is_secret_mask_sentinel(&input.apply_secret) {
            input.apply_secret.trim().to_owned()
        } else {
            existing.hexpool.apply_secret.trim().to_owned()
        };
    if pool_url.is_empty() || node_id.is_empty() || apply_secret.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "pool_url, node_id and apply_secret are required",
        );
    }

    let gateway = HexPoolGatewayClient::new(&pool_url, "");
    match gateway
        .check_apply_status(&ApplyStatusRequest {
            node_id: node_id.clone(),
            apply_secret,
        })
        .await
    {
        Ok(resp) => {
            let mut token_saved = false;
            let mut next = existing;
            next.hexpool.approval_status = resp.status.clone();
            if resp.status.eq_ignore_ascii_case("approved") && !resp.node_token.trim().is_empty() {
                next.hexpool.node_token = resp.node_token.trim().to_owned();
                next.hexpool.enabled = true;
                next.hexpool.assist_enabled = true;
                token_saved = true;
            }
            let activated = !next.hexpool.node_token.trim().is_empty();
            let should_sync = next.hexpool.enabled && activated;
            let hp_for_svc = next.hexpool.clone();
            if let Err(e) = state.persist_config(None, next) {
                return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
            state.services.hexpool.update_config(hp_for_svc).await;
            if should_sync {
                spawn_hexpool_async_sync(state.clone());
            }
            api_ok(json!({
                "ok": true,
                "node_id": resp.node_id,
                "status": resp.status,
                "activated": activated,
                "message": resp.message,
                "token_saved": token_saved,
                "data": {
                    "node_id": resp.node_id,
                    "status": resp.status,
                    "activated": activated,
                    "message": resp.message,
                    "token_saved": token_saved,
                },
            }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct HexPoolRegisterInput {
    #[serde(default)]
    pool_url: String,
    #[serde(default)]
    invite_code: String,
    #[serde(default)]
    node_name: String,
    #[serde(default)]
    callback_url: String,
    #[serde(default)]
    callback_secret: String,
}

async fn hexpool_register(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(input): Json<HexPoolRegisterInput>,
) -> Response {
    let existing = state.config.read().clone();
    let pool_url = if !input.pool_url.trim().is_empty() {
        input.pool_url.trim().to_owned()
    } else {
        existing.hexpool.pool_url.trim().to_owned()
    };
    if pool_url.is_empty() || input.invite_code.trim().is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "pool_url and invite_code are required",
        );
    }
    let node_name = if !input.node_name.trim().is_empty() {
        input.node_name.trim().to_owned()
    } else if !existing.hexpool.node_name.trim().is_empty() {
        existing.hexpool.node_name.trim().to_owned()
    } else {
        "hexgate-node".to_owned()
    };
    let callback_url = if !input.callback_url.trim().is_empty() {
        input.callback_url.trim().to_owned()
    } else {
        existing.hexpool.callback_url.trim().to_owned()
    };
    let callback_secret = if !input.callback_secret.trim().is_empty()
        && !is_secret_mask_sentinel(&input.callback_secret)
    {
        input.callback_secret.trim().to_owned()
    } else if !existing.hexpool.callback_secret.trim().is_empty() {
        existing.hexpool.callback_secret.trim().to_owned()
    } else {
        format!("hxcs_{}", Uuid::new_v4().simple())
    };

    let gateway = HexPoolGatewayClient::new(&pool_url, "");
    let req = RegisterNodeRequest {
        invite_code: input.invite_code.trim().to_owned(),
        node_name: node_name.clone(),
        callback_url: callback_url.clone(),
        callback_secret: callback_secret.clone(),
    };
    match gateway.register(&req).await {
        Ok(resp) => {
            let mut next = existing;
            next.hexpool.pool_url = pool_url;
            next.hexpool.node_name = node_name;
            next.hexpool.node_id = resp.node_id.clone();
            next.hexpool.node_token = resp.node_token.clone();
            next.hexpool.approval_status = if resp.status.trim().is_empty() {
                "approved".into()
            } else {
                resp.status.clone()
            };
            next.hexpool.callback_url = callback_url;
            next.hexpool.callback_secret = callback_secret;
            next.hexpool.enabled = true;
            next.hexpool.assist_enabled = true;
            let hp_for_svc = next.hexpool.clone();
            if let Err(e) = state.persist_config(None, next) {
                return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
            state.services.hexpool.update_config(hp_for_svc).await;
            spawn_hexpool_async_sync(state.clone());
            api_ok(json!({
                "ok": true,
                "node_id": resp.node_id,
                "status": resp.status,
                "activated": true,
                "message": "已通过邀请码注册并启用 HexPool 连接",
                "data": {
                    "node_id": resp.node_id,
                    "status": resp.status,
                    "activated": true,
                    "connected": true,
                },
            }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct HexPoolBrowseParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    media_type: String,
    #[serde(default)]
    online_only: bool,
    #[serde(default = "default_page")]
    page: i64,
    #[serde(default = "default_page_size")]
    page_size: i64,
    #[serde(default)]
    local: Option<bool>,
}
fn default_page() -> i64 {
    1
}
fn default_page_size() -> i64 {
    50
}

async fn hexpool_remote_browse(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<HexPoolBrowseParams>,
) -> Response {
    let hp_cfg = state.config.read().hexpool.clone();
    if hp_cfg.pool_url.trim().is_empty() || hp_cfg.node_token.trim().is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "hexpool gateway pool_url / node_token not configured",
        );
    }
    let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
    let query = HpBrowseQuery {
        q: q.q,
        tmdb_id: q.tmdb_id,
        media_type: q.media_type,
        online_only: q.online_only,
        page: q.page.max(1),
        page_size: q.page_size.clamp(1, 200),
    };
    match gateway.browse_remote(&query).await {
        Ok(resp) => api_ok(json!({
            "data": resp,
            "items": resp.items,
            "total": resp.total,
            "page": resp.page,
            "page_size": resp.page_size,
        })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn hexpool_browse(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<HexPoolBrowseParams>,
) -> Response {
    let hp_cfg = state.config.read().hexpool.clone();
    let has_remote = !hp_cfg.pool_url.trim().is_empty() && !hp_cfg.node_token.trim().is_empty();
    if has_remote && q.local != Some(true) {
        let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
        let query = HpBrowseQuery {
            q: q.q,
            tmdb_id: q.tmdb_id,
            media_type: q.media_type,
            online_only: q.online_only,
            page: q.page.max(1),
            page_size: q.page_size.clamp(1, 200),
        };
        return match gateway.browse_remote(&query).await {
            Ok(resp) => api_ok(json!({
                "data": resp,
                "items": resp.items,
                "total": resp.total,
                "page": resp.page,
                "page_size": resp.page_size,
            })),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }

    match state
        .services
        .hexpool
        .browse_published(&q.q, q.page_size.clamp(1, 200))
        .await
    {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct HexPoolPublishedQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    include_disabled: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default, alias = "origin")]
    publish_origin: String,
    #[serde(default = "default_page")]
    page: i64,
    #[serde(default = "default_page_size")]
    page_size: i64,
}

fn strip_hexpool_row_wire(r: &HexPoolPublishedFileRow) -> Value {
    // Strip pick_code from wire JSON as defense-in-depth on all admin list/get endpoints
    json!({
        "id": r.id,
        "sha1": r.sha1,
        "file_size": r.file_size,
        "file_name": r.file_name,
        "file_path": r.file_path,
        "driver_name": r.driver_name,
        "media_type": r.media_type,
        "tmdb_id": r.tmdb_id,
        "tmdb_title": r.tmdb_title,
        "tmdb_year": r.tmdb_year,
        "season": r.season,
        "episode": r.episode,
        "quality": r.quality,
        "source": r.source,
        "video_codec": r.video_codec,
        "enabled": r.enabled,
        "user_disabled": r.user_disabled,
        "publish_origin": r.publish_origin,
        "updated_at": r.updated_at,
    })
}

async fn hexpool_published(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<HexPoolPublishedQuery>,
) -> Response {
    let page = q.page.max(1);
    let page_size = q.page_size.clamp(1, 200);
    let effective_status = if !q.status.trim().is_empty() {
        q.status.trim().to_ascii_lowercase()
    } else if matches!(
        q.include_disabled.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes"
    ) {
        "all".to_owned()
    } else {
        "enabled".to_owned()
    };

    let query_opt = (!q.q.trim().is_empty()).then_some(q.q.as_str());
    let driver_opt = (!q.driver_name.trim().is_empty()).then_some(q.driver_name.as_str());
    let origin_opt = (!q.publish_origin.trim().is_empty()).then_some(q.publish_origin.as_str());
    let result = state
        .store
        .query_hexpool_published_filtered(
            query_opt,
            Some(effective_status.as_str()),
            driver_opt,
            origin_opt,
            page,
            page_size,
        )
        .await;

    match result {
        Ok((items, total)) => {
            let stats = state.store.count_hexpool_published_stats().await.ok();
            let disabled_count = stats.as_ref().map(|s| s.user_disabled_count).unwrap_or(0);
            let safe_items: Vec<Value> = items.iter().map(strip_hexpool_row_wire).collect();
            api_ok(json!({
                "items": safe_items,
                "total": total,
                "disabled_count": disabled_count,
                "page": page,
                "page_size": page_size,
                "stats": stats,
                "data": {
                    "items": safe_items,
                    "total": total,
                    "disabled_count": disabled_count,
                    "page": page,
                    "page_size": page_size,
                    "stats": stats,
                }
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn is_generic_115_alias(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("115")
        || trimmed.eq_ignore_ascii_case("p115")
        || trimmed.eq_ignore_ascii_case("dual115")
        || trimmed.eq_ignore_ascii_case("115open")
}

fn resolve_hexpool_scan_driver(
    state: &AppState,
    requested_driver: Option<&str>,
) -> Option<(String, Arc<dyn StorageDriver>)> {
    let cfg_driver = state.config.read().hexpool.publish_driver.trim().to_owned();
    let preferred = requested_driver
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!cfg_driver.is_empty()).then_some(cfg_driver.as_str()));

    if let Some(name) = preferred {
        if let Some(drv) = state.drivers.get(name) {
            return Some((name.to_owned(), drv));
        }
        if let Some(d115) = state.resolve_115_driver_strict(name) {
            let eff_name = if d115.account_name().trim().is_empty() {
                name.to_owned()
            } else {
                d115.account_name().trim().to_owned()
            };
            return Some((eff_name, d115 as Arc<dyn StorageDriver>));
        }
        // Strict per-account resolution: never silently collapse an unavailable named 115
        // account onto the primary/default 115 driver.
        if !is_generic_115_alias(name) {
            return None;
        }
    }

    if let Some(drv) = state
        .drivers
        .default_115()
        .or_else(|| state.drivers.get("115"))
    {
        let name = if drv.account_name().trim().is_empty() {
            "115".to_owned()
        } else {
            drv.account_name().trim().to_owned()
        };
        return Some((name, drv));
    }
    if let Some(d115) = state.pool115.primary_driver() {
        let name = if d115.account_name().trim().is_empty() {
            "115".to_owned()
        } else {
            d115.account_name().trim().to_owned()
        };
        return Some((name, d115 as Arc<dyn StorageDriver>));
    }
    None
}

fn is_115_strm_task_for_hexpool(
    state: &AppState,
    cfg: &hexgate_core::HexgateConfig,
    task: &hexgate_core::config::StrmTaskConfig,
) -> bool {
    let st = task.storage_type.trim();
    let sn = task.storage_name.trim();
    if !is_generic_115_alias(st) {
        return false;
    }
    is_generic_115_alias(sn)
        || cfg
            .cookies
            .main_cookies
            .iter()
            .chain(cfg.cookies.guest_cookies.iter())
            .any(|c| c.name.trim().eq_ignore_ascii_case(sn))
        || cfg
            .open_platform
            .accounts
            .iter()
            .any(|a| a.name.trim().eq_ignore_ascii_case(sn))
        || state
            .drivers
            .get(sn)
            .is_some_and(|d| matches!(d.kind(), VfsKind::P115))
        || state.pool115.driver_by_name(sn).is_some()
}

fn collect_hexpool_scan_roots_by_driver(
    state: &AppState,
    cfg: &hexgate_core::HexgateConfig,
    driver_override: Option<&str>,
    override_roots: &[String],
) -> BTreeMap<String, Vec<String>> {
    fn push_unique_root(roots: &mut Vec<String>, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let norm = hexgate_core::normalize_cloud_path(trimmed);
        if !norm.is_empty() && !roots.iter().any(|r| r.eq_ignore_ascii_case(&norm)) {
            roots.push(norm);
        }
    }

    let req_drv = driver_override.map(str::trim).filter(|s| !s.is_empty());
    let default_drv = req_drv
        .map(str::to_owned)
        .or_else(|| {
            let p = cfg.hexpool.publish_driver.trim();
            (!p.is_empty()).then(|| p.to_owned())
        })
        .unwrap_or_else(|| "115".to_owned());

    let mut roots_by_driver: BTreeMap<String, Vec<String>> = BTreeMap::new();

    if !override_roots.is_empty() {
        let mut roots = Vec::new();
        for r in override_roots {
            push_unique_root(&mut roots, r);
        }
        if !roots.is_empty() {
            roots_by_driver.insert(default_drv, roots);
        }
        return roots_by_driver;
    }

    let filter = HexPoolPurityFilter::from_config(&cfg.hexpool);

    for task in &cfg.strm.tasks {
        if task.hexpool_exclude || task.path.trim().is_empty() {
            continue;
        }
        if !is_115_strm_task_for_hexpool(state, cfg, task) {
            continue;
        }
        let drv_key = if !task.storage_name.trim().is_empty() {
            task.storage_name.trim().to_owned()
        } else {
            default_drv.clone()
        };
        if let Some(req) = req_drv {
            let matches_req = drv_key.eq_ignore_ascii_case(req)
                || (is_generic_115_alias(req) && is_generic_115_alias(&drv_key));
            if !matches_req {
                continue;
            }
        }
        let norm_path = hexgate_core::normalize_cloud_path(&task.path);
        if !filter.is_excluded_dir(&norm_path) {
            let canonical_key = roots_by_driver
                .keys()
                .find(|k| k.eq_ignore_ascii_case(&drv_key))
                .cloned()
                .unwrap_or(drv_key);
            push_unique_root(
                roots_by_driver.entry(canonical_key).or_default(),
                &norm_path,
            );
        }
    }

    roots_by_driver.retain(|_, v| !v.is_empty());

    if roots_by_driver.is_empty() {
        let mut dirs = Vec::new();
        for dir in &cfg.hexpool.publish_dirs {
            let norm_path = hexgate_core::normalize_cloud_path(dir);
            if !filter.is_excluded_dir(&norm_path) {
                push_unique_root(&mut dirs, &norm_path);
            }
        }
        if !dirs.is_empty() {
            roots_by_driver.insert(default_drv, dirs);
        }
    }

    roots_by_driver
}

#[cfg(test)]
fn collect_hexpool_scan_roots(
    cfg: &hexgate_core::HexgateConfig,
    override_roots: &[String],
) -> Vec<String> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    fn push_unique_root(roots: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let norm = hexgate_core::normalize_cloud_path(trimmed);
        if !norm.is_empty() && seen.insert(norm.to_ascii_lowercase()) {
            roots.push(norm);
        }
    }

    if !override_roots.is_empty() {
        for r in override_roots {
            push_unique_root(&mut roots, &mut seen, r);
        }
        return roots;
    }

    let filter = HexPoolPurityFilter::from_config(&cfg.hexpool);

    for task in &cfg.strm.tasks {
        if task.hexpool_exclude {
            continue;
        }
        let st = task.storage_type.trim();
        let sn = task.storage_name.trim();
        let is_115 = (st.is_empty()
            || st.eq_ignore_ascii_case("115")
            || st.eq_ignore_ascii_case("p115")
            || st.eq_ignore_ascii_case("dual115")
            || st.eq_ignore_ascii_case("115open"))
            && (sn.is_empty()
                || sn.eq_ignore_ascii_case("115")
                || sn.eq_ignore_ascii_case("p115")
                || sn.eq_ignore_ascii_case("dual115")
                || sn.eq_ignore_ascii_case("115open")
                || cfg
                    .cookies
                    .main_cookies
                    .iter()
                    .chain(cfg.cookies.guest_cookies.iter())
                    .any(|c| c.name.trim().eq_ignore_ascii_case(sn))
                || cfg
                    .open_platform
                    .accounts
                    .iter()
                    .any(|a| a.name.trim().eq_ignore_ascii_case(sn)));
        if !is_115 || task.path.trim().is_empty() {
            continue;
        }
        let norm_path = hexgate_core::normalize_cloud_path(&task.path);
        if !filter.is_excluded_dir(&norm_path) {
            push_unique_root(&mut roots, &mut seen, &norm_path);
        }
    }

    if roots.is_empty() {
        for dir in &cfg.hexpool.publish_dirs {
            let norm_path = hexgate_core::normalize_cloud_path(dir);
            if !filter.is_excluded_dir(&norm_path) {
                push_unique_root(&mut roots, &mut seen, &norm_path);
            }
        }
    }

    roots
}

fn format_hexpool_scan_response(
    report: &HexPoolScanReport,
    added: usize,
    updated: usize,
    synced_remote: bool,
) -> Value {
    let summary = json!({
        "driver_name": report.driver_name,
        "scanned": report.scanned,
        "pure_matched": report.pure_matched,
        "upserted": report.upserted,
        "added": added,
        "updated": updated,
        "removed": report.stale_pruned,
        "pruned": report.stale_pruned,
        "stale_pruned": report.stale_pruned,
        "skipped": report.skipped,
        "skipped_impure": report.skipped,
        "skipped_reasons": report.skipped_reasons,
        "gateway_upserted": report.gateway_upserted,
        "gateway_revoked": report.gateway_revoked,
        "synced_remote": synced_remote,
        "remote_synced": synced_remote,
        "errors": report.errors,
    });
    json!({
        "ok": true,
        "driver_name": report.driver_name,
        "scanned": report.scanned,
        "pure_matched": report.pure_matched,
        "published": report.upserted,
        "upserted": report.upserted,
        "added": added,
        "updated": updated,
        "removed": report.stale_pruned,
        "pruned": report.stale_pruned,
        "stale_pruned": report.stale_pruned,
        "skipped": report.skipped,
        "skipped_impure": report.skipped,
        "skipped_reasons": report.skipped_reasons,
        "gateway_upserted": report.gateway_upserted,
        "gateway_revoked": report.gateway_revoked,
        "synced_remote": synced_remote,
        "remote_synced": synced_remote,
        "errors": report.errors,
        "summary": summary,
        "report": report,
        "data": summary,
    })
}

async fn run_hexpool_scan_and_sync(
    state: &AppState,
    driver_override: Option<&str>,
    roots_override: &[String],
    delete_stale: bool,
) -> Result<Value, (StatusCode, String)> {
    state.set_hexpool_sync_running(true);
    let res =
        run_hexpool_scan_and_sync_inner(state, driver_override, roots_override, delete_stale).await;
    match &res {
        Ok(payload) => {
            let summary = payload
                .get("summary")
                .cloned()
                .unwrap_or_else(|| payload.clone());
            state.record_hexpool_sync_result(None, Some(summary));
        }
        Err((_, msg)) => {
            state.record_hexpool_sync_result(Some(msg), None);
        }
    }
    res
}

async fn run_hexpool_scan_and_sync_inner(
    state: &AppState,
    driver_override: Option<&str>,
    roots_override: &[String],
    delete_stale: bool,
) -> Result<Value, (StatusCode, String)> {
    let cfg = state.config.read().clone();
    state
        .services
        .hexpool
        .update_config(cfg.hexpool.clone())
        .await;

    let roots_by_driver =
        collect_hexpool_scan_roots_by_driver(state, &cfg, driver_override, roots_override);

    // P1-38 + P1-39: When effective share roots are empty (either no 115 STRM paths configured
    // or all paths excluded by `exclude_dirs`), perform a full unpublish locally and on the
    // remote gateway (without 500/1000-row truncation) instead of re-publishing stale rows.
    if roots_by_driver.is_empty() {
        let driver_filter = driver_override.map(str::trim).unwrap_or("");
        let mut report = HexPoolScanReport {
            driver_name: if driver_filter.is_empty() {
                "115".to_owned()
            } else {
                driver_filter.to_owned()
            },
            ..Default::default()
        };
        let mut synced_remote = false;
        if delete_stale {
            let existing_rows = state
                .store
                .list_hexpool_published_keys(driver_filter, false)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

            let mut drivers_to_prune: Vec<String> = Vec::new();
            let mut seen_drivers: HashSet<String> = HashSet::new();
            let mut candidate_revoke_shas: Vec<String> = Vec::new();
            let mut seen_shas: HashSet<String> = HashSet::new();

            for row in &existing_rows {
                let drv = row.driver_name.trim();
                if !drv.is_empty() && seen_drivers.insert(drv.to_ascii_lowercase()) {
                    drivers_to_prune.push(drv.to_owned());
                }
                if row.enabled && !row.user_disabled {
                    let sha = row.sha1.trim().to_ascii_uppercase();
                    if !sha.is_empty() && seen_shas.insert(sha.clone()) {
                        candidate_revoke_shas.push(sha);
                    }
                }
            }
            if !driver_filter.is_empty() && seen_drivers.insert(driver_filter.to_ascii_lowercase())
            {
                drivers_to_prune.push(driver_filter.to_owned());
            }

            let mut total_pruned = 0usize;
            for drv in &drivers_to_prune {
                let pruned = state
                    .store
                    .delete_hexpool_published_files_not_in_keys(drv, &[])
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                total_pruned += pruned as usize;
            }
            report.stale_pruned = total_pruned;

            let revoke_shas: Vec<String> = if driver_filter.is_empty() {
                candidate_revoke_shas
            } else if candidate_revoke_shas.is_empty() {
                Vec::new()
            } else {
                let still_enabled = state
                    .store
                    .find_other_enabled_hexpool_sha1s(&candidate_revoke_shas, &[])
                    .await
                    .unwrap_or_default();
                candidate_revoke_shas
                    .into_iter()
                    .filter(|sha| !still_enabled.contains(sha))
                    .collect()
            };

            if !revoke_shas.is_empty()
                && !cfg.hexpool.pool_url.trim().is_empty()
                && !cfg.hexpool.node_token.trim().is_empty()
            {
                let gateway = HexPoolGatewayClient::from_config(&cfg.hexpool);
                match gateway.unpublish_batch(&revoke_shas).await {
                    Ok(r) => {
                        report.gateway_revoked = r.deleted;
                        synced_remote = true;
                    }
                    Err(e) => {
                        report.errors.push(format!("gateway unpublish: {e}"));
                    }
                }
            }
        }
        return Ok(format_hexpool_scan_response(&report, 0, 0, synced_remote));
    }

    let gateway_configured =
        !cfg.hexpool.pool_url.trim().is_empty() && !cfg.hexpool.node_token.trim().is_empty();

    // Sync latest HexPoolConfig immediately before calling `scan_and_sync_driver` so
    // `purity_filter()` sees the current `exclude_samples` / `min_file_size_mb` / `exclude_dirs`.
    state
        .services
        .hexpool
        .update_config(cfg.hexpool.clone())
        .await;

    let mut combined_report = HexPoolScanReport::default();
    let mut scan_reports: Vec<HexPoolScanReport> = Vec::new();
    let mut scanned_drivers: HashSet<String> = HashSet::new();
    let mut active_driver_keys: HashSet<String> = HashSet::new();
    let mut scanned_driver_names: Vec<String> = Vec::new();
    let mut total_added = 0usize;
    let mut total_updated = 0usize;
    let mut any_driver_resolved = false;
    let mut succeeded_drivers = 0usize;
    let mut first_scan_err: Option<String> = None;

    for (req_drv_name, roots) in &roots_by_driver {
        active_driver_keys.insert(req_drv_name.trim().to_ascii_lowercase());
        let Some((resolved_name, driver)) =
            resolve_hexpool_scan_driver(state, Some(req_drv_name.as_str()))
        else {
            continue;
        };
        any_driver_resolved = true;
        active_driver_keys.insert(resolved_name.trim().to_ascii_lowercase());
        scanned_drivers.insert(req_drv_name.trim().to_ascii_lowercase());
        scanned_drivers.insert(resolved_name.trim().to_ascii_lowercase());

        let before_shas = state
            .store
            .list_hexpool_published_sha1_set(&resolved_name, false)
            .await
            .unwrap_or_default();

        match state
            .services
            .hexpool
            .scan_and_sync_driver(&resolved_name, driver, roots, delete_stale)
            .await
        {
            Ok(rep) => {
                succeeded_drivers += 1;
                let after_shas = state
                    .store
                    .list_hexpool_published_sha1_set(&resolved_name, true)
                    .await
                    .unwrap_or_default();
                let added = after_shas
                    .iter()
                    .filter(|sha| !before_shas.contains(*sha))
                    .count();
                let updated = rep.upserted.saturating_sub(added);

                total_added += added;
                total_updated += updated;
                combined_report.scanned += rep.scanned;
                combined_report.pure_matched += rep.pure_matched;
                combined_report.upserted += rep.upserted;
                combined_report.skipped += rep.skipped;
                combined_report.stale_pruned += rep.stale_pruned;
                combined_report.gateway_upserted += rep.gateway_upserted;
                combined_report.gateway_revoked += rep.gateway_revoked;
                for (reason, cnt) in &rep.skipped_reasons {
                    *combined_report
                        .skipped_reasons
                        .entry(reason.clone())
                        .or_insert(0) += cnt;
                }
                combined_report.errors.extend(rep.errors.iter().cloned());
                if !scanned_driver_names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&rep.driver_name))
                {
                    scanned_driver_names.push(rep.driver_name.clone());
                }
                scan_reports.push(rep);
            }
            Err(e) => {
                let msg = e.to_string();
                if first_scan_err.is_none() {
                    first_scan_err = Some(msg.clone());
                }
                combined_report
                    .errors
                    .push(format!("{resolved_name}: {msg}"));
            }
        }
    }

    if !any_driver_resolved {
        // Fallback when no 115 storage driver is mounted: sync ALL already-indexed enabled rows
        // (P1-39: no 500-row truncation), or just count them when gateway is not configured.
        let hp_cfg = cfg.hexpool;
        let mut report = HexPoolScanReport {
            driver_name: driver_override.unwrap_or("115").to_owned(),
            ..Default::default()
        };
        let mut synced_remote = false;
        let published_count: usize =
            if !hp_cfg.pool_url.trim().is_empty() && !hp_cfg.node_token.trim().is_empty() {
                let enabled_rows = state
                    .store
                    .list_all_hexpool_published_files(driver_override.unwrap_or(""), true)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
                let meta: Vec<ResourceMetadata> =
                    enabled_rows.iter().map(ResourceMetadata::from).collect();
                match gateway.publish_batch(&meta).await {
                    Ok(r) => {
                        report.gateway_upserted = r.upserted;
                        report.skipped = r.skipped;
                        synced_remote = true;
                    }
                    Err(e) => return Err((StatusCode::BAD_GATEWAY, e.to_string())),
                }
                enabled_rows.len()
            } else {
                state
                    .store
                    .count_hexpool_published_files(driver_override.unwrap_or(""), true)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                    as usize
            };
        let mut resp = format_hexpool_scan_response(&report, 0, 0, synced_remote);
        if let Some(obj) = resp.as_object_mut() {
            obj.insert("published".into(), json!(published_count));
            if !synced_remote {
                obj.insert(
                    "message".into(),
                    json!("no 115 driver mounted or gateway not configured; local index ready"),
                );
            }
        }
        return Ok(resp);
    }

    if succeeded_drivers == 0
        && let Some(err_msg) = first_scan_err
    {
        return Err((StatusCode::BAD_GATEWAY, err_msg));
    }

    // D5-P1-2: Prune published rows belonging to removed 115 drivers that no longer have any
    // configured STRM task roots, and revoke unreferenced SHA1s on the gateway (parity with
    // `scheduler::run_hexpool_sync_once` and Go `reconcileRemovedDrivers`).
    if delete_stale && driver_override.is_none() && roots_override.is_empty() {
        let existing_drivers = state
            .store
            .list_hexpool_published_drivers()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let orphan_drivers: Vec<String> = existing_drivers
            .into_iter()
            .filter(|drv_name| {
                let drv_key = drv_name.trim().to_ascii_lowercase();
                !drv_key.is_empty()
                    && !active_driver_keys.contains(&drv_key)
                    && !scanned_drivers.contains(&drv_key)
            })
            .collect();
        if !orphan_drivers.is_empty() {
            let mut revoke_candidates: Vec<(i64, String)> = Vec::new();
            for orphan_drv in orphan_drivers {
                let rows = state
                    .store
                    .list_hexpool_published_keys(&orphan_drv, false)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                for r in &rows {
                    if r.enabled && !r.user_disabled {
                        let sha = r.sha1.trim().to_ascii_uppercase();
                        if !sha.is_empty() {
                            revoke_candidates.push((r.id, sha));
                        }
                    }
                }
                let pruned = state
                    .store
                    .delete_hexpool_published_files_not_in_keys(&orphan_drv, &[])
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                combined_report.stale_pruned += pruned as usize;
            }
            if gateway_configured && !revoke_candidates.is_empty() {
                let ids: Vec<i64> = revoke_candidates.iter().map(|(id, _)| *id).collect();
                let shas: Vec<String> = revoke_candidates.iter().map(|(_, s)| s.clone()).collect();
                let still_held = state
                    .store
                    .find_other_enabled_hexpool_sha1s(&shas, &ids)
                    .await
                    .unwrap_or_default();
                let mut seen_revoke = HashSet::new();
                let revoke_sha1s: Vec<String> = shas
                    .into_iter()
                    .filter(|s| !still_held.contains(s) && seen_revoke.insert(s.clone()))
                    .collect();
                if !revoke_sha1s.is_empty() {
                    let gateway = HexPoolGatewayClient::from_config(&cfg.hexpool);
                    for chunk in revoke_sha1s.chunks(hexgate_services::hexpool::MAX_BATCH_SIZE) {
                        match gateway.unpublish_batch(chunk).await {
                            Ok(r) => combined_report.gateway_revoked += r.deleted,
                            Err(e) => combined_report
                                .errors
                                .push(format!("gateway unpublish removed drivers: {e}")),
                        }
                    }
                }
            }
        }
    }

    combined_report.driver_name = if scanned_driver_names.is_empty() {
        driver_override.unwrap_or("115").to_owned()
    } else {
        scanned_driver_names.join(",")
    };

    let synced_remote = combined_report.gateway_upserted > 0
        || combined_report.gateway_revoked > 0
        || (cfg.hexpool.enabled && gateway_configured && combined_report.errors.is_empty());

    let mut resp =
        format_hexpool_scan_response(&combined_report, total_added, total_updated, synced_remote);
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("scan_reports".into(), json!(scan_reports));
    }
    Ok(resp)
}

fn extract_scan_params(raw: &Value) -> (Option<String>, Vec<String>, bool) {
    let driver_name = raw
        .get("driver_name")
        .or_else(|| raw.get("driver"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let roots: Vec<String> = raw
        .get("root_paths")
        .or_else(|| raw.get("paths"))
        .or_else(|| raw.get("publish_dirs"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let delete_stale = raw
        .get("delete_stale")
        .or_else(|| raw.get("prune_stale"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    (driver_name, roots, delete_stale)
}

async fn hexpool_publish(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));

    let explicit_items: Option<(Vec<HexPoolPublishedFileRow>, bool)> = if raw.is_array() {
        match serde_json::from_value(raw.clone()) {
            Ok(v) => Some((v, false)),
            Err(e) => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid publish items: {e}"),
                );
            }
        }
    } else if let Some(arr) = raw.get("items").filter(|v| v.is_array()) {
        let sync = raw
            .get("sync_remote")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        match serde_json::from_value(arr.clone()) {
            Ok(v) => Some((v, sync)),
            Err(e) => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid publish items: {e}"),
                );
            }
        }
    } else {
        None
    };

    if let Some((items, sync_remote)) = explicit_items {
        let published = match state.services.hexpool.publish_files(&items).await {
            Ok(n) => n,
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };

        let mut remote_upserted = 0usize;
        let mut remote_skipped = 0usize;
        let mut remote_synced = false;
        if sync_remote && !items.is_empty() {
            let hp_cfg = state.config.read().hexpool.clone();
            if !hp_cfg.pool_url.trim().is_empty() && !hp_cfg.node_token.trim().is_empty() {
                let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
                // `ResourceMetadata::from` strictly omits `pick_code`
                let meta: Vec<ResourceMetadata> =
                    items.iter().map(ResourceMetadata::from).collect();
                match gateway.publish_batch(&meta).await {
                    Ok(r) => {
                        remote_upserted = r.upserted;
                        remote_skipped = r.skipped;
                        remote_synced = true;
                    }
                    Err(e) => {
                        return api_err(
                            StatusCode::BAD_GATEWAY,
                            format!(
                                "saved {published} locally but remote gateway sync failed: {e}"
                            ),
                        );
                    }
                }
            }
        }

        return api_ok(json!({
            "published": published,
            "remote_synced": remote_synced,
            "synced_remote": remote_synced,
            "upserted": remote_upserted,
            "skipped": remote_skipped,
            "data": {
                "published": published,
                "remote_synced": remote_synced,
                "synced_remote": remote_synced,
                "upserted": remote_upserted,
                "skipped": remote_skipped,
            }
        }));
    }

    // No explicit items array -> execute real 115 driver scan & sync via `scan_and_sync_driver`
    let (driver_override, roots_override, delete_stale) = extract_scan_params(&raw);
    match run_hexpool_scan_and_sync(
        &state,
        driver_override.as_deref(),
        &roots_override,
        delete_stale,
    )
    .await
    {
        Ok(payload) => api_ok(payload),
        Err((status, msg)) => api_err(status, msg),
    }
}

async fn hexpool_publish_sync(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));

    // Allow optional inline items to publish first before scanning/syncing
    let maybe_items = if raw.is_array() {
        Some(raw.clone())
    } else {
        raw.get("items").cloned().filter(Value::is_array)
    };
    if let Some(arr) = maybe_items
        && let Ok(items) = serde_json::from_value::<Vec<HexPoolPublishedFileRow>>(arr)
        && !items.is_empty()
        && let Err(e) = state.services.hexpool.publish_files(&items).await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let (driver_override, roots_override, delete_stale) = extract_scan_params(&raw);
    match run_hexpool_scan_and_sync(
        &state,
        driver_override.as_deref(),
        &roots_override,
        delete_stale,
    )
    .await
    {
        Ok(payload) => api_ok(payload),
        Err((status, msg)) => api_err(status, msg),
    }
}

async fn hexpool_publish_paths_locked(_auth: AdminAuth) -> Response {
    api_err(
        StatusCode::FORBIDDEN,
        "HexPool 共享范围已锁定为已配置的全部 115 STRM 任务路径，不支持手动添加共享路径",
    )
}

#[derive(Deserialize)]
struct ToggleReq {
    enabled: bool,
}

#[derive(Deserialize, Default)]
struct HexPoolTogglePublishedReq {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    user_disabled: Option<bool>,
}

async fn hexpool_toggle_published(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<HexPoolTogglePublishedReq>,
) -> Response {
    let next_enabled = match (req.user_disabled, req.enabled) {
        (Some(ud), _) => !ud,
        (None, Some(en)) => en,
        (None, None) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                "请指定 enabled 或 user_disabled 字段",
            );
        }
    };

    let existing = match state.store.get_hexpool_published_file(id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("published file not found: {id}"),
            );
        }
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    // D5-P1-4 (Go `SetPublishedUserDisabled` parity): Sync to HexPool gateway FIRST when
    // configured; abort without mutating local DB if gateway fails to prevent split-brain.
    let hp_cfg = state.config.read().hexpool.clone();
    if !hp_cfg.pool_url.trim().is_empty() && !hp_cfg.node_token.trim().is_empty() {
        let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
        if next_enabled {
            if let Err(e) = gateway
                .publish_batch(&[ResourceMetadata::from(&existing)])
                .await
            {
                return api_err(
                    StatusCode::BAD_GATEWAY,
                    format!("同步恢复共享至 HexPool 网关失败，未修改本地状态: {e}"),
                );
            }
        } else if !existing.sha1.trim().is_empty() {
            let still_held = match state
                .store
                .find_other_enabled_hexpool_sha1s(std::slice::from_ref(&existing.sha1), &[id])
                .await
            {
                Ok(set) => set,
                Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            if !still_held.contains(&existing.sha1.trim().to_ascii_uppercase())
                && let Err(e) = gateway
                    .unpublish_batch(std::slice::from_ref(&existing.sha1))
                    .await
            {
                return api_err(
                    StatusCode::BAD_GATEWAY,
                    format!("同步下架至 HexPool 网关失败，未修改本地状态: {e}"),
                );
            }
        }
    }

    if let Err(e) = state
        .store
        .set_hexpool_published_user_disabled(id, !next_enabled)
        .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    if let Err(e) = state
        .store
        .set_hexpool_published_enabled(id, next_enabled)
        .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let updated = state
        .store
        .get_hexpool_published_file(id)
        .await
        .ok()
        .flatten()
        .unwrap_or(existing);

    let msg = if next_enabled {
        "已恢复共享并同步至 HexPool"
    } else {
        "已下架并屏蔽该文件（后续扫描不会重新入池）"
    };
    let safe_item = strip_hexpool_row_wire(&updated);
    api_ok(json!({
        "ok": true,
        "id": id,
        "enabled": updated.enabled,
        "user_disabled": updated.user_disabled,
        "item": safe_item,
        "message": msg,
    }))
}

async fn hexpool_delete_published(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let existing = match state.store.get_hexpool_published_file(id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("published file not found: {id}"),
            );
        }
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    // D5-P1-4 (Go `SetPublishedUserDisabled` parity): Revoke on HexPool gateway FIRST when
    // configured and no other enabled row holds the same SHA1; abort without mutating local DB on
    // gateway error.
    if !existing.sha1.trim().is_empty() {
        let hp_cfg = state.config.read().hexpool.clone();
        if !hp_cfg.pool_url.trim().is_empty() && !hp_cfg.node_token.trim().is_empty() {
            let still_held = match state
                .store
                .find_other_enabled_hexpool_sha1s(std::slice::from_ref(&existing.sha1), &[id])
                .await
            {
                Ok(set) => set,
                Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            if !still_held.contains(&existing.sha1.trim().to_ascii_uppercase()) {
                let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
                if let Err(e) = gateway
                    .unpublish_batch(std::slice::from_ref(&existing.sha1))
                    .await
                {
                    return api_err(
                        StatusCode::BAD_GATEWAY,
                        format!("同步下架至 HexPool 网关失败，未修改本地状态: {e}"),
                    );
                }
            }
        }
    }

    // Soft-disable with `user_disabled = true` instead of hard-deleting so the next scan
    // never immediately re-publishes this file (Go deleteHexPoolPublishedHandler parity).
    if let Err(e) = state
        .store
        .set_hexpool_published_user_disabled(id, true)
        .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let updated = state
        .store
        .get_hexpool_published_file(id)
        .await
        .ok()
        .flatten()
        .unwrap_or(existing);
    let safe_item = strip_hexpool_row_wire(&updated);
    api_ok(json!({
        "ok": true,
        "id": id,
        "deleted": 1,
        "enabled": updated.enabled,
        "user_disabled": updated.user_disabled,
        "item": safe_item,
        "message": "已下架并屏蔽该文件（后续扫描不会重新入池）",
    }))
}

#[derive(Debug, Clone, Deserialize, Default)]
struct HexPoolReceiveItemMeta {
    #[serde(default)]
    sha1: String,
    #[serde(default)]
    file_size: i64,
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    receive_driver: String,
    #[serde(default)]
    receive_dir: String,
    #[serde(default)]
    media_type: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    tmdb_title: String,
    #[serde(default)]
    original_title: String,
    #[serde(default)]
    tmdb_year: i64,
    #[serde(default)]
    season: i64,
    #[serde(default)]
    episode: i64,
    #[serde(default)]
    subscription_id: i64,
    #[serde(default)]
    organizer_task_index: Option<i64>,
    #[serde(default)]
    strm_task_indexes: Vec<i64>,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    overwrite_existing: bool,
}

#[derive(Deserialize, Default)]
struct HexPoolReceiveReq {
    #[serde(default)]
    items: Vec<HexPoolReceiveItemMeta>,
    // Shorthand single-item support
    #[serde(default)]
    sha1: String,
    #[serde(default)]
    file_size: i64,
    #[serde(default)]
    file_name: String,
    #[serde(default, alias = "receive_driver")]
    driver_name: Option<String>,
    #[serde(default, alias = "receive_dir", alias = "dir_path")]
    target_dir: Option<String>,
    #[serde(default)]
    media_type: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    tmdb_title: String,
    #[serde(default)]
    original_title: String,
    #[serde(default)]
    tmdb_year: i64,
    #[serde(default)]
    season: i64,
    #[serde(default)]
    episode: i64,
    #[serde(default)]
    subscription_id: i64,
    #[serde(default)]
    organizer_task_index: Option<i64>,
    #[serde(default)]
    strm_task_indexes: Vec<i64>,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    overwrite_existing: bool,
    #[serde(default)]
    auto_pipeline: Option<bool>,
    #[serde(default, rename = "async")]
    run_async: Option<bool>,
    #[serde(default)]
    sync: bool,
}

#[derive(Deserialize, Default)]
struct HexPoolReceiveQuery {
    #[serde(default)]
    sync: String,
}

fn find_matching_hexpool_organizer_task(
    cfg: &hexgate_core::HexgateConfig,
    remote_dir: &str,
    driver_name: &str,
    explicit_index: Option<i64>,
) -> Option<(i64, hexgate_core::config::OrganizerTaskConfig)> {
    if let Some(idx) = explicit_index
        && idx >= 0
        && let Some(t) = cfg.organizer.tasks.get(idx as usize)
        && !t.task_type.trim().eq_ignore_ascii_case("local")
    {
        return Some((idx, t.clone()));
    }
    let norm_dir = hexgate_core::normalize_cloud_path(remote_dir);
    let drv_norm = driver_name.trim();
    for (idx, t) in cfg.organizer.tasks.iter().enumerate() {
        if !t.enabled || t.task_type.trim().eq_ignore_ascii_case("local") {
            continue;
        }
        if !drv_norm.is_empty()
            && !t.driver_name.trim().is_empty()
            && !t.driver_name.trim().eq_ignore_ascii_case(drv_norm)
            && !(drv_norm.eq_ignore_ascii_case("115") && t.driver_name.trim().is_empty())
        {
            continue;
        }
        let src_norm = hexgate_core::normalize_cloud_path(&t.source_path);
        if !src_norm.is_empty()
            && (norm_dir == src_norm || norm_dir.starts_with(&format!("{src_norm}/")))
        {
            return Some((idx as i64, t.clone()));
        }
    }
    // Fallback to first enabled non-local organizer task when auto_pipeline is explicitly enabled
    cfg.organizer
        .tasks
        .iter()
        .enumerate()
        .find(|(_, t)| t.enabled && !t.task_type.trim().eq_ignore_ascii_case("local"))
        .map(|(idx, t)| (idx as i64, t.clone()))
}

async fn enqueue_hexpool_receive_pipelines(
    state: &AppState,
    items_meta: &[HexPoolReceiveItemMeta],
    res: &ReceiveBatchResult,
    effective_driver: &str,
    effective_dir: &str,
    auto_pipeline_override: Option<bool>,
) -> Vec<i64> {
    let cfg = state.config.read().clone();
    let auto_pipeline_flag = auto_pipeline_override.unwrap_or(cfg.hexpool.auto_pipeline);
    let share_auto_strm = cfg.organizer.share_transfer.auto_generate_strm;
    let mut job_ids = Vec::new();

    for (idx, outcome) in res.outcomes.iter().enumerate() {
        // D5-P1-3 (Go `receiveFile` parity): Only trigger auto-organize pipeline for newly
        // transferred files (`status == "success"`), never for already-existing (`"existed"`) items.
        if outcome.existed
            || outcome.status.eq_ignore_ascii_case("existed")
            || !outcome.status.eq_ignore_ascii_case("success")
        {
            continue;
        }
        let meta = items_meta.get(idx).cloned().unwrap_or_default();
        let remote_dir = if !meta.receive_dir.trim().is_empty() {
            meta.receive_dir.trim().to_owned()
        } else {
            effective_dir.to_owned()
        };
        let drv_name = if !meta.receive_driver.trim().is_empty() {
            meta.receive_driver.trim().to_owned()
        } else {
            effective_driver.to_owned()
        };
        let matched_org = find_matching_hexpool_organizer_task(
            &cfg,
            &remote_dir,
            &drv_name,
            meta.organizer_task_index,
        );

        // P1-40: Strictly honor `cfg.hexpool.auto_pipeline` (unless explicitly overridden in
        // request); never force-start auto organize/STRM pipelines when `auto_pipeline == false`.
        let should_enqueue = auto_pipeline_override.unwrap_or(auto_pipeline_flag);
        if !should_enqueue {
            continue;
        }

        let (org_idx, org_task_opt) = match matched_org {
            Some((i, t)) => (i, Some(t)),
            None => (meta.organizer_task_index.unwrap_or(0), None),
        };
        let mut strm_indexes = meta.strm_task_indexes.clone();
        if strm_indexes.is_empty() {
            if let Some(ref ot) = org_task_opt
                && ot.strm_task_index >= 0
            {
                strm_indexes.push(ot.strm_task_index);
            } else {
                for (si, st) in cfg.strm.tasks.iter().enumerate() {
                    if st.enabled
                        && (st.storage_type.trim().is_empty()
                            || st.storage_type.trim().eq_ignore_ascii_case("115")
                            || st.storage_type.trim().eq_ignore_ascii_case("p115"))
                    {
                        strm_indexes.push(si as i64);
                    }
                }
            }
        }

        let auto_strm = share_auto_strm
            || org_task_opt.as_ref().is_some_and(|t| t.auto_generate_strm)
            || !strm_indexes.is_empty();
        let file_name = if !outcome.file_name.trim().is_empty() {
            outcome.file_name.trim().to_owned()
        } else {
            meta.file_name.trim().to_owned()
        };
        let short_hash: String = outcome.sha1.chars().take(8).collect();
        let share_code = if short_hash.is_empty() {
            "hexpool".to_owned()
        } else {
            format!("hexpool:{short_hash}")
        };

        let snapshot_id = state
            .store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                share_code: share_code.clone(),
                receive_code: String::new(),
                save_path: remote_dir.clone(),
                task_index: org_idx,
                top_level_json: serde_json::to_string(&vec![file_name.clone()])
                    .unwrap_or_else(|_| "[]".into()),
                files_json: "[]".into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap_or(0);

        let media_type_norm = meta.media_type.trim().to_ascii_lowercase();
        let has_locked_identity =
            meta.tmdb_id > 0 && matches!(media_type_norm.as_str(), "movie" | "tv");
        let canonical_title = if !meta.tmdb_title.trim().is_empty() {
            meta.tmdb_title.trim().to_owned()
        } else {
            file_name.clone()
        };
        let original_title = if !meta.original_title.trim().is_empty() {
            meta.original_title.trim().to_owned()
        } else {
            canonical_title.clone()
        };
        let season_number = (media_type_norm == "tv" && meta.season > 0).then_some(meta.season);
        let origin = if !meta.origin.trim().is_empty() {
            meta.origin.trim().to_owned()
        } else {
            "hexpool".to_owned()
        };

        let job = MediaPipelineJobRow {
            id: 0,
            correlation_id: format!("hexpool-{short_hash}-{}", Uuid::now_v7().simple()),
            identity_mode: if has_locked_identity {
                "locked"
            } else {
                "infer"
            }
            .into(),
            origin,
            subscription_id: meta.subscription_id,
            media_request_id: 0,
            media_type: if has_locked_identity {
                media_type_norm
            } else {
                String::new()
            },
            tmdb_id: if has_locked_identity { meta.tmdb_id } else { 0 },
            canonical_title,
            original_title,
            media_year: meta.tmdb_year,
            season_number,
            start_episode_number: meta.episode.max(0),
            total_episode_count: 1,
            organizer_task_index: org_idx,
            strm_task_indexes_json: serde_json::to_string(&strm_indexes)
                .unwrap_or_else(|_| "[]".into()),
            auto_organize: true,
            auto_generate_strm: auto_strm,
            overwrite_existing: meta.overwrite_existing,
            snapshot_id,
            stage: "organize".into(),
            status: "pending".into(),
            error_code: String::new(),
            error_message: String::new(),
            attempts: 0,
            last_attempt_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        };

        if let Ok(job_id) = state.store.create_media_pipeline_job(&job).await {
            if snapshot_id > 0 {
                let _ = state
                    .store
                    .bind_share_transfer_snapshot_pipeline(snapshot_id, job_id)
                    .await;
            }
            job_ids.push(job_id);
            state.emit_system_log(
                "info",
                "hexpool",
                format!(
                    "HexPool 秒传「{}」完成，已创建媒体流水线任务 #{}（目录：{}）",
                    file_name, job_id, remote_dir
                ),
                None,
            );
        }
    }

    job_ids
}

fn is_hexpool_receive_rate_limited(err: &HexError) -> bool {
    match err {
        HexError::RateLimited(_) => true,
        HexError::Upstream { code: 429, .. } => true,
        HexError::Upstream { message, .. } | HexError::Other(message) => {
            let upper = message.to_ascii_uppercase();
            upper.contains("RATE_LIMITED") || upper.contains("429")
        }
        _ => false,
    }
}

async fn execute_hexpool_receive_task(
    state: AppState,
    gateway: HexPoolGatewayClient,
    task_id: String,
    items_meta: Vec<HexPoolReceiveItemMeta>,
    default_driver: String,
    default_dir: String,
    auto_pipeline: Option<bool>,
) -> (ReceiveBatchResult, Vec<i64>) {
    let mut aggregate = ReceiveBatchResult {
        total: items_meta.len(),
        ..Default::default()
    };
    let mut all_pipeline_job_ids = Vec::new();

    // P1-40: Group items by normalized `(driver, target_dir)` while preserving first-seen group
    // order so `receive_batch_instant_transfer` resolves each target directory CID and existing
    // SHA-1 listing ONCE per batch, applies in-batch pacing, and retries RATE_LIMITED/429 with
    // exponential backoff.
    let mut group_order: Vec<(String, String)> = Vec::new();
    let mut group_display: HashMap<(String, String), (String, String)> = HashMap::new();
    let mut grouped_items: HashMap<(String, String), Vec<HexPoolReceiveItemMeta>> = HashMap::new();

    for meta in items_meta {
        let item_driver = if !meta.receive_driver.trim().is_empty() {
            meta.receive_driver.trim().to_owned()
        } else {
            default_driver.clone()
        };
        let raw_dir = if !meta.receive_dir.trim().is_empty() {
            meta.receive_dir.trim()
        } else {
            default_dir.as_str()
        };
        let item_dir = if raw_dir.is_empty() {
            String::new()
        } else {
            hexgate_core::normalize_cloud_path(raw_dir)
        };
        let key = (item_driver.to_ascii_lowercase(), item_dir.clone());
        if !grouped_items.contains_key(&key) {
            group_order.push(key.clone());
            group_display.insert(key.clone(), (item_driver, item_dir));
        }
        grouped_items.entry(key).or_default().push(meta);
    }

    const INTER_GROUP_PACE_MS: u64 = 400;
    const GROUP_RETRY_BACKOFF_MS: [u64; 3] = [500, 1500, 3000];
    let mut prev_group_touched_remote = false;

    for key in group_order {
        let Some(group_metas) = grouped_items.remove(&key) else {
            continue;
        };
        let (group_driver, group_dir) = group_display
            .remove(&key)
            .unwrap_or_else(|| (default_driver.clone(), default_dir.clone()));

        if prev_group_touched_remote {
            tokio::time::sleep(Duration::from_millis(INTER_GROUP_PACE_MS)).await;
        }

        let inputs: Vec<ReceiveItemInput> = group_metas
            .iter()
            .map(|meta| ReceiveItemInput {
                sha1: meta.sha1.trim().to_owned(),
                file_size: meta.file_size,
                file_name: meta.file_name.trim().to_owned(),
            })
            .collect();

        let mut batch_res_opt = None;
        let mut last_err: Option<HexError> = None;
        for attempt in 0..=GROUP_RETRY_BACKOFF_MS.len() {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(GROUP_RETRY_BACKOFF_MS[attempt - 1]))
                    .await;
            }
            match state
                .services
                .hexpool
                .receive_batch_instant_transfer(
                    &gateway,
                    &inputs,
                    (!group_driver.is_empty()).then_some(group_driver.as_str()),
                    (!group_dir.is_empty()).then_some(group_dir.as_str()),
                )
                .await
            {
                Ok(res) => {
                    batch_res_opt = Some(res);
                    last_err = None;
                    break;
                }
                Err(e) => {
                    let retryable = is_hexpool_receive_rate_limited(&e)
                        && attempt < GROUP_RETRY_BACKOFF_MS.len();
                    last_err = Some(e);
                    if !retryable {
                        break;
                    }
                }
            }
        }

        match batch_res_opt {
            Some(batch_res) => {
                let pipe_ids = enqueue_hexpool_receive_pipelines(
                    &state,
                    &group_metas,
                    &batch_res,
                    &group_driver,
                    &group_dir,
                    auto_pipeline,
                )
                .await;
                all_pipeline_job_ids.extend(pipe_ids);
                aggregate.succeeded += batch_res.succeeded;
                aggregate.existed += batch_res.existed;
                aggregate.failed += batch_res.failed;
                let mut touched_remote = false;
                for (idx, outcome) in batch_res.outcomes.into_iter().enumerate() {
                    let is_existed = outcome.existed || outcome.status == "existed";
                    if !is_existed {
                        touched_remote = true;
                    }
                    let is_ok = outcome.status == "success" || is_existed;
                    let method = if is_existed {
                        "existed"
                    } else if is_ok {
                        "rapid"
                    } else {
                        "failed"
                    };
                    let fallback_name = group_metas
                        .get(idx)
                        .map(|m| m.file_name.trim().to_owned())
                        .unwrap_or_default();
                    let file_name = if !outcome.file_name.trim().is_empty() {
                        outcome.file_name.clone()
                    } else {
                        fallback_name
                    };
                    state.record_hexpool_receive_task_item(
                        &task_id,
                        HexPoolReceiveTaskResult {
                            ok: is_ok,
                            existed: is_existed,
                            method: method.into(),
                            remote_dir: group_dir.clone(),
                            file_name,
                            file_id: outcome.pick_code.clone(),
                            holder_alias: String::new(),
                            error_code: String::new(),
                            error_message: outcome.error_message.clone(),
                        },
                    );
                    aggregate.outcomes.push(outcome);
                }
                prev_group_touched_remote = touched_remote;
            }
            None => {
                let err_msg = last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "hexpool batch receive failed".into());
                prev_group_touched_remote = true;
                for meta in &group_metas {
                    aggregate.failed += 1;
                    aggregate
                        .outcomes
                        .push(hexgate_services::ReceiveItemOutcome {
                            sha1: meta.sha1.trim().to_owned(),
                            file_name: meta.file_name.trim().to_owned(),
                            status: "failed".into(),
                            existed: false,
                            pick_code: String::new(),
                            error_message: err_msg.clone(),
                            latency_ms: 0,
                        });
                    state.record_hexpool_receive_task_item(
                        &task_id,
                        HexPoolReceiveTaskResult {
                            ok: false,
                            existed: false,
                            method: "failed".into(),
                            remote_dir: group_dir.clone(),
                            file_name: meta.file_name.trim().to_owned(),
                            file_id: String::new(),
                            holder_alias: String::new(),
                            error_code: String::new(),
                            error_message: err_msg.clone(),
                        },
                    );
                }
            }
        }
    }

    state.finish_hexpool_receive_task(&task_id);
    (aggregate, all_pipeline_job_ids)
}

async fn hexpool_receive(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(query): Query<HexPoolReceiveQuery>,
    Json(mut req): Json<HexPoolReceiveReq>,
) -> Response {
    if req.items.is_empty() && !req.sha1.trim().is_empty() {
        req.items.push(HexPoolReceiveItemMeta {
            sha1: req.sha1.trim().to_owned(),
            file_size: req.file_size,
            file_name: req.file_name.trim().to_owned(),
            receive_driver: req.driver_name.clone().unwrap_or_default(),
            receive_dir: req.target_dir.clone().unwrap_or_default(),
            media_type: req.media_type.clone(),
            tmdb_id: req.tmdb_id,
            tmdb_title: req.tmdb_title.clone(),
            original_title: req.original_title.clone(),
            tmdb_year: req.tmdb_year,
            season: req.season,
            episode: req.episode,
            subscription_id: req.subscription_id,
            organizer_task_index: req.organizer_task_index,
            strm_task_indexes: req.strm_task_indexes.clone(),
            origin: req.origin.clone(),
            overwrite_existing: req.overwrite_existing,
        });
    }
    if req.items.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "items (or sha1) is required");
    }

    let hp_cfg = state.config.read().hexpool.clone();
    let gateway = HexPoolGatewayClient::from_config(&hp_cfg);
    let total = req.items.len();

    let effective_driver = req
        .driver_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            req.items
                .first()
                .map(|i| i.receive_driver.trim())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| hp_cfg.receive_driver.trim())
        .to_owned();
    let effective_dir = req
        .target_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            req.items
                .first()
                .map(|i| i.receive_dir.trim())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| {
            if hp_cfg.receive_dir.trim().is_empty() {
                hp_cfg.effective_receive_dir()
            } else {
                hp_cfg.receive_dir.trim()
            }
        })
        .to_owned();

    let sync_requested = matches!(
        query.sync.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    ) || req.sync
        || req.run_async == Some(false);

    let task = state.create_hexpool_receive_task(total);
    let task_id = task.task_id.clone();

    if !sync_requested {
        let bg_state = state.clone();
        let tid = task_id.clone();
        let items_meta = req.items;
        let auto_pipe = req.auto_pipeline;
        tokio::spawn(async move {
            let _ = execute_hexpool_receive_task(
                bg_state,
                gateway,
                tid,
                items_meta,
                effective_driver,
                effective_dir,
                auto_pipe,
            )
            .await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "task_id": task_id,
                "status": "running",
                "total": total,
                "task": task,
                "data": task,
            })),
        )
            .into_response();
    }

    let (res, pipeline_job_ids) = execute_hexpool_receive_task(
        state.clone(),
        gateway,
        task_id.clone(),
        req.items,
        effective_driver,
        effective_dir,
        req.auto_pipeline,
    )
    .await;
    let final_task = state.get_hexpool_receive_task(&task_id).unwrap_or(task);
    api_ok(json!({
        "ok": true,
        "task_id": task_id,
        "status": "done",
        "total": res.total,
        "succeeded": res.succeeded,
        "existed": res.existed,
        "failed": res.failed,
        "pipeline_job_ids": pipeline_job_ids,
        "outcomes": res.outcomes,
        "task": final_task,
        "data": res,
    }))
}

async fn hexpool_receive_status(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(task_id): Path<String>,
) -> Response {
    match state.get_hexpool_receive_task(task_id.trim()) {
        Some(task) => api_ok(json!({
            "task": task,
            "data": task,
        })),
        None => api_err(
            StatusCode::NOT_FOUND,
            format!("hexpool receive task not found: {task_id}"),
        ),
    }
}

async fn hexpool_tunnel_status(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let hp_cfg = state.config.read().hexpool.clone();
    let ws_url = build_ws_url(&hp_cfg.pool_url).unwrap_or_default();
    let has_token = !hp_cfg.node_token.trim().is_empty();
    let telemetry = state.hexpool_telemetry_snapshot();
    let ws_connected = state.services.hexpool.ws_connected() || telemetry.ws_connected;
    let quota = state.services.hexpool.assist_quota_snapshot().await;
    let ready = hp_cfg.enabled && has_token && !ws_url.is_empty();
    let payload = json!({
        "enabled": hp_cfg.enabled,
        "assist_enabled": true,
        "pool_url": hp_cfg.pool_url,
        "ws_url": ws_url,
        "ws_connected": ws_connected,
        "connected": ws_connected,
        "ws_last_error": telemetry.ws_last_error,
        "ws_connected_at": telemetry.ws_connected_at,
        "ws_last_event_at": telemetry.ws_last_event_at,
        "node_id": hp_cfg.node_id,
        "has_node_token": has_token,
        "callback_url": hp_cfg.callback_url,
        "has_callback_secret": !hp_cfg.callback_secret.trim().is_empty(),
        "ready": ready,
        "assist_quota": quota,
    });
    api_ok(json!({
        "data": payload,
        "ready": ready,
        "ws_connected": ws_connected,
        "connected": ws_connected,
        "ws_last_error": telemetry.ws_last_error,
        "ws_connected_at": telemetry.ws_connected_at,
        "ws_last_event_at": telemetry.ws_last_event_at,
    }))
}

#[derive(Deserialize, Default)]
struct HexPoolLogsQuery {
    #[serde(default)]
    direction: String,
    #[serde(default = "default_page")]
    page: i64,
    #[serde(default)]
    page_size: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

async fn hexpool_logs(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<HexPoolLogsQuery>,
) -> Response {
    let dir = (!q.direction.trim().is_empty()).then_some(q.direction.as_str());
    let page = q.page.max(1);
    let page_size = q.page_size.or(q.limit).unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or_else(|| (page - 1) * page_size).max(0);
    let total = state
        .store
        .count_hexpool_transfer_logs(dir)
        .await
        .unwrap_or(0);
    match state
        .store
        .list_hexpool_transfer_logs_page(dir, page_size, offset)
        .await
    {
        Ok(rows) => api_ok(json!({
            "items": rows,
            "total": total,
            "page": page,
            "page_size": page_size,
            "offset": offset,
            "data": rows,
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// PT Keepalive, 28-Site Catalog, Extension/CookieCloud Sync & Custom Adapters
// =============================================================================

fn build_pt_source_from_instance(
    state: &AppState,
    inst: &PluginInstanceConfig,
) -> Option<PtSource> {
    let kind = inst.plugin_type.trim().to_ascii_lowercase();
    if !matches!(kind.as_str(), "pt" | "torznab") {
        return None;
    }
    let id = if inst.id.trim().is_empty() {
        inst.name.trim()
    } else {
        inst.id.trim()
    };
    if id.is_empty() {
        return None;
    }
    let extra_str = |k: &str| -> String {
        inst.extra
            .get(k)
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let extra_bool = |k: &str, default: bool| -> bool {
        inst.extra
            .get(k)
            .and_then(|v| {
                v.as_bool().or_else(|| {
                    v.as_str().map(|s| {
                        matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
                    })
                })
            })
            .unwrap_or(default)
    };
    let global_proxy = state.config.read().system.proxy.clone();
    let proxy = effective_proxy_for_pt_source(inst, &global_proxy);
    let resolved_custom = match state.resolve_custom_pt_adapter_for_instance(inst) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                id,
                error = %e,
                "custom PT adapter resolution failed; refusing to build empty stub PtSource"
            );
            return None;
        }
    };
    let site_id = {
        let s = extra_str("site_id");
        if !s.is_empty() {
            s
        } else if let Some((ref adapter_id, _, _)) = resolved_custom {
            adapter_id.clone()
        } else {
            id.to_owned()
        }
    };
    let driver = if resolved_custom.is_some() {
        ptcatalog::DRIVER_CUSTOM_SCRIPT.to_owned()
    } else {
        let d = extra_str("driver");
        if !d.is_empty() {
            d
        } else if kind == "torznab" {
            "torznab".into()
        } else {
            String::new()
        }
    };
    let cfg = PtSourceConfig {
        id: id.to_owned(),
        site_id,
        driver,
        auth_type: pt_extra_str(inst, "auth_type"),
        base_url: inst.base_url.clone(),
        api_url: extra_str("api_url"),
        token: inst.token.trim().to_owned(),
        cookie: extra_str("cookie"),
        api_key: extra_str("api_key"),
        passkey: extra_str("passkey"),
        rss_url: extra_str("rss_url"),
        feed_mode: extra_str("feed_mode"),
        auto_confirm_announcement: extra_bool("auto_confirm_announcement", true),
        user_agent: extra_str("user_agent"),
        proxy_url: proxy,
        insecure_tls: inst.insecure_tls,
        state_dir: Some(state.data_dir().join("plugins").join("state")),
        site_config_yaml: extra_str("site_config_yaml"),
    };
    if let Some((_, custom_pkg, custom_settings)) = resolved_custom {
        PtSource::from_config_with_custom_adapter(
            cfg,
            Some(custom_pkg),
            custom_settings,
            extra_str("authorization"),
        )
        .ok()
    } else {
        PtSource::from_config(cfg).ok()
    }
}

fn effective_proxy_for_pt_source(inst: &PluginInstanceConfig, global_proxy: &str) -> String {
    let gp = global_proxy.trim();
    crate::state::resolve_plugin_effective_proxy(inst, (!gp.is_empty()).then_some(gp))
        .unwrap_or_default()
}

#[derive(Clone)]
struct ResolvedPtKeepalivePolicy {
    site_id: String,
    site_name: String,
    keepalive_mode: String,
    keepalive_path: String,
    keepalive_enabled: bool,
    keepalive_interval_days: i64,
    auto_checkin: bool,
    checkin_supported: bool,
    checkin_risk_note: String,
    inactivity_days: i64,
    manual_login_remind_days: i64,
    is_api_key_site: bool,
}

fn pt_instance_has_cookie(inst: &PluginInstanceConfig, policy: &ResolvedPtKeepalivePolicy) -> bool {
    if !pt_extra_str(inst, "cookie").is_empty() {
        return true;
    }
    !policy.is_api_key_site && !inst.token.trim().is_empty()
}

fn pt_extra_str(inst: &PluginInstanceConfig, key: &str) -> String {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn pt_extra_bool(inst: &PluginInstanceConfig, key: &str, default: bool) -> bool {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_bool().or_else(|| {
                v.as_str().map(|s| {
                    matches!(
                        s.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes" | "on"
                    )
                })
            })
        })
        .unwrap_or(default)
}

fn pt_extra_i64(inst: &PluginInstanceConfig, key: &str, default: i64) -> i64 {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
                .or_else(|| v.as_f64().map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(default)
}

fn resolve_pt_keepalive_policy(
    inst: &PluginInstanceConfig,
    builtin_presets: &[ptcatalog::SitePreset],
) -> ResolvedPtKeepalivePolicy {
    let raw_sid = pt_extra_str(inst, "site_id").to_ascii_lowercase();
    let driver = pt_extra_str(inst, "driver").to_ascii_lowercase();
    let explicit_auth_type = pt_extra_str(inst, "auth_type");
    let preset = (!raw_sid.is_empty())
        .then(|| ptcatalog::find_builtin_by_id(&raw_sid))
        .flatten()
        .or_else(|| ptcatalog::match_preset_by_host(builtin_presets, &inst.base_url));

    let effective_driver = if !driver.is_empty() {
        driver.as_str()
    } else if inst.plugin_type.trim().eq_ignore_ascii_case("torznab") {
        ptcatalog::DRIVER_TORZNAB
    } else if let Some(ref p) = preset {
        p.driver.as_str()
    } else {
        ""
    };
    let effective_auth_type = if !explicit_auth_type.is_empty() {
        explicit_auth_type.as_str()
    } else if let Some(ref p) = preset
        && hexgate_sources::is_api_key_auth_type(&p.auth_type)
    {
        p.auth_type.as_str()
    } else {
        ""
    };
    let has_explicit_cookie = !pt_extra_str(inst, "cookie").is_empty();
    let has_explicit_api_key = !pt_extra_str(inst, "api_key").is_empty();

    let mut site_id = if !raw_sid.is_empty() {
        raw_sid
    } else if let Some(ref p) = preset {
        p.id.clone()
    } else {
        inst.id.clone()
    };
    if site_id == "m-team" {
        site_id = "mteam".to_owned();
    }

    let is_api_key_site = hexgate_sources::is_api_key_pt_config(
        effective_driver,
        effective_auth_type,
        has_explicit_cookie,
        has_explicit_api_key,
    ) || site_id == "mteam";

    let site_name = if !inst.name.trim().is_empty() {
        inst.name.trim().to_owned()
    } else if let Some(ref p) = preset {
        p.name.clone()
    } else {
        inst.id.clone()
    };

    let mut keepalive_mode = preset
        .as_ref()
        .map(|p| p.effective_keepalive_mode().to_owned())
        .unwrap_or_else(|| ptcatalog::KEEPALIVE_MODE_WEB_VISIT.to_owned());
    let mut keepalive_path = preset
        .as_ref()
        .map(|p| p.effective_keepalive_path())
        .unwrap_or_else(|| "/index.php".to_owned());
    let mut inactivity_days = preset
        .as_ref()
        .map(|p| i64::from(p.effective_inactivity_days()))
        .unwrap_or(60);
    let mut checkin_supported = preset.as_ref().is_some_and(|p| p.supports_checkin());
    let mut checkin_risk_note = preset
        .as_ref()
        .and_then(|p| p.checkin.as_ref())
        .map(|c| c.risk_note.trim().to_owned())
        .unwrap_or_default();

    if effective_driver.eq_ignore_ascii_case(ptcatalog::DRIVER_MTEAM_API) || site_id == "mteam" {
        keepalive_mode = ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY.to_owned();
        checkin_supported = false;
        inactivity_days = preset
            .as_ref()
            .map(|p| i64::from(p.effective_inactivity_days()))
            .unwrap_or(40);
        if checkin_risk_note.is_empty() {
            checkin_risk_note =
                "M-Team 使用 API-Key 且严禁脚本保活，仅建议浏览器定期手动登录".to_owned();
        }
    } else if is_api_key_site {
        keepalive_mode = ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY.to_owned();
        checkin_supported = false;
        if checkin_risk_note.is_empty() {
            checkin_risk_note = if effective_driver.eq_ignore_ascii_case(ptcatalog::DRIVER_TORZNAB)
            {
                "Torznab 聚合索引器使用 API-Key，无需脚本保活或自动签到".to_owned()
            } else {
                "该站点使用 API-Key/Token 认证，禁止将凭据作为 Cookie 执行脚本保活，仅支持手动登录提醒"
                    .to_owned()
            };
        }
    }

    let custom_inactivity = pt_extra_i64(inst, "inactivity_days", 0);
    if custom_inactivity > 0 {
        inactivity_days = custom_inactivity.clamp(7, 365);
    }

    let keepalive_interval_days = pt_extra_i64(inst, "keepalive_interval_days", 2).clamp(1, 30);
    let default_remind = if inactivity_days <= 30 {
        (inactivity_days - 7).max(5)
    } else {
        25
    };
    let max_remind = (inactivity_days - 3).max(5);
    let manual_login_remind_days =
        pt_extra_i64(inst, "manual_login_remind_days", default_remind).clamp(5, max_remind);

    let (keepalive_enabled, auto_checkin) =
        if keepalive_mode == ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY {
            keepalive_path.clear();
            if checkin_risk_note.is_empty() {
                checkin_risk_note = "该站点仅支持人工登录提醒，不执行脚本保活或签到".to_owned();
            }
            (false, false)
        } else {
            let ka_en = pt_extra_bool(inst, "keepalive_enabled", true);
            let auto_ck = checkin_supported && pt_extra_bool(inst, "auto_checkin", false);
            if !checkin_supported && checkin_risk_note.is_empty() {
                checkin_risk_note = "该站点不支持标准无验证码签到，仅建议使用网页保活".to_owned();
            }
            (ka_en, auto_ck)
        };

    ResolvedPtKeepalivePolicy {
        site_id,
        site_name,
        keepalive_mode,
        keepalive_path,
        keepalive_enabled,
        keepalive_interval_days,
        auto_checkin,
        checkin_supported,
        checkin_risk_note,
        inactivity_days,
        manual_login_remind_days,
        is_api_key_site,
    }
}

pub(crate) fn pt_instance_is_web_visit_without_cookie(
    inst: &PluginInstanceConfig,
) -> Option<(String, String, i32, bool)> {
    let builtin_presets = ptcatalog::builtin_presets();
    let policy = resolve_pt_keepalive_policy(inst, &builtin_presets);
    if policy.is_api_key_site || policy.keepalive_mode != ptcatalog::KEEPALIVE_MODE_WEB_VISIT {
        return None;
    }
    let has_cookie = pt_instance_has_cookie(inst, &policy);
    if has_cookie {
        return None;
    }
    Some((
        policy.site_id,
        policy.site_name,
        i32::try_from(policy.inactivity_days).unwrap_or(60),
        policy.checkin_supported,
    ))
}

fn days_since_iso(now: chrono::DateTime<Utc>, iso: &str) -> Option<i64> {
    let trimmed = iso.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dt = hexgate_db::parse_compat_timestamp(trimmed)?;
    Some(((now - dt).num_hours() / 24).max(0))
}

fn keepalive_health_sort_priority(health: &str) -> u8 {
    match health {
        "cookie_expired" => 0,
        "challenge" => 1,
        "overdue" => 2,
        "manual_due" => 3,
        "no_cookie" | "warning" => 4,
        "unrecorded" => 5,
        "ok" => 6,
        _ => 7,
    }
}

const PT_RSS_CONFIG_KEY: &str = "pt_rss_autofill_config";

// Authoritative persisted state types & helpers shared with `crate::scheduler` (Wave 22 D4-P1-1 / D4-P1-2).
#[allow(unused_imports)]
pub(crate) use crate::scheduler::{
    PtKeepalivePersistedState, PtKeepaliveSitePersisted, PtRssAutofillPersistedState,
    PtRssPersistedState, PtRssSiteStatus,
    ensure_pt_keepalive_site_entry as ensure_persisted_site_entry,
    load_pt_keepalive_persisted_state, load_pt_rss_persisted_state, mask_pt_rss_url_credentials,
    pt_rss_item_dedupe_key, pt_rss_item_is_seen, save_pt_keepalive_persisted_state,
    save_pt_rss_persisted_state,
};

fn apply_keepalive_result_to_persisted(
    rec: &mut PtKeepaliveSitePersisted,
    policy: &ResolvedPtKeepalivePolicy,
    ka: &hexgate_sources::pt::PtKeepaliveResult,
    now: chrono::DateTime<Utc>,
) {
    let ts = if !ka.checked_at.trim().is_empty() {
        ka.checked_at.clone()
    } else {
        now.to_rfc3339()
    };
    rec.last_keepalive_at = ts;
    rec.last_keepalive_status = ka.status.clone();
    rec.last_keepalive_message = ka.message.clone();
    rec.status = ka.status.clone();
    if ka.status == "ok" {
        rec.next_keepalive_at =
            (now + chrono::Duration::days(policy.keepalive_interval_days.max(1))).to_rfc3339();
        rec.total_keepalives = rec.total_keepalives.saturating_add(1);
        rec.consecutive_failures = 0;
        rec.last_error.clear();
    } else if ka.status == "manual_only" {
        rec.next_keepalive_at.clear();
    } else {
        rec.next_keepalive_at = (now + chrono::Duration::hours(12)).to_rfc3339();
        rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
        rec.last_error = ka.message.clone();
    }
}

fn apply_checkin_result_to_persisted(
    rec: &mut PtKeepaliveSitePersisted,
    ck: &hexgate_sources::pt::PtCheckinResult,
    now: chrono::DateTime<Utc>,
) {
    let ts = if !ck.checked_at.trim().is_empty() {
        ck.checked_at.clone()
    } else {
        now.to_rfc3339()
    };
    rec.last_checkin_at = ts;
    rec.last_checkin_status = ck.status.clone();
    rec.last_checkin_message = ck.message.clone();
    if ck.consecutive_signin > 0 {
        rec.checkin_streak = i64::from(ck.consecutive_signin);
    }
    if ck.points_delta > 0 {
        rec.last_points_delta = i64::from(ck.points_delta);
    }
    let shanghai = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    if matches!(ck.status.as_str(), "ok" | "already_signed") {
        rec.last_checkin_date = now.with_timezone(&shanghai).format("%Y-%m-%d").to_string();
        rec.next_checkin_at = (now + chrono::Duration::days(1)).to_rfc3339();
        rec.total_checkins = rec.total_checkins.saturating_add(1);
        rec.consecutive_failures = 0;
        rec.last_error.clear();
        if matches!(
            rec.last_keepalive_status.as_str(),
            "cookie_expired" | "challenge"
        ) {
            rec.last_keepalive_status = "ok".to_owned();
            rec.last_keepalive_at = now.to_rfc3339();
            rec.last_keepalive_message = "签到成功，登录态有效".to_owned();
            rec.status = "ok".to_owned();
        }
    } else {
        rec.next_checkin_at = (now + chrono::Duration::hours(6)).to_rfc3339();
        rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
        rec.last_error = ck.message.clone();
    }
}

/// Persist a direct `keepalive` plugin instance action result into `pt_keepalive_status`
/// (Go `recordPTDirectActionResult` parity).
pub(crate) async fn record_pt_keepalive_direct_result(
    state: &AppState,
    inst: &PluginInstanceConfig,
    res: &hexgate_sources::PtKeepaliveResult,
) {
    let _run_guard = state.pt_keepalive_lock.lock().await;
    let builtin_presets = ptcatalog::builtin_presets();
    let policy = resolve_pt_keepalive_policy(inst, &builtin_presets);
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let mut persisted = load_pt_keepalive_persisted_state(state).await;
    {
        let rec = ensure_persisted_site_entry(&mut persisted, &inst.id, &policy.site_id, &now_iso);
        apply_keepalive_result_to_persisted(rec, &policy, res, now);
    }
    persisted.last_run_at = now_iso;
    let (summary, _, _) = build_pt_keepalive_status_payload_with_state(state, &mut persisted).await;
    persisted.last_summary = Some(summary);
    save_pt_keepalive_persisted_state(state, &mut persisted).await;
}

/// Persist a direct `checkin` plugin instance action result into `pt_keepalive_status`
/// (Go `recordPTDirectActionResult` parity).
pub(crate) async fn record_pt_checkin_direct_result(
    state: &AppState,
    inst: &PluginInstanceConfig,
    res: &hexgate_sources::PtCheckinResult,
) {
    let _run_guard = state.pt_keepalive_lock.lock().await;
    let builtin_presets = ptcatalog::builtin_presets();
    let policy = resolve_pt_keepalive_policy(inst, &builtin_presets);
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let mut persisted = load_pt_keepalive_persisted_state(state).await;
    {
        let rec = ensure_persisted_site_entry(&mut persisted, &inst.id, &policy.site_id, &now_iso);
        apply_checkin_result_to_persisted(rec, res, now);
    }
    persisted.last_run_at = now_iso;
    let (summary, _, _) = build_pt_keepalive_status_payload_with_state(state, &mut persisted).await;
    persisted.last_summary = Some(summary);
    save_pt_keepalive_persisted_state(state, &mut persisted).await;
}

fn pick_newer_iso<'a>(a: &'a str, b: &'a str) -> &'a str {
    match (
        hexgate_db::parse_compat_timestamp(a),
        hexgate_db::parse_compat_timestamp(b),
    ) {
        (Some(ta), Some(tb)) => {
            if ta >= tb {
                a
            } else {
                b
            }
        }
        (Some(_), None) => a,
        (None, Some(_)) => b,
        (None, None) => {
            if !a.trim().is_empty() {
                a
            } else {
                b
            }
        }
    }
}

async fn build_pt_keepalive_site_view(
    state: &AppState,
    inst: &PluginInstanceConfig,
    policy: &ResolvedPtKeepalivePolicy,
    snap: Option<&hexgate_sources::pt::PtSiteKeepaliveSnapshot>,
    persisted: Option<&PtKeepaliveSitePersisted>,
    now: chrono::DateTime<Utc>,
) -> Value {
    let pref_manual_login_at = state
        .store
        .get_user_preference("pt_manual_login", &inst.id)
        .await
        .ok()
        .flatten()
        .and_then(|r| serde_json::from_str::<Value>(&r.value_json).ok())
        .and_then(|v| {
            v.get("recorded_at")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let pref_cookie_updated_at = state
        .store
        .get_user_preference("pt_cookie_updated", &inst.id)
        .await
        .ok()
        .flatten()
        .and_then(|r| serde_json::from_str::<Value>(&r.value_json).ok())
        .and_then(|v| {
            v.get("updated_at")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();

    let manual_login_at = pick_newer_iso(
        persisted
            .map(|p| p.last_manual_login_at.as_str())
            .unwrap_or(""),
        &pref_manual_login_at,
    )
    .to_owned();
    let cookie_updated_at = pick_newer_iso(
        persisted
            .map(|p| p.last_cookie_updated_at.as_str())
            .unwrap_or(""),
        &pref_cookie_updated_at,
    )
    .to_owned();

    let last_ka = snap.and_then(|s| s.last_keepalive.as_ref());
    let last_ck = snap.and_then(|s| s.last_checkin.as_ref());

    // Merge in-memory snapshot with persisted SQLite record, preferring the fresher timestamp.
    let use_mem_ka = match (last_ka, persisted) {
        (Some(k), Some(p)) if !p.last_keepalive_at.trim().is_empty() => {
            pick_newer_iso(&k.checked_at, &p.last_keepalive_at) == k.checked_at.as_str()
        }
        (Some(_), _) => true,
        (None, _) => false,
    };
    let (last_ka_at, last_ka_status, last_ka_msg) = if use_mem_ka {
        let k = last_ka.unwrap();
        (k.checked_at.clone(), k.status.clone(), k.message.clone())
    } else if let Some(p) = persisted {
        (
            p.last_keepalive_at.clone(),
            p.last_keepalive_status.clone(),
            p.last_keepalive_message.clone(),
        )
    } else {
        (String::new(), String::new(), String::new())
    };
    let next_ka_at = persisted
        .map(|p| p.next_keepalive_at.clone())
        .unwrap_or_default();

    let use_mem_ck = match (last_ck, persisted) {
        (Some(c), Some(p)) if !p.last_checkin_at.trim().is_empty() => {
            pick_newer_iso(&c.checked_at, &p.last_checkin_at) == c.checked_at.as_str()
        }
        (Some(_), _) => true,
        (None, _) => false,
    };
    let (last_ck_at, last_ck_status, last_ck_msg, checkin_streak, last_points_delta) = if use_mem_ck
    {
        let c = last_ck.unwrap();
        (
            c.checked_at.clone(),
            c.status.clone(),
            c.message.clone(),
            i64::from(c.consecutive_signin),
            i64::from(c.points_delta),
        )
    } else if let Some(p) = persisted {
        (
            p.last_checkin_at.clone(),
            p.last_checkin_status.clone(),
            p.last_checkin_message.clone(),
            p.checkin_streak,
            p.last_points_delta,
        )
    } else {
        (String::new(), String::new(), String::new(), 0, 0)
    };
    let last_ck_date = persisted
        .map(|p| p.last_checkin_date.clone())
        .unwrap_or_default();
    let next_ck_at = persisted
        .map(|p| p.next_checkin_at.clone())
        .unwrap_or_default();

    let has_cookie = pt_instance_has_cookie(inst, policy);
    let has_credential =
        has_cookie || !inst.token.trim().is_empty() || !pt_extra_str(inst, "api_key").is_empty();
    let days_since_manual = days_since_iso(now, &manual_login_at);

    let active_ts = if policy.keepalive_mode == ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY {
        hexgate_db::parse_compat_timestamp(&manual_login_at)
    } else {
        let mut candidates = Vec::new();
        if let Some(dt) = hexgate_db::parse_compat_timestamp(&manual_login_at) {
            candidates.push(dt);
        }
        if let Some(dt) = hexgate_db::parse_compat_timestamp(&cookie_updated_at) {
            candidates.push(dt);
        }
        if last_ka_status == "ok"
            && let Some(dt) = hexgate_db::parse_compat_timestamp(&last_ka_at)
        {
            candidates.push(dt);
        }
        if matches!(last_ck_status.as_str(), "ok" | "already_signed")
            && let Some(dt) = hexgate_db::parse_compat_timestamp(&last_ck_at)
        {
            candidates.push(dt);
        }
        candidates.into_iter().max()
    };

    let days_since_active = active_ts.map(|dt| ((now - dt).num_hours() / 24).max(0));
    let days_until_inactivity = days_since_active.map(|d| policy.inactivity_days - d);

    let (health, health_reason) = if !inst.enabled {
        ("disabled", "该 PT 实例已禁用".to_owned())
    } else if last_ka_status == "cookie_expired" || last_ck_status == "cookie_expired" {
        (
            "cookie_expired",
            "Cookie 已失效，需重新在浏览器登录并同步 Cookie".to_owned(),
        )
    } else if last_ka_status == "challenge" || last_ck_status == "challenge" {
        (
            "challenge",
            "触发验证码或 Cloudflare 防护，需手动打开浏览器处理".to_owned(),
        )
    } else if policy.keepalive_mode == ptcatalog::KEEPALIVE_MODE_WEB_VISIT && !has_cookie {
        ("no_cookie", "未配置 Cookie，无法执行网页保活".to_owned())
    } else if policy.keepalive_mode == ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY {
        match days_since_manual {
            None => (
                "unrecorded",
                format!(
                    "尚未记录浏览器手动登录时间（建议每 {} 天登录一次并打卡）",
                    policy.manual_login_remind_days
                ),
            ),
            Some(d) => {
                let overdue_threshold =
                    (policy.inactivity_days - 5).max(policy.manual_login_remind_days);
                if d >= overdue_threshold {
                    (
                        "overdue",
                        format!(
                            "距上次手动登录已 {d} 天，临近 {} 天不活跃删号红线",
                            policy.inactivity_days
                        ),
                    )
                } else if d >= policy.manual_login_remind_days {
                    (
                        "manual_due",
                        format!("距上次手动登录已 {d} 天，建议近期使用浏览器登录一次"),
                    )
                } else {
                    (
                        "ok",
                        format!(
                            "距上次手动登录 {d} 天，距 {} 天红线还剩 {} 天",
                            policy.inactivity_days,
                            policy.inactivity_days - d
                        ),
                    )
                }
            }
        }
    } else if let Some(d) = days_since_active
        && d >= (policy.inactivity_days - 5).max(policy.manual_login_remind_days)
    {
        (
            "overdue",
            format!(
                "已 {d} 天未检测到有效保活或登录，临近 {} 天不活跃红线",
                policy.inactivity_days
            ),
        )
    } else if !policy.keepalive_enabled
        && let Some(d) = days_since_active
        && d >= policy.manual_login_remind_days
    {
        (
            "manual_due",
            format!("已关闭自动保活且 {d} 天未登录，建议手动打开站点"),
        )
    } else if matches!(
        last_ka_status.as_str(),
        "announcement_pending" | "error" | "rate_limited"
    ) {
        (
            "warning",
            if last_ka_msg.is_empty() {
                "最近一次网页保活未成功".to_owned()
            } else {
                last_ka_msg.clone()
            },
        )
    } else if !policy.keepalive_enabled {
        if days_since_active.is_none() {
            (
                "unrecorded",
                "已关闭自动保活，且尚未记录手动登录时间".to_owned(),
            )
        } else {
            ("ok", "已关闭自动保活，按手动登录倒计时追踪".to_owned())
        }
    } else if last_ka_at.is_empty() {
        (
            "ok",
            format!(
                "已开启网页保活（每 {} 天随机访问），等待首次巡检",
                policy.keepalive_interval_days
            ),
        )
    } else {
        ("ok", "网页保活正常".to_owned())
    };

    let instance_name = if inst.name.trim().is_empty() {
        policy.site_name.clone()
    } else {
        inst.name.trim().to_owned()
    };

    let mut obj = json!({
        "instance_id": inst.id,
        "instance_name": instance_name,
        "name": instance_name,
        "site_id": policy.site_id,
        "site_name": policy.site_name,
        "base_url": inst.base_url.trim(),
        "enabled": inst.enabled,
        "has_cookie": has_cookie,
        "has_credential": has_credential,
        "keepalive_mode": policy.keepalive_mode,
        "mode": policy.keepalive_mode,
        "keepalive_path": policy.keepalive_path,
        "keepalive_enabled": policy.keepalive_enabled,
        "keepalive_interval_days": policy.keepalive_interval_days,
        "auto_checkin": policy.auto_checkin,
        "checkin_supported": policy.checkin_supported,
        "checkin_risk_note": policy.checkin_risk_note,
        "inactivity_days": policy.inactivity_days,
        "manual_login_remind_days": policy.manual_login_remind_days,
        "health": health,
        "health_reason": health_reason,
        "last_keepalive_at": last_ka_at,
        "last_keepalive_status": last_ka_status,
        "last_keepalive_message": last_ka_msg,
        "next_keepalive_at": next_ka_at,
        "last_checkin_at": last_ck_at,
        "last_checkin_date": last_ck_date,
        "last_checkin_status": last_ck_status,
        "last_checkin_message": last_ck_msg,
        "checkin_streak": checkin_streak,
        "last_points_delta": last_points_delta,
        "next_checkin_at": next_ck_at,
        "last_manual_login_at": manual_login_at,
        "last_cookie_updated_at": cookie_updated_at,
        "status": persisted.map(|p| p.status.as_str()).unwrap_or(""),
        "last_error": persisted.map(|p| p.last_error.as_str()).unwrap_or(""),
        "consecutive_failures": persisted.map(|p| p.consecutive_failures).unwrap_or(0),
        "total_keepalives": persisted.map(|p| p.total_keepalives).unwrap_or(0),
        "total_checkins": persisted.map(|p| p.total_checkins).unwrap_or(0),
        "last_keepalive": last_ka,
        "last_checkin": last_ck,
    });
    if let Some(m) = obj.as_object_mut() {
        if let Some(d) = days_since_active {
            m.insert("days_since_active".into(), json!(d));
        }
        if let Some(d) = days_until_inactivity {
            m.insert("days_until_inactivity".into(), json!(d));
        }
        if let Some(d) = days_since_manual {
            m.insert("days_since_manual_login".into(), json!(d));
        }
    }
    obj
}

async fn build_pt_keepalive_status_payload_with_state(
    state: &AppState,
    persisted: &mut PtKeepalivePersistedState,
) -> (Value, Vec<Value>, bool) {
    let snapshots = state.pt_keepalive.snapshots();
    let snap_map: HashMap<String, _> = snapshots
        .into_iter()
        .map(|s| (s.instance_id.clone(), s))
        .collect();

    let instances = state.config.read().plugins.instances.clone();
    let builtin_presets = ptcatalog::builtin_presets();
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let mut dirty = false;

    let mut items = Vec::new();
    for inst in instances.iter().filter(|i| {
        matches!(
            i.plugin_type.trim().to_ascii_lowercase().as_str(),
            "pt" | "torznab"
        )
    }) {
        let policy = resolve_pt_keepalive_policy(inst, &builtin_presets);
        if !persisted.sites.contains_key(&inst.id) {
            ensure_persisted_site_entry(persisted, &inst.id, &policy.site_id, &now_iso);
            dirty = true;
        }
        let view = build_pt_keepalive_site_view(
            state,
            inst,
            &policy,
            snap_map.get(&inst.id),
            persisted.sites.get(&inst.id),
            now,
        )
        .await;
        items.push(view);
    }

    items.sort_by(|a, b| {
        let pa =
            keepalive_health_sort_priority(a.get("health").and_then(Value::as_str).unwrap_or(""));
        let pb =
            keepalive_health_sort_priority(b.get("health").and_then(Value::as_str).unwrap_or(""));
        pa.cmp(&pb).then_with(|| {
            let na = a
                .get("instance_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let nb = b
                .get("instance_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            na.cmp(&nb)
        })
    });

    let mut enabled = 0usize;
    let mut ok = 0usize;
    let mut need_attention = 0usize;
    let mut expired_or_challenge = 0usize;
    let mut manual_only = 0usize;
    let mut auto_checkin_enabled = 0usize;

    for it in &items {
        if it.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
            enabled += 1;
        }
        if it.get("keepalive_mode").and_then(Value::as_str)
            == Some(ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY)
        {
            manual_only += 1;
        }
        if it
            .get("auto_checkin")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            auto_checkin_enabled += 1;
        }
        match it.get("health").and_then(Value::as_str).unwrap_or("") {
            "ok" => ok += 1,
            "cookie_expired" | "challenge" => {
                expired_or_challenge += 1;
                need_attention += 1;
            }
            "overdue" | "manual_due" | "no_cookie" | "unrecorded" | "warning" => {
                need_attention += 1;
            }
            _ => {}
        }
    }

    let summary = json!({
        "total": items.len(),
        "enabled": enabled,
        "ok": ok,
        "need_attention": need_attention,
        "expired_or_challenge": expired_or_challenge,
        "manual_only": manual_only,
        "auto_checkin_enabled": auto_checkin_enabled,
        "last_run_at": persisted.last_run_at,
        "updated_at": persisted.updated_at,
    });
    (summary, items, dirty)
}

async fn merge_and_save_pt_keepalive_missing_sites_locked(
    state: &AppState,
    candidate_sites: &BTreeMap<String, PtKeepaliveSitePersisted>,
) -> (PtKeepalivePersistedState, Value, Vec<Value>) {
    let _run_guard = state.pt_keepalive_lock.lock().await;
    let mut latest = load_pt_keepalive_persisted_state(state).await;
    let mut merged_any = false;
    for (inst_id, entry) in candidate_sites {
        if !latest.sites.contains_key(inst_id) {
            latest.sites.insert(inst_id.clone(), entry.clone());
            merged_any = true;
        }
    }
    let (summary, items, still_dirty) =
        build_pt_keepalive_status_payload_with_state(state, &mut latest).await;
    if merged_any || still_dirty {
        latest.last_summary = Some(summary.clone());
        save_pt_keepalive_persisted_state(state, &mut latest).await;
    }
    (latest, summary, items)
}

async fn pt_keepalive_status(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let mut persisted = load_pt_keepalive_persisted_state(&state).await;
    let (mut summary, mut items, dirty) =
        build_pt_keepalive_status_payload_with_state(&state, &mut persisted).await;
    if dirty {
        let (latest, rebuilt_summary, rebuilt_items) =
            merge_and_save_pt_keepalive_missing_sites_locked(&state, &persisted.sites).await;
        persisted = latest;
        summary = rebuilt_summary;
        items = rebuilt_items;
    }
    api_ok(json!({
        "summary": summary,
        "items": items,
        "enabled": true,
        "sites": items,
        "last_run_at": persisted.last_run_at,
        "updated_at": persisted.updated_at,
        "data": {
            "summary": summary,
            "items": items,
            "enabled": true,
            "sites": items,
            "last_run_at": persisted.last_run_at,
            "updated_at": persisted.updated_at,
        },
    }))
}

#[derive(Deserialize, Default)]
struct PtKeepaliveRunReq {
    #[serde(default)]
    instance_id: String,
    #[serde(default)]
    site_id: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    include_checkin: bool,
}

async fn pt_keepalive_run(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<PtKeepaliveRunReq>>,
) -> Response {
    let _run_guard = state.pt_keepalive_lock.lock().await;
    let req = body.map(|b| b.0).unwrap_or_default();
    let instances = state.config.read().plugins.instances.clone();
    let builtin_presets = ptcatalog::builtin_presets();
    let mut persisted = load_pt_keepalive_persisted_state(&state).await;
    let mut results = Vec::new();
    let mut checkin_results = Vec::new();
    let now = Utc::now();
    let now_iso = now.to_rfc3339();

    for inst in instances.iter().filter(|i| i.enabled) {
        if !matches!(
            inst.plugin_type.trim().to_ascii_lowercase().as_str(),
            "pt" | "torznab"
        ) {
            continue;
        }
        if !req.instance_id.trim().is_empty() && inst.id != req.instance_id.trim() {
            continue;
        }
        if !req.site_id.trim().is_empty() {
            let sid = pt_extra_str(inst, "site_id");
            if !sid.eq_ignore_ascii_case(req.site_id.trim())
                && !inst.id.eq_ignore_ascii_case(req.site_id.trim())
            {
                continue;
            }
        }
        let policy = resolve_pt_keepalive_policy(inst, &builtin_presets);
        let has_cookie = pt_instance_has_cookie(inst, &policy);
        if policy.is_api_key_site
            || policy.keepalive_mode != ptcatalog::KEEPALIVE_MODE_WEB_VISIT
            || !policy.keepalive_enabled
            || !has_cookie
        {
            continue;
        }
        let Some(src) = build_pt_source_from_instance(&state, inst) else {
            continue;
        };
        let ka = state.pt_keepalive.run_keepalive(&src).await;
        let run_now = Utc::now();
        let ka_blocks_checkin = !ka.ok
            || matches!(
                ka.status.as_str(),
                "cookie_expired" | "challenge" | "no_cookie"
            );
        {
            let rec =
                ensure_persisted_site_entry(&mut persisted, &inst.id, &policy.site_id, &now_iso);
            apply_keepalive_result_to_persisted(rec, &policy, &ka, run_now);
        }
        results.push(json!({
            "instance_id": inst.id,
            "result": ka,
        }));
        // Strictly respect per-site `auto_checkin`: never force checkin when disabled!
        if req.include_checkin
            && policy.auto_checkin
            && policy.checkin_supported
            && !ka_blocks_checkin
        {
            let ck = state.pt_keepalive.run_checkin(&src).await;
            let ck_now = Utc::now();
            {
                let rec = ensure_persisted_site_entry(
                    &mut persisted,
                    &inst.id,
                    &policy.site_id,
                    &now_iso,
                );
                apply_checkin_result_to_persisted(rec, &ck, ck_now);
            }
            checkin_results.push(json!({
                "instance_id": inst.id,
                "result": ck,
            }));
        }
    }

    persisted.last_run_at = Utc::now().to_rfc3339();
    let (summary, items, _) =
        build_pt_keepalive_status_payload_with_state(&state, &mut persisted).await;
    persisted.last_summary = Some(summary.clone());
    save_pt_keepalive_persisted_state(&state, &mut persisted).await;

    let snapshots = state.pt_keepalive.snapshots();
    let ok_cnt = summary.get("ok").and_then(Value::as_u64).unwrap_or(0);
    let attn_cnt = summary
        .get("need_attention")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let msg = format!(
        "已完成 PT 站点巡检，本次执行 {} 个网页保活站点（正常 {} · 需关注 {}）",
        results.len(),
        ok_cnt,
        attn_cnt
    );
    state.emit_topic_event(
        "subscriptions",
        json!({ "action": "pt_keepalive_run", "count": results.len() }),
    );
    api_ok(json!({
        "ok": true,
        "executed": results.len(),
        "count": results.len(),
        "message": msg,
        "summary": summary,
        "items": items,
        "results": results,
        "checkin_results": checkin_results,
        "snapshots": snapshots,
        "data": {
            "ok": true,
            "executed": results.len(),
            "count": results.len(),
            "message": msg,
            "summary": summary,
            "items": items,
            "results": results,
            "checkin_results": checkin_results,
            "snapshots": snapshots,
        }
    }))
}

async fn pt_keepalive_run_single(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
    body: Option<Json<PtKeepaliveRunReq>>,
) -> Response {
    let _run_guard = state.pt_keepalive_lock.lock().await;
    let req = body.map(|b| b.0).unwrap_or_default();
    let mode = req.mode.trim().to_ascii_lowercase();
    if !mode.is_empty() && !matches!(mode.as_str(), "keepalive" | "checkin" | "auto") {
        return api_err(
            StatusCode::BAD_REQUEST,
            "mode 仅支持 keepalive / checkin / auto",
        );
    }

    let inst = state
        .config
        .read()
        .plugins
        .instances
        .iter()
        .find(|i| i.id == instance_id)
        .cloned();
    let Some(inst) = inst else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("PT instance not found: {instance_id}"),
        );
    };
    let builtin_presets = ptcatalog::builtin_presets();
    let policy = resolve_pt_keepalive_policy(&inst, &builtin_presets);
    let Some(src) = build_pt_source_from_instance(&state, &inst) else {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("instance {instance_id} is not a valid PT source"),
        );
    };

    let eff_mode = if mode.is_empty() {
        if req.include_checkin {
            "auto"
        } else {
            "keepalive"
        }
    } else {
        mode.as_str()
    };

    let mut persisted = load_pt_keepalive_persisted_state(&state).await;
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    ensure_persisted_site_entry(&mut persisted, &inst.id, &policy.site_id, &now_iso);

    if matches!(eff_mode, "keepalive" | "auto")
        && (policy.is_api_key_site
            || policy.keepalive_mode == ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY)
    {
        let snap = state
            .pt_keepalive
            .snapshots()
            .into_iter()
            .find(|s| s.instance_id == inst.id);
        let item = build_pt_keepalive_site_view(
            &state,
            &inst,
            &policy,
            snap.as_ref(),
            persisted.sites.get(&inst.id),
            now,
        )
        .await;
        save_pt_keepalive_persisted_state(&state, &mut persisted).await;
        let msg = format!(
            "站点 {} 为仅人工登录模式，已跳过自动脚本保活；请在浏览器手动登录后点击「已登录打卡」",
            policy.site_name
        );
        return api_ok(json!({
            "ok": true,
            "instance_id": instance_id,
            "data": {
                "ok": true,
                "message": msg,
                "keepalive_status": "manual_only",
                "item": item,
            }
        }));
    }

    if eff_mode == "checkin" && !policy.checkin_supported {
        let snap = state
            .pt_keepalive
            .snapshots()
            .into_iter()
            .find(|s| s.instance_id == inst.id);
        let item = build_pt_keepalive_site_view(
            &state,
            &inst,
            &policy,
            snap.as_ref(),
            persisted.sites.get(&inst.id),
            now,
        )
        .await;
        save_pt_keepalive_persisted_state(&state, &mut persisted).await;
        let msg = format!(
            "站点 {} 不支持自动签到：{}",
            policy.site_name, policy.checkin_risk_note
        );
        return api_ok(json!({
            "ok": false,
            "instance_id": instance_id,
            "data": {
                "ok": false,
                "message": msg,
                "checkin_status": "unsupported",
                "checkin_message": policy.checkin_risk_note,
                "item": item,
            }
        }));
    }

    let has_cookie = pt_instance_has_cookie(&inst, &policy);
    let web_visit_no_cookie = !policy.is_api_key_site
        && policy.keepalive_mode == ptcatalog::KEEPALIVE_MODE_WEB_VISIT
        && !has_cookie;

    let do_keepalive = !policy.is_api_key_site
        && (eff_mode == "keepalive"
            || (eff_mode == "auto"
                && policy.keepalive_mode == ptcatalog::KEEPALIVE_MODE_WEB_VISIT
                && policy.keepalive_enabled));
    // In `auto` / default trigger mode, strictly respect per-site `auto_checkin`!
    // Explicit `mode == "checkin"` only runs if the site supports checkin and is not manual_only.
    let mut do_checkin = if policy.is_api_key_site {
        false
    } else {
        match eff_mode {
            "checkin" => {
                policy.checkin_supported
                    && policy.keepalive_mode != ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY
            }
            "auto" => policy.auto_checkin && policy.checkin_supported,
            _ => false,
        }
    };

    let mut messages = Vec::new();
    let mut overall_ok = true;

    let ka = if do_keepalive {
        let res = if web_visit_no_cookie {
            hexgate_sources::PtKeepaliveResult {
                ok: false,
                status: "no_cookie".into(),
                mode: policy.keepalive_mode.clone(),
                site_id: policy.site_id.clone(),
                skipped: false,
                inactivity_days: i32::try_from(policy.inactivity_days).unwrap_or(60),
                checkin_supported: policy.checkin_supported,
                http_status: 0,
                announcement_confirmed: false,
                checked_at: Utc::now().to_rfc3339(),
                message: format!("站点 {} 未配置 Cookie，无法执行网页保活", policy.site_name),
            }
        } else {
            state.pt_keepalive.run_keepalive(&src).await
        };
        let run_now = Utc::now();
        if let Some(rec) = persisted.sites.get_mut(&inst.id) {
            apply_keepalive_result_to_persisted(rec, &policy, &res, run_now);
        }
        if !res.ok {
            overall_ok = false;
        }
        if !res.message.trim().is_empty() {
            messages.push(res.message.clone());
        }
        if !res.ok
            || matches!(
                res.status.as_str(),
                "cookie_expired" | "challenge" | "no_cookie"
            )
        {
            do_checkin = false;
        }
        Some(res)
    } else {
        None
    };

    let ck = if do_checkin {
        let res = if web_visit_no_cookie {
            hexgate_sources::PtCheckinResult {
                ok: false,
                status: "no_cookie".into(),
                site_id: policy.site_id.clone(),
                already_signed: false,
                points_delta: 0,
                consecutive_signin: 0,
                http_status: 0,
                checked_at: Utc::now().to_rfc3339(),
                message: format!("站点 {} 未配置 Cookie，无法执行签到", policy.site_name),
            }
        } else {
            state.pt_keepalive.run_checkin(&src).await
        };
        let ck_now = Utc::now();
        if let Some(rec) = persisted.sites.get_mut(&inst.id) {
            apply_checkin_result_to_persisted(rec, &res, ck_now);
        }
        if !res.ok {
            overall_ok = false;
        }
        if !res.message.trim().is_empty() {
            messages.push(res.message.clone());
        }
        Some(res)
    } else {
        None
    };

    let finish_now = Utc::now();
    persisted.last_run_at = finish_now.to_rfc3339();
    let (summary, _, _) =
        build_pt_keepalive_status_payload_with_state(&state, &mut persisted).await;
    persisted.last_summary = Some(summary);
    save_pt_keepalive_persisted_state(&state, &mut persisted).await;

    let snap = state
        .pt_keepalive
        .snapshots()
        .into_iter()
        .find(|s| s.instance_id == inst.id);
    let item = build_pt_keepalive_site_view(
        &state,
        &inst,
        &policy,
        snap.as_ref(),
        persisted.sites.get(&inst.id),
        finish_now,
    )
    .await;
    let msg = if !messages.is_empty() {
        messages.join("；")
    } else {
        item.get("health_reason")
            .and_then(Value::as_str)
            .unwrap_or("已完成巡检")
            .to_owned()
    };

    api_ok(json!({
        "ok": overall_ok,
        "instance_id": instance_id,
        "result": ka,
        "checkin": ck,
        "data": {
            "ok": overall_ok,
            "message": msg,
            "instance_id": instance_id,
            "keepalive_ran": ka.is_some(),
            "keepalive_status": ka.as_ref().map(|k| k.status.as_str()).unwrap_or(""),
            "keepalive_message": ka.as_ref().map(|k| k.message.as_str()).unwrap_or(""),
            "checkin_ran": ck.is_some(),
            "checkin_status": ck.as_ref().map(|c| c.status.as_str()).unwrap_or(""),
            "checkin_message": ck.as_ref().map(|c| c.message.as_str()).unwrap_or(""),
            "keepalive": ka,
            "checkin": ck,
            "item": item,
        },
    }))
}

async fn pt_keepalive_manual_login(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
) -> Response {
    let _run_guard = state.pt_keepalive_lock.lock().await;
    let now = Utc::now();
    let now_iso = now.to_rfc3339();
    let record = json!({ "instance_id": instance_id, "recorded_at": now_iso });
    if let Err(e) = state
        .store
        .put_user_preference("pt_manual_login", &instance_id, &record.to_string())
        .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let inst = state
        .config
        .read()
        .plugins
        .instances
        .iter()
        .find(|i| i.id == instance_id)
        .cloned();
    let mut persisted = load_pt_keepalive_persisted_state(&state).await;

    let (item, msg) = if let Some(inst) = inst {
        let builtin_presets = ptcatalog::builtin_presets();
        let policy = resolve_pt_keepalive_policy(&inst, &builtin_presets);
        {
            let rec =
                ensure_persisted_site_entry(&mut persisted, &inst.id, &policy.site_id, &now_iso);
            rec.last_manual_login_at = now_iso.clone();
        }
        save_pt_keepalive_persisted_state(&state, &mut persisted).await;
        let snap = state
            .pt_keepalive
            .snapshots()
            .into_iter()
            .find(|s| s.instance_id == inst.id);
        let view = build_pt_keepalive_site_view(
            &state,
            &inst,
            &policy,
            snap.as_ref(),
            persisted.sites.get(&inst.id),
            now,
        )
        .await;
        let msg = format!(
            "已记录站点「{}」手动登录时间，不活跃倒计时已重置（{} 天红线）",
            policy.site_name, policy.inactivity_days
        );
        (Some(view), msg)
    } else {
        {
            let rec = ensure_persisted_site_entry(&mut persisted, &instance_id, "", &now_iso);
            rec.last_manual_login_at = now_iso.clone();
        }
        save_pt_keepalive_persisted_state(&state, &mut persisted).await;
        (None, "已记录手动登录时间".to_owned())
    };
    api_ok(json!({
        "ok": true,
        "data": {
            "ok": true,
            "instance_id": instance_id,
            "recorded_at": now_iso,
            "message": msg,
            "item": item,
        }
    }))
}

// =============================================================================
// PT RSS Autofill & Feed Polling Endpoints (Audit 9.10)
// =============================================================================

fn default_true_bool() -> bool {
    true
}
fn default_rss_poll_interval() -> u64 {
    15
}
fn default_rss_max_items_per_site() -> usize {
    50
}
fn default_rss_max_cached_items() -> usize {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PtRssAutofillConfig {
    #[serde(default = "default_true_bool")]
    pub(crate) enabled: bool,
    #[serde(default = "default_true_bool")]
    pub(crate) auto_discover: bool,
    #[serde(default = "default_rss_poll_interval")]
    pub(crate) poll_interval_minutes: u64,
    #[serde(default = "default_rss_max_items_per_site")]
    pub(crate) max_items_per_site: usize,
    #[serde(default = "default_rss_max_cached_items")]
    pub(crate) max_cached_items: usize,
    #[serde(default = "default_true_bool")]
    pub(crate) redact_passkey: bool,
}

impl Default for PtRssAutofillConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_discover: true,
            poll_interval_minutes: default_rss_poll_interval(),
            max_items_per_site: default_rss_max_items_per_site(),
            max_cached_items: default_rss_max_cached_items(),
            redact_passkey: true,
        }
    }
}

pub(crate) async fn load_pt_rss_config(state: &AppState) -> PtRssAutofillConfig {
    let mut cfg = match state.store.get_internal_state_json(PT_RSS_CONFIG_KEY).await {
        Ok(Some(raw)) if !raw.trim().is_empty() => {
            serde_json::from_str::<PtRssAutofillConfig>(&raw).unwrap_or_default()
        }
        _ => PtRssAutofillConfig {
            poll_interval_minutes: state
                .config
                .read()
                .subscription
                .effective_feed_poll_interval_minutes(),
            ..Default::default()
        },
    };
    cfg.poll_interval_minutes = cfg.poll_interval_minutes.clamp(5, 1440);
    cfg.max_items_per_site = cfg.max_items_per_site.clamp(1, 200);
    cfg.max_cached_items = cfg.max_cached_items.clamp(10, 1000);
    *state.pt_rss_config_cache.write() = Some(cfg.clone());
    cfg
}

fn effective_rss_url_for_instance(inst: &PluginInstanceConfig) -> (String, String) {
    let custom = pt_extra_str(inst, "rss_url");
    if !custom.is_empty() {
        return (custom, "custom_rss".to_owned());
    }
    let auto_url = pt_extra_str(inst, "auto_rss_url");
    if !auto_url.is_empty() {
        return (auto_url, "auto_rss".to_owned());
    }
    (String::new(), "web".to_owned())
}

pub(crate) fn effective_proxy_for_pt_rss(
    inst: &PluginInstanceConfig,
    target_url: &str,
    global_proxy: &str,
) -> Option<String> {
    let p = pt_extra_str(inst, "proxy_url");
    if !p.is_empty() {
        return Some(p);
    }
    let p2 = pt_extra_str(inst, "proxy");
    if !p2.is_empty() {
        return Some(p2);
    }
    if inst.wants_system_proxy() {
        let gp = global_proxy.trim();
        return (!gp.is_empty()).then(|| gp.to_owned());
    }
    let effective_target = if !target_url.trim().is_empty() {
        target_url.trim()
    } else {
        inst.base_url.trim()
    };
    if crate::state::is_private_or_local_base_url(effective_target) {
        return Some("direct".to_owned());
    }
    None
}

pub(crate) fn pt_rss_cookie_for_instance(inst: &PluginInstanceConfig) -> Option<String> {
    let extra_cookie = pt_extra_str(inst, "cookie");
    if !extra_cookie.is_empty() {
        return Some(extra_cookie);
    }
    let auth_type = pt_extra_str(inst, "auth_type").to_ascii_lowercase();
    if matches!(
        auth_type.as_str(),
        "api_key" | "apikey" | "token" | "bearer"
    ) {
        return None;
    }
    let explicit_driver = pt_extra_str(inst, "driver").to_ascii_lowercase();
    let site_id = pt_extra_str(inst, "site_id");
    let preset_info = if !site_id.is_empty() {
        hexgate_sources::ptcatalog::find_builtin_by_id(&site_id)
    } else {
        None
    };
    let preset_driver = preset_info
        .as_ref()
        .map(|p| p.driver.to_ascii_lowercase())
        .unwrap_or_default();
    let effective_driver = if !explicit_driver.is_empty() {
        explicit_driver
    } else {
        preset_driver
    };
    let preset_forbids_cookie = preset_info.as_ref().is_some_and(|p| !p.supports_cookie());
    let is_token_api_driver = preset_forbids_cookie
        || matches!(
            effective_driver.as_str(),
            "mteam_api" | "torznab" | "unit3d_api" | "gazelle_api"
        )
        || inst.plugin_type.eq_ignore_ascii_case("torznab");
    if !is_token_api_driver {
        let tok = inst.token.trim();
        if !tok.is_empty() && tok.contains('=') {
            return Some(tok.to_owned());
        }
    }
    None
}

pub(crate) fn build_pt_rss_http_client(
    state: &AppState,
    inst: &PluginInstanceConfig,
    target_url: &str,
) -> reqwest::Client {
    let global_proxy = state.config.read().system.proxy.clone();
    let effective_proxy = effective_proxy_for_pt_rss(inst, target_url, &global_proxy);
    let ua = pt_extra_str(inst, "user_agent");
    let effective_ua = if !ua.is_empty() {
        ua
    } else {
        hexgate_sources::pt::DEFAULT_PT_RSS_USER_AGENT.to_owned()
    };
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(effective_ua);
    if inst.insecure_tls {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder = hexgate_drivers::apply_optional_proxy(builder, effective_proxy.as_deref());
    builder.build().unwrap_or_default()
}

fn build_pt_rss_sites_snapshot(
    cfg: &hexgate_core::HexgateConfig,
    persisted: &PtRssAutofillPersistedState,
) -> Vec<PtRssSiteStatus> {
    let builtin_presets = ptcatalog::builtin_presets();
    let mut sites = Vec::new();
    for inst in cfg.plugins.instances.iter().filter(|i| {
        matches!(
            i.plugin_type.trim().to_ascii_lowercase().as_str(),
            "pt" | "torznab"
        )
    }) {
        let policy = resolve_pt_keepalive_policy(inst, &builtin_presets);
        let (eff_url, channel) = effective_rss_url_for_instance(inst);
        let driver = {
            let d = pt_extra_str(inst, "driver");
            if !d.is_empty() {
                d
            } else if inst.plugin_type.eq_ignore_ascii_case("torznab") {
                "torznab".to_owned()
            } else {
                "nexusphp".to_owned()
            }
        };
        let has_passkey = !pt_extra_str(inst, "passkey").is_empty();
        let supported =
            driver.eq_ignore_ascii_case(ptcatalog::DRIVER_NEXUSPHP) || !eff_url.is_empty();
        let prev = persisted.sites.get(&inst.id);
        let instance_name = if inst.name.trim().is_empty() {
            policy.site_name.clone()
        } else {
            inst.name.trim().to_owned()
        };
        let auto_rss_url = mask_pt_rss_url_credentials(&pt_extra_str(inst, "auto_rss_url"));
        let prev_item_count = prev
            .map(|p| p.last_item_count.max(p.last_items_count))
            .unwrap_or(0);
        sites.push(PtRssSiteStatus {
            instance_id: inst.id.clone(),
            instance_name,
            site_id: policy.site_id,
            driver,
            enabled: inst.enabled,
            supported: prev.map(|p| p.supported).unwrap_or(supported),
            discovered: prev.map(|p| p.discovered).unwrap_or(has_passkey),
            has_passkey,
            feed_channel: channel,
            effective_rss_url_masked: mask_pt_rss_url_credentials(&eff_url),
            auto_rss_url: prev
                .map(|p| p.auto_rss_url.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or(auto_rss_url),
            last_discover_at: prev.map(|p| p.last_discover_at.clone()).unwrap_or_default(),
            last_fetch_at: prev.map(|p| p.last_fetch_at.clone()).unwrap_or_default(),
            last_poll_at: prev
                .map(|p| {
                    if !p.last_poll_at.is_empty() {
                        p.last_poll_at.clone()
                    } else {
                        p.last_fetch_at.clone()
                    }
                })
                .unwrap_or_default(),
            last_item_count: prev_item_count,
            last_items_count: prev_item_count,
            last_new_count: prev.map(|p| p.last_new_count).unwrap_or(0),
            last_status: prev
                .map(|p| p.last_status.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if !inst.enabled {
                        "disabled".into()
                    } else if !eff_url.is_empty() {
                        "ready".into()
                    } else {
                        "needs_discover".into()
                    }
                }),
            last_error: prev.map(|p| p.last_error.clone()).unwrap_or_default(),
            last_etag: prev.map(|p| p.last_etag.clone()).unwrap_or_default(),
            last_modified: prev.map(|p| p.last_modified.clone()).unwrap_or_default(),
            seen_keys: prev.map(|p| p.seen_keys.clone()).unwrap_or_default(),
        });
    }
    sites
}

#[derive(Deserialize, Default)]
struct PtRssStatusQuery {
    #[serde(default)]
    site_id: String,
    #[serde(default)]
    limit: Option<usize>,
}

async fn pt_rss_status(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<PtRssStatusQuery>,
) -> Response {
    let rss_cfg = load_pt_rss_config(&state).await;
    let persisted = load_pt_rss_persisted_state(&state).await;
    let cfg = state.config.read().clone();
    let sites = build_pt_rss_sites_snapshot(&cfg, &persisted);
    let configured_rss_sites = sites
        .iter()
        .filter(|s| !s.effective_rss_url_masked.is_empty())
        .count();
    let enabled_sites = sites.iter().filter(|s| s.enabled).count();
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let site_filter = q.site_id.trim();
    let items: Vec<PtRssFeedItem> = persisted
        .items
        .iter()
        .filter(|it| site_filter.is_empty() || it.site_id.eq_ignore_ascii_case(site_filter))
        .take(limit)
        .cloned()
        .collect();
    let summary = json!({
        "total_sites": sites.len(),
        "enabled_sites": enabled_sites,
        "configured_rss_sites": configured_rss_sites,
        "cached_items": persisted.items.len(),
        "returned_items": items.len(),
        "seen_keys_count": persisted.seen_keys.len(),
        "last_run_at": persisted.last_run_at,
        "last_discover_at": persisted.last_discover_at,
        "updated_at": persisted.updated_at,
    });
    api_ok(json!({
        "summary": summary,
        "sites": sites,
        "items": items,
        "config": rss_cfg,
        "data": {
            "summary": summary,
            "sites": sites,
            "items": items,
            "config": rss_cfg,
        }
    }))
}

#[derive(Deserialize, Default)]
struct PtRssDiscoverReq {
    #[serde(default)]
    instance_id: String,
    #[serde(default)]
    instance_ids: Vec<String>,
    #[serde(default)]
    force: bool,
}

async fn pt_rss_discover(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<PtRssDiscoverReq>>,
) -> Response {
    let _guard = state.pt_rss_lock.lock().await;
    let req = body.map(|b| b.0).unwrap_or_default();
    let mut filter_ids: HashSet<String> = req
        .instance_ids
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.instance_id.trim().is_empty() {
        filter_ids.insert(req.instance_id.trim().to_ascii_lowercase());
    }

    let instances = state.config.read().plugins.instances.clone();
    let mut persisted = load_pt_rss_persisted_state(&state).await;
    let now_iso = Utc::now().to_rfc3339();
    let mut discovered_updates: HashMap<String, hexgate_sources::pt::PtRssDiscoverResult> =
        HashMap::new();
    let mut results = Vec::new();

    for inst in instances.iter().filter(|i| {
        i.enabled
            && matches!(
                i.plugin_type.trim().to_ascii_lowercase().as_str(),
                "pt" | "torznab"
            )
    }) {
        if !filter_ids.is_empty() && !filter_ids.contains(&inst.id.trim().to_ascii_lowercase()) {
            continue;
        }
        let Some(src) = build_pt_source_from_instance(&state, inst) else {
            continue;
        };
        let disc = src.discover_rss(req.force).await;
        let site_id = {
            let s = pt_extra_str(inst, "site_id");
            if !s.is_empty() { s } else { inst.id.clone() }
        };
        let entry = persisted
            .sites
            .entry(inst.id.clone())
            .or_insert_with(|| PtRssSiteStatus {
                instance_id: inst.id.clone(),
                instance_name: if inst.name.trim().is_empty() {
                    inst.id.clone()
                } else {
                    inst.name.trim().to_owned()
                },
                site_id: site_id.clone(),
                driver: pt_extra_str(inst, "driver"),
                enabled: inst.enabled,
                ..Default::default()
            });
        entry.supported = disc.supported;
        entry.discovered = disc.discovered;
        entry.has_passkey =
            !disc.passkey.trim().is_empty() || !pt_extra_str(inst, "passkey").is_empty();
        entry.feed_channel = disc.feed_channel.clone();
        entry.effective_rss_url_masked = mask_pt_rss_url_credentials(&disc.effective_rss_url);
        entry.last_discover_at = now_iso.clone();
        entry.last_status = if disc.discovered {
            "discovered".into()
        } else if disc.supported {
            "not_found".into()
        } else {
            "unsupported".into()
        };
        entry.last_error = if disc.discovered || !disc.supported {
            String::new()
        } else {
            disc.message.clone()
        };

        results.push(json!({
            "instance_id": inst.id,
            "site_id": site_id,
            "supported": disc.supported,
            "discovered": disc.discovered,
            "has_passkey": !disc.passkey.trim().is_empty(),
            "feed_channel": disc.feed_channel,
            "effective_rss_url": mask_pt_rss_url_credentials(&disc.effective_rss_url),
            "message": disc.message,
        }));

        if disc.supported
            && (!disc.passkey.trim().is_empty() || !disc.auto_rss_url.trim().is_empty())
        {
            discovered_updates.insert(inst.id.clone(), disc);
        }
    }

    let mut updated_instances = Vec::new();
    if !discovered_updates.is_empty() {
        let mut next = state.config.read().clone();
        let mut changed_any = false;
        for inst in &mut next.plugins.instances {
            let Some(disc) = discovered_updates.get(&inst.id) else {
                continue;
            };
            let mut changed = false;
            let cur_pk = pt_extra_str(inst, "passkey");
            if !disc.passkey.trim().is_empty()
                && (cur_pk.is_empty() || req.force)
                && cur_pk != disc.passkey.trim()
            {
                inst.extra.insert(
                    "passkey".into(),
                    serde_yaml_ng::Value::String(disc.passkey.trim().to_owned()),
                );
                changed = true;
            }
            let cur_auto = pt_extra_str(inst, "auto_rss_url");
            if !disc.auto_rss_url.trim().is_empty() && cur_auto != disc.auto_rss_url.trim() {
                inst.extra.insert(
                    "auto_rss_url".into(),
                    serde_yaml_ng::Value::String(disc.auto_rss_url.trim().to_owned()),
                );
                changed = true;
            }
            if changed {
                changed_any = true;
                updated_instances.push(inst.id.clone());
            }
        }
        if changed_any {
            let _ = state.persist_config(None, next);
        }
    }

    persisted.last_discover_at = now_iso.clone();
    save_pt_rss_persisted_state(&state, &mut persisted).await;

    let cfg = state.config.read().clone();
    let sites = build_pt_rss_sites_snapshot(&cfg, &persisted);
    let summary = json!({
        "total_sites": sites.len(),
        "probed_sites": results.len(),
        "discovered_count": discovered_updates.len(),
        "updated_count": updated_instances.len(),
        "last_discover_at": persisted.last_discover_at,
    });
    api_ok(json!({
        "ok": true,
        "summary": summary,
        "sites": sites,
        "items": persisted.items,
        "discovered_count": discovered_updates.len(),
        "updated_instances": updated_instances,
        "results": results,
        "data": {
            "summary": summary,
            "sites": sites,
            "results": results,
            "updated_instances": updated_instances,
        }
    }))
}

#[derive(Deserialize, Default)]
struct PtRssRunReq {
    #[serde(default)]
    instance_id: String,
    #[serde(default)]
    instance_ids: Vec<String>,
    #[serde(default)]
    discover_missing: Option<bool>,
    #[serde(default)]
    force_discover: bool,
    #[serde(default)]
    limit: Option<usize>,
}

async fn pt_rss_run(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<PtRssRunReq>>,
) -> Response {
    let _guard = state.pt_rss_lock.lock().await;
    let req = body.map(|b| b.0).unwrap_or_default();
    let rss_cfg = load_pt_rss_config(&state).await;
    let discover_missing = req.discover_missing.unwrap_or(rss_cfg.auto_discover);
    let max_per_site = req
        .limit
        .unwrap_or(rss_cfg.max_items_per_site)
        .clamp(1, 200);

    let mut filter_ids: HashSet<String> = req
        .instance_ids
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if !req.instance_id.trim().is_empty() {
        filter_ids.insert(req.instance_id.trim().to_ascii_lowercase());
    }

    let instances = state.config.read().plugins.instances.clone();
    let mut persisted = load_pt_rss_persisted_state(&state).await;
    let mut seen_set: HashSet<String> = persisted.seen_keys.iter().cloned().collect();
    for s in persisted.sites.values() {
        for k in &s.seen_keys {
            seen_set.insert(k.clone());
        }
    }
    let now_iso = Utc::now().to_rfc3339();

    let mut discovered_updates: HashMap<String, hexgate_sources::pt::PtRssDiscoverResult> =
        HashMap::new();
    let mut newly_added_items: Vec<PtRssFeedItem> = Vec::new();
    let mut fetched_sites = 0usize;
    let mut failed_sites = 0usize;
    let mut total_fetched = 0usize;
    let mut duplicates_skipped = 0usize;

    for inst in instances.iter().filter(|i| {
        i.enabled
            && matches!(
                i.plugin_type.trim().to_ascii_lowercase().as_str(),
                "pt" | "torznab"
            )
    }) {
        if !filter_ids.is_empty() && !filter_ids.contains(&inst.id.trim().to_ascii_lowercase()) {
            continue;
        }
        let site_id = {
            let s = pt_extra_str(inst, "site_id");
            if !s.is_empty() { s } else { inst.id.clone() }
        };
        let site_name = if inst.name.trim().is_empty() {
            site_id.clone()
        } else {
            inst.name.trim().to_owned()
        };

        let (mut rss_url, mut channel) = effective_rss_url_for_instance(inst);
        if (rss_url.is_empty() || req.force_discover)
            && discover_missing
            && let Some(src) = build_pt_source_from_instance(&state, inst)
        {
            let disc = src.discover_rss(req.force_discover).await;
            if disc.supported
                && (!disc.passkey.trim().is_empty() || !disc.auto_rss_url.trim().is_empty())
            {
                if rss_url.is_empty() && !disc.effective_rss_url.trim().is_empty() {
                    rss_url = disc.effective_rss_url.clone();
                    channel = disc.feed_channel.clone();
                }
                discovered_updates.insert(inst.id.clone(), disc);
            }
        }

        let entry = persisted
            .sites
            .entry(inst.id.clone())
            .or_insert_with(|| PtRssSiteStatus {
                instance_id: inst.id.clone(),
                instance_name: site_name.clone(),
                site_id: site_id.clone(),
                driver: pt_extra_str(inst, "driver"),
                enabled: inst.enabled,
                ..Default::default()
            });
        entry.instance_name = site_name.clone();
        entry.site_id = site_id.clone();
        entry.enabled = inst.enabled;
        entry.feed_channel = channel.clone();
        entry.effective_rss_url_masked = mask_pt_rss_url_credentials(&rss_url);

        if rss_url.trim().is_empty() {
            entry.last_status = "no_rss_url".into();
            entry.last_error = "未配置 RSS 链接且未发现可用自动 RSS".into();
            continue;
        }

        let client = build_pt_rss_http_client(&state, inst, &rss_url);
        let rss_cookie = pt_rss_cookie_for_instance(inst);
        match hexgate_sources::pt::fetch_pt_rss_feed_with_auth(
            &client,
            &rss_url,
            &site_id,
            &site_name,
            rss_cookie.as_deref(),
            Some(&inst.base_url),
            rss_cfg.redact_passkey,
        )
        .await
        {
            Ok(mut feed_items) => {
                fetched_sites += 1;
                feed_items.truncate(max_per_site);
                let site_count = feed_items.len();
                total_fetched += site_count;
                let mut site_new = 0usize;
                for it in feed_items {
                    if pt_rss_item_is_seen(&it, &seen_set) {
                        duplicates_skipped += 1;
                        continue;
                    }
                    let key = pt_rss_item_dedupe_key(&it);
                    if seen_set.insert(key.clone()) {
                        persisted.seen_keys.push(key.clone());
                        entry.seen_keys.push(key);
                        newly_added_items.push(it);
                        site_new += 1;
                    } else {
                        duplicates_skipped += 1;
                    }
                }
                if entry.seen_keys.len() > 200 {
                    let drop_n = entry.seen_keys.len() - 200;
                    entry.seen_keys.drain(0..drop_n);
                }
                entry.last_fetch_at = now_iso.clone();
                entry.last_poll_at = now_iso.clone();
                entry.last_item_count = site_count;
                entry.last_items_count = site_count;
                entry.last_new_count = site_new;
                entry.last_status = "ok".into();
                entry.last_error.clear();
            }
            Err(e) => {
                failed_sites += 1;
                entry.last_fetch_at = now_iso.clone();
                entry.last_poll_at = now_iso.clone();
                entry.last_status = "error".into();
                entry.last_error = e.to_string();
            }
        }
    }

    // Persist any newly discovered passkeys / auto_rss_urls into config (never overwriting custom rss_url)
    if !discovered_updates.is_empty() {
        let mut next = state.config.read().clone();
        let mut changed_any = false;
        for inst in &mut next.plugins.instances {
            let Some(disc) = discovered_updates.get(&inst.id) else {
                continue;
            };
            let cur_pk = pt_extra_str(inst, "passkey");
            if !disc.passkey.trim().is_empty()
                && (cur_pk.is_empty() || req.force_discover)
                && cur_pk != disc.passkey.trim()
            {
                inst.extra.insert(
                    "passkey".into(),
                    serde_yaml_ng::Value::String(disc.passkey.trim().to_owned()),
                );
                changed_any = true;
            }
            let cur_auto = pt_extra_str(inst, "auto_rss_url");
            if !disc.auto_rss_url.trim().is_empty() && cur_auto != disc.auto_rss_url.trim() {
                inst.extra.insert(
                    "auto_rss_url".into(),
                    serde_yaml_ng::Value::String(disc.auto_rss_url.trim().to_owned()),
                );
                changed_any = true;
            }
        }
        if changed_any {
            let _ = state.persist_config(None, next);
        }
    }

    // Prepend newest items, trim history & seen_keys to bounded limits
    if !newly_added_items.is_empty() {
        let mut merged = newly_added_items.clone();
        merged.append(&mut persisted.items);
        merged.truncate(rss_cfg.max_cached_items);
        persisted.items = merged;
    }
    if persisted.seen_keys.len() > 4000 {
        let excess = persisted.seen_keys.len() - 4000;
        persisted.seen_keys.drain(0..excess);
    }
    persisted.last_run_at = Utc::now().to_rfc3339();
    if !discovered_updates.is_empty() {
        persisted.last_discover_at = persisted.last_run_at.clone();
    }
    save_pt_rss_persisted_state(&state, &mut persisted).await;

    let cfg = state.config.read().clone();
    let sites = build_pt_rss_sites_snapshot(&cfg, &persisted);
    let summary = json!({
        "total_sites": sites.len(),
        "fetched_sites": fetched_sites,
        "failed_sites": failed_sites,
        "discovered_sites": discovered_updates.len(),
        "total_fetched": total_fetched,
        "new_items": newly_added_items.len(),
        "duplicates_skipped": duplicates_skipped,
        "cached_items": persisted.items.len(),
        "last_run_at": persisted.last_run_at,
    });
    api_ok(json!({
        "ok": failed_sites == 0 || fetched_sites > 0,
        "summary": summary,
        "items": persisted.items,
        "new_items": newly_added_items,
        "sites": sites,
        "data": {
            "summary": summary,
            "items": persisted.items,
            "new_items": newly_added_items,
            "sites": sites,
        }
    }))
}

async fn get_pt_rss_config(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let rss_cfg = load_pt_rss_config(&state).await;
    let sub_cfg = state.config.read().subscription.clone();
    let view = json!({
        "enabled": rss_cfg.enabled,
        "auto_discover": rss_cfg.auto_discover,
        "poll_interval_minutes": rss_cfg.poll_interval_minutes,
        "max_items_per_site": rss_cfg.max_items_per_site,
        "max_cached_items": rss_cfg.max_cached_items,
        "redact_passkey": rss_cfg.redact_passkey,
        "pt_search_mode": sub_cfg.effective_pt_search_mode(),
        "pt_fallback_24h_enabled": sub_cfg.pt_fallback_24h_enabled,
        "pt_verify_rss_metadata": sub_cfg.effective_pt_verify_rss_metadata(),
        "feed_poll_interval_minutes": sub_cfg.effective_feed_poll_interval_minutes(),
    });
    api_ok(json!({ "config": view, "data": view }))
}

#[derive(Deserialize, Default)]
struct PutPtRssConfigReq {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    auto_discover: Option<bool>,
    #[serde(default, alias = "feed_poll_interval_minutes")]
    poll_interval_minutes: Option<u64>,
    #[serde(default)]
    max_items_per_site: Option<usize>,
    #[serde(default)]
    max_cached_items: Option<usize>,
    #[serde(default)]
    redact_passkey: Option<bool>,
    #[serde(default)]
    pt_search_mode: Option<String>,
    #[serde(default)]
    pt_fallback_24h_enabled: Option<bool>,
    #[serde(default)]
    pt_verify_rss_metadata: Option<bool>,
}

async fn put_pt_rss_config(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let patch = match raw.get("data").or_else(|| raw.get("config")) {
        Some(inner) if inner.is_object() => inner.clone(),
        _ => raw,
    };
    let req: PutPtRssConfigReq = match serde_json::from_value(patch) {
        Ok(r) => r,
        Err(e) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("invalid pt rss config: {e}"),
            );
        }
    };
    let mut rss_cfg = load_pt_rss_config(&state).await;
    if let Some(v) = req.enabled {
        rss_cfg.enabled = v;
    }
    if let Some(v) = req.auto_discover {
        rss_cfg.auto_discover = v;
    }
    if let Some(v) = req.poll_interval_minutes {
        rss_cfg.poll_interval_minutes = v.clamp(5, 1440);
    }
    if let Some(v) = req.max_items_per_site {
        rss_cfg.max_items_per_site = v.clamp(1, 200);
    }
    if let Some(v) = req.max_cached_items {
        rss_cfg.max_cached_items = v.clamp(10, 1000);
    }
    if let Some(v) = req.redact_passkey {
        rss_cfg.redact_passkey = v;
    }

    if let Ok(serialized) = serde_json::to_string(&rss_cfg)
        && let Err(e) = state
            .store
            .set_internal_state_json(PT_RSS_CONFIG_KEY, &serialized)
            .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    *state.pt_rss_config_cache.write() = Some(rss_cfg.clone());

    let mut need_cfg_save = false;
    let mut next_cfg = state.config.read().clone();
    if let Some(v) = req.poll_interval_minutes {
        next_cfg.subscription.feed_poll_interval_minutes = v.clamp(5, 1440);
        need_cfg_save = true;
    }
    if let Some(mode) = req.pt_search_mode {
        next_cfg.subscription.pt_search_mode = match mode.trim().to_ascii_lowercase().as_str() {
            "initial_then_rss" => "initial_then_rss".to_owned(),
            "rss_only" => "rss_only".to_owned(),
            "always_active" => "always_active".to_owned(),
            _ => "initial_then_rss".to_owned(),
        };
        need_cfg_save = true;
    }
    if let Some(v) = req.pt_fallback_24h_enabled {
        next_cfg.subscription.pt_fallback_24h_enabled = v;
        need_cfg_save = true;
    }
    if let Some(v) = req.pt_verify_rss_metadata {
        next_cfg.subscription.pt_verify_rss_metadata = Some(v);
        need_cfg_save = true;
    }
    if need_cfg_save && let Err(e) = state.persist_config(None, next_cfg.clone()) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let view = json!({
        "enabled": rss_cfg.enabled,
        "auto_discover": rss_cfg.auto_discover,
        "poll_interval_minutes": rss_cfg.poll_interval_minutes,
        "max_items_per_site": rss_cfg.max_items_per_site,
        "max_cached_items": rss_cfg.max_cached_items,
        "redact_passkey": rss_cfg.redact_passkey,
        "pt_search_mode": next_cfg.subscription.effective_pt_search_mode(),
        "pt_fallback_24h_enabled": next_cfg.subscription.pt_fallback_24h_enabled,
        "pt_verify_rss_metadata": next_cfg.subscription.effective_pt_verify_rss_metadata(),
        "feed_poll_interval_minutes": next_cfg.subscription.effective_feed_poll_interval_minutes(),
    });
    api_ok(json!({
        "saved": true,
        "config": view,
        "data": view,
    }))
}

fn read_pt_extension_token_from_config(state: &AppState) -> Option<String> {
    let cfg = state.config.read();
    let top = cfg.pt_cookie_sync.extension_sync_token.trim();
    if !top.is_empty() {
        return Some(top.to_owned());
    }
    cfg.subscription
        .pt_cookie_sync
        .as_ref()
        .map(|s| s.extension_sync_token.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn verify_pt_extension_token(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(expected) = read_pt_extension_token_from_config(state) else {
        return Err(api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "PT browser extension token is not configured",
        ));
    };
    let presented = headers
        .get("x-sync-token")
        .or_else(|| headers.get("x-extension-token"))
        .or_else(|| headers.get("x-api-key"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| extract_bearer_header(headers));
    match presented {
        Some(t) if constant_time_eq(t.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(api_err(
            StatusCode::UNAUTHORIZED,
            "invalid PT extension token",
        )),
    }
}

async fn pt_ext_ping(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_pt_extension_token(&state, &headers).await {
        return resp;
    }
    api_ok(json!({
        "ok": true,
        "app": "Lux",
        "engine": "lux-hex",
        "version": env!("CARGO_PKG_VERSION"),
        "time": Utc::now().to_rfc3339(),
    }))
}

async fn pt_ext_sites(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_pt_extension_token(&state, &headers).await {
        return resp;
    }
    let builtin = builtin_pt_site_catalog();
    let custom: Vec<Value> = state
        .store
        .list_custom_pt_adapters()
        .await
        .unwrap_or_default()
        .iter()
        .map(|row| build_custom_pt_adapter_view(row, false))
        .collect();
    let (instances, ext_auto_create) = {
        let cfg = state.config.read();
        (
            cfg.plugins.instances.clone(),
            cfg.pt_cookie_sync.extension_auto_create,
        )
    };
    let sites_views: Vec<Value> = builtin
        .iter()
        .filter(|p| p.supports_cookie())
        .map(|p| {
            let inst = instances.iter().find(|i| {
                i.plugin_type.eq_ignore_ascii_case("pt")
                    && (pt_extra_str(i, "site_id").eq_ignore_ascii_case(&p.id)
                        || match_pt_preset_by_host(&i.base_url).is_some_and(|m| m.id == p.id))
            });
            json!({
                "id": p.id,
                "site_id": p.id,
                "name": p.name,
                "base_url": p.base_url,
                "domains": p.effective_domains(),
                "configured": inst.is_some(),
                "instance_id": inst.map(|i| i.id.as_str()).unwrap_or(""),
                "enabled": inst.is_some_and(|i| i.enabled),
                "has_token": inst.is_some_and(|i| !i.token.trim().is_empty()),
                "auto_create_ok": ext_auto_create,
            })
        })
        .collect();
    let configured: Vec<Value> = instances
        .iter()
        .filter(|i| {
            matches!(
                i.plugin_type.to_ascii_lowercase().as_str(),
                "pt" | "torznab"
            )
        })
        .map(|i| {
            json!({
                "id": i.id,
                "name": i.name,
                "base_url": i.base_url,
                "enabled": i.enabled,
                "site_id": pt_extra_str(i, "site_id"),
            })
        })
        .collect();
    api_ok(json!({
        "sites": sites_views,
        "configured_instances": configured,
        "custom_adapters": custom,
    }))
}

fn push_site_entry_into_cookie_data(
    site: &Value,
    cookie_data: &mut BTreeMap<String, Vec<CookieCloudItem>>,
    item_ua: &mut Option<String>,
) {
    if item_ua.is_none()
        && let Some(ua) = site
            .get("user_agent")
            .or_else(|| site.get("userAgent"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        *item_ua = Some(ua.to_owned());
    }

    let site_id = site
        .get("site_id")
        .or_else(|| site.get("siteId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let mut domain = site
        .get("domain")
        .or_else(|| site.get("host"))
        .or_else(|| site.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if domain.is_empty()
        && !site_id.is_empty()
        && let Some(preset) = find_pt_preset_by_id(site_id)
    {
        domain = preset.base_url;
    }

    if let Some(arr) = site.get("cookies").and_then(Value::as_array) {
        for item_val in arr {
            if let Ok(mut ci) = serde_json::from_value::<CookieCloudItem>(item_val.clone()) {
                if ci.domain.trim().is_empty() {
                    ci.domain = domain.clone();
                }
                let bucket = if ci.domain.trim().is_empty() {
                    domain.clone()
                } else {
                    ci.domain.clone()
                };
                if !bucket.is_empty() && !ci.name.trim().is_empty() {
                    cookie_data.entry(bucket).or_default().push(ci);
                }
            }
        }
    }
    if let Some(hdr) = site
        .get("cookie_header")
        .or_else(|| site.get("cookie"))
        .and_then(Value::as_str)
    {
        let items = parse_cookie_header_string(hdr, &domain);
        if !items.is_empty() && !domain.is_empty() {
            cookie_data.entry(domain).or_default().extend(items);
        }
    }
}

/// Convert diverse browser-extension JSON payloads into a canonical `CookieCloudPayload`.
/// Supports:
/// - Browser extension `items: [{ site_id?, domain?, url?, cookie?, cookies?, user_agent? }]`
/// - Native CookieCloudPayload (`{ cookie_data: { "hdsky.me": [ ... ] } }`)
/// - `{ sites: [ ... ] }`
/// - Flat single-site `{ site_id?, domain?, url?, cookies?, cookie_header?/cookie? }`
fn parse_extension_cookie_payload(
    raw: &Value,
) -> (CookieCloudPayload, Option<String>, Option<bool>) {
    let mut user_agent = raw
        .get("user_agent")
        .or_else(|| raw.get("userAgent"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let auto_create = raw
        .get("auto_create")
        .or_else(|| raw.get("auto_create_sites"))
        .and_then(Value::as_bool);

    // Format 1: Native CookieCloudPayload (`{ cookie_data: { "hdsky.me": [ ... ] } }`)
    if raw.get("cookie_data").is_some_and(Value::is_object)
        && let Ok(cc) = serde_json::from_value::<CookieCloudPayload>(raw.clone())
    {
        return (cc, user_agent, auto_create);
    }

    let mut cookie_data: BTreeMap<String, Vec<CookieCloudItem>> = BTreeMap::new();

    // Format 2: Browser extension `{ items: [ { site_id?, domain?, url?, cookie?, cookies?, user_agent? } ] }`
    if let Some(items) = raw.get("items").and_then(Value::as_array) {
        for item in items {
            push_site_entry_into_cookie_data(item, &mut cookie_data, &mut user_agent);
        }
    }

    // Format 3: `{ sites: [ { domain/url, cookies: [...], cookie_header/cookie: "a=1; b=2" } ] }`
    if let Some(sites) = raw.get("sites").and_then(Value::as_array) {
        for site in sites {
            push_site_entry_into_cookie_data(site, &mut cookie_data, &mut user_agent);
        }
    }

    // Format 4: Flat `{ site_id?, domain?, url?, cookies: [...], cookie_header?/cookie? }`
    push_site_entry_into_cookie_data(raw, &mut cookie_data, &mut user_agent);

    (
        CookieCloudPayload {
            cookie_data,
            local_storage_data: Value::Null,
            update_time: Utc::now().to_rfc3339(),
        },
        user_agent,
        auto_create,
    )
}

fn parse_cookie_header_string(header: &str, domain: &str) -> Vec<CookieCloudItem> {
    let mut out = Vec::new();
    for seg in header.split(';') {
        let seg = seg.trim();
        if let Some((k, v)) = seg.split_once('=') {
            let name = k.trim();
            if !name.is_empty() {
                out.push(CookieCloudItem {
                    name: name.to_owned(),
                    value: v.trim().to_owned(),
                    domain: domain.to_owned(),
                    path: "/".into(),
                    expiration_date: None,
                    secure: true,
                    http_only: false,
                });
            }
        }
    }
    out
}

fn build_pt_cookie_sync_report_json(
    source: &str,
    dry_run: bool,
    before_instances: &[PluginInstanceConfig],
    after_instances: &[PluginInstanceConfig],
    report: &hexgate_services::PtCookieSyncReport,
    payload: &CookieCloudPayload,
) -> Value {
    let before_map: HashMap<&str, &str> = before_instances
        .iter()
        .filter(|i| i.plugin_type.eq_ignore_ascii_case("pt"))
        .map(|i| (i.id.as_str(), i.token.trim()))
        .collect();
    let mut items = Vec::new();
    let mut actual_updated = 0usize;
    let mut unchanged = 0usize;
    let mut created = 0usize;

    for inst in after_instances
        .iter()
        .filter(|i| i.plugin_type.eq_ignore_ascii_case("pt"))
    {
        let sid = pt_extra_str(inst, "site_id");
        let name = if inst.name.trim().is_empty() {
            inst.id.clone()
        } else {
            inst.name.clone()
        };
        match before_map.get(inst.id.as_str()) {
            None => {
                created += 1;
                let cnt = inst
                    .token
                    .split(';')
                    .filter(|s| !s.trim().is_empty())
                    .count();
                items.push(json!({
                    "site_id": sid,
                    "site_name": name,
                    "instance_id": inst.id,
                    "action": "created",
                    "cookie_count": cnt,
                    "message": format!("已自动创建站点实例（{cnt} 项 Cookie）"),
                }));
            }
            Some(&prev_tok) => {
                if inst.token.trim() != prev_tok {
                    actual_updated += 1;
                    let cnt = inst
                        .token
                        .split(';')
                        .filter(|s| !s.trim().is_empty())
                        .count();
                    items.push(json!({
                        "site_id": sid,
                        "site_name": name,
                        "instance_id": inst.id,
                        "action": "updated",
                        "cookie_count": cnt,
                        "message": format!("已更新 {cnt} 项 Cookie"),
                    }));
                } else if report
                    .matched_sites
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(&sid) || m.eq_ignore_ascii_case(&inst.id))
                {
                    unchanged += 1;
                    let cnt = inst
                        .token
                        .split(';')
                        .filter(|s| !s.trim().is_empty())
                        .count();
                    items.push(json!({
                        "site_id": sid,
                        "site_name": name,
                        "instance_id": inst.id,
                        "action": "unchanged",
                        "cookie_count": cnt,
                        "message": "Cookie 无变化",
                    }));
                }
            }
        }
    }

    let skipped = report.skipped_api_key + report.skipped_empty;
    let summary = format!(
        "更新 {actual_updated} 站、新建 {created} 站、无变化 {unchanged} 站、跳过 {skipped} 站"
    );
    json!({
        "source": source,
        "dry_run": dry_run,
        "synced_at": Utc::now().to_rfc3339(),
        "domains": payload.cookie_data.len(),
        "updated": actual_updated,
        "created": created,
        "unchanged": unchanged,
        "skipped": skipped,
        "skipped_api_key": report.skipped_api_key,
        "skipped_empty": report.skipped_empty,
        "matched_sites": report.matched_sites,
        "summary": summary,
        "items": items,
    })
}

pub(crate) async fn mark_pt_cookies_updated(
    state: &AppState,
    before: &[PluginInstanceConfig],
    after: &[PluginInstanceConfig],
) {
    let effective_cookie = |i: &PluginInstanceConfig| -> String {
        let t = i.token.trim();
        if !t.is_empty() {
            t.to_owned()
        } else {
            pt_extra_str(i, "cookie")
        }
    };
    let before_map: HashMap<&str, String> = before
        .iter()
        .filter(|i| i.plugin_type.eq_ignore_ascii_case("pt"))
        .map(|i| (i.id.as_str(), effective_cookie(i)))
        .collect();
    let changed_instances: Vec<&PluginInstanceConfig> = after
        .iter()
        .filter(|i| i.plugin_type.eq_ignore_ascii_case("pt"))
        .filter(|inst| match before_map.get(inst.id.as_str()) {
            None => true,
            Some(prev) => prev != &effective_cookie(inst),
        })
        .collect();
    if changed_instances.is_empty() {
        return;
    }

    let now_iso = Utc::now().to_rfc3339();
    let _guard = state.pt_keepalive_lock.lock().await;
    let mut persisted = load_pt_keepalive_persisted_state(state).await;
    for inst in changed_instances {
        let _ = state
            .store
            .put_user_preference(
                "pt_cookie_updated",
                &inst.id,
                &json!({ "updated_at": now_iso }).to_string(),
            )
            .await;
        let rec = ensure_persisted_site_entry(
            &mut persisted,
            &inst.id,
            &pt_extra_str(inst, "site_id"),
            &now_iso,
        );
        rec.last_cookie_updated_at = now_iso.clone();
        if matches!(
            rec.last_keepalive_status.as_str(),
            "cookie_expired" | "no_cookie"
        ) {
            rec.last_keepalive_status.clear();
            rec.last_keepalive_message = "已同步新 Cookie，等待下次保活验证".to_owned();
            rec.next_keepalive_at = now_iso.clone();
        }
    }
    save_pt_keepalive_persisted_state(state, &mut persisted).await;
}

fn pt_instance_needs_auto_rss_fill(inst: &PluginInstanceConfig, force: bool) -> bool {
    if !inst.enabled || !inst.plugin_type.trim().eq_ignore_ascii_case("pt") {
        return false;
    }
    if hexgate_sources::is_api_key_auth_type(&pt_extra_str(inst, "auth_type")) {
        return false;
    }
    let drv = pt_extra_str(inst, "driver").to_ascii_lowercase();
    let sid = pt_extra_str(inst, "site_id").to_ascii_lowercase();
    let is_nexusphp = if drv.is_empty() {
        sid != "mteam" && sid != "m-team"
    } else {
        drv == ptcatalog::DRIVER_NEXUSPHP
    };
    if !is_nexusphp {
        return false;
    }
    let has_cookie = !inst.token.trim().is_empty() || !pt_extra_str(inst, "cookie").is_empty();
    let has_passkey = !pt_extra_str(inst, "passkey").is_empty();
    let has_auto_rss = !pt_extra_str(inst, "auto_rss_url").is_empty();
    if !has_cookie && !has_passkey {
        return false;
    }
    if force {
        return true;
    }
    !has_passkey || !has_auto_rss
}

/// Synchronously probe enabled NexusPHP PT instances for passkey + `auto_rss_url` and persist
/// discovered values into `config.yaml` without overriding custom `rss_url` (Go `autoFillPTRSSForInstances` parity).
pub(crate) async fn autofill_pt_rss_for_instances(
    state: &AppState,
    instance_ids: &[String],
    force: bool,
) -> HashMap<String, hexgate_sources::pt::PtRssDiscoverResult> {
    let mut results = HashMap::new();
    let want_set: HashSet<String> = instance_ids
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if !instance_ids.is_empty() && want_set.is_empty() {
        return results;
    }

    let candidates: Vec<PluginInstanceConfig> = state
        .config
        .read()
        .plugins
        .instances
        .iter()
        .filter(|inst| {
            (want_set.is_empty() || want_set.contains(&inst.id.trim().to_ascii_lowercase()))
                && pt_instance_needs_auto_rss_fill(inst, force)
        })
        .cloned()
        .collect();
    if candidates.is_empty() {
        return results;
    }

    let probe_all = async {
        let mut set = tokio::task::JoinSet::new();
        for inst in candidates {
            let st = state.clone();
            set.spawn(async move {
                let src = build_pt_source_from_instance(&st, &inst)?;
                let disc = tokio::time::timeout(Duration::from_secs(8), src.discover_rss(force))
                    .await
                    .ok()?;
                if disc.supported
                    && (!disc.passkey.trim().is_empty() || !disc.auto_rss_url.trim().is_empty())
                {
                    Some((inst.id, disc))
                } else {
                    None
                }
            });
        }
        let mut out = HashMap::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(Some((id, disc))) = joined {
                out.insert(id, disc);
            }
        }
        out
    };

    if let Ok(found) = tokio::time::timeout(Duration::from_secs(10), probe_all).await {
        results = found;
    }
    if results.is_empty() {
        return results;
    }

    let mut next = state.config.read().clone();
    let mut changed_any = false;
    let mut updated_names = Vec::new();
    for inst in &mut next.plugins.instances {
        let Some(disc) = results.get(&inst.id) else {
            continue;
        };
        let mut changed = false;
        let cur_pk = pt_extra_str(inst, "passkey");
        if !disc.passkey.trim().is_empty()
            && (cur_pk.is_empty() || force)
            && cur_pk != disc.passkey.trim()
        {
            inst.extra.insert(
                "passkey".into(),
                serde_yaml_ng::Value::String(disc.passkey.trim().to_owned()),
            );
            changed = true;
        }
        let cur_auto = pt_extra_str(inst, "auto_rss_url");
        if !disc.auto_rss_url.trim().is_empty() && cur_auto != disc.auto_rss_url.trim() {
            inst.extra.insert(
                "auto_rss_url".into(),
                serde_yaml_ng::Value::String(disc.auto_rss_url.trim().to_owned()),
            );
            changed = true;
        }
        if changed {
            changed_any = true;
            updated_names.push(if inst.name.trim().is_empty() {
                inst.id.clone()
            } else {
                inst.name.clone()
            });
        }
    }
    if changed_any {
        let _ = state.persist_config(None, next);
        {
            let _guard = state.pt_rss_lock.lock().await;
            let now_iso = Utc::now().to_rfc3339();
            let mut persisted = load_pt_rss_persisted_state(state).await;
            for (inst_id, disc) in &results {
                let entry =
                    persisted
                        .sites
                        .entry(inst_id.clone())
                        .or_insert_with(|| PtRssSiteStatus {
                            instance_id: inst_id.clone(),
                            enabled: true,
                            ..Default::default()
                        });
                entry.supported = disc.supported;
                entry.discovered = disc.discovered;
                entry.has_passkey = !disc.passkey.trim().is_empty();
                entry.feed_channel = disc.feed_channel.clone();
                entry.effective_rss_url_masked =
                    mask_pt_rss_url_credentials(&disc.effective_rss_url);
                entry.last_discover_at = now_iso.clone();
                entry.last_status = "discovered".into();
                entry.last_error.clear();
            }
            persisted.last_discover_at = now_iso;
            save_pt_rss_persisted_state(state, &mut persisted).await;
        }
        state.emit_system_log(
            "info",
            "subscription",
            format!(
                "已为 {} 个 PT 站点自动提取 Passkey 并生成 RSS 订阅链接（{}）",
                updated_names.len(),
                updated_names.join("、")
            ),
            None,
        );
    }

    results
}

fn collect_sync_autofill_instance_ids(summary: &Value) -> Vec<String> {
    summary
        .get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|it| {
                    let action = it.get("action").and_then(Value::as_str).unwrap_or("");
                    if matches!(action, "created" | "updated" | "unchanged") {
                        it.get("instance_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn annotate_sync_summary_with_rss_autofill(
    summary: &mut Value,
    filled: &HashMap<String, hexgate_sources::pt::PtRssDiscoverResult>,
) {
    if filled.is_empty() {
        return;
    }
    if let Some(items) = summary.get_mut("items").and_then(Value::as_array_mut) {
        for it in items {
            let inst_id = it
                .get("instance_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if let Some(res) = filled.get(inst_id)
                && !res.auto_rss_url.trim().is_empty()
                && let Some(obj) = it.as_object_mut()
            {
                let cur_msg = obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let next_msg = if cur_msg.is_empty() {
                    "已自动生成 RSS".to_owned()
                } else {
                    format!("{cur_msg} · 已自动生成 RSS")
                };
                obj.insert("message".into(), json!(next_msg));
            }
        }
    }
}

/// Real PT browser extension cookie sync: writes filtered cookie headers directly into PT
/// plugin `inst.token` via `sync_cookies_to_pt_instances` and persists/hot-reloads config.
async fn pt_ext_push_cookies(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(resp) = verify_pt_extension_token(&state, &headers).await {
        return resp;
    }

    let (cc_payload, user_agent, req_auto_create) = parse_extension_cookie_payload(&payload);
    if cc_payload.cookie_data.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "请至少提供一条站点 Cookie 同步记录",
        );
    }

    let before_instances = state.config.read().plugins.instances.clone();
    let mut next = state.config.read().clone();
    let auto_create = req_auto_create.unwrap_or(next.pt_cookie_sync.extension_auto_create);

    let report = sync_cookies_to_pt_instances(
        &mut next.plugins.instances,
        &cc_payload,
        auto_create,
        user_agent.as_deref(),
        None,
    );

    let after_instances = next.plugins.instances.clone();
    let mut summary = build_pt_cookie_sync_report_json(
        "extension",
        false,
        &before_instances,
        &after_instances,
        &report,
        &cc_payload,
    );
    let actual_changed = summary.get("updated").and_then(Value::as_u64).unwrap_or(0)
        + summary.get("created").and_then(Value::as_u64).unwrap_or(0)
        > 0;

    if actual_changed {
        if let Err(e) = state.persist_config(None, next) {
            return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        mark_pt_cookies_updated(&state, &before_instances, &after_instances).await;
    }

    // Trigger synchronous PT RSS auto-discovery for synced instances missing passkey/auto_rss_url (Go parity).
    let auto_fill_ids = collect_sync_autofill_instance_ids(&summary);
    let filled = if !auto_fill_ids.is_empty() {
        autofill_pt_rss_for_instances(&state, &auto_fill_ids, false).await
    } else {
        HashMap::new()
    };
    annotate_sync_summary_with_rss_autofill(&mut summary, &filled);

    *LAST_PT_COOKIE_SYNC.write() = Some(summary.clone());
    let _ = state
        .store
        .put_user_preference("pt_extension", "last_sync", &summary.to_string())
        .await;
    state.emit_topic_event("subscriptions", summary.clone());

    let updated = summary.get("updated").and_then(Value::as_u64).unwrap_or(0);
    let created = summary.get("created").and_then(Value::as_u64).unwrap_or(0);
    api_ok(json!({
        "synced": true,
        "updated": updated,
        "created": created,
        "rss_discovered_count": filled.len(),
        "skipped_api_key": report.skipped_api_key,
        "skipped_empty": report.skipped_empty,
        "matched_sites": report.matched_sites,
        "report": report,
        "data": summary,
    }))
}

async fn pt_site_catalog(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let presets = ptcatalog::builtin_presets();
    let instances = state.config.read().plugins.instances.clone();
    let custom: Vec<Value> = state
        .store
        .list_custom_pt_adapters()
        .await
        .unwrap_or_default()
        .iter()
        .map(|row| build_custom_pt_adapter_view(row, false))
        .collect();

    let enriched_sites: Vec<Value> = presets
        .iter()
        .map(|p| {
            let configured_inst = instances.iter().find(|i| {
                if !matches!(
                    i.plugin_type.to_ascii_lowercase().as_str(),
                    "pt" | "torznab"
                ) {
                    return false;
                }
                let sid = pt_extra_str(i, "site_id").to_ascii_lowercase();
                if !sid.is_empty()
                    && (sid.eq_ignore_ascii_case(&p.id)
                        || (p.id.eq_ignore_ascii_case("mteam") && sid == "m-team"))
                {
                    return true;
                }
                if i.id.eq_ignore_ascii_case(&p.id) {
                    return true;
                }
                ptcatalog::match_preset_by_host(&presets, &i.base_url).is_some_and(|m| m.id == p.id)
            });
            let mut val = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                obj.insert("configured".into(), json!(configured_inst.is_some()));
                obj.insert(
                    "enabled".into(),
                    json!(configured_inst.is_some_and(|ci| ci.enabled)),
                );
                obj.insert(
                    "has_token".into(),
                    json!(configured_inst.is_some_and(|ci| !ci.token.trim().is_empty())),
                );
                obj.insert(
                    "has_passkey".into(),
                    json!(
                        configured_inst.is_some_and(|ci| !pt_extra_str(ci, "passkey").is_empty())
                    ),
                );
                obj.insert(
                    "has_auto_rss".into(),
                    json!(
                        configured_inst
                            .is_some_and(|ci| !pt_extra_str(ci, "auto_rss_url").is_empty())
                    ),
                );
                obj.insert(
                    "has_custom_rss".into(),
                    json!(
                        configured_inst.is_some_and(|ci| !pt_extra_str(ci, "rss_url").is_empty())
                    ),
                );
                if let Some(ci) = configured_inst {
                    obj.insert("instance_id".into(), json!(ci.id));
                    obj.insert("instance_name".into(), json!(ci.name));
                }
            }
            val
        })
        .collect();

    let site_config_dir = state
        .data_dir()
        .join("site-configs")
        .to_string_lossy()
        .to_string();

    api_ok(json!({
        "sites": enriched_sites,
        "site_config_dir": site_config_dir,
        "total": enriched_sites.len(),
        "builtin_engines": ["nexusphp", "mteam_api", "torznab", "custom_script"],
        "custom_adapters": custom,
        "data": {
            "sites": enriched_sites,
            "site_config_dir": site_config_dir,
            "total": enriched_sites.len(),
            "custom_adapters": custom,
        }
    }))
}

fn parse_adapter_settings_json(raw: &str) -> BTreeMap<String, String> {
    if raw.trim().is_empty() {
        return BTreeMap::new();
    }
    serde_json::from_str::<serde_json::Map<String, Value>>(raw)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| {
            let val = match v {
                Value::String(s) => s,
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Null => return None,
                other => other.to_string(),
            };
            Some((k, val))
        })
        .collect()
}

fn build_custom_pt_adapter_view(row: &CustomPtAdapterRow, include_package_json: bool) -> Value {
    let raw_settings = parse_adapter_settings_json(&row.settings_json);
    let mut domains: Vec<String> = Vec::new();
    let mut network_domains: Vec<String> = Vec::new();
    let mut credential_domains: Vec<String> = Vec::new();
    let mut operations: Vec<String> = Vec::new();
    let mut settings_fields: Vec<SettingField> = Vec::new();
    let mut non_secret_settings: BTreeMap<String, String> = BTreeMap::new();
    let mut secret_set_keys: Vec<String> = Vec::new();

    if let Ok(pkg) = parse_package_json(row.package_json.as_bytes()) {
        let secret_keys: HashSet<String> = pkg
            .settings_fields
            .iter()
            .filter(|f| f.secret || f.field_type.trim().eq_ignore_ascii_case("password"))
            .map(|f| f.key.clone())
            .collect();
        for (k, v) in raw_settings {
            if secret_keys.contains(&k) {
                if !v.trim().is_empty() {
                    secret_set_keys.push(k);
                }
            } else {
                non_secret_settings.insert(k, v);
            }
        }
        domains = pkg.domains;
        network_domains = pkg.network_domains;
        credential_domains = pkg.credential_domains;
        operations = pkg.operations;
        settings_fields = pkg.settings_fields;
    }

    let mut view = json!({
        "id": row.id,
        "name": row.name,
        "version": row.version,
        "description": row.description,
        "enabled": row.enabled,
        "domains": domains,
        "network_domains": network_domains,
        "credential_domains": credential_domains,
        "operations": operations,
        "settings_fields": settings_fields,
        "settings": non_secret_settings,
        "secret_set_keys": secret_set_keys,
        "has_rollback": !row.previous_package_json.trim().is_empty(),
        "previous_version": row.previous_version,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    });
    if include_package_json && let Some(obj) = view.as_object_mut() {
        obj.insert("package_json".into(), json!(row.package_json));
    }
    view
}

#[derive(Deserialize, Default)]
struct AiInstructionsQuery {
    #[serde(default)]
    format: String,
}

async fn custom_pt_adapter_ai_guide(
    _auth: AdminAuth,
    Query(q): Query<AiInstructionsQuery>,
) -> Response {
    if q.format.trim().eq_ignore_ascii_case("json") {
        return api_ok(json!({
            "filename": "Lux-自定义站点-AI适配说明.md",
            "content": AI_GUIDE_MARKDOWN,
        }));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/markdown; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            r#"attachment; filename="Lux-PT-AI-Guide.md"; filename*=UTF-8''Lux-%E8%87%AA%E5%AE%9A%E4%B9%89%E7%AB%99%E7%82%B9-AI%E9%80%82%E9%85%8D%E8%AF%B4%E6%98%8E.md"#,
        )
        .body(Body::from(AI_GUIDE_MARKDOWN))
        .unwrap_or_else(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn list_custom_pt_adapters(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.list_custom_pt_adapters().await {
        Ok(rows) => {
            let views: Vec<Value> = rows
                .iter()
                .map(|row| build_custom_pt_adapter_view(row, false))
                .collect();
            api_ok(json!({ "adapters": views }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_custom_pt_adapter(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.store.get_custom_pt_adapter(&id).await {
        Ok(Some(row)) => {
            let view = build_custom_pt_adapter_view(&row, true);
            api_ok(json!({ "data": view, "adapter": view }))
        }
        Ok(None) => api_err(StatusCode::NOT_FOUND, format!("adapter not found: {id}")),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Import a `.hexgate-site.json` v1 custom PT adapter package (preserving user `settings_json`,
/// snapshotting previous version for rollback, and always defaulting `enabled = false`).
/// Also retains backwards compatibility with direct `CustomPtAdapterRow` test fixtures.
async fn import_custom_pt_adapter(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    // 1. Check for canonical `.hexgate-site.json` package input:
    //    - `{ package_json: "<v1 json>" }` (without legacy previous_package_json)
    //    - `{ package: { ... } }`
    //    - Direct v1 package JSON object (`domains` + `operations` + `id`)
    let is_legacy_row_fixture = raw.get("previous_package_json").is_some()
        && raw.get("domains").is_none()
        && raw.get("package").is_none();

    if is_legacy_row_fixture {
        let mut row: CustomPtAdapterRow = match serde_json::from_value(raw) {
            Ok(r) => r,
            Err(e) => return api_err(StatusCode::BAD_REQUEST, format!("invalid adapter row: {e}")),
        };
        if row.id.trim().is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "adapter id required");
        }
        // Preserve existing settings_json if updating an existing adapter
        if let Ok(Some(existing)) = state.store.get_custom_pt_adapter(&row.id).await
            && !existing.settings_json.trim().is_empty()
            && existing.settings_json.trim() != "{}"
            && (row.settings_json.trim().is_empty() || row.settings_json.trim() == "{}")
        {
            row.settings_json = existing.settings_json;
        }
        return match state.store.upsert_custom_pt_adapter(&row).await {
            Ok(()) => {
                let _ = state.sync_custom_pt_adapters_runtime().await;
                api_ok(json!({ "saved": true, "id": row.id, "enabled": false }))
            }
            Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    let pkg_bytes: Vec<u8> = if let Some(s) = raw
        .get("package_json")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        s.as_bytes().to_vec()
    } else if let Some(pkg_obj) = raw.get("package").filter(|v| !v.is_null()) {
        if let Some(s) = pkg_obj.as_str() {
            s.trim().as_bytes().to_vec()
        } else {
            serde_json::to_vec(pkg_obj).unwrap_or_default()
        }
    } else if raw.get("package_json").is_some() || raw.get("package").is_some() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "请提供 .hexgate-site.json 适配包内容",
        );
    } else {
        serde_json::to_vec(&raw).unwrap_or_default()
    };

    let pkg = match parse_package_json(&pkg_bytes) {
        Ok(p) => p,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let canonical_json = match pkg.marshal_export_json() {
        Ok(j) => j,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    match state
        .store
        .import_custom_pt_adapter(
            &pkg.id,
            &pkg.name,
            &pkg.version,
            &pkg.description,
            &canonical_json,
        )
        .await
    {
        Ok((saved, replaced)) => {
            let _ = state.sync_custom_pt_adapters_runtime().await;
            state.events.publish(
                "subscriptions",
                json!({
                    "action": "custom_pt_adapter_imported",
                    "id": saved.id,
                    "replaced": replaced,
                }),
            );
            let message = if replaced {
                "已更新自定义站点适配包（已自动停用，请验证后重新启用）"
            } else {
                "已导入自定义站点适配包（默认停用，请先预览测试再启用）"
            };
            api_ok(json!({
                "message": message,
                "replaced": replaced,
                "saved": true,
                "id": saved.id,
                "enabled": saved.enabled,
                "adapter": build_custom_pt_adapter_view(&saved, true),
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn set_custom_pt_adapter_enabled(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ToggleReq>,
) -> Response {
    let norm_id = id.trim().to_ascii_lowercase();
    match state.store.get_custom_pt_adapter(&norm_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return api_err(StatusCode::NOT_FOUND, format!("adapter not found: {id}")),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    if let Err(e) = state
        .store
        .set_custom_pt_adapter_enabled(&norm_id, req.enabled)
        .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let _ = state.sync_custom_pt_adapters_runtime().await;
    state.events.publish(
        "subscriptions",
        json!({
            "action": "custom_pt_adapter_toggled",
            "id": norm_id,
            "enabled": req.enabled,
        }),
    );
    match state.store.get_custom_pt_adapter(&norm_id).await {
        Ok(Some(updated)) => api_ok(json!({
            "ok": true,
            "id": updated.id,
            "enabled": updated.enabled,
            "adapter": build_custom_pt_adapter_view(&updated, false),
        })),
        Ok(None) => api_err(StatusCode::NOT_FOUND, format!("adapter not found: {id}")),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn update_custom_pt_adapter_settings(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(raw): Json<Value>,
) -> Response {
    let norm_id = id.trim().to_ascii_lowercase();
    let existing = match state.store.get_custom_pt_adapter(&norm_id).await {
        Ok(Some(r)) => r,
        Ok(None) => return api_err(StatusCode::NOT_FOUND, format!("adapter not found: {id}")),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let patch = match raw.get("settings") {
        Some(inner) if inner.is_object() => inner,
        Some(_) => return api_err(StatusCode::BAD_REQUEST, "settings must be an object"),
        None => &raw,
    };
    let Some(obj) = patch.as_object() else {
        return api_err(
            StatusCode::BAD_REQUEST,
            "settings payload must be an object",
        );
    };

    let mut merged = parse_adapter_settings_json(&existing.settings_json);
    for (raw_key, v) in obj {
        let k = raw_key.trim();
        if k.is_empty() {
            continue;
        }
        match v {
            Value::String(s) => {
                if s == "__CLEAR__" {
                    merged.remove(k);
                } else if s.trim().is_empty() || is_secret_mask_sentinel(s) {
                    // Preserve existing stored value when empty or masked sentinel
                } else {
                    merged.insert(k.to_owned(), s.clone());
                }
            }
            Value::Null => {
                // Preserve existing stored value
            }
            Value::Number(n) => {
                merged.insert(k.to_owned(), n.to_string());
            }
            Value::Bool(b) => {
                merged.insert(k.to_owned(), b.to_string());
            }
            other => {
                let s = other.to_string();
                if !s.trim().is_empty() {
                    merged.insert(k.to_owned(), s);
                }
            }
        }
    }

    let next_json = match serde_json::to_string(&merged) {
        Ok(s) => s,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    match state
        .store
        .update_custom_pt_adapter_settings(&norm_id, &next_json)
        .await
    {
        Ok(Some(saved)) => {
            let _ = state.sync_custom_pt_adapters_runtime().await;
            api_ok(json!({
                "ok": true,
                "saved": true,
                "message": "已保存自定义站点配置",
                "adapter": build_custom_pt_adapter_view(&saved, false),
            }))
        }
        Ok(None) => api_err(StatusCode::NOT_FOUND, format!("adapter not found: {id}")),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn rollback_custom_pt_adapter(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let norm_id = id.trim().to_ascii_lowercase();
    let existing = match state.store.get_custom_pt_adapter(&norm_id).await {
        Ok(Some(r)) => r,
        Ok(None) => return api_err(StatusCode::NOT_FOUND, format!("adapter not found: {id}")),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if existing.previous_package_json.trim().is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "没有可回滚的历史版本");
    }
    // Strictly validate PreviousPackageJSON before mutating DB (Go rollbackCustomPTAdapterHandler parity).
    let prev_pkg = match parse_package_json(existing.previous_package_json.as_bytes()) {
        Ok(p) => p,
        Err(e) => {
            return api_err(StatusCode::BAD_REQUEST, format!("历史版本校验失败: {e}"));
        }
    };
    let canonical_prev_json = prev_pkg
        .marshal_export_json()
        .unwrap_or_else(|_| existing.previous_package_json.clone());
    match state.store.rollback_custom_pt_adapter(&norm_id).await {
        Ok(false) => return api_err(StatusCode::BAD_REQUEST, "没有可回滚的历史版本"),
        Ok(true) => {}
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    // Restore ALL metadata fields (`name`, `version`, `description`, canonical `package_json`)
    // from the validated previous package and keep the adapter disabled until verified.
    let restored_name = prev_pkg.name.trim();
    let restored_version = if !prev_pkg.version.trim().is_empty() {
        prev_pkg.version.trim().to_owned()
    } else {
        existing.previous_version.trim().to_owned()
    };
    let restored_desc = prev_pkg.description.trim();
    let now_iso = Utc::now().to_rfc3339();
    if let Err(e) = sqlx::query(
        "UPDATE custom_pt_site_adapters SET name = ?, version = ?, description = ?, package_json = ?, enabled = 0, updated_at = ? WHERE id = ?",
    )
    .bind(restored_name)
    .bind(&restored_version)
    .bind(restored_desc)
    .bind(&canonical_prev_json)
    .bind(&now_iso)
    .bind(&norm_id)
    .execute(state.store.pool())
    .await
    {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let _ = state.sync_custom_pt_adapters_runtime().await;
    state.events.publish(
        "subscriptions",
        json!({
            "action": "custom_pt_adapter_rolled_back",
            "id": norm_id,
        }),
    );
    match state.store.get_custom_pt_adapter(&norm_id).await {
        Ok(Some(updated)) => api_ok(json!({
            "rolled_back": true,
            "id": updated.id,
            "message": format!("已回滚至版本 {} 并自动停用", updated.version),
            "adapter": build_custom_pt_adapter_view(&updated, false),
        })),
        Ok(None) => api_err(StatusCode::NOT_FOUND, format!("adapter not found: {id}")),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn export_custom_pt_adapter(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let norm_id = id.trim().to_ascii_lowercase();
    match state.store.get_custom_pt_adapter(&norm_id).await {
        Ok(Some(row)) => {
            let pkg = match parse_package_json(row.package_json.as_bytes()) {
                Ok(p) => p,
                Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            let clean_json = match pkg.marshal_export_json() {
                Ok(j) => j,
                Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            let sanitized_id: String = pkg
                .id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let filename_id = if sanitized_id.is_empty() {
                "adapter"
            } else {
                sanitized_id.as_str()
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .header(
                    header::CONTENT_DISPOSITION,
                    format!(r#"attachment; filename="{filename_id}.hexgate-site.json""#),
                )
                .body(Body::from(clean_json))
                .unwrap_or_else(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        Ok(None) => api_err(StatusCode::NOT_FOUND, "adapter not found"),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct AdapterPreviewReq {
    #[serde(default)]
    package_json: String,
    #[serde(default)]
    package: Option<Value>,
    #[serde(default = "default_preview_op")]
    operation: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    imdb_id: String,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    media_type: String,
    #[serde(default)]
    page: i32,
    #[serde(default)]
    limit: usize,
    #[serde(default)]
    cookie: String,
    #[serde(default)]
    authorization: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    passkey: String,
    #[serde(default)]
    rss_url: String,
    #[serde(default)]
    user_agent: String,
    #[serde(default)]
    credentials: AdapterCredentials,
}
fn default_preview_op() -> String {
    "latest".into()
}

fn sanitize_preview_secret(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_secret_mask_sentinel(trimmed) {
        String::new()
    } else {
        trimmed.to_owned()
    }
}

fn merge_flat_preview_credentials(req: &mut AdapterPreviewReq) {
    // Strip mask sentinel placeholders ("********" / "••••••••") from pre-populated nested
    // credentials & settings so literal mask values are NEVER sent to upstream PT sites.
    req.credentials.cookie = sanitize_preview_secret(&req.credentials.cookie);
    req.credentials.authorization = sanitize_preview_secret(&req.credentials.authorization);
    req.credentials.api_key = sanitize_preview_secret(&req.credentials.api_key);
    req.credentials.passkey = sanitize_preview_secret(&req.credentials.passkey);
    req.credentials.rss_url = sanitize_preview_secret(&req.credentials.rss_url);
    req.credentials.user_agent = req.credentials.user_agent.trim().to_owned();
    req.credentials
        .settings
        .retain(|_, v| !is_secret_mask_sentinel(v));

    let flat_cookie = sanitize_preview_secret(&req.cookie);
    if !flat_cookie.is_empty() {
        req.credentials.cookie = flat_cookie;
    }
    let flat_authorization = sanitize_preview_secret(&req.authorization);
    if !flat_authorization.is_empty() {
        req.credentials.authorization = flat_authorization;
    }
    let flat_api_key = sanitize_preview_secret(&req.api_key);
    if !flat_api_key.is_empty() {
        req.credentials.api_key = flat_api_key;
    }
    let flat_passkey = sanitize_preview_secret(&req.passkey);
    if !flat_passkey.is_empty() {
        req.credentials.passkey = flat_passkey;
    }
    let flat_rss_url = sanitize_preview_secret(&req.rss_url);
    if !flat_rss_url.is_empty() {
        req.credentials.rss_url = flat_rss_url;
    }
    if !req.user_agent.trim().is_empty() {
        req.credentials.user_agent = req.user_agent.trim().to_owned();
    }
}

fn find_matched_pt_instance_for_adapter(
    state: &AppState,
    adapter_id: &str,
) -> Option<PluginInstanceConfig> {
    let norm = adapter_id.trim();
    if norm.is_empty() {
        return None;
    }
    let instances = state.config.read().plugins.instances.clone();
    instances
        .iter()
        .find(|i| {
            i.plugin_type.trim().eq_ignore_ascii_case("pt")
                && pt_extra_str(i, "custom_adapter_id").eq_ignore_ascii_case(norm)
        })
        .or_else(|| {
            instances.iter().find(|i| {
                i.plugin_type.trim().eq_ignore_ascii_case("pt")
                    && (pt_extra_str(i, "site_id").eq_ignore_ascii_case(norm)
                        || i.id.trim().eq_ignore_ascii_case(norm))
            })
        })
        .cloned()
}

async fn preview_custom_pt_adapter_inline(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(mut req): Json<AdapterPreviewReq>,
) -> Response {
    let raw_bytes = if !req.package_json.trim().is_empty() {
        req.package_json.as_bytes().to_vec()
    } else if let Some(ref val) = req.package {
        serde_json::to_vec(val).unwrap_or_default()
    } else {
        return api_err(
            StatusCode::BAD_REQUEST,
            "package_json or package is required",
        );
    };
    let pkg = match parse_package_json(&raw_bytes) {
        Ok(p) => p,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    merge_flat_preview_credentials(&mut req);

    // Optionally match an existing PT instance & persisted adapter settings by `pkg.id` so
    // inline previews inherit instance-level proxy/TLS, metadata, and stored settings while
    // still honoring any explicit overrides supplied in the preview request.
    let matched_inst = find_matched_pt_instance_for_adapter(&state, &pkg.id);
    if let Some(ref inst) = matched_inst {
        apply_instance_fallback_credentials_for_adapter_preview(inst, &mut req);
    }
    let stored_settings = {
        let norm_id = pkg.id.trim().to_ascii_lowercase();
        if norm_id.is_empty() {
            None
        } else {
            state
                .store
                .get_custom_pt_adapter(&norm_id)
                .await
                .ok()
                .flatten()
                .map(|row| parse_adapter_settings_json(&row.settings_json))
        }
    };
    run_adapter_preview(&state, &pkg, req, stored_settings, matched_inst.as_ref()).await
}

fn apply_instance_fallback_credentials_for_adapter_preview(
    inst: &PluginInstanceConfig,
    req: &mut AdapterPreviewReq,
) {
    let caller_provided_cookie = !req.credentials.cookie.trim().is_empty();
    let caller_provided_api_key = !req.credentials.api_key.trim().is_empty();

    if req.base_url.trim().is_empty() && !inst.base_url.trim().is_empty() {
        req.base_url = inst.base_url.trim().to_owned();
    }

    // Resolve explicit `extra["cookie"]` and `extra["api_key"]` FIRST so they are never
    // skipped or overwritten by legacy `inst.token`.
    let extra_cookie = pt_extra_str(inst, "cookie");
    let extra_api_key = pt_extra_str(inst, "api_key");
    if !caller_provided_cookie && !extra_cookie.is_empty() {
        req.credentials.cookie = extra_cookie;
    }
    if !caller_provided_api_key && !extra_api_key.is_empty() {
        req.credentials.api_key = extra_api_key;
    }

    let inst_token = inst.token.trim();
    if !inst_token.is_empty() {
        let auth_type = pt_extra_str(inst, "auth_type").to_ascii_lowercase();
        let driver = pt_extra_str(inst, "driver").to_ascii_lowercase();
        let is_api_key_only = hexgate_sources::is_api_key_auth_type(&auth_type)
            || matches!(driver.as_str(), "mteam_api" | "torznab");
        let is_cookie_only = auth_type == "cookie";

        if is_api_key_only {
            // API-key / token-based sites: NEVER copy `inst.token` into `cookie`.
            if !caller_provided_api_key && req.credentials.api_key.trim().is_empty() {
                req.credentials.api_key = inst_token.to_owned();
            }
        } else if is_cookie_only {
            // Cookie-based sites: NEVER copy `inst.token` into `api_key`.
            if !caller_provided_cookie && req.credentials.cookie.trim().is_empty() {
                req.credentials.cookie = inst_token.to_owned();
            }
        } else if !caller_provided_cookie && !caller_provided_api_key {
            // Unspecified auth_type/driver: only fall back `inst.token` when the caller did
            // not explicitly override either credential side (prevents cross-header pollution),
            // and never copy `inst.token` into `api_key` when a Cookie is already configured.
            let has_cookie = !req.credentials.cookie.trim().is_empty();
            let has_api_key = !req.credentials.api_key.trim().is_empty();
            if !has_cookie {
                req.credentials.cookie = inst_token.to_owned();
            }
            if !has_api_key && !has_cookie {
                req.credentials.api_key = inst_token.to_owned();
            }
        }
    }

    if req.credentials.authorization.trim().is_empty() {
        let auth = pt_extra_str(inst, "authorization");
        if !auth.is_empty() {
            req.credentials.authorization = auth;
        }
    }
    if req.credentials.passkey.trim().is_empty() {
        let pk = pt_extra_str(inst, "passkey");
        if !pk.is_empty() {
            req.credentials.passkey = pk;
        }
    }
    if req.credentials.rss_url.trim().is_empty() {
        let rss = pt_extra_str(inst, "rss_url");
        if !rss.is_empty() {
            req.credentials.rss_url = rss;
        }
    }
    if req.credentials.user_agent.trim().is_empty() {
        let ua = pt_extra_str(inst, "user_agent");
        if !ua.is_empty() {
            req.credentials.user_agent = ua;
        }
    }
}

async fn preview_custom_pt_adapter_by_id(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<AdapterPreviewReq>>,
) -> Response {
    let norm_id = id.trim().to_ascii_lowercase();
    let row = match state.store.get_custom_pt_adapter(&norm_id).await {
        Ok(Some(r)) => r,
        Ok(None) => return api_err(StatusCode::NOT_FOUND, format!("adapter not found: {id}")),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let pkg = match parse_package_json(row.package_json.as_bytes()) {
        Ok(p) => p,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let mut req = body.map(|b| b.0).unwrap_or_default();
    merge_flat_preview_credentials(&mut req);

    let matched_inst = find_matched_pt_instance_for_adapter(&state, &pkg.id);

    // Always fill missing metadata (`base_url`, `passkey`, `rss_url`, `user_agent`,
    // `authorization`) and missing-side credentials from the matched PT instance while
    // respecting any caller-provided partial overrides without cross-header token pollution.
    if let Some(ref inst) = matched_inst {
        apply_instance_fallback_credentials_for_adapter_preview(inst, &mut req);
    }

    let stored_settings = parse_adapter_settings_json(&row.settings_json);
    run_adapter_preview(
        &state,
        &pkg,
        req,
        Some(stored_settings),
        matched_inst.as_ref(),
    )
    .await
}

#[cfg(test)]
fn test_allowed_local_preview_states() -> &'static std::sync::Mutex<HashSet<usize>> {
    static ALLOWED: std::sync::OnceLock<std::sync::Mutex<HashSet<usize>>> =
        std::sync::OnceLock::new();
    ALLOWED.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

#[cfg(test)]
fn allow_http_local_ports_for_preview(state: &AppState) -> bool {
    let key = std::sync::Arc::as_ptr(&state.config) as usize;
    test_allowed_local_preview_states()
        .lock()
        .map(|set| set.contains(&key))
        .unwrap_or(false)
}

#[cfg(not(test))]
fn allow_http_local_ports_for_preview(_state: &AppState) -> bool {
    false
}

fn build_pt_adapter_preview_http_client(
    state: &AppState,
    matched_inst: Option<&PluginInstanceConfig>,
    target_url: &str,
) -> Option<reqwest::Client> {
    let allow_local = allow_http_local_ports_for_preview(state);
    // Preview runs with `allow_http_local_ports: false` in production; never bypass proxy to reach private/local URLs.
    if !allow_local && hexgate_core::is_private_or_local_url(target_url) {
        return None;
    }
    let global_proxy = state.config.read().system.proxy.clone();
    let effective_proxy = match matched_inst {
        Some(inst) => effective_proxy_for_pt_rss(inst, target_url, &global_proxy),
        None => None,
    };
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15));
    if let Some(inst) = matched_inst
        && inst.insecure_tls
    {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder = hexgate_drivers::apply_optional_proxy(builder, effective_proxy.as_deref());
    builder.build().ok()
}

async fn run_adapter_preview(
    state: &AppState,
    pkg: &AdapterPackage,
    mut req: AdapterPreviewReq,
    stored_settings: Option<BTreeMap<String, String>>,
    matched_inst: Option<&PluginInstanceConfig>,
) -> Response {
    if let Some(settings) = stored_settings {
        for (k, v) in settings {
            req.credentials.settings.entry(k).or_insert(v);
        }
    }
    let op = {
        let trimmed = req.operation.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            "latest".to_owned()
        } else {
            trimmed
        }
    };
    let input = ExecutionInput {
        query: req.query.trim().to_owned(),
        imdb_id: req.imdb_id.trim().to_owned(),
        tmdb_id: req.tmdb_id,
        media_type: req.media_type.trim().to_owned(),
        page: req.page,
        max_pages: 1,
        limit: req.limit,
        torrent_id: String::new(),
        download_url: String::new(),
    };
    let opts = RuntimeOptions {
        base_url: req.base_url.trim().to_owned(),
        credentials: req.credentials,
        timeout: Duration::from_secs(15),
        allow_http_local_ports: allow_http_local_ports_for_preview(state),
    };
    let effective_target = if !opts.base_url.is_empty() {
        opts.base_url.clone()
    } else {
        pkg.primary_base_url()
    };
    let preview_http = build_pt_adapter_preview_http_client(state, matched_inst, &effective_target);
    let started = Instant::now();
    // Strictly read-only: `execute_preview_with_http_client` blocks `"download"` with `HexError::RiskBlocked`
    let result = execute_preview_with_http_client(pkg, &op, &input, &opts, preview_http).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(AdapterPreviewResult::Profile { profile }) => api_ok(json!({
            "ok": true,
            "operation": op,
            "duration_ms": duration_ms,
            "profile": profile,
        })),
        Ok(AdapterPreviewResult::Items {
            operation,
            items,
            truncated,
        }) => api_ok(json!({
            "ok": true,
            "operation": operation,
            "duration_ms": duration_ms,
            "count": items.len(),
            "truncated": truncated,
            "items": items,
        })),
        Err(HexError::RiskBlocked(msg)) => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "error": msg,
                "duration_ms": duration_ms,
            })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": err.to_string(),
                "duration_ms": duration_ms,
            })),
        )
            .into_response(),
    }
}

async fn delete_custom_pt_adapter(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let norm_id = id.trim().to_ascii_lowercase();
    match state.store.delete_custom_pt_adapter(&norm_id).await {
        Ok(0) => api_err(StatusCode::NOT_FOUND, "adapter not found"),
        Ok(n) => {
            let _ = state.sync_custom_pt_adapters_runtime().await;
            state.events.publish(
                "subscriptions",
                json!({
                    "action": "custom_pt_adapter_deleted",
                    "id": norm_id,
                }),
            );
            api_ok(json!({
                "deleted": n,
                "id": norm_id,
                "message": "已删除自定义站点适配包",
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn mask_secret_preview(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 8 {
        return "****".to_owned();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}

fn build_pt_cookie_sync_config_view(cfg: &hexgate_core::HexgateConfig) -> Value {
    let sc = &cfg.pt_cookie_sync;
    let masked = cfg.masked_for_api().pt_cookie_sync;
    let last_sync = LAST_PT_COOKIE_SYNC.read().clone();
    json!({
        "cookiecloud_enabled": sc.cookiecloud_enabled,
        "cookiecloud_url": sc.cookiecloud_url,
        "cookiecloud_uuid": sc.cookiecloud_uuid,
        "cookiecloud_password": masked.cookiecloud_password,
        "cookiecloud_has_password": !sc.cookiecloud_password.trim().is_empty(),
        "cookiecloud_interval_min": sc.effective_cookiecloud_interval_min(),
        "cookiecloud_auto_create": sc.cookiecloud_auto_create,
        "cookiecloud_user_agent": sc.cookiecloud_user_agent,
        "cookiecloud_use_proxy": sc.cookiecloud_use_proxy,
        "extension_sync_token": masked.extension_sync_token,
        "extension_has_token": !sc.extension_sync_token.trim().is_empty(),
        "extension_token_preview": mask_secret_preview(&sc.extension_sync_token),
        "extension_auto_create": sc.extension_auto_create,
        "pt_search_mode": cfg.subscription.effective_pt_search_mode(),
        "pt_fallback_24h_enabled": cfg.subscription.pt_fallback_24h_enabled,
        "pt_verify_rss_metadata": cfg.subscription.effective_pt_verify_rss_metadata(),
        "feed_poll_interval_minutes": cfg.subscription.effective_feed_poll_interval_minutes(),
        "extension_endpoints": {
            "ping": "/api/pt/extension/ping",
            "sites": "/api/pt/extension/sites",
            "cookies": "/api/pt/extension/cookies",
        },
        "last_sync": last_sync,
    })
}

async fn get_pt_cookie_sync_config(_auth: AdminAuth, State(state): State<AppState>) -> Json<Value> {
    let cfg = state.config.read().clone();
    Json(json!({ "data": build_pt_cookie_sync_config_view(&cfg) }))
}

#[derive(Deserialize, Default)]
struct PutPtCookieSyncConfigReq {
    #[serde(default)]
    cookiecloud_enabled: Option<bool>,
    #[serde(default)]
    cookiecloud_url: Option<String>,
    #[serde(default)]
    cookiecloud_uuid: Option<String>,
    #[serde(default)]
    cookiecloud_password: Option<String>,
    #[serde(default)]
    cookiecloud_interval_min: Option<u64>,
    #[serde(default)]
    cookiecloud_auto_create: Option<bool>,
    #[serde(default)]
    cookiecloud_user_agent: Option<String>,
    #[serde(default, alias = "use_proxy")]
    cookiecloud_use_proxy: Option<bool>,
    #[serde(default)]
    extension_auto_create: Option<bool>,
    #[serde(default)]
    extension_sync_token: Option<String>,
    #[serde(default)]
    pt_search_mode: Option<String>,
    #[serde(default)]
    pt_fallback_24h_enabled: Option<bool>,
    #[serde(default)]
    pt_verify_rss_metadata: Option<bool>,
    #[serde(default)]
    feed_poll_interval_minutes: Option<u64>,
}

async fn put_pt_cookie_sync_config(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let payload = match raw.get("data") {
        Some(inner) if inner.is_object() => inner.clone(),
        _ => raw,
    };
    let req: PutPtCookieSyncConfigReq = match serde_json::from_value(payload) {
        Ok(c) => c,
        Err(e) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("invalid pt_cookie_sync config: {e}"),
            );
        }
    };
    let mut next = state.config.read().clone();
    {
        let sc = &mut next.pt_cookie_sync;
        if let Some(v) = req.cookiecloud_enabled {
            sc.cookiecloud_enabled = v;
        }
        if let Some(v) = req.cookiecloud_url {
            sc.cookiecloud_url = v.trim().trim_end_matches('/').to_owned();
        }
        if let Some(v) = req.cookiecloud_uuid {
            sc.cookiecloud_uuid = v.trim().to_owned();
        }
        if let Some(v) = req.cookiecloud_password {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !is_secret_mask_sentinel(trimmed) {
                sc.cookiecloud_password = trimmed.to_owned();
            }
        }
        if let Some(v) = req.cookiecloud_interval_min {
            sc.cookiecloud_interval_min = v;
            sc.cookiecloud_interval_min = sc.effective_cookiecloud_interval_min();
        }
        if let Some(v) = req.cookiecloud_auto_create {
            sc.cookiecloud_auto_create = v;
        }
        if let Some(v) = req.cookiecloud_user_agent {
            sc.cookiecloud_user_agent = v.trim().to_owned();
        }
        if let Some(v) = req.cookiecloud_use_proxy {
            sc.cookiecloud_use_proxy = v;
        }
        if let Some(v) = req.extension_auto_create {
            sc.extension_auto_create = v;
        }
        if let Some(v) = req.extension_sync_token {
            let trimmed = v.trim();
            if !trimmed.is_empty() && !is_secret_mask_sentinel(trimmed) {
                sc.extension_sync_token = trimmed.to_owned();
            }
        }
    }
    // Preserve all 4 PT strategy fields on `config.subscription` matching Go `putPTCookieSyncConfigHandler`.
    if let Some(mode) = req.pt_search_mode {
        next.subscription.pt_search_mode = match mode.trim().to_ascii_lowercase().as_str() {
            "initial_then_rss" => "initial_then_rss".to_owned(),
            "rss_only" => "rss_only".to_owned(),
            "always_active" => "always_active".to_owned(),
            _ => "initial_then_rss".to_owned(),
        };
    }
    if let Some(v) = req.pt_fallback_24h_enabled {
        next.subscription.pt_fallback_24h_enabled = v;
    }
    if let Some(v) = req.pt_verify_rss_metadata {
        next.subscription.pt_verify_rss_metadata = Some(v);
    }
    if let Some(iv) = req.feed_poll_interval_minutes
        && iv > 0
    {
        next.subscription.feed_poll_interval_minutes = iv.min(1440);
    }
    next.subscription.pt_cookie_sync = Some(next.pt_cookie_sync.clone());

    let view = build_pt_cookie_sync_config_view(&next);
    match state.persist_config(None, next) {
        Ok(rev) => api_ok(json!({
            "saved": true,
            "revision": rev,
            "message": "PT 同步与找种策略已保存",
            "data": view,
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct RunPtCookieSyncReq {
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    auto_create: Option<bool>,
    #[serde(default, alias = "url")]
    cookiecloud_url: String,
    #[serde(default, alias = "uuid")]
    cookiecloud_uuid: String,
    #[serde(default, alias = "password")]
    cookiecloud_password: String,
    #[serde(default, alias = "user_agent")]
    cookiecloud_user_agent: String,
    #[serde(default, alias = "use_proxy")]
    cookiecloud_use_proxy: Option<bool>,
}

fn effective_proxy_for_cookiecloud<'a>(
    cc_url: &str,
    use_proxy: bool,
    global_proxy: &'a str,
) -> Option<&'a str> {
    if use_proxy {
        let gp = global_proxy.trim();
        return (!gp.is_empty()).then_some(gp);
    }
    if crate::state::is_private_or_local_base_url(cc_url) {
        return Some("direct");
    }
    None
}

async fn run_pt_cookie_sync(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<RunPtCookieSyncReq>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    let (sync_cfg, proxy) = {
        let cfg = state.config.read();
        (cfg.pt_cookie_sync.clone(), cfg.system.proxy.clone())
    };

    let cc_url = if !req.cookiecloud_url.trim().is_empty() {
        req.cookiecloud_url.trim().to_owned()
    } else {
        sync_cfg.cookiecloud_url.trim().to_owned()
    };
    let cc_uuid = if !req.cookiecloud_uuid.trim().is_empty() {
        req.cookiecloud_uuid.trim().to_owned()
    } else {
        sync_cfg.cookiecloud_uuid.trim().to_owned()
    };
    let cc_password = if !req.cookiecloud_password.trim().is_empty()
        && !is_secret_mask_sentinel(&req.cookiecloud_password)
    {
        req.cookiecloud_password.trim().to_owned()
    } else {
        sync_cfg.cookiecloud_password.trim().to_owned()
    };
    let ua_override = if !req.cookiecloud_user_agent.trim().is_empty() {
        Some(req.cookiecloud_user_agent.trim().to_owned())
    } else if !sync_cfg.cookiecloud_user_agent.trim().is_empty() {
        Some(sync_cfg.cookiecloud_user_agent.trim().to_owned())
    } else {
        None
    };
    let auto_create = req.auto_create.unwrap_or(sync_cfg.cookiecloud_auto_create);
    let use_proxy = req
        .cookiecloud_use_proxy
        .unwrap_or(sync_cfg.cookiecloud_use_proxy);

    let effective_proxy = effective_proxy_for_cookiecloud(&cc_url, use_proxy, &proxy);
    let payload = match fetch_cookiecloud(&cc_url, &cc_uuid, &cc_password, effective_proxy).await {
        Ok(p) => p,
        Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    };

    let before_instances = state.config.read().plugins.instances.clone();
    let mut simulated = state.config.read().clone();
    let report = sync_cookies_to_pt_instances(
        &mut simulated.plugins.instances,
        &payload,
        auto_create,
        ua_override.as_deref(),
        None,
    );

    let after_instances = simulated.plugins.instances.clone();
    let mut summary = build_pt_cookie_sync_report_json(
        "cookiecloud",
        req.dry_run,
        &before_instances,
        &after_instances,
        &report,
        &payload,
    );
    let actual_changed = summary.get("updated").and_then(Value::as_u64).unwrap_or(0)
        + summary.get("created").and_then(Value::as_u64).unwrap_or(0)
        > 0;

    // Strictly honor `dry_run: true` as preview: NEVER mutate or persist `config.yaml`!
    let mut rss_discovered_count = 0usize;
    if !req.dry_run {
        if actual_changed {
            if let Err(e) = state.persist_config(None, simulated) {
                return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
            mark_pt_cookies_updated(&state, &before_instances, &after_instances).await;
        }
        // Trigger synchronous PT RSS auto-discovery for synced instances missing passkey/auto_rss_url (Go parity).
        let auto_fill_ids = collect_sync_autofill_instance_ids(&summary);
        let filled = if !auto_fill_ids.is_empty() {
            autofill_pt_rss_for_instances(&state, &auto_fill_ids, false).await
        } else {
            HashMap::new()
        };
        rss_discovered_count = filled.len();
        annotate_sync_summary_with_rss_autofill(&mut summary, &filled);

        *LAST_PT_COOKIE_SYNC.write() = Some(summary.clone());
        let _ = state
            .store
            .put_user_preference("pt_cookie_sync", "last_run", &summary.to_string())
            .await;
    }

    let domain_count = payload.cookie_data.len();
    let updated = summary.get("updated").and_then(Value::as_u64).unwrap_or(0);
    let created = summary.get("created").and_then(Value::as_u64).unwrap_or(0);
    api_ok(json!({
        "synced": !req.dry_run,
        "dry_run": req.dry_run,
        "domains": domain_count,
        "update_time": payload.update_time,
        "updated": updated,
        "created": created,
        "rss_discovered_count": rss_discovered_count,
        "updated_instances": report.matched_sites,
        "report": report,
        "data": summary,
    }))
}

async fn rotate_pt_ext_token(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let tok = format!("hgpt_{}", Uuid::new_v4().simple());
    let mut next = state.config.read().clone();
    next.pt_cookie_sync.extension_sync_token = tok.clone();
    next.subscription.pt_cookie_sync = Some(next.pt_cookie_sync.clone());
    match state.persist_config(None, next) {
        Ok(_) => {
            let preview = mask_secret_preview(&tok);
            api_ok(json!({
                "token": tok,
                "token_preview": preview,
                "data": { "token": tok, "token_preview": preview },
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn revoke_pt_ext_token(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let mut next = state.config.read().clone();
    next.pt_cookie_sync.extension_sync_token.clear();
    next.subscription.pt_cookie_sync = Some(next.pt_cookie_sync.clone());
    match state.persist_config(None, next) {
        Ok(_) => api_ok(json!({
            "revoked": true,
            "message": "浏览器扩展同步令牌已吊销",
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Full Downloader Management Routes (P0-15: qBittorrent & Transmission + External UDS)
// =============================================================================

fn manifest_str_field(manifest: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = manifest
            .get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return s.to_owned();
        }
    }
    if let Some(defaults) = manifest.get("defaults").and_then(Value::as_object) {
        for k in keys {
            if let Some(s) = defaults
                .get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return s.to_owned();
            }
        }
    }
    String::new()
}

fn instance_first_extra_str(inst: &PluginInstanceConfig, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = inst
            .extra
            .get(*k)
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            return s;
        }
    }
    String::new()
}

async fn list_downloaders(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let instances = state.config.read().plugins.instances.clone();
    let known_ext_plugins = state.plugin_host.list_known_external_plugins();
    let ext_manifests_by_id: HashMap<String, Value> = known_ext_plugins
        .iter()
        .map(|snap| (normalize_plugin_id(&snap.id), snap.manifest.clone()))
        .collect();
    let ext_downloader_types: HashSet<String> = known_ext_plugins
        .iter()
        .filter(|snap| snap.category.trim().eq_ignore_ascii_case("downloader"))
        .map(|snap| normalize_plugin_id(&snap.id))
        .collect();
    let instances_by_id: HashMap<String, &PluginInstanceConfig> = instances
        .iter()
        .map(|i| (i.id.trim().to_ascii_lowercase(), i))
        .collect();

    let mut items = Vec::new();
    let mut seen = HashSet::new();

    for inst in instances.iter().filter(|i| {
        let kind_norm = normalize_plugin_id(&i.plugin_type);
        matches!(
            kind_norm.as_str(),
            "qbittorrent" | "qb" | "transmission" | "tr"
        ) || i.category.trim().eq_ignore_ascii_case("downloader")
            || ext_downloader_types.contains(&kind_norm)
            || state.downloaders.contains_key(&i.id)
    }) {
        seen.insert(inst.id.clone());
        let registered = state.downloaders.contains_key(&inst.id);
        let kind_norm = normalize_plugin_id(&inst.plugin_type);
        let manifest = ext_manifests_by_id.get(&kind_norm);
        let name = if !inst.name.trim().is_empty() {
            inst.name.trim().to_owned()
        } else if let Some(m) = manifest {
            let mn = manifest_str_field(m, &["display_name", "name"]);
            if !mn.is_empty() { mn } else { inst.id.clone() }
        } else {
            inst.id.clone()
        };
        let base_url = if !inst.base_url.trim().is_empty() {
            inst.base_url.trim().to_owned()
        } else {
            let from_extra =
                instance_first_extra_str(inst, &["base_url", "rpc_url", "url", "endpoint"]);
            if !from_extra.is_empty() {
                from_extra
            } else if let Some(m) = manifest {
                manifest_str_field(m, &["default_base_url", "base_url", "rpc_url"])
            } else {
                String::new()
            }
        };
        let default_save_path = {
            let from_extra = instance_first_extra_str(
                inst,
                &["default_save_path", "save_path", "download_dir", "dir"],
            );
            if !from_extra.is_empty() {
                from_extra
            } else if let Some(m) = manifest {
                manifest_str_field(m, &["default_save_path", "save_path", "download_dir"])
            } else {
                String::new()
            }
        };
        let default_category = instance_first_extra_str(inst, &["default_category", "category"]);
        let mut entry_json = json!({
            "id": inst.id,
            "name": name,
            "kind": inst.plugin_type,
            "enabled": inst.enabled,
            "registered": registered,
            "base_url": base_url,
            "default_save_path": default_save_path,
            "default_category": default_category,
        });
        if let Some(m) = manifest
            && let Some(caps) = m.get("capabilities").filter(|v| v.is_array())
            && let Some(obj) = entry_json.as_object_mut()
        {
            obj.insert("capabilities".into(), caps.clone());
        }
        items.push(entry_json);
    }

    // Include dynamically injected downloaders (e.g., tests or runtime UDS plugins without config entry)
    for entry in state.downloaders.iter() {
        if seen.insert(entry.key().clone()) {
            let dl_id = entry.key();
            let dl_kind = entry.value().kind();
            let inst_opt = instances_by_id
                .get(&dl_id.trim().to_ascii_lowercase())
                .copied();
            let manifest = ext_manifests_by_id
                .get(&normalize_plugin_id(dl_kind))
                .or_else(|| ext_manifests_by_id.get(&normalize_plugin_id(dl_id)));
            let name = inst_opt
                .map(|i| i.name.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    manifest
                        .map(|m| manifest_str_field(m, &["display_name", "name"]))
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| dl_id.clone());
            let base_url = inst_opt
                .map(|i| {
                    if !i.base_url.trim().is_empty() {
                        i.base_url.trim().to_owned()
                    } else {
                        instance_first_extra_str(i, &["base_url", "rpc_url", "url", "endpoint"])
                    }
                })
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    manifest
                        .map(|m| {
                            manifest_str_field(m, &["default_base_url", "base_url", "rpc_url"])
                        })
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
            let default_save_path = inst_opt
                .map(|i| {
                    instance_first_extra_str(
                        i,
                        &["default_save_path", "save_path", "download_dir", "dir"],
                    )
                })
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    manifest
                        .map(|m| {
                            manifest_str_field(
                                m,
                                &["default_save_path", "save_path", "download_dir"],
                            )
                        })
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
            let default_category = inst_opt
                .map(|i| instance_first_extra_str(i, &["default_category", "category"]))
                .unwrap_or_default();
            let mut entry_json = json!({
                "id": dl_id,
                "name": name,
                "kind": dl_kind,
                "enabled": inst_opt.map(|i| i.enabled).unwrap_or(true),
                "registered": true,
                "base_url": base_url,
                "default_save_path": default_save_path,
                "default_category": default_category,
            });
            if let Some(m) = manifest
                && let Some(caps) = m.get("capabilities").filter(|v| v.is_array())
                && let Some(obj) = entry_json.as_object_mut()
            {
                obj.insert("capabilities".into(), caps.clone());
            }
            items.push(entry_json);
        }
    }

    api_ok(json!({
        "downloaders": items,
        "items": items,
        "data": items,
    }))
}

#[derive(Deserialize, Default)]
struct DownloaderTasksQuery {
    #[serde(default)]
    downloader_id: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    q: String,
}

fn normalize_downloader_task_json(t: &hexgate_sources::downloaders::DownloaderTask) -> Value {
    let mut val = serde_json::to_value(t).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        let info_hash = if !t.info_hash.trim().is_empty() {
            t.info_hash.clone()
        } else {
            t.hash.clone()
        };
        obj.insert("info_hash".into(), json!(info_hash));
        if t.download_speed == 0 && t.dlspeed > 0 {
            obj.insert("download_speed".into(), json!(t.dlspeed));
        }
        if t.upload_speed == 0 && t.upspeed > 0 {
            obj.insert("upload_speed".into(), json!(t.upspeed));
        }
        if t.downloaded_bytes == 0 && t.downloaded > 0 {
            obj.insert("downloaded_bytes".into(), json!(t.downloaded));
        }
    }
    val
}

fn resolve_downloader_name(state: &AppState, dl_id: &str) -> String {
    state
        .config
        .read()
        .plugins
        .instances
        .iter()
        .find(|i| i.id.eq_ignore_ascii_case(dl_id))
        .map(|i| {
            if i.name.trim().is_empty() {
                i.id.clone()
            } else {
                i.name.trim().to_owned()
            }
        })
        .unwrap_or_else(|| dl_id.to_owned())
}

async fn list_all_downloader_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DownloaderTasksQuery>,
) -> Response {
    let mut tasks_out = Vec::new();
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let target_filter = q.downloader_id.trim();
    let downloaders: Vec<_> = state
        .downloaders
        .iter()
        .filter_map(|e| {
            let dl_id = e.key().clone();
            let dl_name = resolve_downloader_name(&state, &dl_id);
            if !target_filter.is_empty()
                && !dl_id.eq_ignore_ascii_case(target_filter)
                && !dl_name.eq_ignore_ascii_case(target_filter)
            {
                return None;
            }
            Some((dl_id, dl_name, e.value().clone()))
        })
        .collect();
    let fetched = join_all(
        downloaders
            .into_iter()
            .map(|(dl_id, dl_name, dl)| async move {
                let res = tokio::time::timeout(Duration::from_secs(30), dl.list_tasks()).await;
                (dl_id, dl_name, dl.kind().to_owned(), res)
            }),
    )
    .await;
    for (dl_id, dl_name, dl_kind, res) in fetched {
        match res {
            Ok(Ok(list)) => {
                for t in list {
                    if !matches_task_filter(&t, &q) {
                        continue;
                    }
                    let task_val = normalize_downloader_task_json(&t);
                    tasks_out.push(json!({
                        "downloader_id": dl_id,
                        "downloader_name": dl_name,
                        "downloader_kind": dl_kind,
                        "task": task_val,
                    }));
                }
            }
            Ok(Err(e)) => {
                warnings.push(format!("{dl_name}: {e}"));
                errors.push(json!({ "downloader_id": dl_id, "error": e.to_string() }));
            }
            Err(_) => {
                let msg = "request timed out (30s)".to_owned();
                warnings.push(format!("{dl_name}: {msg}"));
                errors.push(json!({ "downloader_id": dl_id, "error": msg }));
            }
        }
    }
    api_ok(json!({
        "tasks": tasks_out,
        "items": tasks_out,
        "warnings": warnings,
        "errors": errors,
        "data": { "tasks": tasks_out, "warnings": warnings, "errors": errors },
    }))
}

async fn list_single_downloader_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<DownloaderTasksQuery>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    match dl.list_tasks().await {
        Ok(list) => {
            let filtered: Vec<Value> = list
                .iter()
                .filter(|t| matches_task_filter(t, &q))
                .map(normalize_downloader_task_json)
                .collect();
            api_ok(json!({
                "id": id,
                "kind": dl.kind(),
                "tasks": filtered,
                "items": filtered,
                "data": filtered,
            }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

fn matches_task_filter(
    t: &hexgate_sources::downloaders::DownloaderTask,
    q: &DownloaderTasksQuery,
) -> bool {
    if !q.state.trim().is_empty()
        && !t
            .state
            .to_ascii_lowercase()
            .contains(&q.state.trim().to_ascii_lowercase())
    {
        return false;
    }
    if !q.category.trim().is_empty() && !t.category.eq_ignore_ascii_case(q.category.trim()) {
        return false;
    }
    if !q.tag.trim().is_empty()
        && !t
            .tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case(q.tag.trim()))
    {
        return false;
    }
    if !q.q.trim().is_empty() {
        let kw = q.q.trim().to_ascii_lowercase();
        if !t.name.to_ascii_lowercase().contains(&kw)
            && !t.hash.to_ascii_lowercase().contains(&kw)
            && !t.tracker.to_ascii_lowercase().contains(&kw)
        {
            return false;
        }
    }
    true
}

fn path_device_id(path: &FsPath) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| m.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn check_dir_writable(dir: &FsPath) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe_name = format!(".hexgate_landing_probe_{}", Uuid::new_v4().simple());
    let probe_path = dir.join(probe_name);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe_path);
            true
        }
        Err(_) => false,
    }
}

fn local_path_matches_prefix(candidate: &str, root: &str) -> bool {
    let c = candidate.trim().trim_end_matches('/');
    let r = root.trim().trim_end_matches('/');
    if c.is_empty() || r.is_empty() {
        return false;
    }
    c == r || c.starts_with(&format!("{r}/")) || r.starts_with(&format!("{c}/"))
}

fn collect_upload_and_organizer_coverage(
    cfg: &hexgate_core::HexgateConfig,
    local_dir: &str,
    staging_dir: &str,
) -> (Vec<String>, Vec<String>) {
    let mut upload_tasks = Vec::new();
    for (idx, ut) in cfg.upload.tasks.iter().enumerate() {
        if !ut.enabled {
            continue;
        }
        if local_path_matches_prefix(&ut.local_dir, local_dir)
            || local_path_matches_prefix(&ut.local_dir, staging_dir)
        {
            let label = if ut.name.trim().is_empty() {
                format!("upload#{idx}")
            } else {
                ut.name.trim().to_owned()
            };
            upload_tasks.push(label);
        }
    }

    let mut organizer_tasks = Vec::new();
    for (idx, ot) in cfg.organizer.tasks.iter().enumerate() {
        if !ot.enabled {
            continue;
        }
        let is_local = ot.task_type.trim().eq_ignore_ascii_case("local");
        let covered = if is_local {
            local_path_matches_prefix(&ot.source_path, local_dir)
                || local_path_matches_prefix(&ot.source_path, staging_dir)
        } else {
            // Cloud organizer task covering either configured upload target remote_dir or default_save_dir
            let def_save = cfg.subscription.default_save_dir.trim();
            (!def_save.is_empty() && local_path_matches_prefix(&ot.source_path, def_save))
                || cfg.upload.tasks.iter().any(|ut| {
                    ut.enabled
                        && (local_path_matches_prefix(&ut.local_dir, local_dir)
                            || local_path_matches_prefix(&ut.local_dir, staging_dir))
                        && local_path_matches_prefix(&ot.source_path, &ut.remote_dir)
                })
        };
        if covered {
            let label = if ot.name.trim().is_empty() {
                format!("organizer#{idx}")
            } else {
                ot.name.trim().to_owned()
            };
            organizer_tasks.push(label);
        }
    }
    (upload_tasks, organizer_tasks)
}

fn is_downloader_plugin_instance(state: &AppState, inst: &PluginInstanceConfig) -> bool {
    inst.normalized_category() == "downloader"
        || matches!(
            inst.plugin_type.trim().to_ascii_lowercase().as_str(),
            "qbittorrent" | "qb" | "transmission" | "tr"
        )
        || state
            .plugin_host
            .resolve_external_category(&inst.plugin_type)
            .as_deref()
            == Some("downloader")
}

async fn evaluate_downloader_landing_health(state: &AppState) -> Value {
    let cfg = state.config.read().clone();
    let default_save_dir = cfg.subscription.default_save_dir.clone();
    let explicit_staging = cfg.subscription.staging_dir.trim().to_owned();
    let explicit_stage_dev = if !explicit_staging.is_empty() {
        let _ = std::fs::create_dir_all(&explicit_staging);
        path_device_id(FsPath::new(&explicit_staging))
    } else {
        None
    };

    // Build effective path mappings list matching Go `effectiveDownloaderPathMappings`
    let mappings = crate::scheduler::effective_downloader_path_mappings(&cfg);

    // Collect unique configured + dynamically registered downloaders
    struct DlTarget {
        id: String,
        name: String,
        kind: String,
        enabled: bool,
        default_save_path: String,
        local_save_path: String,
        client: Option<Arc<dyn DownloaderClient>>,
    }
    let mut targets: Vec<DlTarget> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    for inst in &cfg.plugins.instances {
        if !is_downloader_plugin_instance(state, inst) {
            continue;
        }
        let id = inst.id.trim().to_owned();
        if id.is_empty() || !seen_ids.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let client = state.downloaders.get(&id).map(|e| e.value().clone());
        targets.push(DlTarget {
            name: if inst.name.trim().is_empty() {
                id.clone()
            } else {
                inst.name.trim().to_owned()
            },
            kind: inst.plugin_type.clone(),
            enabled: inst.enabled,
            default_save_path: pt_extra_str(inst, "default_save_path")
                .trim_end_matches('/')
                .to_owned(),
            local_save_path: pt_extra_str(inst, "local_save_path")
                .trim_end_matches('/')
                .to_owned(),
            id,
            client,
        });
    }
    for entry in state.downloaders.iter() {
        let id = entry.key().clone();
        if seen_ids.insert(id.to_ascii_lowercase()) {
            targets.push(DlTarget {
                name: id.clone(),
                kind: entry.value().kind().to_owned(),
                enabled: true,
                default_save_path: String::new(),
                local_save_path: String::new(),
                id,
                client: Some(entry.value().clone()),
            });
        }
    }

    let mut checks = Vec::new();
    let mut dl_entries = Vec::new();
    let mut connected_count = 0usize;
    let mut ready_count = 0usize;
    let mut covered_mapping_keys: HashSet<(String, String)> = HashSet::new();

    for t in &targets {
        // Short-timeout connectivity/auth probe
        let (connected, version, free_space_bytes, probed_save_path, probe_error) =
            if let Some(ref cli) = t.client {
                match tokio::time::timeout(
                    Duration::from_millis(1500),
                    cli.get_version_and_free_space(),
                )
                .await
                {
                    Ok(Ok(st)) => (
                        st.ok,
                        st.version,
                        st.free_space_bytes,
                        st.default_save_path.trim().trim_end_matches('/').to_owned(),
                        if st.ok { String::new() } else { st.message },
                    ),
                    Ok(Err(e)) => (false, String::new(), 0, String::new(), e.to_string()),
                    Err(_) => (
                        false,
                        String::new(),
                        0,
                        String::new(),
                        "下载器探活超时（1.5s）".to_owned(),
                    ),
                }
            } else {
                (
                    false,
                    String::new(),
                    0,
                    String::new(),
                    "下载器实例未注册到运行时".to_owned(),
                )
            };

        if connected {
            connected_count += 1;
        }

        // Resolve path mapping(s) for this downloader
        let matching_maps: Vec<&DownloaderPathMapping> = mappings
            .iter()
            .filter(|m| {
                m.downloader_id.trim().is_empty()
                    || m.downloader_id.trim().eq_ignore_ascii_case(&t.id)
            })
            .collect();

        let (remote_pref, local_pref, auto_same_path) = if let Some(first) = matching_maps.first() {
            covered_mapping_keys.insert((
                first.downloader_id.trim().to_ascii_lowercase(),
                first.remote_prefix.trim().to_owned(),
            ));
            (
                first.remote_prefix.trim().trim_end_matches('/').to_owned(),
                first.local_prefix.trim().trim_end_matches('/').to_owned(),
                false,
            )
        } else {
            let eff_remote = if !t.default_save_path.is_empty() {
                t.default_save_path.clone()
            } else {
                probed_save_path.clone()
            };
            let eff_local = if !t.local_save_path.is_empty() {
                t.local_save_path.clone()
            } else {
                eff_remote.clone()
            };
            let same = t.local_save_path.is_empty();
            (eff_remote, eff_local, same)
        };

        let (staging_dir, auto_staging) = if !explicit_staging.is_empty() {
            (explicit_staging.clone(), false)
        } else if !local_pref.is_empty() {
            (
                FsPath::new(&local_pref)
                    .join(".hexgate-staging")
                    .to_string_lossy()
                    .into_owned(),
                true,
            )
        } else {
            ("data/staging".to_owned(), true)
        };

        let local_path = FsPath::new(&local_pref);
        let exists = !local_pref.is_empty() && local_path.is_dir();
        let readable = exists && std::fs::read_dir(local_path).is_ok();
        let writable = exists && check_dir_writable(local_path);
        let same_device = if !readable {
            false
        } else if auto_staging {
            true
        } else {
            match (explicit_stage_dev, path_device_id(local_path)) {
                (Some(s_dev), Some(l_dev)) => s_dev == l_dev,
                _ => false,
            }
        };
        let mapping_ready = !remote_pref.is_empty() && !local_pref.is_empty() && readable;
        let (matching_upload_tasks, matching_organizer_tasks) =
            collect_upload_and_organizer_coverage(&cfg, &local_pref, &staging_dir);
        let upload_task_covered = !matching_upload_tasks.is_empty();
        let organizer_task_covered = !matching_organizer_tasks.is_empty();

        let (status, message) = if !t.enabled {
            ("disabled", "下载器已禁用".to_owned())
        } else if !connected {
            (
                "error",
                format!(
                    "下载器未连通或鉴权失败：{}",
                    if probe_error.is_empty() {
                        "无法连接"
                    } else {
                        probe_error.as_str()
                    }
                ),
            )
        } else if local_pref.is_empty() {
            (
                "warning",
                "已连通但未配置下载目录或路径映射（请填写默认下载目录或本机对应路径）".to_owned(),
            )
        } else if !exists || !readable {
            (
                "error",
                if auto_same_path {
                    format!(
                        "Lux 无法直接访问 {local_pref}；若容器挂载路径不同，请在下载器设置中填写「本机对应路径」"
                    )
                } else {
                    format!("宿主机目录不可见或非目录: {local_pref}")
                },
            )
        } else if !writable {
            (
                "warning",
                format!("目录 {local_pref} 可读但不可写，无法创建硬链暂存目录"),
            )
        } else if !same_device {
            (
                "warning",
                format!(
                    "目录可读但与暂存区 {staging_dir} 跨文件系统（将退化为复制，清空 staging_dir 即可自动同盘硬链）"
                ),
            )
        } else {
            ready_count += 1;
            if auto_same_path {
                (
                    "ok",
                    "下载器已连通，同路径自动就绪（已默认启用同盘硬链暂存，无需额外配置）"
                        .to_owned(),
                )
            } else {
                (
                    "ok",
                    "下载器已连通，映射目录可读可写且同盘硬链就绪".to_owned(),
                )
            }
        };

        dl_entries.push(json!({
            "id": t.id,
            "name": t.name,
            "kind": t.kind,
            "enabled": t.enabled,
            "connected": connected,
            "version": version,
            "free_space_bytes": free_space_bytes,
            "status": status,
        }));

        checks.push(json!({
            "downloader_id": t.id,
            "downloader_name": t.name,
            "kind": t.kind,
            "connected": connected,
            "version": version,
            "free_space_bytes": free_space_bytes,
            "probe_error": probe_error,
            "remote_prefix": remote_pref,
            "local_prefix": local_pref,
            "exists": exists,
            "readable": readable,
            "writable": writable,
            "same_device": same_device,
            "mapping_ready": mapping_ready,
            "staging_dir": staging_dir,
            "upload_task_covered": upload_task_covered,
            "matching_upload_tasks": matching_upload_tasks,
            "organizer_task_covered": organizer_task_covered,
            "matching_organizer_tasks": matching_organizer_tasks,
            "status": status,
            "message": message,
        }));
    }

    // Also include any standalone wildcard/explicit path mappings not yet emitted above
    for m in &cfg.subscription.downloader_path_mappings {
        let key = (
            m.downloader_id.trim().to_ascii_lowercase(),
            m.remote_prefix.trim().to_owned(),
        );
        if covered_mapping_keys.contains(&key) {
            continue;
        }
        let local_pref = m.local_prefix.trim().trim_end_matches('/').to_owned();
        let remote_pref = m.remote_prefix.trim().trim_end_matches('/').to_owned();
        let (staging_dir, auto_staging) = if !explicit_staging.is_empty() {
            (explicit_staging.clone(), false)
        } else if !local_pref.is_empty() {
            (
                FsPath::new(&local_pref)
                    .join(".hexgate-staging")
                    .to_string_lossy()
                    .into_owned(),
                true,
            )
        } else {
            ("data/staging".to_owned(), true)
        };
        let local_path = FsPath::new(&local_pref);
        let exists = !local_pref.is_empty() && local_path.is_dir();
        let readable = exists && std::fs::read_dir(local_path).is_ok();
        let writable = exists && check_dir_writable(local_path);
        let same_device = if !readable {
            false
        } else if auto_staging {
            true
        } else {
            match (explicit_stage_dev, path_device_id(local_path)) {
                (Some(s_dev), Some(l_dev)) => s_dev == l_dev,
                _ => false,
            }
        };
        let (matching_upload_tasks, matching_organizer_tasks) =
            collect_upload_and_organizer_coverage(&cfg, &local_pref, &staging_dir);
        let msg = if !readable {
            format!("宿主机目录不可见或非目录: {local_pref}")
        } else if !writable {
            format!("目录 {local_pref} 可读但不可写")
        } else if same_device {
            "映射目录可读可写且支持同盘硬链".to_owned()
        } else {
            format!("目录可读但与暂存区 {staging_dir} 跨文件系统")
        };
        checks.push(json!({
            "downloader_id": m.downloader_id.trim(),
            "remote_prefix": remote_pref,
            "local_prefix": local_pref,
            "exists": exists,
            "readable": readable,
            "writable": writable,
            "same_device": same_device,
            "mapping_ready": !remote_pref.is_empty() && readable,
            "staging_dir": staging_dir,
            "upload_task_covered": !matching_upload_tasks.is_empty(),
            "matching_upload_tasks": matching_upload_tasks,
            "organizer_task_covered": !matching_organizer_tasks.is_empty(),
            "matching_organizer_tasks": matching_organizer_tasks,
            "status": if readable && writable && same_device { "ok" } else if readable { "warning" } else { "error" },
            "message": msg,
        }));
    }

    let drivers = state.drivers.list();
    let storage_ready = !drivers.is_empty() || state.pool115.primary_driver().is_some();
    let enabled_dl_count = targets.iter().filter(|t| t.enabled).count();
    let healthy = if enabled_dl_count > 0 {
        ready_count == enabled_dl_count
    } else {
        storage_ready
    };

    json!({
        "healthy": healthy,
        "downloader_count": dl_entries.len(),
        "connected_count": connected_count,
        "ready_count": ready_count,
        "checks": checks,
        "downloaders": dl_entries,
        "default_save_dir": default_save_dir,
        "staging_dir": explicit_staging,
        "storage_ready": storage_ready,
        "drivers": drivers,
    })
}

async fn downloader_landing_health(_auth: AdminAuth, State(state): State<AppState>) -> Json<Value> {
    Json(evaluate_downloader_landing_health(&state).await)
}

async fn downloader_status(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    match dl.get_version_and_free_space().await {
        Ok(st) => api_ok(json!({
            "id": id,
            "kind": dl.kind(),
            "ok": st.ok,
            "connected": st.ok,
            "version": st.version,
            "free_space_bytes": st.free_space_bytes,
            "default_save_path": st.default_save_path,
            "message": st.message,
        })),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn downloader_free_space(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    match dl.get_version_and_free_space().await {
        Ok(st) => api_ok(json!({
            "id": id,
            "kind": dl.kind(),
            "ok": st.ok,
            "version": st.version,
            "free_space_bytes": st.free_space_bytes,
            "default_save_path": st.default_save_path,
            "message": st.message,
            "data": st,
        })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

/// Build a JSON payload for `/api/downloaders/{id}/limits` that omits unset optional fields
/// (matching Go `omitempty` so frontend `GlobalLimitsDialog` does not render `"null"`).
fn build_downloader_limits_payload(
    id: &str,
    kind: Option<&str>,
    updated: bool,
    limits: &DownloaderLimits,
) -> Value {
    let mut obj = serde_json::Map::new();
    if updated {
        obj.insert("updated".into(), json!(true));
    }
    obj.insert("id".into(), json!(id));
    if let Some(k) = kind {
        obj.insert("kind".into(), json!(k));
    }
    if let Some(v) = limits.download_bps {
        obj.insert("download_bps".into(), json!(v));
    }
    if let Some(v) = limits.upload_bps {
        obj.insert("upload_bps".into(), json!(v));
    }
    obj.insert("dl_limit".into(), json!(limits.download_bps.unwrap_or(0)));
    obj.insert("up_limit".into(), json!(limits.upload_bps.unwrap_or(0)));
    if let Some(v) = limits.alt_speed {
        obj.insert("alt_speed".into(), json!(v));
    }
    if let Some(v) = limits.max_active_downloads {
        obj.insert("max_active_downloads".into(), json!(v));
    }
    if let Some(v) = limits.max_active_uploads {
        obj.insert("max_active_uploads".into(), json!(v));
    }
    if let Some(v) = limits.max_active_torrents {
        obj.insert("max_active_torrents".into(), json!(v));
    }
    obj.insert("data".into(), json!(limits));
    Value::Object(obj)
}

/// Real qB/TR `get_limits` (eliminates 405 on GET /api/downloaders/:id/limits).
async fn downloader_get_limits(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    match dl.get_limits().await {
        Ok(limits) => api_ok(build_downloader_limits_payload(
            &id,
            Some(dl.kind()),
            false,
            &limits,
        )),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct DownloaderLimitsInput {
    #[serde(default, alias = "dl_limit", alias = "download_limit")]
    download_bps: Option<i64>,
    #[serde(default, alias = "up_limit", alias = "upload_limit")]
    upload_bps: Option<i64>,
    #[serde(default)]
    alt_speed: Option<bool>,
    #[serde(default)]
    max_active_downloads: Option<i32>,
    #[serde(default)]
    max_active_uploads: Option<i32>,
    #[serde(default)]
    max_active_torrents: Option<i32>,
}

/// Real qB/TR `set_limits` (accepts POST & PUT, pushes live speed/queue limits to the daemon).
async fn downloader_set_limits(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<DownloaderLimitsInput>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let limits = DownloaderLimits {
        download_bps: req.download_bps.map(|v| v.max(0)),
        upload_bps: req.upload_bps.map(|v| v.max(0)),
        alt_speed: req.alt_speed,
        max_active_downloads: req.max_active_downloads,
        max_active_uploads: req.max_active_uploads,
        max_active_torrents: req.max_active_torrents,
    };
    match dl.set_limits(&limits).await {
        Ok(applied) => api_ok(build_downloader_limits_payload(&id, None, true, &applied)),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct DetectPathReq {
    #[serde(default, alias = "instance_id", alias = "id")]
    downloader_id: String,
    #[serde(default, rename = "type", alias = "plugin_type", alias = "kind")]
    plugin_type: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    insecure_tls: bool,
    #[serde(default)]
    use_proxy: Option<bool>,
    #[serde(default)]
    extra: BTreeMap<String, Value>,
    #[serde(default)]
    remote_save_path: String,
    #[serde(default)]
    hint_local_dirs: Vec<String>,
    #[serde(default)]
    mount_roots: Vec<String>,
    #[serde(default)]
    exclude_paths: Vec<String>,
    #[serde(default)]
    max_depth: usize,
    #[serde(default)]
    max_probe_dirs: usize,
    #[serde(default)]
    disable_active_probe: bool,
    #[serde(default)]
    auto_save: bool,
}

fn json_extra_str(map: &BTreeMap<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[allow(clippy::too_many_arguments)]
fn build_ephemeral_downloader_client(
    id: &str,
    plugin_type: &str,
    base_url: &str,
    username: &str,
    password: &str,
    default_save_path: String,
    default_category: String,
    insecure_tls: bool,
    proxy_url: Option<&str>,
) -> Result<Arc<dyn DownloaderClient>, String> {
    let kind = plugin_type.trim().to_ascii_lowercase();
    match kind.as_str() {
        "qbittorrent" | "qb" => Ok(Arc::new(
            QBittorrentClient::new(id, base_url, username, password)
                .with_defaults(default_save_path, default_category, insecure_tls)
                .with_proxy(proxy_url),
        )),
        "transmission" | "tr" => Ok(Arc::new(
            TransmissionClient::new(id, base_url, username, password)
                .with_defaults(default_save_path, insecure_tls)
                .with_proxy(proxy_url),
        )),
        "" => Err("下载器类型不能为空".to_owned()),
        other => Err(format!("不支持的下载器类型: {other}")),
    }
}

fn persist_learned_downloader_path_mapping(
    state: &AppState,
    downloader_id: &str,
    remote_prefix: &str,
    local_prefix: &str,
    same_path: bool,
) -> Result<bool, String> {
    let dl_id = downloader_id.trim();
    let rp = remote_prefix.trim().trim_end_matches('/');
    let lp = local_prefix.trim().trim_end_matches('/');
    if rp.is_empty() || (lp.is_empty() && !same_path) {
        return Ok(false);
    }
    let effective_lp = if lp.is_empty() { rp } else { lp };
    let mut next = state.config.read().clone();
    let mut updated_instance = false;

    if !dl_id.is_empty() {
        for inst in &mut next.plugins.instances {
            if !is_downloader_plugin_instance(state, inst) {
                continue;
            }
            if !inst.id.trim().eq_ignore_ascii_case(dl_id)
                && !inst.name.trim().eq_ignore_ascii_case(dl_id)
            {
                continue;
            }
            let cur_remote = pt_extra_str(inst, "default_save_path")
                .trim_end_matches('/')
                .to_owned();
            if cur_remote.is_empty() || cur_remote.eq_ignore_ascii_case(rp) {
                if cur_remote.is_empty() {
                    inst.extra.insert(
                        "default_save_path".into(),
                        serde_yaml_ng::Value::String(rp.to_owned()),
                    );
                }
                if same_path || effective_lp.eq_ignore_ascii_case(rp) {
                    inst.extra.remove("local_save_path");
                } else {
                    inst.extra.insert(
                        "local_save_path".into(),
                        serde_yaml_ng::Value::String(effective_lp.to_owned()),
                    );
                }
                updated_instance = true;
            }
            break;
        }
    }

    if !updated_instance {
        let mut found = false;
        for m in &mut next.subscription.downloader_path_mappings {
            if m.downloader_id.trim().eq_ignore_ascii_case(dl_id)
                && m.remote_prefix
                    .trim()
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(rp)
            {
                m.local_prefix = effective_lp.to_owned();
                found = true;
                break;
            }
        }
        if !found {
            next.subscription
                .downloader_path_mappings
                .push(DownloaderPathMapping {
                    downloader_id: dl_id.to_owned(),
                    remote_prefix: rp.to_owned(),
                    local_prefix: effective_lp.to_owned(),
                    extra: BTreeMap::new(),
                });
        }
    }

    state
        .persist_config(None, next)
        .map_err(|e| e.to_string())?;
    Ok(true)
}

async fn downloader_detect_path_body(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<DetectPathReq>,
) -> Response {
    let id = req.downloader_id.trim().to_owned();
    run_detect_path(state, id, req).await
}

async fn downloader_detect_path_by_id(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<DetectPathReq>>,
) -> Response {
    run_detect_path(state, id, body.map(|b| b.0).unwrap_or_default()).await
}

async fn run_detect_path(state: AppState, mut target_id: String, req: DetectPathReq) -> Response {
    let cfg = state.config.read().clone();
    let saved_inst = if !target_id.is_empty() {
        cfg.plugins
            .instances
            .iter()
            .find(|inst| {
                is_downloader_plugin_instance(&state, inst)
                    && (inst.id.trim().eq_ignore_ascii_case(&target_id)
                        || inst.name.trim().eq_ignore_ascii_case(&target_id))
            })
            .cloned()
    } else {
        None
    };
    if let Some(ref inst) = saved_inst {
        target_id = inst.id.clone();
    }

    let mut remote_save_path = req.remote_save_path.trim().to_owned();
    let mut hint_local_dirs = req.hint_local_dirs.clone();
    if remote_save_path.is_empty() {
        let s = json_extra_str(&req.extra, "default_save_path");
        if !s.is_empty() {
            remote_save_path = s;
        }
    }
    let draft_local = json_extra_str(&req.extra, "local_save_path");
    if !draft_local.is_empty() && !hint_local_dirs.contains(&draft_local) {
        hint_local_dirs.push(draft_local);
    }
    if let Some(ref inst) = saved_inst {
        if remote_save_path.is_empty() {
            let s = pt_extra_str(inst, "default_save_path");
            if !s.is_empty() {
                remote_save_path = s;
            }
        }
        let saved_local = pt_extra_str(inst, "local_save_path");
        if !saved_local.is_empty() && !hint_local_dirs.contains(&saved_local) {
            hint_local_dirs.push(saved_local);
        }
    }

    let mut exclude_paths = req.exclude_paths.clone();
    let data_dir_str = state.data_dir().to_string_lossy().into_owned();
    if !data_dir_str.is_empty() && !exclude_paths.contains(&data_dir_str) {
        exclude_paths.push(data_dir_str);
    }
    for st in &cfg.strm.tasks {
        let d = st.output_dir.trim();
        if !d.is_empty() && !exclude_paths.iter().any(|p| p == d) {
            exclude_paths.push(d.to_owned());
        }
    }

    // Build ephemeral client when caller passes an unsaved draft `base_url`,
    // otherwise resolve the registered or configured downloader instance.
    let mut ephemeral_uds_cleanup: Option<(String, String)> = None;
    let dl: Arc<dyn DownloaderClient> = if !req.base_url.trim().is_empty() {
        let plugin_type = if !req.plugin_type.trim().is_empty() {
            req.plugin_type.trim().to_owned()
        } else if let Some(ref inst) = saved_inst {
            inst.plugin_type.clone()
        } else {
            String::new()
        };
        let password = if req.password.is_empty() || is_secret_mask_sentinel(&req.password) {
            saved_inst
                .as_ref()
                .map(|i| i.password.clone())
                .unwrap_or_default()
        } else {
            req.password.clone()
        };
        let default_cat = {
            let c = json_extra_str(&req.extra, "default_category");
            if !c.is_empty() {
                c
            } else {
                saved_inst
                    .as_ref()
                    .map(|i| pt_extra_str(i, "default_category"))
                    .unwrap_or_default()
            }
        };
        let ephemeral_id = if !target_id.is_empty() {
            target_id.as_str()
        } else if !req.name.trim().is_empty() {
            req.name.trim()
        } else {
            "draft-downloader"
        };
        let global_proxy_opt =
            (!cfg.system.proxy.trim().is_empty()).then_some(cfg.system.proxy.trim());
        let extra_insecure = req
            .extra
            .get("insecure_tls")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let eff_insecure = req.insecure_tls || extra_insecure;
        let mut draft_inst = PluginInstanceConfig {
            id: ephemeral_id.to_owned(),
            plugin_type: plugin_type.clone(),
            base_url: req.base_url.trim().to_owned(),
            username: req.username.trim().to_owned(),
            password: password.clone(),
            insecure_tls: eff_insecure,
            use_proxy: req
                .use_proxy
                .unwrap_or_else(|| saved_inst.as_ref().is_some_and(|i| i.wants_system_proxy())),
            ..Default::default()
        };
        for (k, v) in &req.extra {
            if let Ok(yv) = serde_yaml_ng::to_value(v) {
                draft_inst.extra.insert(k.clone(), yv);
            }
        }
        let norm_plugin_id = normalize_plugin_id(&plugin_type);
        if state
            .plugin_host
            .resolve_external_category(&norm_plugin_id)
            .as_deref()
            == Some("downloader")
        {
            let probe_inst_id = format!("__detect_{}", Uuid::now_v7().simple());
            let cfg_json = crate::state::build_remote_plugin_instance_json(
                &draft_inst,
                &probe_inst_id,
                &norm_plugin_id,
                cfg.system.proxy.trim(),
                Some("downloader"),
            );
            ephemeral_uds_cleanup = Some((norm_plugin_id.clone(), probe_inst_id.clone()));
            let host_policy = Some(Arc::new(state.services.filemanager.host_policies().clone()));
            Arc::new(RemoteDownloaderClient::new(
                state.plugin_host.clone(),
                &norm_plugin_id,
                probe_inst_id,
                cfg_json,
                host_policy,
            ))
        } else {
            let eff_proxy =
                crate::state::resolve_plugin_effective_proxy(&draft_inst, global_proxy_opt);
            match build_ephemeral_downloader_client(
                ephemeral_id,
                &plugin_type,
                req.base_url.trim(),
                req.username.trim(),
                &password,
                remote_save_path.clone(),
                default_cat,
                eff_insecure,
                eff_proxy.as_deref(),
            ) {
                Ok(client) => client,
                Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
            }
        }
    } else if let Some(registered) = (!target_id.is_empty())
        .then(|| crate::scheduler::resolve_downloader(&state, &target_id))
        .flatten()
    {
        registered
    } else if let Some(ref inst) = saved_inst {
        if inst.base_url.trim().is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "下载器连接地址未配置");
        }
        let norm_plugin_id = normalize_plugin_id(&inst.plugin_type);
        if state
            .plugin_host
            .resolve_external_category(&norm_plugin_id)
            .as_deref()
            == Some("downloader")
        {
            let probe_inst_id = format!("__detect_{}", Uuid::now_v7().simple());
            let cfg_json = crate::state::build_remote_plugin_instance_json(
                inst,
                &probe_inst_id,
                &norm_plugin_id,
                cfg.system.proxy.trim(),
                Some("downloader"),
            );
            ephemeral_uds_cleanup = Some((norm_plugin_id.clone(), probe_inst_id.clone()));
            let host_policy = Some(Arc::new(state.services.filemanager.host_policies().clone()));
            Arc::new(RemoteDownloaderClient::new(
                state.plugin_host.clone(),
                &norm_plugin_id,
                probe_inst_id,
                cfg_json,
                host_policy,
            ))
        } else {
            let global_proxy_opt =
                (!cfg.system.proxy.trim().is_empty()).then_some(cfg.system.proxy.trim());
            let eff_proxy = crate::state::resolve_plugin_effective_proxy(inst, global_proxy_opt);
            let eff_insecure = inst.insecure_tls
                || inst
                    .extra
                    .get("insecure_tls")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            match build_ephemeral_downloader_client(
                &inst.id,
                &inst.plugin_type,
                inst.base_url.trim(),
                inst.username.trim(),
                &inst.password,
                remote_save_path.clone(),
                pt_extra_str(inst, "default_category"),
                eff_insecure,
                eff_proxy.as_deref(),
            ) {
                Ok(client) => client,
                Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
            }
        }
    } else if target_id.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "请提供下载器连接地址或有效的 instance_id",
        );
    } else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("downloader not found: {target_id}"),
        );
    };

    let opts = PathDetectOptions {
        remote_save_path,
        hint_local_dirs,
        mount_roots: req.mount_roots,
        exclude_paths,
        max_depth: if req.max_depth == 0 { 4 } else { req.max_depth },
        max_probe_dirs: if req.max_probe_dirs == 0 {
            32
        } else {
            req.max_probe_dirs
        },
        disable_active_probe: req.disable_active_probe,
        ..Default::default()
    };

    let detect_res = detect_path_mapping(dl.as_ref(), &opts).await;
    if let Some((plugin_id, probe_inst_id)) = ephemeral_uds_cleanup
        && let Ok((client, _)) = state.plugin_host.ensure_client(&plugin_id).await
    {
        let _ = client.delete_instance(&probe_inst_id).await;
    }

    match detect_res {
        Ok(res) => {
            let mut saved = false;
            if req.auto_save
                && res.detected
                && !target_id.is_empty()
                && let Ok(ok) = persist_learned_downloader_path_mapping(
                    &state,
                    &target_id,
                    &res.remote_save_path,
                    &res.local_save_path,
                    res.same_path,
                )
            {
                saved = ok;
            }
            api_ok(json!({
                "ok": true,
                "id": target_id,
                "saved": saved,
                "data": res,
                "result": res,
            }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, format!("路径自动检测失败: {e}")),
    }
}

#[derive(Deserialize, Default)]
struct AddTorrentJsonReq {
    #[serde(default, alias = "instance_id")]
    downloader_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    kind: String,
    #[serde(default, alias = "magnet")]
    url: String,
    #[serde(default, alias = "urls")]
    magnets: Vec<String>,
    #[serde(default)]
    payload_token: String,
    #[serde(default, alias = "payload_b64", alias = "torrent")]
    torrent_base64: String,
    #[serde(default, alias = "source_id")]
    source_instance_id: String,
    #[serde(default)]
    external_id: String,
    #[serde(default)]
    save_path: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    content_layout: Option<String>,
    #[serde(default)]
    auto_tmm: Option<bool>,
    #[serde(default)]
    upload_limit: Option<i64>,
    #[serde(default)]
    download_limit: Option<i64>,
}

const MAX_DOWNLOADER_TORRENT_FETCH_BYTES: usize = 8 * 1024 * 1024;

pub(crate) enum DownloaderFetchedPayload {
    Torrent {
        bytes: Vec<u8>,
        meta: TorrentMetadata,
    },
    Magnet {
        url: String,
        info_hash: String,
    },
}

fn redeem_submitted_url(state: &AppState, raw: &str) -> Result<(String, bool), String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("hexgate-payload://") {
        state
            .resolve_payload_token(trimmed)
            .map(|u| (u, true))
            .ok_or_else(|| "PT 下载令牌已过期或无效，请重新搜索获取".to_owned())
    } else {
        Ok((trimmed.to_owned(), false))
    }
}

fn plugin_extra_str(inst: &PluginInstanceConfig, key: &str) -> String {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn is_mteam_plugin_instance(inst: &PluginInstanceConfig) -> bool {
    let kind = inst.plugin_type.trim().to_ascii_lowercase();
    if !matches!(kind.as_str(), "pt" | "torznab") {
        return false;
    }
    let drv = plugin_extra_str(inst, "driver");
    if drv.eq_ignore_ascii_case(DRIVER_MTEAM_API) {
        return true;
    }
    let site_id = plugin_extra_str(inst, "site_id");
    if !site_id.is_empty()
        && find_pt_preset_by_id(&site_id)
            .is_some_and(|p| p.driver.eq_ignore_ascii_case(DRIVER_MTEAM_API))
    {
        return true;
    }
    if !inst.id.trim().is_empty()
        && find_pt_preset_by_id(inst.id.trim())
            .is_some_and(|p| p.driver.eq_ignore_ascii_case(DRIVER_MTEAM_API))
    {
        return true;
    }
    let haystacks = [
        site_id.to_ascii_lowercase(),
        inst.id.to_ascii_lowercase(),
        inst.name.to_ascii_lowercase(),
        inst.base_url.to_ascii_lowercase(),
        plugin_extra_str(inst, "api_url").to_ascii_lowercase(),
    ];
    haystacks
        .iter()
        .any(|s| s.contains("mteam") || s.contains("m-team"))
}

fn find_plugin_instance_for_downloader_submit<'a>(
    cfg: &'a hexgate_core::HexgateConfig,
    source_id: &str,
    url: &str,
) -> Option<&'a PluginInstanceConfig> {
    let sid = source_id.trim();
    if !sid.is_empty()
        && let Some(inst) = cfg.plugins.instances.iter().find(|i| {
            i.enabled && (i.id.eq_ignore_ascii_case(sid) || i.name.eq_ignore_ascii_case(sid))
        })
    {
        return Some(inst);
    }
    if url.trim().to_ascii_lowercase().starts_with("mteam-id://")
        && let Some(inst) = cfg
            .plugins
            .instances
            .iter()
            .find(|i| i.enabled && is_mteam_plugin_instance(i))
    {
        return Some(inst);
    }
    let parsed_url = reqwest::Url::parse(url.trim()).ok();
    if let Some(ref parsed) = parsed_url
        && let Some(host) = parsed.host_str().map(str::to_ascii_lowercase)
    {
        let is_loopback = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]");
        for inst in cfg.plugins.instances.iter().filter(|i| i.enabled) {
            let api_url = plugin_extra_str(inst, "api_url");
            for candidate_base in [inst.base_url.trim(), api_url.as_str()] {
                if !candidate_base.is_empty()
                    && let Ok(base) = reqwest::Url::parse(candidate_base)
                    && base
                        .host_str()
                        .is_some_and(|h| h.eq_ignore_ascii_case(&host))
                    && (!is_loopback
                        || base.port_or_known_default() == parsed.port_or_known_default())
                {
                    return Some(inst);
                }
            }
        }
    }
    None
}

fn build_pt_source_for_downloader_submit(
    state: &AppState,
    inst: &PluginInstanceConfig,
    state_dir: &FsPath,
    global_proxy: &str,
) -> Option<PtSource> {
    let extra_bool = |key: &str, def: bool| -> bool {
        inst.extra.get(key).and_then(|v| v.as_bool()).unwrap_or(def)
    };
    let proxy_url = effective_proxy_for_pt_source(inst, global_proxy);
    let id = if inst.id.trim().is_empty() {
        inst.name.trim().to_owned()
    } else {
        inst.id.trim().to_owned()
    };
    let driver = {
        let d = plugin_extra_str(inst, "driver");
        if !d.is_empty() {
            d
        } else if inst.plugin_type.trim().eq_ignore_ascii_case("torznab") {
            ptcatalog::DRIVER_TORZNAB.to_owned()
        } else {
            String::new()
        }
    };
    let mut cfg = PtSourceConfig {
        id: id.clone(),
        site_id: {
            let s = plugin_extra_str(inst, "site_id");
            if !s.is_empty() { s } else { id }
        },
        driver,
        auth_type: pt_extra_str(inst, "auth_type"),
        base_url: inst.base_url.clone(),
        api_url: plugin_extra_str(inst, "api_url"),
        token: inst.token.trim().to_owned(),
        cookie: plugin_extra_str(inst, "cookie"),
        api_key: plugin_extra_str(inst, "api_key"),
        passkey: plugin_extra_str(inst, "passkey"),
        rss_url: plugin_extra_str(inst, "rss_url"),
        feed_mode: plugin_extra_str(inst, "feed_mode"),
        auto_confirm_announcement: extra_bool("auto_confirm_announcement", true),
        user_agent: plugin_extra_str(inst, "user_agent"),
        proxy_url,
        insecure_tls: inst.insecure_tls,
        state_dir: Some(state_dir.to_path_buf()),
        site_config_yaml: plugin_extra_str(inst, "site_config_yaml"),
    };
    match state.resolve_custom_pt_adapter_for_instance(inst) {
        Ok(Some((resolved_id, pkg, settings))) => {
            cfg.driver = DRIVER_CUSTOM_SCRIPT.to_owned();
            if cfg.site_id.trim().is_empty() || cfg.site_id.eq_ignore_ascii_case(&cfg.id) {
                cfg.site_id = resolved_id;
            }
            PtSource::from_config_with_custom_adapter(
                cfg,
                Some(pkg),
                settings,
                plugin_extra_str(inst, "authorization"),
            )
            .ok()
        }
        Ok(None) => PtSource::from_config(cfg).ok(),
        Err(_) => None,
    }
}

fn build_anime_source_for_downloader_submit(
    inst: &PluginInstanceConfig,
    global_proxy: &str,
) -> Option<AnimeRssSource> {
    let kind = inst.plugin_type.trim().to_ascii_lowercase();
    let site_hint = {
        let s = plugin_extra_str(inst, "site");
        if !s.is_empty() {
            s
        } else if matches!(kind.as_str(), "mikan" | "nyaa" | "dmhy") {
            kind
        } else {
            "mikan".to_owned()
        }
    };
    let gp = global_proxy.trim();
    let proxy_url =
        crate::state::resolve_plugin_effective_proxy(inst, (!gp.is_empty()).then_some(gp))
            .unwrap_or_default();
    AnimeRssSource::from_config(AnimeRssConfig {
        id: inst.id.clone(),
        site: AnimeSite::parse_str(&site_hint),
        base_url: inst.base_url.clone(),
        custom_rss_url: plugin_extra_str(inst, "custom_rss_url"),
        proxy_url,
        insecure_tls: inst.insecure_tls,
        ..Default::default()
    })
    .ok()
}

fn build_remote_source_instance_json(
    inst: &PluginInstanceConfig,
    id: &str,
    plugin_id: &str,
    global_proxy: &str,
) -> Value {
    crate::state::build_remote_plugin_instance_json(
        inst,
        id,
        plugin_id,
        global_proxy,
        Some("source"),
    )
}

pub(crate) fn resolve_external_uds_source_for_payload(
    state: &AppState,
    cfg: &hexgate_core::HexgateConfig,
    source_id: &str,
    download_url: &str,
    global_proxy: &str,
) -> Option<RemoteSourceClient> {
    let sid = source_id.trim();
    let host_policy = Some(Arc::new(state.services.filemanager.host_policies().clone()));

    // 1. Prefer registered live source in `state.sources` when `source_id` is supplied.
    if !sid.is_empty()
        && let Some(src_entry) = state.sources.get(sid)
    {
        let src = src_entry.value().clone();
        let plugin_id = normalize_plugin_id(src.kind());
        if state
            .plugin_host
            .resolve_external_category(&plugin_id)
            .as_deref()
            == Some("source")
        {
            let inst_id = if src.id().trim().is_empty() {
                sid.to_owned()
            } else {
                src.id().trim().to_owned()
            };
            let cfg_json = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id.eq_ignore_ascii_case(&inst_id) || i.name.eq_ignore_ascii_case(sid))
                .map(|inst| {
                    build_remote_source_instance_json(inst, &inst_id, &plugin_id, global_proxy)
                })
                .unwrap_or_else(|| json!({ "id": inst_id, "type": plugin_id }));
            return Some(RemoteSourceClient::new(
                state.plugin_host.clone(),
                &plugin_id,
                inst_id,
                cfg_json,
                host_policy,
            ));
        }
    }

    // 2. Fallback to matched enabled plugin instance backed by a known external UDS source plugin
    //    (self-healed via RemoteSourceClient -> ensure_client on crash or lazy start).
    if let Some(inst) = find_plugin_instance_for_downloader_submit(cfg, sid, download_url) {
        let plugin_id = normalize_plugin_id(&inst.plugin_type);
        if state
            .plugin_host
            .resolve_external_category(&plugin_id)
            .as_deref()
            == Some("source")
        {
            let inst_id = if inst.id.trim().is_empty() {
                inst.name.trim().to_owned()
            } else {
                inst.id.trim().to_owned()
            };
            let cfg_json =
                build_remote_source_instance_json(inst, &inst_id, &plugin_id, global_proxy);
            return Some(RemoteSourceClient::new(
                state.plugin_host.clone(),
                &plugin_id,
                inst_id,
                cfg_json,
                host_policy,
            ));
        }
    }

    None
}

pub(crate) fn convert_source_payload_to_downloader_payload(
    payload: SourcePayload,
    label: &str,
) -> hexgate_core::Result<DownloaderFetchedPayload> {
    if payload.kind.eq_ignore_ascii_case("magnet") || !payload.magnet.trim().is_empty() {
        let mag = if !payload.magnet.trim().is_empty() {
            payload.magnet
        } else {
            payload.url
        };
        return Ok(DownloaderFetchedPayload::Magnet {
            info_hash: if !payload.info_hash.trim().is_empty() {
                payload.info_hash
            } else {
                extract_magnet_info_hash(&mag).unwrap_or_default()
            },
            url: mag,
        });
    }
    if !payload.payload_b64.trim().is_empty() {
        let bytes = decode_base64_bytes(&payload.payload_b64)
            .map_err(|e| HexError::Parse(format!("{label}返回的种子 Base64 载荷无效: {e}")))?;
        let meta = parse_torrent_metadata(&bytes)?;
        return Ok(DownloaderFetchedPayload::Torrent { bytes, meta });
    }
    if payload
        .url
        .trim()
        .to_ascii_lowercase()
        .starts_with("magnet:?")
    {
        let mag = payload.url.trim().to_owned();
        return Ok(DownloaderFetchedPayload::Magnet {
            info_hash: if !payload.info_hash.trim().is_empty() {
                payload.info_hash
            } else {
                extract_magnet_info_hash(&mag).unwrap_or_default()
            },
            url: mag,
        });
    }
    Err(HexError::Parse(format!("{label}返回的种子载荷为空")))
}

fn effective_proxy_for_generic_torrent_fetch<'a>(
    target_url: &str,
    _global_proxy: &'a str,
) -> Option<&'a str> {
    if crate::state::is_private_or_local_base_url(target_url) {
        return Some("direct");
    }
    None
}

async fn fetch_downloader_torrent_payload(
    state: &AppState,
    source_id: &str,
    external_id: &str,
    download_url: &str,
) -> hexgate_core::Result<DownloaderFetchedPayload> {
    let trimmed = download_url.trim();
    if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        return Ok(DownloaderFetchedPayload::Magnet {
            info_hash: extract_magnet_info_hash(trimmed).unwrap_or_default(),
            url: trimmed.to_owned(),
        });
    }

    let cfg = state.config_snapshot();
    let global_proxy = cfg.system.proxy.trim().to_owned();
    let state_dir = state.data_dir().join("plugins").join("state");

    // 0. D4-P1-7: Prefer registered external UDS source plugins (`/v1/instances/{id}/source/payload`)
    //    FIRST before falling back to ephemeral built-in PT/Anime builders or generic HTTP fetch.
    if let Some(remote_src) =
        resolve_external_uds_source_for_payload(state, &cfg, source_id, trimmed, &global_proxy)
    {
        match remote_src
            .fetch_torrent_payload(external_id, trimmed, false)
            .await
        {
            Ok(payload) => {
                return convert_source_payload_to_downloader_payload(payload, "外置源插件");
            }
            Err(HexError::Unsupported(_)) => {}
            Err(e) => return Err(e),
        }
    }

    // 1. Prefer authoritative built-in plugin-level fetch (handles M-Team API, site cookies, announcement confirm)
    if let Some(inst) = find_plugin_instance_for_downloader_submit(&cfg, source_id, trimmed) {
        let kind = inst.plugin_type.trim().to_ascii_lowercase();
        if matches!(kind.as_str(), "pt" | "torznab")
            && let Some(pt) =
                build_pt_source_for_downloader_submit(state, inst, &state_dir, &global_proxy)
        {
            let payload = pt.fetch_torrent_payload(trimmed, external_id).await?;
            return convert_source_payload_to_downloader_payload(payload, "PT 插件");
        }
        if matches!(kind.as_str(), "anime" | "rss" | "mikan" | "nyaa" | "dmhy")
            && let Some(anime) = build_anime_source_for_downloader_submit(inst, &global_proxy)
        {
            let payload = anime.fetch_torrent_payload(trimmed).await?;
            if payload.kind.eq_ignore_ascii_case("magnet")
                || !payload.magnet.trim().is_empty()
                || !payload.payload_b64.trim().is_empty()
            {
                return convert_source_payload_to_downloader_payload(payload, "番剧源");
            }
        }
    }

    if trimmed.to_ascii_lowercase().starts_with("mteam-id://") {
        return Err(HexError::InvalidInput(
            "未找到已启用的 M-Team PT 插件实例，无法解析 mteam-id:// 种子链接".into(),
        ));
    }

    // 2. Generic HTTP(S) .torrent binary fetch (honoring system proxy, 3xx -> magnet:?, 8 MiB cap)
    let parsed_url = reqwest::Url::parse(trimmed)
        .map_err(|_| HexError::InvalidInput("无效的种子下载 URL".into()))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(HexError::InvalidInput(
            "仅支持 http/https 协议的种子链接".into(),
        ));
    }

    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20));
    let eff_proxy = effective_proxy_for_generic_torrent_fetch(trimmed, &global_proxy);
    builder = hexgate_drivers::apply_optional_proxy(builder, eff_proxy);
    let client = builder
        .build()
        .map_err(|e| HexError::Network(format!("构建下载种子 HTTP 客户端失败: {e}")))?;

    let mut cur_url = trimmed.to_owned();
    for hop in 0..=8 {
        let resp = client
            .get(&cur_url)
            .header("User-Agent", "Hexgate/1.0")
            .send()
            .await
            .map_err(|e| HexError::Network(format!("下载种子文件失败: {e}")))?;
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim();
            if loc.to_ascii_lowercase().starts_with("magnet:?") {
                return Ok(DownloaderFetchedPayload::Magnet {
                    info_hash: extract_magnet_info_hash(loc).unwrap_or_default(),
                    url: loc.to_owned(),
                });
            }
            if hop >= 8 || loc.is_empty() {
                return Err(HexError::upstream(format!(
                    "下载种子重定向过多或缺少 Location (HTTP {status})"
                )));
            }
            cur_url = reqwest::Url::parse(&cur_url)
                .and_then(|b| b.join(loc))
                .map(|u| u.to_string())
                .unwrap_or_else(|_| loc.to_owned());
            continue;
        }
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!("站点拒绝下载种子: HTTP {status}")));
        }
        if status == 429 {
            return Err(HexError::RateLimited(
                "下载种子触发站点限流: HTTP 429".into(),
            ));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!("下载种子失败: HTTP {status}")));
        }
        let raw = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("读取种子响应体失败: {e}")))?;
        if raw.len() > MAX_DOWNLOADER_TORRENT_FETCH_BYTES {
            return Err(HexError::InvalidInput("种子文件超过 8 MiB 安全上限".into()));
        }
        let bytes = raw.to_vec();
        let meta = parse_torrent_metadata(&bytes)?;
        return Ok(DownloaderFetchedPayload::Torrent { bytes, meta });
    }
    Err(HexError::upstream("下载种子失败：重定向未收敛"))
}

async fn submit_url_to_downloader(
    state: &AppState,
    dl: &dyn DownloaderClient,
    raw_url: &str,
    source_id: &str,
    external_id: &str,
    opts: &AddTorrentOptions,
) -> Result<SubmitTorrentResult, (StatusCode, String)> {
    let (resolved, from_payload_token) =
        redeem_submitted_url(state, raw_url).map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    let trimmed = resolved.trim();
    if trimmed.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "下载链接不能为空".into()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("ed2k://") {
        return Err((
            StatusCode::BAD_REQUEST,
            "ED2K 链接不支持推送 BT 下载器，请使用 115 云端离线".into(),
        ));
    }
    if lower.starts_with("magnet:?") {
        return dl
            .add_url_with_options(trimmed, opts)
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()));
    }

    let is_mteam = lower.starts_with("mteam-id://");
    let is_http = lower.starts_with("http://") || lower.starts_with("https://");
    let has_external_uds_source = {
        let cfg = state.config_snapshot();
        resolve_external_uds_source_for_payload(state, &cfg, source_id, trimmed, &cfg.system.proxy)
            .is_some()
    };
    if from_payload_token || is_mteam || is_http || has_external_uds_source {
        let is_authoritative_pt = {
            let cfg = state.config_snapshot();
            from_payload_token
                || is_mteam
                || has_external_uds_source
                || find_plugin_instance_for_downloader_submit(&cfg, source_id, trimmed).is_some_and(
                    |inst| {
                        matches!(
                            inst.plugin_type.trim().to_ascii_lowercase().as_str(),
                            "pt" | "torznab"
                        )
                    },
                )
        };
        return match fetch_downloader_torrent_payload(state, source_id, external_id, trimmed).await
        {
            Ok(DownloaderFetchedPayload::Torrent { bytes, meta }) => {
                match dl.add_torrent_bytes(&bytes, opts).await {
                    Ok(mut res) => {
                        if res.info_hash.trim().is_empty() && !meta.info_hash.trim().is_empty() {
                            res.info_hash = meta.info_hash.trim().to_ascii_lowercase();
                        }
                        if res.name.trim().is_empty() && !meta.name.trim().is_empty() {
                            res.name = meta.name;
                        }
                        Ok(res)
                    }
                    Err(HexError::Unsupported(_)) if !is_authoritative_pt => dl
                        .add_url_with_options(trimmed, opts)
                        .await
                        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string())),
                    Err(e) => Err((StatusCode::BAD_GATEWAY, e.to_string())),
                }
            }
            Ok(DownloaderFetchedPayload::Magnet {
                url: mag,
                info_hash,
            }) => match dl.add_url_with_options(&mag, opts).await {
                Ok(mut res) => {
                    if res.info_hash.trim().is_empty() && !info_hash.trim().is_empty() {
                        res.info_hash = info_hash.trim().to_ascii_lowercase();
                    }
                    Ok(res)
                }
                Err(e) => Err((StatusCode::BAD_GATEWAY, e.to_string())),
            },
            Err(e) => Err((StatusCode::BAD_GATEWAY, format!("拉取种子载荷失败: {e}"))),
        };
    }

    dl.add_url_with_options(trimmed, opts)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))
}

fn clean_opt_nonempty(v: Option<String>) -> Option<String> {
    v.and_then(|s| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_owned())
    })
}

fn clean_opt_positive(v: Option<i64>) -> Option<i64> {
    v.filter(|&n| n > 0)
}

async fn downloader_submit_body(
    _auth: AdminAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let parsed_id = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| {
            v.get("downloader_id")
                .or_else(|| v.get("instance_id"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
        })
        .filter(|s| !s.is_empty());

    let id = match parsed_id {
        Some(id) => id,
        None => {
            if let Some(dl) = crate::scheduler::resolve_downloader(&state, "") {
                dl.id().to_owned()
            } else {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    "downloader_id is required (no active downloader configured)",
                );
            }
        }
    };
    downloader_add_torrent_inner(state, id, headers, body).await
}

/// Add a torrent via either `multipart/form-data` (`.torrent` binary file upload) or
/// `application/json` (base64 `.torrent` payload, batch `magnets`, single `url`/`magnet`,
/// or `hexgate-payload://` PT payload token).
async fn downloader_add_torrent(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    downloader_add_torrent_inner(state, id, headers, body).await
}

async fn downloader_add_torrent_inner(
    state: AppState,
    id: String,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };

    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let (torrent_bytes, urls_raw, is_batch, opts, source_id, external_id) = if content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        let Some(boundary) = extract_multipart_boundary(content_type) else {
            return api_err(StatusCode::BAD_REQUEST, "missing multipart boundary");
        };
        let parts = parse_multipart_form(&body, &boundary);
        let mut file_bytes: Option<Vec<u8>> = None;
        let mut fields: HashMap<String, String> = HashMap::new();
        for part in parts {
            let name = part.name.to_ascii_lowercase();
            if part.filename.is_some() || matches!(name.as_str(), "file" | "torrent" | "torrents") {
                if !part.data.is_empty() && file_bytes.is_none() {
                    file_bytes = Some(part.data);
                }
            } else {
                fields.insert(name, String::from_utf8_lossy(&part.data).trim().to_owned());
            }
        }
        let tags: Vec<String> = fields
            .get("tags")
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_owned())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let paused = fields
            .get("paused")
            .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
        let auto_tmm = fields
            .get("auto_tmm")
            .map(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
        let opts = AddTorrentOptions {
            save_path: clean_opt_nonempty(fields.get("save_path").cloned()),
            category: clean_opt_nonempty(fields.get("category").cloned()),
            tags,
            paused,
            content_layout: clean_opt_nonempty(fields.get("content_layout").cloned()),
            auto_tmm,
            upload_limit: clean_opt_positive(
                fields.get("upload_limit").and_then(|s| s.parse().ok()),
            ),
            download_limit: clean_opt_positive(
                fields.get("download_limit").and_then(|s| s.parse().ok()),
            ),
        };
        let mut urls = Vec::new();
        if let Some(u) = fields
            .get("url")
            .or_else(|| fields.get("magnet"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            urls.push(u.to_owned());
        }
        if let Some(ptok) = fields
            .get("payload_token")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            if ptok.starts_with("hexgate-payload://") {
                urls.push(ptok.to_owned());
            } else {
                urls.push(format!("hexgate-payload://{ptok}"));
            }
        }
        let source_id = fields
            .get("source_instance_id")
            .or_else(|| fields.get("source_id"))
            .cloned()
            .unwrap_or_default();
        let external_id = fields.get("external_id").cloned().unwrap_or_default();
        (file_bytes, urls, false, opts, source_id, external_id)
    } else {
        let req: AddTorrentJsonReq = match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return api_err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
        };
        let _ = &req.downloader_id;
        let decoded = if !req.torrent_base64.trim().is_empty() {
            match decode_base64_bytes(req.torrent_base64.trim()) {
                Ok(b) => Some(b),
                Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
            }
        } else {
            None
        };
        let opts = AddTorrentOptions {
            save_path: clean_opt_nonempty(req.save_path),
            category: clean_opt_nonempty(req.category),
            tags: req.tags,
            paused: req.paused,
            content_layout: clean_opt_nonempty(req.content_layout),
            auto_tmm: req.auto_tmm,
            upload_limit: clean_opt_positive(req.upload_limit),
            download_limit: clean_opt_positive(req.download_limit),
        };
        let has_batch_magnets = !req.magnets.is_empty();
        let mut urls = Vec::new();
        for m in req.magnets {
            let t = m.trim();
            if !t.is_empty() {
                urls.push(t.to_owned());
            }
        }
        if !req.url.trim().is_empty() {
            urls.push(req.url.trim().to_owned());
        }
        if !req.payload_token.trim().is_empty() {
            let ptok = req.payload_token.trim();
            if ptok.starts_with("hexgate-payload://") {
                urls.push(ptok.to_owned());
            } else {
                urls.push(format!("hexgate-payload://{ptok}"));
            }
        }
        (
            decoded,
            urls,
            has_batch_magnets,
            opts,
            req.source_instance_id,
            req.external_id,
        )
    };

    if let Some(bytes) = torrent_bytes {
        return match dl.add_torrent_bytes(&bytes, &opts).await {
            Ok(res) => api_ok(json!({
                "ok": true,
                "submitted": 1,
                "id": id,
                "info_hash": res.info_hash,
                "name": res.name,
                "already_exists": res.already_exists,
                "result": res,
                "data": res,
            })),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }

    if urls_raw.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "either torrent file/torrent_base64 or url/magnet/magnets is required",
        );
    }

    // Batch mode when `magnets` array (or multiple URLs) was supplied
    if is_batch || urls_raw.len() > 1 {
        let mut results = Vec::with_capacity(urls_raw.len());
        let mut errors = Vec::new();
        for raw in urls_raw {
            match submit_url_to_downloader(
                &state,
                dl.as_ref(),
                &raw,
                &source_id,
                &external_id,
                &opts,
            )
            .await
            {
                Ok(res) => results.push(res),
                Err((_, msg)) => errors.push(msg),
            }
        }
        if results.is_empty() && !errors.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": errors[0], "errors": errors })),
            )
                .into_response();
        }
        let first = results.first().cloned();
        return api_ok(json!({
            "ok": true,
            "submitted": results.len(),
            "id": id,
            "info_hash": first.as_ref().map(|r| r.info_hash.as_str()).unwrap_or(""),
            "name": first.as_ref().map(|r| r.name.as_str()).unwrap_or(""),
            "result": first,
            "results": results,
            "errors": errors,
            "data": results,
        }));
    }

    // Single URL / magnet / hexgate-payload:// token submission
    match submit_url_to_downloader(
        &state,
        dl.as_ref(),
        &urls_raw[0],
        &source_id,
        &external_id,
        &opts,
    )
    .await
    {
        Ok(res) => api_ok(json!({
            "ok": true,
            "submitted": 1,
            "id": id,
            "info_hash": res.info_hash,
            "name": res.name,
            "already_exists": res.already_exists,
            "result": res,
            "data": res,
        })),
        Err((status, msg)) => api_err(status, msg),
    }
}

#[derive(Deserialize, Default)]
struct TaskDetailQuery {
    #[serde(default, alias = "files")]
    include_files: Option<String>,
    #[serde(default, alias = "trackers")]
    include_trackers: Option<String>,
    #[serde(default, alias = "peers")]
    include_peers: Option<String>,
}

fn parse_query_bool(raw: &Option<String>, default: bool) -> bool {
    match raw.as_deref().map(str::trim) {
        Some(v) if !v.is_empty() => !matches!(
            v.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        _ => default,
    }
}

async fn downloader_task_detail(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((id, hash)): Path<(String, String)>,
    Query(q): Query<TaskDetailQuery>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let inc_files = parse_query_bool(&q.include_files, true);
    let inc_trackers = parse_query_bool(&q.include_trackers, true);
    let inc_peers = parse_query_bool(&q.include_peers, true);
    match dl
        .get_task_detail(&hash, inc_files, inc_trackers, inc_peers)
        .await
    {
        Ok(Some(task)) => {
            let norm = normalize_downloader_task_json(&task);
            api_ok(json!({ "id": id, "task": norm, "data": norm }))
        }
        Ok(None) => api_err(StatusCode::NOT_FOUND, format!("task not found: {hash}")),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct HashQuery {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
}

fn normalize_request_hashes(single_body: &str, single_query: &str, list: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(list.len() + 2);
    let mut out = Vec::with_capacity(list.len() + 2);
    let mut add = |raw: &str| {
        let h = raw.trim().to_ascii_lowercase();
        if !h.is_empty() && seen.insert(h.clone()) {
            out.push(h);
        }
    };
    add(single_body);
    add(single_query);
    for item in list {
        add(item);
    }
    out
}

#[derive(Deserialize, Default)]
struct DownloaderHashesReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    #[serde(default)]
    delete_files: bool,
}

async fn downloader_pause_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderHashesReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.pause(&hashes).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "paused": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn downloader_resume_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderHashesReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.resume(&hashes).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "resumed": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn downloader_delete_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderHashesReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.delete(&hashes, req.delete_files).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "deleted": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn downloader_recheck_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderHashesReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.recheck(&hashes).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "rechecked": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn downloader_reannounce_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderHashesReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.reannounce(&hashes).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "reannounced": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderMoveReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    #[serde(alias = "location")]
    save_path: String,
}

async fn downloader_move_tasks(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderMoveReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    if req.save_path.trim().is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "save_path is required");
    }
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.move_location(&hashes, req.save_path.trim()).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "moved": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderFilesReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default, alias = "file_indices", alias = "indices")]
    selected_indices: Vec<usize>,
}

async fn downloader_set_files_body(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderFilesReq>,
) -> Response {
    let hash = if !req.info_hash.trim().is_empty() {
        req.info_hash.trim().to_owned()
    } else {
        q.info_hash.trim().to_owned()
    };
    if hash.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash is required");
    }
    set_files_impl(state, id, hash, req.selected_indices).await
}

async fn downloader_set_files_by_hash(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((id, hash)): Path<(String, String)>,
    Json(req): Json<DownloaderFilesReq>,
) -> Response {
    set_files_impl(state, id, hash, req.selected_indices).await
}

async fn set_files_impl(
    state: AppState,
    id: String,
    hash: String,
    selected_indices: Vec<usize>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    match dl.set_file_selection(&hash, &selected_indices).await {
        Ok(changed) => api_ok(json!({ "ok": true, "changed": changed })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderCategoryReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    #[serde(default)]
    category: String,
}

async fn downloader_set_category(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderCategoryReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.set_category(&hashes, req.category.trim()).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "updated": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderTagsReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(
        default = "default_tag_mode",
        deserialize_with = "deserialize_tag_update_mode"
    )]
    mode: TagUpdateMode,
}
fn default_tag_mode() -> TagUpdateMode {
    TagUpdateMode::Add
}
fn deserialize_tag_update_mode<'de, D>(
    deserializer: D,
) -> std::result::Result<TagUpdateMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<String> = Option::deserialize(deserializer)?;
    match raw
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "add" => Ok(TagUpdateMode::Add),
        "remove" | "delete" => Ok(TagUpdateMode::Remove),
        "set" | "replace" => Ok(TagUpdateMode::Set),
        other => Err(serde::de::Error::custom(format!(
            "unsupported tag update mode: {other}"
        ))),
    }
}

async fn downloader_update_tags(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderTagsReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.update_tags(&hashes, &req.tags, req.mode).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "updated": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderTaskLimitsReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    #[serde(default, alias = "dl_limit", alias = "download_limit")]
    download_bps: Option<i64>,
    #[serde(default, alias = "up_limit", alias = "upload_limit")]
    upload_bps: Option<i64>,
}

async fn downloader_set_task_limits(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderTaskLimitsReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    let limits = DownloaderTaskLimits {
        download_bps: req.download_bps.map(|v| v.max(0)),
        upload_bps: req.upload_bps.map(|v| v.max(0)),
    };
    match dl.set_task_limits(&hashes, &limits).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "updated": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderTaskOptionsReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    #[serde(default)]
    force_start: Option<bool>,
    #[serde(default)]
    sequential_download: Option<bool>,
    #[serde(default)]
    first_last_piece_prio: Option<bool>,
    #[serde(default)]
    super_seeding: Option<bool>,
    #[serde(default)]
    auto_tmm: Option<bool>,
}

async fn downloader_set_task_options(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderTaskOptionsReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    let opts = DownloaderTaskOptions {
        force_start: req.force_start,
        sequential_download: req.sequential_download,
        first_last_piece_prio: req.first_last_piece_prio,
        super_seeding: req.super_seeding,
        auto_tmm: req.auto_tmm,
    };
    match dl.set_task_options(&hashes, &opts).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "updated": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderQueueReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    action: DownloaderQueueAction,
}

async fn downloader_queue_action(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderQueueReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    match dl.queue_action(&hashes, req.action).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "updated": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderShareLimitsReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    #[serde(default)]
    ratio_limit: Option<f64>,
    #[serde(default)]
    seeding_time_limit_min: Option<i64>,
}

async fn downloader_set_share_limits(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderShareLimitsReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    if hashes.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash or hashes is required");
    }
    let limits = DownloaderShareLimits {
        ratio_limit: req.ratio_limit,
        seeding_time_limit_min: req.seeding_time_limit_min,
    };
    match dl.set_share_limits(&hashes, &limits).await {
        Ok(()) => api_ok(json!({ "ok": true, "count": hashes.len(), "updated": hashes.len() })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderManageTrackersReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    action: String,
    #[serde(default)]
    urls: Vec<String>,
    #[serde(default)]
    old_url: String,
    #[serde(default)]
    new_url: String,
}

async fn downloader_manage_trackers_body(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderManageTrackersReq>,
) -> Response {
    let hash = if !req.info_hash.trim().is_empty() {
        req.info_hash.trim().to_owned()
    } else {
        q.info_hash.trim().to_owned()
    };
    if hash.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "info_hash is required");
    }
    manage_trackers_impl(state, id, hash, req).await
}

async fn downloader_manage_trackers_by_hash(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((id, hash)): Path<(String, String)>,
    Json(req): Json<DownloaderManageTrackersReq>,
) -> Response {
    manage_trackers_impl(state, id, hash, req).await
}

async fn manage_trackers_impl(
    state: AppState,
    id: String,
    hash: String,
    req: DownloaderManageTrackersReq,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    let action = match req.action.trim().to_ascii_lowercase().as_str() {
        "add" => TrackerAction::Add { urls: req.urls },
        "remove" | "delete" => TrackerAction::Remove { urls: req.urls },
        "edit" | "replace" => TrackerAction::Edit {
            old_url: req.old_url,
            new_url: req.new_url,
        },
        other => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("unsupported tracker action: {other}"),
            );
        }
    };
    match dl.manage_trackers(&hash, &action).await {
        Ok(()) => api_ok(json!({ "ok": true })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DownloaderReplaceTrackersReq {
    #[serde(default, alias = "hash", alias = "id")]
    info_hash: String,
    #[serde(default)]
    hashes: Vec<String>,
    find: String,
    #[serde(default)]
    replace: String,
}

async fn downloader_replace_trackers(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<HashQuery>,
    Json(req): Json<DownloaderReplaceTrackersReq>,
) -> Response {
    let Some(dl) = crate::scheduler::resolve_downloader(&state, &id) else {
        return api_err(StatusCode::NOT_FOUND, format!("downloader not found: {id}"));
    };
    if req.find.trim().is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "find pattern is required");
    }
    let hashes = normalize_request_hashes(&req.info_hash, &q.info_hash, &req.hashes);
    match dl.replace_trackers(&hashes, &req.find, &req.replace).await {
        Ok(res) => api_ok(json!({
            "ok": true,
            "matched_tasks": res.matched_tasks,
            "updated_trackers": res.updated_trackers,
            "updated_tracks": res.updated_trackers,
            "skipped_tasks": res.skipped_tasks,
            "data": res,
            "result": res,
        })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

// =============================================================================
// Pure-Rust Multipart & Base64 Helpers (zero extra Cargo dependencies)
// =============================================================================

struct MultipartPart {
    name: String,
    filename: Option<String>,
    data: Vec<u8>,
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("boundary")
        {
            let b = v.trim().trim_matches('"').trim();
            if !b.is_empty() {
                return Some(b.to_owned());
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_multipart_form(body: &[u8], boundary: &str) -> Vec<MultipartPart> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut parts = Vec::new();
    let mut cursor = match find_bytes(body, delim_bytes) {
        Some(pos) => pos + delim_bytes.len(),
        None => return parts,
    };

    while cursor < body.len() {
        // End boundary `--`
        if body[cursor..].starts_with(b"--") {
            break;
        }
        // Skip CRLF / LF after boundary
        if body[cursor..].starts_with(b"\r\n") {
            cursor += 2;
        } else if body[cursor..].starts_with(b"\n") {
            cursor += 1;
        }

        let Some(next_rel) = find_bytes(&body[cursor..], delim_bytes) else {
            break;
        };
        let chunk = &body[cursor..cursor + next_rel];
        cursor += next_rel + delim_bytes.len();

        let (header_bytes, payload_raw) = if let Some(sep) = find_bytes(chunk, b"\r\n\r\n") {
            (&chunk[..sep], &chunk[sep + 4..])
        } else if let Some(sep) = find_bytes(chunk, b"\n\n") {
            (&chunk[..sep], &chunk[sep + 2..])
        } else {
            continue;
        };

        let payload = payload_raw
            .strip_suffix(b"\r\n")
            .or_else(|| payload_raw.strip_suffix(b"\n"))
            .unwrap_or(payload_raw);

        let header_str = String::from_utf8_lossy(header_bytes);
        let mut field_name = String::new();
        let mut filename = None;
        for line in header_str.lines() {
            if line
                .to_ascii_lowercase()
                .starts_with("content-disposition:")
            {
                for kv in line.split(';').skip(1) {
                    let kv = kv.trim();
                    if let Some((k, v)) = kv.split_once('=') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().trim_matches('"').to_owned();
                        if key == "name" {
                            field_name = val;
                        } else if key == "filename" {
                            filename = Some(val);
                        }
                    }
                }
            }
        }
        if !field_name.is_empty() || filename.is_some() {
            parts.push(MultipartPart {
                name: field_name,
                filename,
                data: payload.to_vec(),
            });
        }
    }
    parts
}

fn decode_base64_bytes(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    let val_of = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((cleaned.len() * 3) / 4);
    let mut i = 0;
    while i < cleaned.len() {
        let b0 = cleaned[i];
        if b0 == b'=' {
            break;
        }
        let v0 = val_of(b0).ok_or_else(|| "invalid base64 character".to_owned())?;
        let v1 = cleaned
            .get(i + 1)
            .copied()
            .and_then(val_of)
            .ok_or_else(|| "truncated base64 input".to_owned())?;
        out.push((v0 << 2) | (v1 >> 4));

        if let Some(&b2) = cleaned.get(i + 2)
            && b2 != b'='
        {
            let v2 = val_of(b2).ok_or_else(|| "invalid base64 character".to_owned())?;
            out.push((v1 << 4) | (v2 >> 2));
            if let Some(&b3) = cleaned.get(i + 3)
                && b3 != b'='
            {
                let v3 = val_of(b3).ok_or_else(|| "invalid base64 character".to_owned())?;
                out.push((v2 << 6) | v3);
            }
        }
        i += 4;
    }
    Ok(out)
}

// =============================================================================
// OpenAPI 3.0.3 (AdminAuth Protected, Audit 1.13) & 16-Tool MCP JSON-RPC (Audit 1.14)
// =============================================================================

struct McpToolPropSpec {
    name: &'static str,
    ty: &'static str,
    description: &'static str,
}

struct McpToolSpec {
    name: &'static str,
    method: &'static str,
    path: &'static str,
    tag: &'static str,
    summary: &'static str,
    description: &'static str,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
    required: &'static [&'static str],
    properties: &'static [McpToolPropSpec],
}

/// Exact 16 operational MCP tools matching Go `internal/server/openapi_mcp.go` (`hexToolCatalog`).
const HEX_MCP_TOOL_CATALOG: &[McpToolSpec] = &[
    McpToolSpec {
        name: "system_overview",
        method: "get",
        path: "/api/dashboard/overview",
        tag: "dashboard",
        summary: "获取 Lux 系统概览与运行状态",
        description: "返回 115 配置就绪状态、Emby 连通配置以及定时任务数量概览。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &[],
        properties: &[],
    },
    McpToolSpec {
        name: "accounts_budget_status",
        method: "get",
        path: "/api/accounts",
        tag: "115",
        summary: "查询 115 账号每日请求预算与 405 冷却状态",
        description: "返回各 115 账号今日 API 请求数、后台 70% 水位上限及风控冷却状态（绝不返回 Cookie 明文）。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &[],
        properties: &[McpToolPropSpec {
            name: "account_name",
            ty: "string",
            description: "可选：按账号名称过滤",
        }],
    },
    McpToolSpec {
        name: "tasks_list",
        method: "get",
        path: "/api/tasks/scheduled",
        tag: "strm",
        summary: "列出已注册的 STRM 与识别整理定时任务",
        description: "返回 STRM 任务与整理任务的索引、名称、启用状态及下次调度时间。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &[],
        properties: &[],
    },
    McpToolSpec {
        name: "organizer_records_list",
        method: "get",
        path: "/api/organizer/records",
        tag: "organizer",
        summary: "查询识别整理记录（含置信度与复核告警）",
        description: "分页查询识别整理历史记录，支持按 status 过滤（planned/success/failed/skipped）。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &[],
        properties: &[
            McpToolPropSpec {
                name: "status",
                ty: "string",
                description: "可选：状态过滤",
            },
            McpToolPropSpec {
                name: "limit",
                ty: "integer",
                description: "可选：每页条数，默认 20",
            },
        ],
    },
    McpToolSpec {
        name: "organizer_tmdb_search",
        method: "get",
        path: "/api/organizer/tmdb/search",
        tag: "organizer",
        summary: "搜索 TMDB 影视条目（含豆瓣辅源回退）",
        description: "按关键词与年份搜索电影或剧集候选，中文冷门条目自动尝试豆瓣辅源消歧。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: true,
        required: &["query"],
        properties: &[
            McpToolPropSpec {
                name: "query",
                ty: "string",
                description: "影视名称",
            },
            McpToolPropSpec {
                name: "type",
                ty: "string",
                description: "movie 或 tv，默认 movie",
            },
            McpToolPropSpec {
                name: "year",
                ty: "integer",
                description: "可选：发行年份",
            },
        ],
    },
    McpToolSpec {
        name: "deletions_pending_list",
        method: "get",
        path: "/api/deletions/pending",
        tag: "files",
        summary: "列出延迟回收站待清理的云端文件",
        description: "查看进入延迟回收保护期的 Emby 联动删除记录及自动清理倒计时。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &[],
        properties: &[McpToolPropSpec {
            name: "status",
            ty: "string",
            description: "pending / restored / purged / failed / all",
        }],
    },
    McpToolSpec {
        name: "deletions_pending_restore",
        method: "post",
        path: "/api/deletions/pending/{id}/restore",
        tag: "files",
        summary: "从延迟回收池恢复指定记录（取消待清理）",
        description: "将待清理记录标记为 restored，阻止到期后删除远端 115 文件。",
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &["id"],
        properties: &[McpToolPropSpec {
            name: "id",
            ty: "integer",
            description: "待删除记录 ID",
        }],
    },
    McpToolSpec {
        name: "share_transfer_execute",
        method: "post",
        path: "/api/organizer/share-transfer",
        tag: "organizer",
        summary: "执行 115 分享链接转存并触发整理",
        description: "接收 115 分享链接及可选的 TMDB 锁定身份，转存到指定整理任务来源目录。",
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
        required: &["link"],
        properties: &[
            McpToolPropSpec {
                name: "link",
                ty: "string",
                description: "115 分享链接（可含提取码）",
            },
            McpToolPropSpec {
                name: "tmdb_id",
                ty: "integer",
                description: "可选：锁定 TMDB ID",
            },
            McpToolPropSpec {
                name: "media_type",
                ty: "string",
                description: "可选：movie 或 tv",
            },
            McpToolPropSpec {
                name: "confirm",
                ty: "boolean",
                description: "危险/写操作显式确认标记，必须为 true",
            },
        ],
    },
    McpToolSpec {
        name: "strm_task_run",
        method: "post",
        path: "/api/tasks/strm/{index}/run",
        tag: "strm",
        summary: "触发指定索引的 STRM 生成任务",
        description: "异步触发 STRM 任务（遵循每日后台预算与 405 冷却保护）。",
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: true,
        required: &["index"],
        properties: &[McpToolPropSpec {
            name: "index",
            ty: "integer",
            description: "STRM 任务索引（从 0 开始）",
        }],
    },
    McpToolSpec {
        name: "subscriptions_health",
        method: "get",
        path: "/api/subscriptions/health",
        tag: "subscriptions",
        summary: "查询资源订阅全链路健康状态",
        description: "一次性检查 TMDB、目标云盘、Emby 影子库、外部资源源及 PT 下载器同盘硬链/落点刹车状态。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &[],
        properties: &[],
    },
    McpToolSpec {
        name: "subscriptions_list",
        method: "get",
        path: "/api/subscriptions",
        tag: "subscriptions",
        summary: "列出资源订阅与追更进度（含智能等待预测）",
        description: "返回订阅列表、已入库/缺口/等待/洗版计数、下次预计入库时刻与国产剧超集提示。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &[],
        properties: &[McpToolPropSpec {
            name: "status",
            ty: "string",
            description: "可选：all / active / paused / completed",
        }],
    },
    McpToolSpec {
        name: "subscriptions_detail",
        method: "get",
        path: "/api/subscriptions/{id}",
        tag: "subscriptions",
        summary: "查询单条资源订阅详情与单集缺口矩阵",
        description: "返回指定订阅的单集状态、智能等待/历史发布预测倒计时、跟组锁定与洗版回收状态。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &["id"],
        properties: &[McpToolPropSpec {
            name: "id",
            ty: "integer",
            description: "订阅 ID",
        }],
    },
    McpToolSpec {
        name: "subscriptions_discover",
        method: "get",
        path: "/api/discover/search",
        tag: "subscriptions",
        summary: "发现搜索电影/剧集并标注本地订阅与 Emby 已有集数",
        description: "基于 TMDB 与豆瓣辅源搜索影视条目，附带本地订阅状态与 Emby 影子库对齐集数。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: true,
        required: &["query"],
        properties: &[
            McpToolPropSpec {
                name: "query",
                ty: "string",
                description: "影视名称、TMDB ID 或豆瓣链接",
            },
            McpToolPropSpec {
                name: "kind",
                ty: "string",
                description: "可选：multi / movie / tv，默认 multi",
            },
            McpToolPropSpec {
                name: "year",
                ty: "integer",
                description: "可选：发行年份",
            },
        ],
    },
    McpToolSpec {
        name: "subscriptions_create",
        method: "post",
        path: "/api/subscriptions",
        tag: "subscriptions",
        summary: "按 TMDB 锚点创建 Cloud-First 资源订阅",
        description: "幂等创建（或复用）指定电影/剧集的自动追更订阅，自动与 Emby 影子库对账并按五级 Cloud-First 路由获取。",
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: true,
        required: &["kind", "tmdb_id"],
        properties: &[
            McpToolPropSpec {
                name: "kind",
                ty: "string",
                description: "movie 或 tv",
            },
            McpToolPropSpec {
                name: "tmdb_id",
                ty: "integer",
                description: "TMDB 条目 ID",
            },
            McpToolPropSpec {
                name: "selection_mode",
                ty: "string",
                description: "可选：smart（默认）或 rule",
            },
            McpToolPropSpec {
                name: "target_storage_id",
                ty: "string",
                description: "可选：目标云盘存储实例 ID",
            },
            McpToolPropSpec {
                name: "upgrade_enabled",
                ty: "boolean",
                description: "可选：是否允许无痛洗版（旧文件入延迟回收站），默认 true",
            },
            McpToolPropSpec {
                name: "follow_future",
                ty: "boolean",
                description: "可选：剧集是否追更未来播出集，默认 true",
            },
        ],
    },
    McpToolSpec {
        name: "subscriptions_search_now",
        method: "post",
        path: "/api/subscriptions/{id}/search-now",
        tag: "subscriptions",
        summary: "立即触发指定订阅的搜源与投递",
        description: "对指定订阅立刻执行固定分享追更、外部源搜索、智能等待/跟组匹配与投递/洗版评估。",
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: true,
        required: &["id"],
        properties: &[McpToolPropSpec {
            name: "id",
            ty: "integer",
            description: "订阅 ID",
        }],
    },
    McpToolSpec {
        name: "downloaders_landing_health",
        method: "get",
        path: "/api/downloaders/landing-health",
        tag: "downloaders",
        summary: "检查 PT 下载器路径映射与同盘硬链落点健康",
        description: "验证 downloader_path_mappings 宿主机可读性、与 staging_dir 同盘 st_dev 硬链状态及落点刹车状态。",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        required: &[],
        properties: &[],
    },
];

struct OpenApiOpSpec {
    path: &'static str,
    method: &'static str,
    operation_id: &'static str,
    tag: &'static str,
    summary: &'static str,
    public: bool,
    path_params: &'static [(&'static str, &'static str)],
    query_params: &'static [(&'static str, &'static str, &'static str)],
    request_schema_ref: Option<&'static str>,
    response_schema_ref: Option<&'static str>,
}

const OPENAPI_EXTRA_OPS: &[OpenApiOpSpec] = &[
    // Auth & System
    OpenApiOpSpec {
        path: "/healthz",
        method: "get",
        operation_id: "healthz",
        tag: "auth",
        summary: "Service liveness and 115 pool health check",
        public: true,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/login",
        method: "post",
        operation_id: "adminLogin",
        tag: "auth",
        summary: "Authenticate administrator and issue JWT bearer token",
        public: true,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("LoginRequest"),
        response_schema_ref: Some("LoginResponse"),
    },
    OpenApiOpSpec {
        path: "/api/session",
        method: "get",
        operation_id: "getSession",
        tag: "auth",
        summary: "Inspect current authenticated session",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/events",
        method: "get",
        operation_id: "streamEvents",
        tag: "auth",
        summary: "Subscribe to Server-Sent Events (SSE) realtime updates",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: None,
    },
    // Dashboard & Logs
    OpenApiOpSpec {
        path: "/api/system/host",
        method: "get",
        operation_id: "getSystemHost",
        tag: "dashboard",
        summary: "Get host CPU, memory, network RX/TX and uptime telemetry",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/logs",
        method: "get",
        operation_id: "querySystemLogs",
        tag: "dashboard",
        summary: "Query structured system logs with level/category/search filters",
        public: false,
        path_params: &[],
        query_params: &[
            (
                "level",
                "string",
                "Filter by level (info/warn/error/success)",
            ),
            ("category", "string", "Filter by log category"),
            ("search", "string", "Search substring"),
            ("limit", "integer", "Page size (1-500)"),
            ("page", "integer", "Page number (1-based)"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // Config
    OpenApiOpSpec {
        path: "/api/config",
        method: "get",
        operation_id: "getConfig",
        tag: "config",
        summary: "Read masked Lux configuration with ETag revision",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/config",
        method: "put",
        operation_id: "updateConfig",
        tag: "config",
        summary: "Update Lux configuration (supports If-Match optimistic locking)",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/config/proxy/test",
        method: "post",
        operation_id: "testConfigProxy",
        tag: "config",
        summary: "Test outbound HTTP/SOCKS5 proxy connectivity",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // 115 & Playback
    OpenApiOpSpec {
        path: "/d/pickcode/{pick_code}/{name}",
        method: "get",
        operation_id: "redirect302ByPickCode",
        tag: "115",
        summary: "Native 302 redirect playback by 115 pick_code",
        public: true,
        path_params: &[("pick_code", "115 pick_code"), ("name", "Media file name")],
        query_params: &[("sign", "string", "Optional HMAC playback signature")],
        request_schema_ref: None,
        response_schema_ref: None,
    },
    OpenApiOpSpec {
        path: "/d/{storage}/{path}",
        method: "get",
        operation_id: "redirect302ByStoragePath",
        tag: "115",
        summary: "Native 302 redirect playback by storage name and cloud path",
        public: true,
        path_params: &[("storage", "Storage name"), ("path", "Cloud media path")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: None,
    },
    OpenApiOpSpec {
        path: "/api/v1/resolve",
        method: "get",
        operation_id: "resolveStreamGet",
        tag: "115",
        summary: "Resolve direct CDN stream URL and headers as JSON",
        public: false,
        path_params: &[],
        query_params: &[
            ("pick_code", "string", "115 pick_code"),
            ("path", "string", "Cloud path"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/v1/resolve",
        method: "post",
        operation_id: "resolveStreamPost",
        tag: "115",
        summary: "Resolve direct CDN stream URL via JSON request",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/v1/hls/{pick_code}",
        method: "get",
        operation_id: "resolveCloudHls",
        tag: "115",
        summary: "Resolve 115 cloud-transcoded M3U8 HLS variants",
        public: false,
        path_params: &[("pick_code", "115 pick_code")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/115/folders",
        method: "get",
        operation_id: "list115Folders",
        tag: "115",
        summary: "Browse 115 cloud directories",
        public: false,
        path_params: &[],
        query_params: &[("cid", "string", "Directory CID (default 0)")],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/115/binding-generations",
        method: "get",
        operation_id: "get115BindingGenerations",
        tag: "115",
        summary: "Inspect 115 account & STRM task binding generations",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // STRM & Upload Tasks
    OpenApiOpSpec {
        path: "/api/tasks/scheduler",
        method: "get",
        operation_id: "listSchedulerTasks",
        tag: "strm",
        summary: "List live background scheduler jobs",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/tasks/{task_type}/{index}/run",
        method: "post",
        operation_id: "runIndexedTask",
        tag: "strm",
        summary: "Trigger indexed STRM, upload, or organizer task",
        public: false,
        path_params: &[
            ("task_type", "Task type (strm/upload/organizer)"),
            ("index", "0-based task index"),
        ],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/strm/life-events/status",
        method: "get",
        operation_id: "getStrmLifeEventsStatus",
        tag: "strm",
        summary: "Get 115 life-events incremental STRM sync status",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/strm/life-events/poll",
        method: "post",
        operation_id: "pollStrmLifeEvents",
        tag: "strm",
        summary: "Poll 115 life-events cursor and apply incremental STRM updates",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/upload/records",
        method: "get",
        operation_id: "listUploadRecords",
        tag: "strm",
        summary: "List local-to-cloud upload queue records",
        public: false,
        path_params: &[],
        query_params: &[("limit", "integer", "Max records")],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/upload/records/{id}/retry",
        method: "post",
        operation_id: "retryUploadRecord",
        tag: "strm",
        summary: "Retry a failed upload record",
        public: false,
        path_params: &[("id", "Upload record ID")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // Organizer, Episode Plans & Media Pipelines
    OpenApiOpSpec {
        path: "/api/organizer/tasks/{index}/run",
        method: "post",
        operation_id: "runOrganizerTask",
        tag: "organizer",
        summary: "Trigger indexed media organizer task",
        public: false,
        path_params: &[("index", "Organizer task index")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/organizer/records/{id}/reorganize",
        method: "post",
        operation_id: "reorganizeRecord",
        tag: "organizer",
        summary: "Re-organize a record with manual TMDB override",
        public: false,
        path_params: &[("id", "Organizer record ID")],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/organizer/plans",
        method: "get",
        operation_id: "listEpisodePlans",
        tag: "organizer",
        summary: "List download episode mapping plans",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/organizer/plans/preview",
        method: "post",
        operation_id: "previewEpisodePlan",
        tag: "organizer",
        summary: "Preview season/episode file mapping plan",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/organizer/plans/{plan_key}",
        method: "patch",
        operation_id: "patchEpisodePlan",
        tag: "organizer",
        summary: "Update episode mapping overrides for a plan key",
        public: false,
        path_params: &[("plan_key", "Episode plan key")],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/organizer/plans/{plan_key}",
        method: "delete",
        operation_id: "deleteEpisodePlan",
        tag: "organizer",
        summary: "Delete episode mapping plan",
        public: false,
        path_params: &[("plan_key", "Episode plan key")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/media-pipelines",
        method: "get",
        operation_id: "listMediaPipelines",
        tag: "organizer",
        summary: "List ingest/organize/STRM media pipeline jobs",
        public: false,
        path_params: &[],
        query_params: &[("limit", "integer", "Max records")],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/media-pipelines",
        method: "post",
        operation_id: "createMediaPipeline",
        tag: "organizer",
        summary: "Create a new media pipeline job",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/link/inspect",
        method: "post",
        operation_id: "inspectResourceLinks",
        tag: "organizer",
        summary: "Inspect 115 share, magnet, ed2k, and cloud links",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/link/submit",
        method: "post",
        operation_id: "submitResourceLinks",
        tag: "organizer",
        summary: "Submit inspected links to 115 transfer, offline download, or BT downloader",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // Subscriptions & Discover
    OpenApiOpSpec {
        path: "/api/discover/detail",
        method: "get",
        operation_id: "discoverMediaDetail",
        tag: "subscriptions",
        summary: "Get detailed TMDB metadata and seasons for a title",
        public: false,
        path_params: &[],
        query_params: &[
            ("kind", "string", "movie or tv"),
            ("tmdb_id", "integer", "TMDB ID"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/discover/trending",
        method: "get",
        operation_id: "discoverTrending",
        tag: "subscriptions",
        summary: "Get trending movies and TV shows",
        public: false,
        path_params: &[],
        query_params: &[("kind", "string", "all/movie/tv")],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/subscriptions/{id}",
        method: "put",
        operation_id: "updateSubscription",
        tag: "subscriptions",
        summary: "Update subscription settings",
        public: false,
        path_params: &[("id", "Subscription ID")],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/subscriptions/{id}",
        method: "delete",
        operation_id: "deleteSubscription",
        tag: "subscriptions",
        summary: "Delete a subscription",
        public: false,
        path_params: &[("id", "Subscription ID")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/subscriptions/rule-sets",
        method: "get",
        operation_id: "listSubscriptionRuleSets",
        tag: "subscriptions",
        summary: "List subscription quality/cutoff rule sets",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // Sources
    OpenApiOpSpec {
        path: "/api/sources",
        method: "get",
        operation_id: "listSources",
        tag: "sources",
        summary: "List active resource search sources",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/sources/search",
        method: "post",
        operation_id: "searchSources",
        tag: "sources",
        summary: "Execute active multi-source search across PanSou, TG, Anime, Dian115, and PT",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/sources/feed",
        method: "get",
        operation_id: "fetchSourcesFeed",
        tag: "sources",
        summary: "Fetch passive feed items from configured sources",
        public: false,
        path_params: &[],
        query_params: &[("limit", "integer", "Max items per source")],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/sources/diagnose",
        method: "post",
        operation_id: "diagnoseSources",
        tag: "sources",
        summary: "Run connectivity and search health diagnostics on sources",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // Downloaders
    OpenApiOpSpec {
        path: "/api/downloaders",
        method: "get",
        operation_id: "listDownloaders",
        tag: "downloaders",
        summary: "List configured qBittorrent and Transmission downloaders",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/downloaders/tasks",
        method: "get",
        operation_id: "listDownloaderTasks",
        tag: "downloaders",
        summary: "List active torrent tasks across all downloaders",
        public: false,
        path_params: &[],
        query_params: &[
            ("downloader_id", "string", "Filter by downloader ID"),
            ("state", "string", "Filter by torrent state"),
            ("q", "string", "Filter by name/hash/tracker"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/downloaders/{id}/status",
        method: "get",
        operation_id: "getDownloaderStatus",
        tag: "downloaders",
        summary: "Get downloader version, speeds, task counts, and free space",
        public: false,
        path_params: &[("id", "Downloader instance ID")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/downloaders/{id}/limits",
        method: "get",
        operation_id: "getDownloaderLimits",
        tag: "downloaders",
        summary: "Get global speed and queue limits for a downloader",
        public: false,
        path_params: &[("id", "Downloader instance ID")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/downloaders/{id}/limits",
        method: "put",
        operation_id: "setDownloaderLimits",
        tag: "downloaders",
        summary: "Update global speed and queue limits on a downloader",
        public: false,
        path_params: &[("id", "Downloader instance ID")],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/downloaders/{id}/add-torrent",
        method: "post",
        operation_id: "addDownloaderTorrent",
        tag: "downloaders",
        summary: "Submit magnet link, .torrent file, or PT payload token to downloader",
        public: false,
        path_params: &[("id", "Downloader instance ID")],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/downloaders/{id}/detect-path",
        method: "post",
        operation_id: "detectDownloaderPathMapping",
        tag: "downloaders",
        summary: "Auto-detect remote-to-local container path mapping for a downloader",
        public: false,
        path_params: &[("id", "Downloader instance ID")],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/downloaders/{id}/tasks/{hash}",
        method: "get",
        operation_id: "getDownloaderTaskDetail",
        tag: "downloaders",
        summary: "Get torrent detail including files, trackers, and peers",
        public: false,
        path_params: &[("id", "Downloader ID"), ("hash", "Torrent info_hash")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // Files & Storage
    OpenApiOpSpec {
        path: "/api/storages",
        method: "get",
        operation_id: "listStorages",
        tag: "files",
        summary: "List configured cloud and local storage drivers",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/files/roots",
        method: "get",
        operation_id: "listFileManagerRoots",
        tag: "files",
        summary: "List unified file manager storage roots",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/files/{source}/list",
        method: "get",
        operation_id: "listManagedFiles",
        tag: "files",
        summary: "List files and directories under a storage source",
        public: false,
        path_params: &[("source", "Storage source ID")],
        query_params: &[("path", "string", "Directory path (default /)")],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/deletions/pending/{id}/purge",
        method: "post",
        operation_id: "purgePendingDeletion",
        tag: "files",
        summary: "Immediately purge a pending delayed-deletion item",
        public: false,
        path_params: &[("id", "Pending deletion record ID")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // Emby & Segments
    OpenApiOpSpec {
        path: "/api/users/emby",
        method: "get",
        operation_id: "listEmbyUsers",
        tag: "emby",
        summary: "List Emby users, expiry dates, groups, and ban state",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/emby/monitor/status",
        method: "get",
        operation_id: "getEmbyMonitorStatus",
        tag: "emby",
        summary: "Get Emby playback risk monitor status and active sessions",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/emby/risk-events",
        method: "get",
        operation_id: "listEmbyRiskEvents",
        tag: "emby",
        summary: "Query Emby concurrent-IP and client risk events",
        public: false,
        path_params: &[],
        query_params: &[
            ("user", "string", "Filter by user"),
            ("limit", "integer", "Max items"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/emby/segments/marks",
        method: "get",
        operation_id: "listEmbySegmentMarks",
        tag: "emby",
        summary: "List Emby intro/credits skip segment marks",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // HexPool
    OpenApiOpSpec {
        path: "/api/hexpool/callback/challenge",
        method: "post",
        operation_id: "hexpoolChallengeCallback",
        tag: "hexpool",
        summary: "HMAC-SHA256 authenticated P2P Range SHA-1 challenge webhook",
        public: true,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/status",
        method: "get",
        operation_id: "getHexPoolStatus",
        tag: "hexpool",
        summary: "Get HexPool node status, WebSocket tunnel state, and assist quota",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("HexPoolStatus"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/config",
        method: "put",
        operation_id: "updateHexPoolConfig",
        tag: "hexpool",
        summary: "Update HexPool node and assist configuration",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/apply",
        method: "post",
        operation_id: "applyHexPoolNode",
        tag: "hexpool",
        summary: "Submit approval-gated join request to HexPool gateway",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/register",
        method: "post",
        operation_id: "registerHexPoolNode",
        tag: "hexpool",
        summary: "Register node immediately using a HexPool invite code",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/browse",
        method: "get",
        operation_id: "browseHexPoolResources",
        tag: "hexpool",
        summary: "Browse shared resources from HexPool gateway or local index",
        public: false,
        path_params: &[],
        query_params: &[
            ("q", "string", "Search query"),
            ("page", "integer", "Page number"),
            ("page_size", "integer", "Items per page"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/publish",
        method: "post",
        operation_id: "publishHexPoolItems",
        tag: "hexpool",
        summary: "Publish explicit items or trigger 115 directory scan into HexPool",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("HexPoolScanReport"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/publish/sync",
        method: "post",
        operation_id: "syncHexPoolPublished",
        tag: "hexpool",
        summary: "Scan configured 115 roots, prune stale entries, and sync to HexPool gateway",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("HexPoolScanReport"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/sync",
        method: "post",
        operation_id: "syncHexPoolAlias",
        tag: "hexpool",
        summary: "Scan and sync HexPool published media index",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("HexPoolScanReport"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/published",
        method: "get",
        operation_id: "listHexPoolPublished",
        tag: "hexpool",
        summary: "List locally published HexPool media files (pick_code redacted)",
        public: false,
        path_params: &[],
        query_params: &[
            ("q", "string", "Search query"),
            ("status", "string", "enabled / disabled / all"),
            ("driver_name", "string", "Filter by 115 driver name"),
            ("page", "integer", "Page number"),
            ("page_size", "integer", "Page size"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/published/{id}",
        method: "put",
        operation_id: "toggleHexPoolPublished",
        tag: "hexpool",
        summary: "Enable or disable a published HexPool file",
        public: false,
        path_params: &[("id", "Published file ID")],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/published/{id}",
        method: "delete",
        operation_id: "deleteHexPoolPublished",
        tag: "hexpool",
        summary: "Delete a published HexPool file record and unpublish from gateway",
        public: false,
        path_params: &[("id", "Published file ID")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/receive",
        method: "post",
        operation_id: "receiveHexPoolResources",
        tag: "hexpool",
        summary: "Rapid-upload shared HexPool resources to 115 and trigger MediaPipelineJob",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/hexpool/logs",
        method: "get",
        operation_id: "listHexPoolTransferLogs",
        tag: "hexpool",
        summary: "List paginated HexPool assist and receive transfer logs",
        public: false,
        path_params: &[],
        query_params: &[
            ("direction", "string", "assist or receive"),
            ("page", "integer", "Page number"),
            ("page_size", "integer", "Page size"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // PT Keepalive, RSS Autofill, Extension & Adapters
    OpenApiOpSpec {
        path: "/api/pt/catalog",
        method: "get",
        operation_id: "listPtSiteCatalog",
        tag: "pt",
        summary: "List built-in 28 PT site presets and custom adapters",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/pt/keepalive/status",
        method: "get",
        operation_id: "getPtKeepaliveStatus",
        tag: "pt",
        summary: "Get persisted PT keepalive and check-in status across all sites",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("PtKeepaliveStatus"),
    },
    OpenApiOpSpec {
        path: "/api/pt/keepalive/run",
        method: "post",
        operation_id: "runPtKeepalive",
        tag: "pt",
        summary: "Run keepalive across configured PT sites respecting auto_checkin",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("PtKeepaliveStatus"),
    },
    OpenApiOpSpec {
        path: "/api/pt/keepalive/{instance_id}/run",
        method: "post",
        operation_id: "runSinglePtKeepalive",
        tag: "pt",
        summary: "Run keepalive or check-in for a single PT site instance",
        public: false,
        path_params: &[("instance_id", "PT plugin instance ID")],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/pt/keepalive/{instance_id}/manual-login",
        method: "post",
        operation_id: "recordPtManualLogin",
        tag: "pt",
        summary: "Record browser manual login timestamp to reset inactivity timer",
        public: false,
        path_params: &[("instance_id", "PT plugin instance ID")],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/pt/rss/status",
        method: "get",
        operation_id: "getPtRssStatus",
        tag: "pt",
        summary: "Get PT RSS autofill site statuses, summary, and cached feed items",
        public: false,
        path_params: &[],
        query_params: &[
            ("site_id", "string", "Filter items by site ID"),
            ("limit", "integer", "Max returned items"),
        ],
        request_schema_ref: None,
        response_schema_ref: Some("PtRssStatus"),
    },
    OpenApiOpSpec {
        path: "/api/pt/rss/run",
        method: "post",
        operation_id: "runPtRssPoll",
        tag: "pt",
        summary: "Discover missing RSS URLs, fetch & parse PT RSS feeds, and deduplicate items",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("PtRssStatus"),
    },
    OpenApiOpSpec {
        path: "/api/pt/rss/discover",
        method: "post",
        operation_id: "discoverPtRssUrls",
        tag: "pt",
        summary: "Probe NexusPHP PT sites to auto-fill passkey and auto_rss_url",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("PtRssStatus"),
    },
    OpenApiOpSpec {
        path: "/api/pt/rss/config",
        method: "get",
        operation_id: "getPtRssConfig",
        tag: "pt",
        summary: "Get PT RSS autofill and feed polling configuration",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/pt/rss/config",
        method: "put",
        operation_id: "putPtRssConfig",
        tag: "pt",
        summary: "Update PT RSS autofill and feed polling configuration",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/pt/extension/cookies",
        method: "post",
        operation_id: "pushPtExtensionCookies",
        tag: "pt",
        summary: "Sync PT site cookies pushed by browser extension",
        public: true,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/pt/adapters",
        method: "get",
        operation_id: "listCustomPtAdapters",
        tag: "pt",
        summary: "List installed custom PT site adapter packages",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/pt/adapters",
        method: "post",
        operation_id: "importCustomPtAdapter",
        tag: "pt",
        summary: "Import a declarative .hexgate-site.json v1 custom PT adapter",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // Plugins
    OpenApiOpSpec {
        path: "/api/plugins",
        method: "get",
        operation_id: "listPlugins",
        tag: "plugins",
        summary: "List plugin descriptors and configured instances",
        public: false,
        path_params: &[],
        query_params: &[("category", "string", "Optional category filter")],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/plugins/catalog",
        method: "get",
        operation_id: "listPluginCatalog",
        tag: "plugins",
        summary: "List built-in storage, source, and downloader plugin catalog",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/plugins/instances/test",
        method: "post",
        operation_id: "testPluginInstance",
        tag: "plugins",
        summary: "Test connectivity and credentials for a plugin instance",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    OpenApiOpSpec {
        path: "/api/plugins/{id}/instances/{instance_id}/actions/{action}",
        method: "post",
        operation_id: "executePluginInstanceAction",
        tag: "plugins",
        summary: "Execute a plugin-specific action (e.g. keepalive, checkin, discover_rss)",
        public: false,
        path_params: &[
            ("id", "Plugin type ID"),
            ("instance_id", "Instance ID"),
            ("action", "Action ID"),
        ],
        query_params: &[],
        request_schema_ref: Some("GenericObject"),
        response_schema_ref: Some("ApiSuccessResponse"),
    },
    // OpenAPI & MCP
    OpenApiOpSpec {
        path: "/api/openapi.json",
        method: "get",
        operation_id: "getOpenApiSpec",
        tag: "mcp",
        summary: "Retrieve OpenAPI 3.0.3 machine-readable API specification",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: None,
        response_schema_ref: Some("GenericObject"),
    },
    OpenApiOpSpec {
        path: "/api/mcp",
        method: "post",
        operation_id: "mcpJsonRpc",
        tag: "mcp",
        summary: "Model Context Protocol (MCP) JSON-RPC 2.0 endpoint (16 operational tools)",
        public: false,
        path_params: &[],
        query_params: &[],
        request_schema_ref: Some("McpJsonRpcRequest"),
        response_schema_ref: Some("McpJsonRpcResponse"),
    },
];

fn build_openapi_3_0_3_spec() -> Value {
    let mut paths = serde_json::Map::new();

    // 1. Register all 16 Go MCP tool operations (exact parity with Go `serveOpenAPISpec`)
    for spec in HEX_MCP_TOOL_CATALOG {
        let mut op = serde_json::Map::new();
        op.insert("operationId".into(), json!(spec.name));
        op.insert("summary".into(), json!(spec.summary));
        op.insert("description".into(), json!(spec.description));
        op.insert("tags".into(), json!([spec.tag]));
        op.insert("security".into(), json!([{ "bearerAuth": [] }]));
        if spec.destructive {
            op.insert("x-cli-dangerous".into(), json!("confirm"));
        }

        // Extract any `{param}` path parameters automatically
        let mut params = Vec::new();
        for seg in spec.path.split('/') {
            if let Some(pname) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                let p_type = spec
                    .properties
                    .iter()
                    .find(|p| p.name == pname)
                    .map(|p| p.ty)
                    .unwrap_or("string");
                let p_desc = spec
                    .properties
                    .iter()
                    .find(|p| p.name == pname)
                    .map(|p| p.description)
                    .unwrap_or(pname);
                params.push(json!({
                    "name": pname,
                    "in": "path",
                    "required": true,
                    "description": p_desc,
                    "schema": { "type": p_type },
                }));
            }
        }

        if spec.method == "get" {
            for prop in spec.properties {
                if spec.path.contains(&format!("{{{}}}", prop.name)) {
                    continue;
                }
                let is_req = spec.required.contains(&prop.name);
                params.push(json!({
                    "name": prop.name,
                    "in": "query",
                    "required": is_req,
                    "description": prop.description,
                    "schema": { "type": prop.ty },
                }));
            }
        } else {
            let mut body_props = serde_json::Map::new();
            let mut body_required = Vec::new();
            for prop in spec.properties {
                if spec.path.contains(&format!("{{{}}}", prop.name)) {
                    continue;
                }
                body_props.insert(
                    prop.name.to_owned(),
                    json!({ "type": prop.ty, "description": prop.description }),
                );
                if spec.required.contains(&prop.name) {
                    body_required.push(prop.name);
                }
            }
            if !body_props.is_empty() {
                let mut schema = json!({
                    "type": "object",
                    "properties": body_props,
                });
                if !body_required.is_empty() {
                    schema["required"] = json!(body_required);
                }
                op.insert(
                    "requestBody".into(),
                    json!({
                        "required": !body_required.is_empty(),
                        "content": {
                            "application/json": { "schema": schema }
                        }
                    }),
                );
            }
        }

        if !params.is_empty() {
            op.insert("parameters".into(), Value::Array(params));
        }

        op.insert(
            "responses".into(),
            json!({
                "200": {
                    "description": "成功",
                    "content": {
                        "application/json": {
                            "schema": { "$ref": "#/components/schemas/ApiSuccessResponse" }
                        }
                    }
                },
                "401": {
                    "description": "未认证或令牌失效",
                    "content": {
                        "application/json": {
                            "schema": { "$ref": "#/components/schemas/ErrorResponse" }
                        }
                    }
                }
            }),
        );

        let path_entry = paths
            .entry(spec.path.to_owned())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(obj) = path_entry.as_object_mut() {
            obj.insert(spec.method.to_owned(), Value::Object(op));
        }
    }

    // 2. Register full primary REST domain operations across all 17 domains
    for spec in OPENAPI_EXTRA_OPS {
        let mut op = serde_json::Map::new();
        op.insert("operationId".into(), json!(spec.operation_id));
        op.insert("summary".into(), json!(spec.summary));
        op.insert("tags".into(), json!([spec.tag]));
        if spec.public {
            op.insert("security".into(), json!([]));
        } else {
            op.insert("security".into(), json!([{ "bearerAuth": [] }]));
        }

        let mut params = Vec::new();
        for &(pname, pdesc) in spec.path_params {
            params.push(json!({
                "name": pname,
                "in": "path",
                "required": true,
                "description": pdesc,
                "schema": { "type": "string" }
            }));
        }
        for &(qname, qty, qdesc) in spec.query_params {
            params.push(json!({
                "name": qname,
                "in": "query",
                "required": false,
                "description": qdesc,
                "schema": { "type": qty }
            }));
        }
        if !params.is_empty() {
            op.insert("parameters".into(), Value::Array(params));
        }

        if let Some(req_ref) = spec.request_schema_ref {
            op.insert(
                "requestBody".into(),
                json!({
                    "required": true,
                    "content": {
                        "application/json": {
                            "schema": { "$ref": format!("#/components/schemas/{req_ref}") }
                        }
                    }
                }),
            );
        }

        let ok_resp = match spec.response_schema_ref {
            Some(resp_ref) => json!({
                "description": "OK",
                "content": {
                    "application/json": {
                        "schema": { "$ref": format!("#/components/schemas/{resp_ref}") }
                    }
                }
            }),
            None => json!({ "description": "OK" }),
        };
        op.insert(
            "responses".into(),
            json!({
                "200": ok_resp,
                "400": {
                    "description": "Bad Request",
                    "content": {
                        "application/json": {
                            "schema": { "$ref": "#/components/schemas/ErrorResponse" }
                        }
                    }
                }
            }),
        );

        let path_entry = paths
            .entry(spec.path.to_owned())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(obj) = path_entry.as_object_mut() {
            obj.entry(spec.method.to_owned())
                .or_insert_with(|| Value::Object(op));
        }
    }

    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "Lux Management & Agent API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Lux Rust Management REST API, 302 Direct Engine, and 16-Tool MCP Agent Specification"
        },
        "servers": [{ "url": "/", "description": "Current Lux server" }],
        "security": [{ "bearerAuth": [] }],
        "tags": [
            { "name": "auth", "description": "Authentication, session, health, and SSE stream" },
            { "name": "dashboard", "description": "Overview, host telemetry, and system logs" },
            { "name": "config", "description": "Configuration read/write and connectivity tests" },
            { "name": "115", "description": "115 accounts, budgets, folders, and 302 direct playback" },
            { "name": "strm", "description": "STRM tasks, scheduler, 115 life-events, and uploads" },
            { "name": "organizer", "description": "Media organizer, TMDB search, episode plans, pipelines, and link submission" },
            { "name": "subscriptions", "description": "Cloud-First subscriptions, discovery, and rule sets" },
            { "name": "sources", "description": "Multi-source search, passive feeds, and diagnostics" },
            { "name": "downloaders", "description": "qBittorrent/Transmission control and landing-health checks" },
            { "name": "files", "description": "Unified storage browser and delayed pending deletions" },
            { "name": "emby", "description": "Emby users, playback risk monitor, and media segments" },
            { "name": "hexpool", "description": "HexPool P2P rapid-upload federation, scanning, and receive pipelines" },
            { "name": "pt", "description": "PT keepalive, RSS autofill, CookieCloud/extension sync, and custom adapters" },
            { "name": "plugins", "description": "Storage, source, and downloader plugin instances" },
            { "name": "mcp", "description": "OpenAPI specification and MCP JSON-RPC 2.0 server" }
        ],
        "paths": Value::Object(paths),
        "components": {
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "bearerFormat": "JWT",
                    "description": "JWT token returned by POST /api/login"
                },
                "apiKeyAuth": {
                    "type": "apiKey",
                    "in": "header",
                    "name": "X-API-Key",
                    "description": "Configured webhook_api_key for automation endpoints"
                }
            },
            "schemas": {
                "GenericObject": {
                    "type": "object",
                    "additionalProperties": true
                },
                "ErrorResponse": {
                    "type": "object",
                    "required": ["error"],
                    "properties": {
                        "error": { "type": "string" }
                    }
                },
                "ApiSuccessResponse": {
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "message": { "type": "string" },
                        "data": { "type": "object", "additionalProperties": true }
                    }
                },
                "LoginRequest": {
                    "type": "object",
                    "required": ["username", "password"],
                    "properties": {
                        "username": { "type": "string" },
                        "password": { "type": "string", "format": "password" }
                    }
                },
                "LoginResponse": {
                    "type": "object",
                    "properties": {
                        "token": { "type": "string" },
                        "username": { "type": "string" },
                        "role": { "type": "string" }
                    }
                },
                "SystemOverview": {
                    "type": "object",
                    "properties": {
                        "configured": { "type": "boolean" },
                        "emby_configured": { "type": "boolean" },
                        "strm_tasks": { "type": "integer" },
                        "organizer_tasks": { "type": "integer" },
                        "delayed_delete": { "type": "boolean" }
                    }
                },
                "AccountBudgetStatus": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "role": { "type": "string" },
                        "enabled": { "type": "boolean" },
                        "daily_budget": { "type": "integer" },
                        "used_today": { "type": "integer" },
                        "in_cooldown": { "type": "boolean" }
                    }
                },
                "DownloaderLandingCheck": {
                    "type": "object",
                    "properties": {
                        "downloader_id": { "type": "string" },
                        "connected": { "type": "boolean" },
                        "remote_prefix": { "type": "string" },
                        "local_prefix": { "type": "string" },
                        "readable": { "type": "boolean" },
                        "writable": { "type": "boolean" },
                        "same_device": { "type": "boolean" },
                        "mapping_ready": { "type": "boolean" },
                        "staging_dir": { "type": "string" },
                        "upload_task_covered": { "type": "boolean" },
                        "organizer_task_covered": { "type": "boolean" },
                        "message": { "type": "string" }
                    }
                },
                "HexPoolStatus": {
                    "type": "object",
                    "properties": {
                        "enabled": { "type": "boolean" },
                        "ws_connected": { "type": "boolean" },
                        "published_total": { "type": "integer" },
                        "published_enabled": { "type": "integer" },
                        "today_assists": { "type": "integer" }
                    }
                },
                "HexPoolScanReport": {
                    "type": "object",
                    "properties": {
                        "driver_name": { "type": "string" },
                        "scanned": { "type": "integer" },
                        "added": { "type": "integer" },
                        "updated": { "type": "integer" },
                        "removed": { "type": "integer" },
                        "skipped_impure": { "type": "integer" },
                        "synced_remote": { "type": "boolean" }
                    }
                },
                "PtKeepaliveStatus": {
                    "type": "object",
                    "properties": {
                        "summary": { "type": "object", "additionalProperties": true },
                        "items": { "type": "array", "items": { "type": "object" } }
                    }
                },
                "PtRssStatus": {
                    "type": "object",
                    "properties": {
                        "summary": { "type": "object", "additionalProperties": true },
                        "sites": { "type": "array", "items": { "type": "object" } },
                        "items": { "type": "array", "items": { "type": "object" } }
                    }
                },
                "McpJsonRpcRequest": {
                    "type": "object",
                    "required": ["jsonrpc", "method"],
                    "properties": {
                        "jsonrpc": { "type": "string", "enum": ["2.0"] },
                        "id": {},
                        "method": { "type": "string" },
                        "params": { "type": "object", "additionalProperties": true }
                    }
                },
                "McpJsonRpcResponse": {
                    "type": "object",
                    "required": ["jsonrpc"],
                    "properties": {
                        "jsonrpc": { "type": "string" },
                        "id": {},
                        "result": { "type": "object", "additionalProperties": true },
                        "error": {
                            "type": "object",
                            "properties": {
                                "code": { "type": "integer" },
                                "message": { "type": "string" }
                            }
                        }
                    }
                }
            }
        }
    })
}

async fn openapi_spec(_auth: AdminAuth) -> Json<Value> {
    Json(build_openapi_3_0_3_spec())
}

#[derive(Deserialize)]
struct McpRpcReq {
    #[serde(default = "default_jsonrpc")]
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}
fn default_jsonrpc() -> String {
    "2.0".into()
}

fn mcp_arg_str(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn mcp_arg_i64(args: &Value, key: &str, fallback: i64) -> i64 {
    args.get(key)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
                .or_else(|| v.as_f64().map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(fallback)
}

#[derive(Debug)]
enum McpToolDispatchError {
    UnknownTool(String),
    Execution(String),
}

struct McpSubscriptionSearchGuard<'a> {
    state: &'a AppState,
    id: i64,
}

impl Drop for McpSubscriptionSearchGuard<'_> {
    fn drop(&mut self) {
        self.state.finish_subscription_search(self.id);
    }
}

fn extract_share_snapshot_entries(
    share_files: &[hexgate_core::VfsFile],
    after_names: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut top_level_names = Vec::new();
    let mut seen_top = HashSet::new();
    for name in after_names {
        let trimmed = name.trim();
        if !trimmed.is_empty() && seen_top.insert(trimmed.to_ascii_lowercase()) {
            top_level_names.push(trimmed.to_owned());
        }
    }

    let mut snapshot_files = Vec::new();
    let mut seen_files = HashSet::new();
    for f in share_files {
        let rel = f.path.trim().trim_start_matches('/');
        let eff = if !rel.is_empty() { rel } else { f.name.trim() };
        if eff.is_empty() {
            continue;
        }
        if !f.is_dir && seen_files.insert(eff.to_ascii_lowercase()) {
            snapshot_files.push(eff.to_owned());
        }
        if after_names.is_empty() {
            let first_seg = eff.split('/').next().map(str::trim).unwrap_or("");
            if !first_seg.is_empty() && seen_top.insert(first_seg.to_ascii_lowercase()) {
                top_level_names.push(first_seg.to_owned());
            }
        }
    }

    (top_level_names, snapshot_files)
}

#[allow(clippy::too_many_arguments)]
async fn create_mcp_share_transfer_pipeline_job(
    state: &AppState,
    cfg: &hexgate_core::HexgateConfig,
    share_code: &str,
    receive_code: &str,
    save_path: &str,
    driver_name: &str,
    tmdb_id: i64,
    media_type: &str,
    top_level_names: &[String],
    snapshot_files: &[String],
) -> Result<(i64, i64, String, String), McpToolDispatchError> {
    let matched_org = find_matching_hexpool_organizer_task(cfg, save_path, driver_name, None);
    let org_idx = matched_org.as_ref().map(|(i, _)| *i).unwrap_or(0);
    let org_task_opt = matched_org.map(|(_, t)| t);

    let mut strm_indexes: Vec<i64> = Vec::new();
    if let Some(ref ot) = org_task_opt
        && ot.strm_task_index >= 0
    {
        strm_indexes.push(ot.strm_task_index);
    } else {
        for (si, st) in cfg.strm.tasks.iter().enumerate() {
            if st.enabled
                && (st.storage_type.trim().is_empty()
                    || st.storage_type.trim().eq_ignore_ascii_case("115")
                    || st.storage_type.trim().eq_ignore_ascii_case("p115"))
            {
                strm_indexes.push(si as i64);
            }
        }
    }

    let snap_id = if top_level_names.is_empty() && snapshot_files.is_empty() {
        0
    } else {
        state
            .store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                share_code: share_code.to_owned(),
                receive_code: receive_code.to_owned(),
                save_path: save_path.to_owned(),
                task_index: org_idx,
                top_level_json: serde_json::to_string(top_level_names)
                    .unwrap_or_else(|_| "[]".into()),
                files_json: serde_json::to_string(snapshot_files).unwrap_or_else(|_| "[]".into()),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?
    };

    let media_type_norm = media_type.trim().to_ascii_lowercase();
    let (job_status, error_code, error_message) = if snap_id == 0 {
        (
            "needs_review",
            MEDIA_ERROR_SNAPSHOT_MISSING,
            "转存完成但未能记录资源快照，已阻止自动整理",
        )
    } else {
        ("pending", "", "")
    };

    let auto_strm = cfg.organizer.share_transfer.auto_generate_strm
        || org_task_opt.as_ref().is_some_and(|t| t.auto_generate_strm);

    let job_id = state
        .store
        .create_media_pipeline_job(&MediaPipelineJobRow {
            id: 0,
            correlation_id: format!("mcp-share-{share_code}-{}", Uuid::now_v7().simple()),
            identity_mode: if tmdb_id > 0 { "locked" } else { "infer" }.into(),
            origin: "mcp".into(),
            subscription_id: 0,
            media_request_id: 0,
            media_type: if matches!(media_type_norm.as_str(), "movie" | "tv") {
                media_type_norm
            } else {
                String::new()
            },
            tmdb_id,
            canonical_title: String::new(),
            original_title: String::new(),
            media_year: 0,
            season_number: None,
            start_episode_number: 0,
            total_episode_count: snapshot_files.len().max(top_level_names.len()).max(1) as i64,
            organizer_task_index: org_idx,
            strm_task_indexes_json: serde_json::to_string(&strm_indexes)
                .unwrap_or_else(|_| "[]".into()),
            auto_organize: true,
            auto_generate_strm: auto_strm,
            overwrite_existing: false,
            snapshot_id: snap_id,
            stage: "organize".into(),
            status: job_status.to_owned(),
            error_code: error_code.to_owned(),
            error_message: error_message.to_owned(),
            attempts: 0,
            last_attempt_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;

    if snap_id > 0 {
        state
            .store
            .bind_share_transfer_snapshot_pipeline(snap_id, job_id)
            .await
            .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
    }

    Ok((
        job_id,
        snap_id,
        job_status.to_owned(),
        error_code.to_owned(),
    ))
}

fn resolve_mcp_strm_account_key(
    state: &AppState,
    task: &hexgate_core::StrmTaskConfig,
    driver: &dyn StorageDriver,
) -> String {
    if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
        let cookies_cfg = state.config.read().cookies.clone();
        let target_name = task.storage_name.trim();
        let matched = if !target_name.is_empty() && !target_name.eq_ignore_ascii_case("115") {
            cookies_cfg
                .main_cookies
                .iter()
                .find(|a| a.enabled && a.name.trim().eq_ignore_ascii_case(target_name))
        } else {
            cookies_cfg
                .main_cookies
                .iter()
                .find(|a| a.enabled && !a.cookie.trim().is_empty())
        };
        if let Some(acct) = matched {
            let qk = acct.quota_key();
            if !qk.trim().is_empty() {
                return qk;
            }
        }
    }
    resolve_account_key("", driver)
}

async fn execute_mcp_subscriptions_discover(
    tmdb: &hexgate_organizer::TmdbClient,
    args: &Value,
) -> Result<Value, McpToolDispatchError> {
    let query = {
        let q = mcp_arg_str(args, "query");
        if !q.is_empty() {
            q
        } else {
            mcp_arg_str(args, "q")
        }
    };
    if query.is_empty() {
        return Err(McpToolDispatchError::Execution("query 不能为空".into()));
    }
    let raw_kind = {
        let k = mcp_arg_str(args, "kind");
        if !k.is_empty() {
            k
        } else {
            mcp_arg_str(args, "media_type")
        }
    };
    let kind = match raw_kind.to_ascii_lowercase().as_str() {
        "movie" => "movie",
        "tv" => "tv",
        _ => "multi",
    };
    let year_raw = mcp_arg_i64(args, "year", 0);
    let year = (year_raw > 0).then_some(year_raw as i32);
    let results = tmdb
        .discover_search(kind, &query, year)
        .await
        .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
    Ok(json!({ "results": results }))
}

async fn dispatch_mcp_tool(
    state: &AppState,
    name: &str,
    args: &Value,
) -> Result<Value, McpToolDispatchError> {
    let tool = name.trim();
    match tool {
        // 1. system_overview (plus aliases)
        "system_overview" | "get_system_overview" | "hexgate_overview" => {
            let cfg = state.config.read().clone();
            let scheduled = state
                .scheduler_bridge()
                .map(|b| b.list_jobs())
                .unwrap_or_default();
            let configured = !cfg.cookies.main_cookies.is_empty()
                || !cfg.open_platform.accounts.is_empty()
                || state.pool115.primary_driver().is_some()
                || !state.drivers.list().is_empty();
            let embedded = state.is_embedded_in_lux();
            Ok(json!({
                "configured": configured,
                "embedded_in_lux": embedded,
                "emby_configured": embedded || !cfg.emby.url.trim().is_empty(),
                "strm_tasks": cfg.strm.tasks.len(),
                "organizer_tasks": cfg.organizer.tasks.len(),
                "delayed_delete": cfg.emby.delayed_delete_enabled,
                "scheduled_tasks": scheduled,
                "pool115": state.pool115.stats(),
                "drivers": state.drivers.list(),
                "downloaders": state.downloaders.len(),
                "sources": state.sources.len(),
            }))
        }

        // 2. accounts_budget_status (plus alias list_115_accounts)
        "accounts_budget_status" | "list_115_accounts" => {
            let filter = mcp_arg_str(args, "account_name").to_ascii_lowercase();
            let cfg = state.config.read().clone();
            let mut accounts = Vec::new();
            let mut push_acc =
                |name: String, role: &str, enabled: bool, quota_key: String, daily_budget: u64| {
                    if !filter.is_empty() && !name.to_ascii_lowercase().contains(&filter) {
                        return;
                    }
                    let snap = state.budgets.snapshot(&quota_key);
                    accounts.push(json!({
                    "name": name,
                    "role": role,
                    "enabled": enabled,
                    "quota_key": quota_key,
                    "daily_budget": if daily_budget > 0 { daily_budget } else { snap.daily_budget },
                    "budget": snap,
                }));
                };

            for (idx, c) in cfg.cookies.main_cookies.iter().enumerate() {
                if c.cookie.trim().is_empty() {
                    continue;
                }
                let name = if c.name.trim().is_empty() {
                    format!("主账号 #{}", idx + 1)
                } else {
                    c.name.trim().to_owned()
                };
                push_acc(name, "main", c.enabled, c.quota_key(), c.daily_budget);
            }
            for (idx, c) in cfg.cookies.guest_cookies.iter().enumerate() {
                if c.cookie.trim().is_empty() {
                    continue;
                }
                let name = if c.name.trim().is_empty() {
                    format!("客号 #{}", idx + 1)
                } else {
                    c.name.trim().to_owned()
                };
                push_acc(name, "guest", c.enabled, c.quota_key(), c.daily_budget);
            }
            for (idx, acc) in cfg.open_platform.accounts.iter().enumerate() {
                if acc.access_token.trim().is_empty() && acc.refresh_token.trim().is_empty() {
                    continue;
                }
                let name = if acc.name.trim().is_empty() {
                    format!("Open115 #{}", idx + 1)
                } else {
                    acc.name.trim().to_owned()
                };
                let role = if acc.role.trim().is_empty() {
                    "open"
                } else {
                    acc.role.trim()
                };
                let (quota_key, eff_budget) =
                    crate::state::open115_quota_key_and_budget(acc, &cfg, None);
                push_acc(name, role, acc.enabled, quota_key, eff_budget);
            }
            Ok(json!({
                "accounts": accounts,
                "count": accounts.len(),
                "snapshots": state.budgets.list_snapshots(),
            }))
        }

        // 3. tasks_list (plus alias list_strm_tasks)
        "tasks_list" | "list_strm_tasks" => {
            let cfg = state.config.read().clone();
            let strm_list: Vec<Value> = cfg
                .strm
                .tasks
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    json!({
                        "index": i,
                        "name": t.name,
                        "enabled": t.enabled,
                        "storage_name": t.storage_name,
                        "path": t.path,
                        "output_dir": t.output_dir,
                    })
                })
                .collect();
            let org_list: Vec<Value> = cfg
                .organizer
                .tasks
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    json!({
                        "index": i,
                        "name": t.name,
                        "enabled": t.enabled,
                        "task_type": t.task_type,
                        "source_path": t.source_path,
                        "movie_dest_path": t.movie_dest_path,
                        "tv_dest_path": t.tv_dest_path,
                    })
                })
                .collect();
            let scheduled = state
                .scheduler_bridge()
                .map(|b| b.list_jobs())
                .unwrap_or_default();
            Ok(json!({
                "strm_tasks": strm_list.len(),
                "organizer_tasks": org_list.len(),
                "strm_task_items": strm_list,
                "organizer_task_items": org_list,
                "scheduled": scheduled,
            }))
        }

        // 4. organizer_records_list (plus alias list_organizer_records)
        "organizer_records_list" | "list_organizer_records" => {
            let status_filter = mcp_arg_str(args, "status").to_ascii_lowercase();
            let limit = mcp_arg_i64(args, "limit", 20).clamp(1, 200);
            let rows = state
                .store
                .list_organizer_records(limit * 4)
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
            let filtered: Vec<_> = rows
                .into_iter()
                .filter(|r| {
                    status_filter.is_empty() || r.status.trim().eq_ignore_ascii_case(&status_filter)
                })
                .take(limit as usize)
                .collect();
            Ok(json!({ "total": filtered.len(), "records": filtered }))
        }

        // 5. organizer_tmdb_search
        "organizer_tmdb_search" => {
            let query = mcp_arg_str(args, "query");
            if query.is_empty() {
                return Err(McpToolDispatchError::Execution("query 不能为空".into()));
            }
            let raw_type = mcp_arg_str(args, "type");
            let media_type = if raw_type.eq_ignore_ascii_case("tv") {
                "tv"
            } else {
                "movie"
            };
            let year_raw = mcp_arg_i64(args, "year", 0);
            let year = (year_raw > 0).then_some(year_raw as i32);
            let tmdb = state.tmdb_client();
            let tmdb_res = tmdb.search_options(media_type, &query, year).await;
            match tmdb_res {
                Ok(results) if !results.is_empty() => Ok(json!({ "results": results })),
                Ok(results) => {
                    let douban = state.douban_client();
                    let hint = douban
                        .search_subject(&query, media_type)
                        .await
                        .ok()
                        .flatten();
                    Ok(json!({ "results": results, "douban_hint": hint }))
                }
                Err(e) => {
                    let douban = state.douban_client();
                    if let Ok(Some(hint)) = douban.search_subject(&query, media_type).await {
                        Ok(json!({ "results": [], "douban_hint": hint }))
                    } else {
                        Err(McpToolDispatchError::Execution(e.to_string()))
                    }
                }
            }
        }

        // 6. deletions_pending_list (plus alias list_pending_deletions)
        "deletions_pending_list" | "list_pending_deletions" => {
            let status_raw = mcp_arg_str(args, "status").to_ascii_lowercase();
            let status_filter = if status_raw.is_empty() {
                "pending".to_owned()
            } else if status_raw == "all" {
                String::new()
            } else {
                status_raw
            };
            let all = state
                .store
                .list_pending_deletions(200)
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
            let items: Vec<_> = all
                .into_iter()
                .filter(|r| {
                    status_filter.is_empty() || r.status.trim().eq_ignore_ascii_case(&status_filter)
                })
                .collect();
            Ok(json!({ "items": items, "count": items.len() }))
        }

        // 7. deletions_pending_restore
        "deletions_pending_restore" => {
            let id = mcp_arg_i64(args, "id", 0);
            if id <= 0 {
                return Err(McpToolDispatchError::Execution("id 必须大于 0".into()));
            }
            let item = state
                .store
                .get_pending_deletion(id)
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?
                .ok_or_else(|| {
                    McpToolDispatchError::Execution(format!("未找到待删除记录 #{id}"))
                })?;
            state
                .store
                .update_pending_deletion_status(item.id, "restored", "")
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
            Ok(json!({
                "restored_id": item.id,
                "remote_path": item.remote_path,
                "status": "restored",
            }))
        }

        // 8. share_transfer_execute (plus alias transfer_share / submit_link)
        "share_transfer_execute" | "transfer_share" | "submit_link" => {
            let confirm = args
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !confirm {
                return Err(McpToolDispatchError::Execution(
                    "此操作会向 115 转存并触发整理，请传入 confirm=true 显式确认".into(),
                ));
            }
            let link = mcp_arg_str(args, "link");
            if link.is_empty() {
                return Err(McpToolDispatchError::Execution("link 不能为空".into()));
            }
            let inspected = hexgate_subscription::inspect_resource_links(&link);
            let share_item = inspected
                .iter()
                .find(|it| !it.share_code.trim().is_empty())
                .ok_or_else(|| {
                    McpToolDispatchError::Execution("未能从 link 解析出有效的 115 分享码".into())
                })?;
            let pwd = if !share_item.receive_code.trim().is_empty() {
                share_item.receive_code.trim().to_owned()
            } else {
                mcp_arg_str(args, "receive_code")
            };

            let requested_storage = {
                let s = mcp_arg_str(args, "storage");
                if !s.is_empty() {
                    s
                } else {
                    mcp_arg_str(args, "driver_name")
                }
            };
            let driver = if !requested_storage.is_empty() {
                state.resolve_115_driver_strict(&requested_storage)
            } else {
                state.pool115.primary_driver()
            }
            .ok_or_else(|| McpToolDispatchError::Execution("未配置可用的 115 账号".into()))?;

            let cfg = state.config.read().clone();
            let save_path = {
                let configured = cfg.organizer.share_transfer.save_path.trim();
                if !configured.is_empty() {
                    hexgate_core::normalize_cloud_path(configured)
                } else {
                    "/转存".to_owned()
                }
            };
            let dir_id = driver
                .ensure_dir_path(&save_path)
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;

            let before_names: HashSet<String> = driver
                .list_dir(&dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .collect();
            let share_entries = driver
                .list_share_files_recursive(&share_item.share_code, &pwd, 4)
                .await
                .unwrap_or_default();

            driver
                .receive_share(&share_item.share_code, &pwd, &dir_id)
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;

            let after_names: Vec<String> = driver
                .list_dir(&dir_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.name)
                .filter(|n| !before_names.contains(n))
                .collect();
            let (top_level_names, snapshot_files) =
                extract_share_snapshot_entries(&share_entries, &after_names);

            let tmdb_id = mcp_arg_i64(args, "tmdb_id", 0);
            let media_type = mcp_arg_str(args, "media_type").to_ascii_lowercase();
            let (job_id, snap_id, job_status, error_code) = create_mcp_share_transfer_pipeline_job(
                state,
                &cfg,
                &share_item.share_code,
                &pwd,
                &save_path,
                driver.account_name(),
                tmdb_id,
                &media_type,
                &top_level_names,
                &snapshot_files,
            )
            .await?;
            Ok(json!({
                "ok": true,
                "share_code": share_item.share_code,
                "save_path": save_path,
                "pipeline_job_id": job_id,
                "snapshot_id": snap_id,
                "status": job_status,
                "error_code": error_code,
                "top_level_names": top_level_names,
            }))
        }

        // 9. strm_task_run (plus alias trigger_strm_task)
        "strm_task_run" | "trigger_strm_task" => {
            let idx_raw = mcp_arg_i64(args, "index", -1);
            if idx_raw < 0 {
                return Err(McpToolDispatchError::Execution("index 无效".into()));
            }
            let idx = idx_raw as usize;
            let (task, strm_cfg, system_host) = {
                let cfg = state.config.read();
                let Some(task) = cfg.strm.tasks.get(idx).cloned() else {
                    return Err(McpToolDispatchError::Execution(format!(
                        "STRM 任务 #{idx} 不存在"
                    )));
                };
                (task, cfg.strm.clone(), cfg.system.host.clone())
            };
            let storage_key = if task.storage_name.trim().is_empty() {
                "115"
            } else {
                task.storage_name.trim()
            };
            let driver = state
                .drivers
                .get(storage_key)
                .or_else(|| {
                    (storage_key.eq_ignore_ascii_case("115")
                        || storage_key.eq_ignore_ascii_case("p115"))
                    .then(|| state.drivers.default_115())
                    .flatten()
                })
                .or_else(|| {
                    state
                        .resolve_115_driver_strict(storage_key)
                        .map(|d| d as Arc<dyn StorageDriver>)
                })
                .ok_or_else(|| {
                    McpToolDispatchError::Execution(format!("未找到存储驱动: {storage_key}"))
                })?;

            let effective_task = resolve_effective_task_for_driver(&task, driver.as_ref());
            let effective_output_dir = strm_cfg.effective_output_dir(&effective_task);
            let account_key = resolve_mcp_strm_account_key(state, &effective_task, driver.as_ref());
            let baseline_task_key = scoped_baseline_task_key(&account_key, &effective_task.name);

            let task_id = format!("strm:{idx}");
            let task_name = if effective_task.name.trim().is_empty() {
                format!("STRM #{idx}")
            } else {
                effective_task.name.clone()
            };
            let handle = state
                .runtime_tasks
                .start(&task_id, TaskKind::Strm, &task_name, Some(idx))
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;

            let bg_state = state.clone();
            let bg_task_name = task_name.clone();
            let bg_effective_task = effective_task.clone();
            let bg_account_key = account_key.clone();
            let bg_baseline_key = baseline_task_key.clone();
            let bg_system_host = system_host.clone();
            tokio::spawn(async move {
                handle.set_current_item(&bg_effective_task.path, "正在扫描目录并生成 STRM...");
                let all_output_dirs: Vec<String> = strm_cfg
                    .tasks
                    .iter()
                    .map(|t| strm_cfg.effective_output_dir(t))
                    .filter(|d| !d.trim().is_empty())
                    .collect();
                let opts = StrmRunOptions {
                    all_output_dirs,
                    cancel: Some(handle.cancel_token().subscribe()),
                    account_key: Some(bg_account_key),
                    baseline_task_key: Some(bg_baseline_key),
                    system_host: bg_system_host,
                    redirect_port: 0,
                    embedded_protocol: Some(bg_state.is_embedded_in_lux()),
                };
                let scope = binding_scope_for_strm_task(idx);
                let scoped_gen = bg_state
                    .store
                    .get_binding_generation(&scope)
                    .await
                    .unwrap_or(0);
                let effective_gen = bg_state.strm.resolve_binding_generation(scoped_gen).await;
                match bg_state
                    .strm
                    .run_task_with_options(
                        driver,
                        &strm_cfg,
                        &bg_effective_task,
                        effective_gen,
                        opts,
                    )
                    .await
                {
                    Ok(report) => {
                        handle.complete(format!(
                            "完成: 写入 {} / 未变 {}",
                            report.strm_written, report.strm_unchanged
                        ));
                    }
                    Err(e) => {
                        handle.fail(format!("{bg_task_name} 失败: {e}"));
                    }
                }
            });

            Ok(json!({
                "triggered": true,
                "index": idx,
                "task_id": task_id,
                "task_name": task_name,
                "storage_type": effective_task.storage_type,
                "effective_output_dir": effective_output_dir,
                "account_key": account_key,
                "baseline_task_key": baseline_task_key,
                "system_host": system_host,
                "message": format!("STRM 任务 #{idx} 已触发"),
            }))
        }

        // 10. subscriptions_health
        "subscriptions_health" => {
            let cfg = state.config_snapshot();
            let subs = state.store.list_subscriptions().await.unwrap_or_default();
            let claims = state
                .store
                .list_episode_claims(100)
                .await
                .unwrap_or_default();
            let landing = evaluate_downloader_landing_health(state).await;
            let source_count = state.sources.len();
            let downloader_count = state.downloaders.len();
            let has_115 =
                state.drivers.default_115().is_some() || state.pool115.primary_driver().is_some();
            let has_storage = !state.drivers.list().is_empty() || has_115;
            let has_tmdb = state.has_effective_tmdb_api_key();
            let embedded_lux_catalog = state.is_embedded_in_lux() || state.host_catalog().is_some();
            let has_emby = embedded_lux_catalog
                || (!cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty());
            let scheduler_enabled = cfg.subscription.effective_scheduler_enabled();

            let mut checks: Vec<Value> = Vec::new();
            let mut worst = "ok";
            let mut record_check = |key: &str, label: &str, st: &str, detail: String| {
                if st == "error" {
                    worst = "error";
                } else if st == "warn" && worst != "error" {
                    worst = "warn";
                }
                checks.push(json!({
                    "key": key,
                    "label": label,
                    "status": st,
                    "detail": detail,
                }));
            };

            if scheduler_enabled {
                record_check("scheduler", "后台自动巡检", "ok", "后台调度运行中".into());
            } else {
                record_check(
                    "scheduler",
                    "后台自动巡检",
                    "warn",
                    "订阅后台自动巡检已暂停".into(),
                );
            }
            if has_tmdb {
                record_check("tmdb", "TMDB 元数据", "ok", "TMDB API Key 已配置".into());
            } else {
                record_check(
                    "tmdb",
                    "TMDB 元数据",
                    "error",
                    "尚未配置 TMDB API Key".into(),
                );
            }
            if has_storage {
                record_check("storage", "目标云盘落点", "ok", "云盘存储实例已就绪".into());
            } else {
                record_check(
                    "storage",
                    "目标云盘落点",
                    "error",
                    "尚未启用任何云盘存储实例".into(),
                );
            }
            if embedded_lux_catalog {
                record_check(
                    "emby_shadow",
                    "Lux 媒体库直连对账",
                    "ok",
                    "已内置直连 Lux 媒体库".into(),
                );
            } else if has_emby {
                record_check(
                    "emby_shadow",
                    "Emby 影子库对账",
                    "ok",
                    "已接入 Emby 影子库".into(),
                );
            } else {
                record_check(
                    "emby_shadow",
                    "Emby 影子库对账",
                    "warn",
                    "未配置 Emby 连接".into(),
                );
            }
            if source_count > 0 {
                record_check(
                    "sources",
                    "资源获取通道",
                    "ok",
                    format!("已启用 {source_count} 个外部资源源插件"),
                );
            } else {
                record_check(
                    "sources",
                    "资源获取通道",
                    "warn",
                    "尚未启用外部资源源插件".into(),
                );
            }
            record_check(
                "claims",
                "剧集防重锁",
                "ok",
                format!("{} 条活跃锁定", claims.len()),
            );

            Ok(json!({
                "ok": true,
                "status": worst,
                "checks": checks,
                "subscription_count": subs.len(),
                "active_claims": claims.len(),
                "source_count": source_count,
                "downloader_count": downloader_count,
                "has_115": has_115,
                "landing_health": landing,
            }))
        }

        // 11. subscriptions_list (plus alias list_subscriptions)
        "subscriptions_list" | "list_subscriptions" => {
            let status_filter = mcp_arg_str(args, "status").to_ascii_lowercase();
            let subs = state
                .store
                .list_subscriptions()
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
            let items: Vec<_> = subs
                .into_iter()
                .filter(|s| {
                    status_filter.is_empty()
                        || status_filter == "all"
                        || s.status.trim().eq_ignore_ascii_case(&status_filter)
                })
                .collect();
            Ok(json!({ "subscriptions": items, "count": items.len() }))
        }

        // 12. subscriptions_detail
        "subscriptions_detail" => {
            let id = mcp_arg_i64(args, "id", 0);
            if id <= 0 {
                return Err(McpToolDispatchError::Execution("id 必须大于 0".into()));
            }
            let sub = state
                .store
                .get_subscription(id)
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?
                .ok_or_else(|| McpToolDispatchError::Execution(format!("未找到订阅 #{id}")))?;
            let wanted = state.store.list_wanted_items(id).await.unwrap_or_default();
            Ok(json!({
                "subscription": sub,
                "wanted_items": wanted,
                "wanted_count": wanted.len(),
            }))
        }

        // 13. subscriptions_discover (plus alias hexgate_discover_search)
        "subscriptions_discover" | "hexgate_discover_search" => {
            let tmdb = state
                .shared_tmdb_client()
                .unwrap_or_else(|| Arc::new(state.tmdb_client()));
            execute_mcp_subscriptions_discover(tmdb.as_ref(), args).await
        }

        // 14. subscriptions_create (plus alias create_subscription)
        "subscriptions_create" | "create_subscription" => {
            let kind = mcp_arg_str(args, "kind").to_ascii_lowercase();
            let tmdb_id = mcp_arg_i64(args, "tmdb_id", 0);
            if (kind != "movie" && kind != "tv") || tmdb_id <= 0 {
                return Err(McpToolDispatchError::Execution(
                    "必须提供有效的 kind(movie|tv) 与 tmdb_id".into(),
                ));
            }
            let title_override = mcp_arg_str(args, "title");
            let mut explicit_seasons: Vec<i64> = args
                .get("seasons")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| {
                            v.as_i64()
                                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                        })
                        .filter(|&s| s >= 0)
                        .collect()
                })
                .unwrap_or_default();
            explicit_seasons.sort_unstable();
            explicit_seasons.dedup();

            // Idempotent reuse if subscription for `(kind, tmdb_id)` already exists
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
                let existing = state
                    .store
                    .get_subscription(existing_id)
                    .await
                    .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
                let wanted = state
                    .store
                    .list_wanted_items(existing_id)
                    .await
                    .unwrap_or_default();
                return Ok(json!({
                    "id": existing_id,
                    "subscription": existing,
                    "wanted_items": wanted,
                    "wanted_count": wanted.len(),
                    "reused": true,
                }));
            }

            let mut seasons_episodes: Vec<(i64, i64)> = Vec::new();
            let mut media_seasons_to_save: Vec<MediaSeasonRow> = Vec::new();
            let mut fetched_details: Option<hexgate_organizer::TmdbSubscriptionDetails> = None;

            let media_row = if let Some(tmdb) = state.shared_tmdb_client()
                && let Ok(det) = tmdb.fetch_subscription_details(&kind, tmdb_id).await
            {
                if kind == "tv" {
                    let wanted_seasons: HashSet<i64> = explicit_seasons.iter().copied().collect();
                    for s in &det.seasons {
                        if s.season_number < 0 {
                            continue;
                        }
                        let ep_count = s.episode_count.max(s.episodes.len() as i32) as i64;
                        if s.season_number == 0 && ep_count <= 0 {
                            continue;
                        }
                        media_seasons_to_save.push(MediaSeasonRow {
                            id: 0,
                            media_item_id: 0,
                            season_number: s.season_number as i64,
                            name: s.name.clone(),
                            air_date: s.air_date.clone(),
                            episode_count: ep_count.max(1),
                            episodes_json: serde_json::to_string(&s.episodes)
                                .unwrap_or_else(|_| "[]".into()),
                            created_at: String::new(),
                            updated_at: String::new(),
                        });
                        let include = if !wanted_seasons.is_empty() {
                            wanted_seasons.contains(&(s.season_number as i64))
                        } else {
                            s.season_number > 0
                        };
                        if include {
                            seasons_episodes.push((s.season_number as i64, ep_count.max(1)));
                        }
                    }
                }
                let row = MediaItemRow {
                    id: 0,
                    kind: kind.clone(),
                    tmdb_id: det.tmdb_id,
                    imdb_id: det.imdb_id.clone(),
                    douban_id: String::new(),
                    title: det.title.clone(),
                    original_title: det.original_title.clone(),
                    year: det.year.unwrap_or(0) as i64,
                    status: det.status.clone(),
                    release_date: det.release_date.clone(),
                    poster_path: det.poster_path.clone(),
                    backdrop_path: det.backdrop_path.clone(),
                    created_at: String::new(),
                    updated_at: String::new(),
                };
                fetched_details = Some(det);
                row
            } else {
                if kind == "tv" {
                    if !explicit_seasons.is_empty() {
                        for &s in &explicit_seasons {
                            seasons_episodes.push((s, 1));
                        }
                    } else if let Ok(Some(mid)) = sqlx::query_scalar::<_, i64>(
                        "SELECT id FROM media_items WHERE LOWER(kind) = LOWER(?) AND tmdb_id = ? LIMIT 1",
                    )
                    .bind(&kind)
                    .bind(tmdb_id)
                    .fetch_optional(state.store.pool())
                    .await
                    {
                        let pre_seasons = state
                            .store
                            .list_media_seasons(mid)
                            .await
                            .unwrap_or_default();
                        for ps in &pre_seasons {
                            if ps.season_number > 0 {
                                seasons_episodes.push((ps.season_number, ps.episode_count.max(1)));
                            }
                        }
                        media_seasons_to_save = pre_seasons;
                    }
                }
                let fallback_title = if title_override.is_empty() {
                    format!("TMDB #{tmdb_id}")
                } else {
                    title_override
                };
                MediaItemRow {
                    id: 0,
                    kind: kind.clone(),
                    tmdb_id,
                    imdb_id: String::new(),
                    douban_id: String::new(),
                    title: fallback_title.clone(),
                    original_title: fallback_title,
                    year: 0,
                    status: String::new(),
                    release_date: String::new(),
                    poster_path: String::new(),
                    backdrop_path: String::new(),
                    created_at: String::new(),
                    updated_at: String::new(),
                }
            };

            let selection_mode = {
                let m = mcp_arg_str(args, "selection_mode");
                if m.eq_ignore_ascii_case("rule") {
                    "rule".to_owned()
                } else {
                    "smart".to_owned()
                }
            };
            let resolved_rule_set_id: Option<i64> = if selection_mode == "rule" {
                let explicit_id = args
                    .get("rule_set_id")
                    .and_then(Value::as_i64)
                    .filter(|&v| v > 0);
                if explicit_id.is_some() {
                    explicit_id
                } else {
                    let rules = hexgate_subscription::load_rule_sets(&state.store)
                        .await
                        .unwrap_or_default();
                    let pick_identity = hexgate_subscription::MediaIdentity {
                        kind: kind.clone(),
                        tmdb_id: media_row.tmdb_id,
                        title: media_row.title.clone(),
                        original_title: media_row.original_title.clone(),
                        year: media_row.year as i32,
                        original_language: fetched_details
                            .as_ref()
                            .map(|d| d.original_language.clone())
                            .unwrap_or_default(),
                        origin_countries: fetched_details
                            .as_ref()
                            .map(|d| d.origin_countries.clone())
                            .unwrap_or_default(),
                        genre_ids: fetched_details
                            .as_ref()
                            .map(|d| d.genre_ids.clone())
                            .unwrap_or_default(),
                        ..Default::default()
                    };
                    match hexgate_subscription::pick_rule_set(&pick_identity, &rules) {
                        Some((picked, _)) => Some(picked.id),
                        None => {
                            return Err(McpToolDispatchError::Execution(
                                "规则模式需要绑定规则组，当前尚未配置可用规则组".into(),
                            ));
                        }
                    }
                }
            } else {
                None
            };
            let cfg_sub = state.config.read().subscription.clone();
            let target_storage_id = {
                let t = mcp_arg_str(args, "target_storage_id");
                if !t.is_empty() {
                    t
                } else if !cfg_sub.default_storage_id.trim().is_empty() {
                    cfg_sub.default_storage_id.trim().to_owned()
                } else {
                    "115".to_owned()
                }
            };
            let upgrade_enabled = args
                .get("upgrade_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let follow_future = if kind == "movie" {
                false
            } else {
                args.get("follow_future")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
            };

            // Full real subscription creation chain: upsert media + create subscription +
            // initialize wanted units + persist rich seasons & L1 identity meta + shadow reconcile.
            let sub_id = state
                .subscription
                .subscribe_media(&media_row, &seasons_episodes, &target_storage_id)
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;

            if let Ok(Some(sub)) = state.store.get_subscription(sub_id).await
                && !media_seasons_to_save.is_empty()
            {
                for ms in &mut media_seasons_to_save {
                    ms.media_item_id = sub.media_item_id;
                }
                let _ = state
                    .store
                    .upsert_media_seasons(sub.media_item_id, &media_seasons_to_save)
                    .await;
            }

            let ident_meta = if let Some(ref det) = fetched_details {
                MediaIdentityMeta::from_tmdb_subscription_details(det)
            } else {
                MediaIdentityMeta {
                    tmdb_id: media_row.tmdb_id,
                    imdb_id: media_row.imdb_id.clone(),
                    title: media_row.title.clone(),
                    original_title: media_row.original_title.clone(),
                    year: media_row.year as i32,
                    ..Default::default()
                }
            };
            let _ = state
                .subscription
                .save_subscription_identity_meta(sub_id, &ident_meta)
                .await;

            let mut final_seasons: Vec<i64> = if !explicit_seasons.is_empty() {
                explicit_seasons
            } else {
                seasons_episodes
                    .iter()
                    .map(|(s, _)| *s)
                    .filter(|&s| s >= 0)
                    .collect()
            };
            final_seasons.sort_unstable();
            final_seasons.dedup();
            if kind == "movie" {
                final_seasons.clear();
            }
            let seasons_json =
                serde_json::to_string(&final_seasons).unwrap_or_else(|_| "[]".into());
            let now_iso = Utc::now().to_rfc3339();
            let _ = sqlx::query(
                r#"UPDATE subscriptions
                   SET selection_mode = ?,
                       rule_set_id = ?,
                       seasons_json = ?,
                       follow_future = ?,
                       upgrade_enabled = ?,
                       downloader_id = CASE WHEN ? <> '' THEN ? ELSE downloader_id END,
                       updated_at = ?
                   WHERE id = ?"#,
            )
            .bind(&selection_mode)
            .bind(resolved_rule_set_id)
            .bind(&seasons_json)
            .bind(follow_future)
            .bind(upgrade_enabled)
            .bind(cfg_sub.default_downloader_id.trim())
            .bind(cfg_sub.default_downloader_id.trim())
            .bind(&now_iso)
            .bind(sub_id)
            .execute(state.store.pool())
            .await;

            let reconcile = state
                .subscription
                .reconcile_subscription_with_shadow(sub_id)
                .await
                .ok();
            let saved = state
                .store
                .get_subscription(sub_id)
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
            let wanted = state
                .store
                .list_wanted_items(sub_id)
                .await
                .unwrap_or_default();
            Ok(json!({
                "id": sub_id,
                "subscription": saved,
                "wanted_items": wanted,
                "wanted_count": wanted.len(),
                "reconciled": reconcile.is_some(),
                "reused": false,
            }))
        }

        // 15. subscriptions_search_now (delegates directly to organizer_sub::run_targeted_subscription_grab)
        "subscriptions_search_now" => {
            let id = mcp_arg_i64(args, "id", 0);
            if id <= 0 {
                return Err(McpToolDispatchError::Execution("id 必须大于 0".into()));
            }
            if !state.begin_subscription_search(id) {
                return Err(McpToolDispatchError::Execution(
                    "该订阅正在后台搜源中，请稍候".into(),
                ));
            }
            let _search_guard = McpSubscriptionSearchGuard { state, id };

            let mut val = crate::routes::organizer_sub::run_targeted_subscription_grab(
                state,
                id,
                None,
                None,
                None,
                &[],
            )
            .await
            .map_err(|(_, msg)| McpToolDispatchError::Execution(msg))?;

            if let Some(obj) = val.as_object_mut() {
                if !obj.contains_key("searched_sources")
                    && let Some(v) = obj.get("queried_sources").cloned()
                {
                    obj.insert("searched_sources".into(), v);
                }
                if !obj.contains_key("candidates_found")
                    && let Some(v) = obj.get("fetched_items").cloned()
                {
                    obj.insert("candidates_found".into(), v);
                }
                if !obj.contains_key("delivered_count")
                    && let Some(v) = obj.get("dispatched_units").cloned()
                {
                    obj.insert("delivered_count".into(), v);
                }
            }
            Ok(val)
        }

        // 16. downloaders_landing_health
        "downloaders_landing_health" => Ok(evaluate_downloader_landing_health(state).await),

        // Backward-compatible & supplementary operational aliases
        "hexgate_inspect_links" => {
            let text = {
                let t = mcp_arg_str(args, "text");
                if !t.is_empty() {
                    t
                } else {
                    mcp_arg_str(args, "link")
                }
            };
            Ok(json!(hexgate_subscription::inspect_resource_links(&text)))
        }
        "hexgate_list_downloaders" | "list_downloader_tasks" => {
            let mut downloaders = Vec::new();
            let mut tasks = Vec::new();
            let dl_snapshot: Vec<_> = state
                .downloaders
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect();
            for (id, dl) in dl_snapshot {
                downloaders.push(json!({ "id": id, "kind": dl.kind() }));
                if let Ok(Ok(list)) =
                    tokio::time::timeout(Duration::from_secs(3), dl.list_tasks()).await
                {
                    for t in list {
                        tasks.push(json!({
                            "downloader_id": id,
                            "task": normalize_downloader_task_json(&t),
                        }));
                    }
                }
            }
            Ok(json!({ "downloaders": downloaders, "tasks": tasks }))
        }
        "hexgate_pt_keepalive_status" => {
            let mut persisted = load_pt_keepalive_persisted_state(state).await;
            let (summary, items, _) =
                build_pt_keepalive_status_payload_with_state(state, &mut persisted).await;
            Ok(json!({
                "catalog_count": ptcatalog::builtin_presets().len(),
                "summary": summary,
                "items": items,
                "snapshots": state.pt_keepalive.snapshots(),
            }))
        }
        "hexgate_hexpool_status" | "get_hexpool_status" => {
            let stats = state.services.hexpool.stats().await.ok();
            let quota = state.services.hexpool.assist_quota_snapshot().await;
            Ok(json!({
                "ws_connected": state.services.hexpool.ws_connected(),
                "stats": stats,
                "assist_quota": quota,
            }))
        }
        "list_emby_users" => {
            let users = state
                .services
                .monitor
                .list_users()
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
            Ok(json!({ "users": users, "count": users.len() }))
        }
        "get_emby_monitor_status" => {
            let st = state.services.monitor.status();
            let snapshots = state.services.monitor.active_session_snapshots();
            Ok(json!({
                "running": state.services.monitor.is_running(),
                "active_sessions": st.active_sessions,
                "active_users": st.active_users,
                "sessions": snapshots,
            }))
        }
        "query_system_logs" => {
            let level = mcp_arg_str(args, "level");
            let category = mcp_arg_str(args, "category");
            let search = mcp_arg_str(args, "search");
            let limit = mcp_arg_i64(args, "limit", 50).clamp(1, 200);
            let page = state
                .store
                .query_system_logs(SystemLogQuery {
                    level: (!level.is_empty()).then_some(level),
                    category: (!category.is_empty()).then_some(category),
                    search: (!search.is_empty()).then_some(search),
                    limit: Some(limit),
                    page: Some(1),
                    include_total: Some(true),
                    ..Default::default()
                })
                .await
                .map_err(|e| McpToolDispatchError::Execution(e.to_string()))?;
            Ok(json!(page))
        }
        "search_sources" => {
            let keyword = {
                let k = mcp_arg_str(args, "keyword");
                if !k.is_empty() {
                    k
                } else {
                    mcp_arg_str(args, "query")
                }
            };
            if keyword.is_empty() {
                return Err(McpToolDispatchError::Execution("keyword 不能为空".into()));
            }
            let sq = SearchQuery {
                keyword,
                media_type: mcp_arg_str(args, "media_type"),
                ..Default::default()
            };
            let mut all = Vec::new();
            let mut warnings = Vec::new();
            let src_snapshot: Vec<_> = state
                .sources
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect();
            for (sid, src) in src_snapshot {
                match tokio::time::timeout(Duration::from_secs(10), src.search(&sq)).await {
                    Ok(Ok(items)) => all.extend(items),
                    Ok(Err(e)) => warnings.push(format!("{sid}: {e}")),
                    Err(_) => warnings.push(format!("{sid}: timeout")),
                }
            }
            Ok(json!({ "items": all, "count": all.len(), "warnings": warnings }))
        }
        "trigger_organizer_task" => {
            let idx = mcp_arg_i64(args, "index", -1);
            if idx < 0 {
                return Err(McpToolDispatchError::Execution("index 无效".into()));
            }
            let cfg = state.config.read();
            let Some(task) = cfg.organizer.tasks.get(idx as usize) else {
                return Err(McpToolDispatchError::Execution(format!(
                    "整理任务 #{idx} 不存在"
                )));
            };
            Ok(json!({
                "index": idx,
                "name": task.name,
                "enabled": task.enabled,
                "source_path": task.source_path,
                "message": format!("已定位整理任务 #{idx}（{}）", task.name),
            }))
        }

        // Unknown tool -> explicit JSON-RPC error (-32602), NEVER silent fallback!
        unknown => Err(McpToolDispatchError::UnknownTool(unknown.to_owned())),
    }
}

async fn mcp_rpc(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<McpRpcReq>,
) -> Json<Value> {
    let jsonrpc = if req.jsonrpc.trim().is_empty() {
        "2.0".to_owned()
    } else {
        req.jsonrpc
    };

    match req.method.as_str() {
        "initialize" => Json(json!({
            "jsonrpc": jsonrpc,
            "id": req.id,
            "result": {
                "protocolVersion": "2024-11-05",
                "serverInfo": {
                    "name": "hexgate-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": {
                    "tools": { "listChanged": false }
                }
            }
        })),
        "notifications/initialized" => Json(json!({
            "jsonrpc": jsonrpc,
            "id": req.id,
            "result": {}
        })),
        "ping" => Json(json!({
            "jsonrpc": jsonrpc,
            "id": req.id,
            "result": {}
        })),
        "tools/list" => {
            let tools: Vec<Value> = HEX_MCP_TOOL_CATALOG
                .iter()
                .map(|spec| {
                    let mut props = serde_json::Map::new();
                    for p in spec.properties {
                        props.insert(
                            p.name.to_owned(),
                            json!({ "type": p.ty, "description": p.description }),
                        );
                    }
                    let mut schema = json!({
                        "type": "object",
                        "properties": props,
                    });
                    if !spec.required.is_empty() {
                        schema["required"] = json!(spec.required);
                    }
                    json!({
                        "name": spec.name,
                        "description": format!("{} — {}", spec.summary, spec.description),
                        "inputSchema": schema,
                        "annotations": {
                            "readOnlyHint": spec.read_only,
                            "destructiveHint": spec.destructive,
                            "idempotentHint": spec.idempotent,
                            "openWorldHint": spec.open_world,
                        }
                    })
                })
                .collect();
            Json(json!({
                "jsonrpc": jsonrpc,
                "id": req.id,
                "result": { "tools": tools }
            }))
        }
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if name.is_empty() {
                return Json(json!({
                    "jsonrpc": jsonrpc,
                    "id": req.id,
                    "error": {
                        "code": -32602,
                        "message": "invalid tools/call params: missing tool name"
                    }
                }));
            }
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            match dispatch_mcp_tool(&state, name, &args).await {
                Ok(val) => {
                    let encoded =
                        serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
                    Json(json!({
                        "jsonrpc": jsonrpc,
                        "id": req.id,
                        "result": {
                            "isError": false,
                            "content": [{ "type": "text", "text": encoded }]
                        }
                    }))
                }
                Err(McpToolDispatchError::UnknownTool(unknown)) => Json(json!({
                    "jsonrpc": jsonrpc,
                    "id": req.id,
                    "error": {
                        "code": -32602,
                        "message": format!("unknown tool: {unknown}")
                    }
                })),
                Err(McpToolDispatchError::Execution(err_msg)) => Json(json!({
                    "jsonrpc": jsonrpc,
                    "id": req.id,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": err_msg }]
                    }
                })),
            }
        }
        other => Json(json!({
            "jsonrpc": jsonrpc,
            "id": req.id,
            "error": {
                "code": -32601,
                "message": format!("method not found: {other}")
            }
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, header};
    use hexgate_core::config::{
        CookieAccount, CookiesConfig, OrganizerTaskConfig, StrmTaskConfig, UploadTaskConfig,
    };
    use hexgate_core::{BehaviorEvent, DownloadInfo, SpaceInfo, UploadOutcome, VfsFile};
    use hexgate_db::{Database, PendingDeletionRow};
    use hexgate_p115::ApiEndpoints;
    use hexgate_sources::downloaders::{DownloaderStatus, DownloaderTask};
    use hexgate_subscription::CandidateInput;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    async fn setup_test_app() -> (TempDir, AppState, Router, String) {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db_path = dir.path().join("hexgate.db");
        let db = Database::connect(&db_path).await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();
        // Let any fire-and-forget startup tasks spawned by `sync_runtime_from_config` drain first.
        tokio::task::yield_now().await;
        let token = crate::auth::issue_token(&state.jwt_secret(), "admin", "admin", 3600).unwrap();
        let app = crate::routes::build_router_with_spa_dir(state.clone(), None);
        (dir, state, app, token)
    }

    async fn call_json(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req_builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            req_builder = req_builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let body_bytes = if let Some(v) = body {
            req_builder = req_builder.header(header::CONTENT_TYPE, "application/json");
            serde_json::to_vec(&v).unwrap()
        } else {
            Vec::new()
        };
        let req = req_builder.body(Body::from(body_bytes)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let val = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes) }));
        (status, val)
    }

    struct Mock115ScanDriver {
        account: String,
        files: Vec<VfsFile>,
    }

    #[async_trait]
    impl StorageDriver for Mock115ScanDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            &self.account
        }
        async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
            Ok(VfsFile {
                id: "dir_movies".into(),
                name: path.rsplit('/').next().unwrap_or("Movies").into(),
                path: path.to_owned(),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
            Ok(self.files.clone())
        }
        async fn list_flat_tree(
            &self,
            _root_dir_id: &str,
            _root_path: &str,
            _max_workers: Option<u8>,
        ) -> hexgate_core::Result<Vec<VfsFile>> {
            Ok(self.files.clone())
        }
        async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn move_files(
            &self,
            _target_dir_id: &str,
            _file_ids: &[String],
        ) -> hexgate_core::Result<()> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(
            &self,
            _renames: &HashMap<String, String>,
        ) -> hexgate_core::Result<()> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn resolve_download(
            &self,
            _pick_code: &str,
            _user_agent: &str,
        ) -> hexgate_core::Result<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn upload_file(
            &self,
            _local_path: &FsPath,
            _remote_dir_id: &str,
            _remote_name: &str,
        ) -> hexgate_core::Result<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn list_changes(
            &self,
            _page: usize,
            _limit: usize,
        ) -> hexgate_core::Result<Vec<BehaviorEvent>> {
            Ok(Vec::new())
        }
        async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    struct MockDownloader {
        id: String,
        online: bool,
        save_path: String,
    }

    #[async_trait]
    impl DownloaderClient for MockDownloader {
        fn id(&self) -> &str {
            &self.id
        }
        fn kind(&self) -> &str {
            "qbittorrent"
        }
        async fn list_tasks(&self) -> hexgate_core::Result<Vec<DownloaderTask>> {
            Ok(Vec::new())
        }
        async fn add_url(
            &self,
            _url: &str,
            _save_path: Option<&str>,
            _category: Option<&str>,
        ) -> hexgate_core::Result<()> {
            Ok(())
        }
        async fn get_version_and_free_space(&self) -> hexgate_core::Result<DownloaderStatus> {
            if self.online {
                Ok(DownloaderStatus {
                    ok: true,
                    version: "v4.6.5".into(),
                    free_space_bytes: 500_000_000_000,
                    default_save_path: self.save_path.clone(),
                    message: "ok".into(),
                })
            } else {
                Err(HexError::Network("connection refused".into()))
            }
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

    #[tokio::test]
    async fn openapi_3_0_3_spec_has_non_empty_paths_methods_security_and_schemas() {
        let (_dir, _state, app, tok) = setup_test_app().await;

        let (st, spec) = call_json(&app, "GET", "/api/openapi.json", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(spec["openapi"], "3.0.3");
        assert!(spec["components"]["securitySchemes"]["bearerAuth"].is_object());
        assert!(spec["components"]["schemas"]["SystemOverview"].is_object());
        assert!(spec["components"]["schemas"]["HexPoolScanReport"].is_object());
        assert!(spec["components"]["schemas"]["DownloaderLandingCheck"].is_object());

        let paths = spec["paths"].as_object().expect("paths must be object");
        assert!(
            paths.len() >= 50,
            "expected >= 50 paths, got {}",
            paths.len()
        );
        for (path, item) in paths {
            let methods = item.as_object().expect("path item must be object");
            assert!(
                !methods.is_empty(),
                "OpenAPI path {path} must not be empty {{}}"
            );
            for (method, op) in methods {
                assert!(
                    matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete"),
                    "unexpected method {method} on {path}"
                );
                assert!(
                    op["operationId"].as_str().is_some_and(|s| !s.is_empty()),
                    "missing operationId on {method} {path}"
                );
                assert!(
                    op["summary"].as_str().is_some_and(|s| !s.is_empty()),
                    "missing summary on {method} {path}"
                );
                assert!(
                    op["responses"].as_object().is_some_and(|r| !r.is_empty()),
                    "missing responses on {method} {path}"
                );
            }
        }
    }

    #[tokio::test]
    async fn mcp_server_exposes_16_go_tools_executes_real_calls_and_rejects_unknown_tools() {
        let (_dir, state, app, tok) = setup_test_app().await;

        // Seed a pending deletion record so deletions_pending_list + restore execute against real SQLite
        let del_id = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "115".into(),
                remote_file_id: "fid-1".into(),
                remote_path: "/Movies/Dune.mkv".into(),
                local_path: "/strm/Dune.strm".into(),
                size_bytes: 1024,
                reason: "emby_delete".into(),
                status: "pending".into(),
                purge_after: Utc::now().to_rfc3339(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // 1. initialize
        let (st, init) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

        // 2. notifications/initialized & ping
        let (st, _) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, ping) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(ping["result"].is_object());

        // 3. tools/list -> exact 16 Go tools with inputSchema & annotations
        let (st, list) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 16);
        for t in tools {
            assert!(t["inputSchema"]["type"] == "object");
            assert!(t["annotations"]["readOnlyHint"].is_boolean());
            assert!(t["annotations"]["destructiveHint"].is_boolean());
            assert!(t["annotations"]["idempotentHint"].is_boolean());
            assert!(t["annotations"]["openWorldHint"].is_boolean());
        }

        // 4. tools/call: real execution on deletions_pending_list + restore + subscriptions_create
        let (st, res) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "deletions_pending_list", "arguments": { "status": "pending" } }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res["result"]["isError"], false);
        assert!(
            res["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("/Movies/Dune.mkv")
        );

        let (st, restored) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "deletions_pending_restore", "arguments": { "id": del_id } }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(restored["result"]["isError"], false);
        assert_eq!(
            state
                .store
                .get_pending_deletion(del_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "restored"
        );

        let (st, sub_created) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "subscriptions_create",
                    "arguments": { "kind": "movie", "tmdb_id": 603, "title": "The Matrix" }
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(sub_created["result"]["isError"], false);
        assert_eq!(state.store.list_subscriptions().await.unwrap().len(), 1);

        // Destructive share_transfer_execute without confirm=true -> isError: true
        let (st, denied) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "share_transfer_execute",
                    "arguments": { "link": "https://115.com/s/sw123" }
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(denied["result"]["isError"], true);
        assert!(
            denied["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("confirm=true")
        );

        // 5. Unknown tool MUST return JSON-RPC error -32602 (never silent overview!)
        let (st, unk) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "nonexistent_tool_xyz", "arguments": {} }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(unk["error"]["code"], -32602);
        assert!(unk["result"].is_null());

        // 6. Unknown JSON-RPC method -> -32601
        let (st, bad_method) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({"jsonrpc": "2.0", "id": 9, "method": "bogus/method"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(bad_method["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn hexpool_scan_publish_crud_and_receive_creates_media_pipeline_job() {
        let (_dir, state, app, tok) = setup_test_app().await;

        // 1. Register mock 115 StorageDriver with 1 pure movie + 1 impure sample
        let pure_sha1 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let sample_sha1 = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let mock_drv = Arc::new(Mock115ScanDriver {
            account: "115".into(),
            files: vec![
                VfsFile {
                    id: "f1".into(),
                    name: "Dune.Part.Two.2024.2160p.REMUX.HEVC.mkv".into(),
                    path: "/Movies/Dune.Part.Two.2024.2160p.REMUX.HEVC.mkv".into(),
                    size: 200 * 1024 * 1024,
                    is_dir: false,
                    pick_code: "pc_secret_1".into(),
                    sha1: pure_sha1.into(),
                    ..Default::default()
                },
                VfsFile {
                    id: "f2".into(),
                    name: "Dune.Part.Two.2024.sample.mkv".into(),
                    path: "/Movies/Dune.Part.Two.2024.sample.mkv".into(),
                    size: 120 * 1024 * 1024,
                    is_dir: false,
                    pick_code: "pc_secret_2".into(),
                    sha1: sample_sha1.into(),
                    ..Default::default()
                },
            ],
        });
        state.drivers.register("115", mock_drv);
        {
            let mut cfg = state.config.write();
            cfg.hexpool.exclude_samples = true;
            cfg.hexpool.min_file_size_mb = 50;
            cfg.hexpool.auto_pipeline = true;
            cfg.strm.tasks.push(StrmTaskConfig {
                name: "Movies".into(),
                storage_type: "115".into(),
                storage_name: "115".into(),
                path: "/Movies".into(),
                enabled: true,
                ..Default::default()
            });
            cfg.organizer.tasks.push(OrganizerTaskConfig {
                name: "Cloud Org".into(),
                enabled: true,
                task_type: "cloud".into(),
                source_path: "/HexPoolInbox".into(),
                auto_generate_strm: true,
                ..Default::default()
            });
        }

        // 2. Trigger real scan via POST /api/hexpool/sync
        let (st, scan) = call_json(&app, "POST", "/api/hexpool/sync", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "scan={scan}");
        assert_eq!(scan["scanned"], 2, "scan={scan}");
        assert_eq!(scan["added"], 1, "scan={scan}");
        assert_eq!(scan["skipped_impure"], 1, "scan={scan}");

        // 3. List published & verify pick_code is NEVER leaked on wire
        let (st, pub_list) = call_json(
            &app,
            "GET",
            "/api/hexpool/published?driver_name=115",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(pub_list["total"], 1);
        let item = &pub_list["items"][0];
        let pub_id = item["id"].as_i64().unwrap();
        assert!(item.get("pick_code").is_none());

        // 4. Toggle disabled via PUT /api/hexpool/published/{id}
        let (st, toggled) = call_json(
            &app,
            "PUT",
            &format!("/api/hexpool/published/{pub_id}"),
            Some(&tok),
            Some(json!({ "enabled": false })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(toggled["enabled"], false);
        assert_eq!(toggled["user_disabled"], true);

        // 5. Soft-disable via DELETE /api/hexpool/published/{id} (P1-34: user_disabled=true tombstone)
        let (st, deleted) = call_json(
            &app,
            "DELETE",
            &format!("/api/hexpool/published/{pub_id}"),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(deleted["deleted"], 1);
        assert_eq!(deleted["enabled"], false);
        assert_eq!(deleted["user_disabled"], true);
        let tombstone = state
            .store
            .get_hexpool_published_file(pub_id)
            .await
            .unwrap()
            .expect("DELETE /api/hexpool/published/{id} must retain user_disabled tombstone row");
        assert!(tombstone.user_disabled);
        assert!(!tombstone.enabled);

        // 6. POST /api/hexpool/receive with mock 115 HTTP endpoints -> returns 202 async task, records transfer log + MediaPipelineJobRow
        let recv_sha1 = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";
        let mock_115 = Router::new()
            .route(
                "/files/getid",
                get(|| async { Json(json!({ "state": true, "id": "9001" })) }),
            )
            .route(
                "/files/list",
                get(move || async move {
                    Json(json!({
                        "state": true,
                        "count": 1,
                        "data": [{
                            "fid": "555",
                            "n": "Inception.2010.2160p.mkv",
                            "s": 2147483648_i64,
                            "pc": "pc_recv_1",
                            "sha": recv_sha1
                        }]
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_115).await;
        });
        let base = format!("http://{addr}");

        let cookies_cfg = CookiesConfig {
            main_cookies: vec![CookieAccount {
                name: "main115".into(),
                cookie: "UID=10086_A1_1700000000; CID=c1; SEID=s1".into(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        state
            .pool115
            .sync_cookies_config(&cookies_cfg, None)
            .unwrap();
        let drv115 = state.pool115.primary_driver().unwrap();
        drv115.client().set_api_endpoints(ApiEndpoints {
            dir_name_2_cid: format!("{base}/files/getid"),
            file_list: format!("{base}/files/list"),
            ..Default::default()
        });

        let (st, rx) = call_json(
            &app,
            "POST",
            "/api/hexpool/receive",
            Some(&tok),
            Some(json!({
                "sha1": recv_sha1,
                "file_name": "Inception.2010.2160p.mkv",
                "file_size": 2147483648_i64,
                "receive_dir": "/HexPoolInbox",
                "media_type": "movie",
                "tmdb_id": 27205,
                "tmdb_title": "Inception",
                "tmdb_year": 2010,
                "auto_pipeline": true
            })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "receive response: {rx}");
        let task_id = rx["task_id"].as_str().unwrap().to_owned();
        assert!(task_id.starts_with("hp_rx_"), "task_id={task_id}");

        let mut task_snap = Value::Null;
        for _ in 0..40 {
            let (tst, body) = call_json(
                &app,
                "GET",
                &format!("/api/hexpool/receive/{task_id}"),
                Some(&tok),
                None,
            )
            .await;
            assert_eq!(tst, StatusCode::OK, "task poll: {body}");
            if body["task"]["running"] == false {
                task_snap = body["task"].clone();
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(task_snap["running"], false, "task_snap={task_snap}");
        assert_eq!(task_snap["succeeded"], 1, "task_snap={task_snap}");
        assert_eq!(
            task_snap["results"][0]["existed"], true,
            "task_snap={task_snap}"
        );

        // D5-P1-3: `existed` receive outcomes must NOT trigger auto-organize pipeline jobs.
        assert!(
            state
                .store
                .list_media_pipeline_jobs(20)
                .await
                .unwrap()
                .is_empty(),
            "existed receive outcome must not enqueue a media pipeline job"
        );

        // Fresh rapid-transfer `success` outcome DOES enqueue a locked MediaPipelineJobRow.
        let created_ids = enqueue_hexpool_receive_pipelines(
            &state,
            &[HexPoolReceiveItemMeta {
                sha1: recv_sha1.into(),
                file_size: 2147483648_i64,
                file_name: "Inception.2010.2160p.mkv".into(),
                receive_dir: "/HexPoolInbox".into(),
                media_type: "movie".into(),
                tmdb_id: 27205,
                tmdb_title: "Inception".into(),
                tmdb_year: 2010,
                ..Default::default()
            }],
            &ReceiveBatchResult {
                total: 1,
                succeeded: 1,
                existed: 0,
                failed: 0,
                outcomes: vec![hexgate_services::ReceiveItemOutcome {
                    sha1: recv_sha1.into(),
                    file_name: "Inception.2010.2160p.mkv".into(),
                    status: "success".into(),
                    existed: false,
                    pick_code: "pc_recv_1".into(),
                    error_message: String::new(),
                    latency_ms: 12,
                }],
            },
            "main115",
            "/HexPoolInbox",
            Some(true),
        )
        .await;
        assert_eq!(created_ids.len(), 1);
        let jobs = state.store.list_media_pipeline_jobs(20).await.unwrap();
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        assert_eq!(job.origin, "hexpool");
        assert_eq!(job.tmdb_id, 27205);
        assert_eq!(job.identity_mode, "locked");

        // Verify paginated transfer logs
        let (st, logs) = call_json(
            &app,
            "GET",
            "/api/hexpool/logs?direction=receive&page=1&page_size=10",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(logs["total"], 1);
        assert_eq!(logs["items"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn pt_keepalive_persists_across_reload_and_rss_autofill_discovers_and_dedupes() {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db_path = dir.path().join("hexgate.db");

        let checkin_hits = Arc::new(AtomicUsize::new(0));
        let checkin_hits_srv = checkin_hits.clone();

        let mock_pt = Router::new()
            .route(
                "/index.php",
                get(|| async {
                    "<html><body>Welcome back, <a href=\"userdetails.php?id=100\">TestUser</a> | <a href=\"logout.php\">Logout</a></body></html>"
                }),
            )
            .route(
                "/attendance.php",
                get(move || {
                    let hits = checkin_hits_srv.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>签到成功</body></html>"
                    }
                }),
            )
            .route(
                "/usercp.php",
                get(|| async {
                    "<html><body>Passkey: abcdef1234567890abcdef1234567890</body></html>"
                }),
            )
            .route(
                "/torrentrss.php",
                get(|| async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
                    <rss version="2.0">
                      <channel>
                        <title>DemoPT</title>
                        <item>
                          <title>Dune.Part.Two.2024.2160p.WEB-DL</title>
                          <guid>https://demopt.local/details.php?id=101</guid>
                          <link>https://demopt.local/details.php?id=101</link>
                          <enclosure url="https://demopt.local/download.php?id=101&amp;passkey=abcdef1234567890abcdef1234567890" length="15000000000" type="application/x-bittorrent"/>
                        </item>
                      </channel>
                    </rss>"#
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_pt).await;
        });
        let base_url = format!("http://{addr}");

        let db = Database::connect(&db_path).await.unwrap();
        let state = AppState::initialize(cfg_path.clone(), db).await.unwrap();
        let tok = crate::auth::issue_token(&state.jwt_secret(), "admin", "admin", 3600).unwrap();

        // Configure a NexusPHP PT site with auto_checkin=false
        {
            let mut next = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("hdsky".into()),
            );
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            extra.insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));
            extra.insert("auto_checkin".into(), serde_yaml_ng::Value::Bool(false));
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-demo".into(),
                name: "DemoPT".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: base_url.clone(),
                token: "c_secure_uid=100; c_secure_pass=abc".into(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }
        let app = crate::routes::build_router_with_spa_dir(state.clone(), None);

        // 1. Run keepalive with include_checkin=true -> auto_checkin=false MUST prevent checkin!
        let (st, run_res) = call_json(
            &app,
            "POST",
            "/api/pt/keepalive/run",
            Some(&tok),
            Some(json!({ "include_checkin": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(run_res["executed"], 1);
        assert_eq!(
            checkin_hits.load(Ordering::SeqCst),
            0,
            "auto_checkin=false must strictly block checkin requests"
        );

        // 2. Simulate full server restart by instantiating a brand-new AppState on same DB/config
        let db2 = Database::connect(&db_path).await.unwrap();
        let state2 = AppState::initialize(cfg_path.clone(), db2).await.unwrap();
        let tok2 = crate::auth::issue_token(&state2.jwt_secret(), "admin", "admin", 3600).unwrap();
        let app2 = crate::routes::build_router_with_spa_dir(state2.clone(), None);

        let (st, reloaded) =
            call_json(&app2, "GET", "/api/pt/keepalive/status", Some(&tok2), None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(!reloaded["last_run_at"].as_str().unwrap_or("").is_empty());
        let item = &reloaded["items"][0];
        assert_eq!(item["instance_id"], "pt-demo");
        assert_eq!(item["last_keepalive_status"], "ok");
        assert!(!item["last_keepalive_at"].as_str().unwrap_or("").is_empty());

        // 3. PT RSS config GET/PUT
        let (st, cfg_put) = call_json(
            &app2,
            "PUT",
            "/api/pt/rss/config",
            Some(&tok2),
            Some(json!({ "poll_interval_minutes": 30, "redact_passkey": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(cfg_put["config"]["poll_interval_minutes"], 30);

        // 4. PT RSS discover fills passkey + auto_rss_url into config
        let (st, disc) = call_json(
            &app2,
            "POST",
            "/api/pt/rss/discover",
            Some(&tok2),
            Some(json!({ "force": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(disc["discovered_count"], 1);
        assert!(
            disc["results"][0]["effective_rss_url"]
                .as_str()
                .unwrap()
                .contains("passkey=***")
        );

        // 5. PT RSS run fetches & parses RSS XML and deduplicates on 2nd run
        let (st, rss1) = call_json(&app2, "POST", "/api/pt/rss/run", Some(&tok2), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(rss1["summary"]["fetched_sites"], 1);
        assert_eq!(rss1["summary"]["new_items"], 1);
        assert_eq!(rss1["items"].as_array().unwrap().len(), 1);
        // Passkey redacted in returned torrent_url
        assert!(
            rss1["items"][0]["torrent_url"]
                .as_str()
                .unwrap()
                .contains("passkey=***")
        );

        let (st, rss2) = call_json(&app2, "POST", "/api/pt/rss/run", Some(&tok2), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(rss2["summary"]["new_items"], 0);
        assert_eq!(rss2["summary"]["duplicates_skipped"], 1);

        let (st, rss_status) =
            call_json(&app2, "GET", "/api/pt/rss/status", Some(&tok2), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(rss_status["summary"]["cached_items"], 1);
    }

    #[tokio::test]
    async fn downloader_landing_health_reports_real_connectivity_dir_mapping_and_task_coverage() {
        let (dir, state, app, tok) = setup_test_app().await;
        let landing_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&landing_dir).unwrap();
        let landing_str = landing_dir.to_string_lossy().into_owned();

        // Register healthy mock downloader + matching upload & organizer tasks
        state.downloaders.insert(
            "qb-ok".into(),
            Arc::new(MockDownloader {
                id: "qb-ok".into(),
                online: true,
                save_path: "/downloads".into(),
            }),
        );
        {
            let mut cfg = state.config.write();
            let mut extra = BTreeMap::new();
            extra.insert(
                "default_save_path".into(),
                serde_yaml_ng::Value::String("/downloads".into()),
            );
            extra.insert(
                "local_save_path".into(),
                serde_yaml_ng::Value::String(landing_str.clone()),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "qb-ok".into(),
                name: "Primary qB".into(),
                plugin_type: "qbittorrent".into(),
                category: "downloader".into(),
                enabled: true,
                extra,
                ..Default::default()
            });
            cfg.upload.tasks.push(UploadTaskConfig {
                name: "PT Uploader".into(),
                local_dir: landing_str.clone(),
                remote_dir: "/Inbox".into(),
                enabled: true,
                ..Default::default()
            });
            cfg.organizer.tasks.push(OrganizerTaskConfig {
                name: "Inbox Organizer".into(),
                enabled: true,
                task_type: "cloud".into(),
                source_path: "/Inbox".into(),
                ..Default::default()
            });
        }

        let (st, health) = call_json(
            &app,
            "GET",
            "/api/downloaders/landing-health",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(health["healthy"], true);
        assert_eq!(health["downloader_count"], 1);
        assert_eq!(health["connected_count"], 1);
        assert_eq!(health["ready_count"], 1);
        let check = &health["checks"][0];
        assert_eq!(check["downloader_id"], "qb-ok");
        assert_eq!(check["connected"], true);
        assert_eq!(check["readable"], true);
        assert_eq!(check["writable"], true);
        assert_eq!(check["same_device"], true);
        assert_eq!(check["mapping_ready"], true);
        assert_eq!(check["upload_task_covered"], true);
        assert_eq!(check["organizer_task_covered"], true);

        // Add offline downloader pointing to non-existent dir -> healthy becomes false
        state.downloaders.insert(
            "qb-bad".into(),
            Arc::new(MockDownloader {
                id: "qb-bad".into(),
                online: false,
                save_path: "/does-not-exist-anywhere".into(),
            }),
        );
        let (st, health2) = call_json(
            &app,
            "GET",
            "/api/downloaders/landing-health",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(health2["downloader_count"], 2);
        assert_eq!(health2["healthy"], false);
        let bad_check = health2["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["downloader_id"] == "qb-bad")
            .unwrap();
        assert_eq!(bad_check["connected"], false);
        assert_eq!(bad_check["readable"], false);
    }

    async fn call_raw(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut req_builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            req_builder = req_builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let body_bytes = if let Some(v) = body {
            req_builder = req_builder.header(header::CONTENT_TYPE, "application/json");
            serde_json::to_vec(&v).unwrap()
        } else {
            Vec::new()
        };
        let req = req_builder.body(Body::from(body_bytes)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        (status, headers, bytes)
    }

    fn make_js_custom_adapter_pkg(id: &str, version: &str, domain: &str) -> Value {
        json!({
            "format_version": 1,
            "id": id,
            "name": format!("Mock PT {version}"),
            "version": version,
            "description": format!("Mock JS adapter v{version}"),
            "domains": [domain],
            "network_domains": ["cdn.example.test"],
            "credential_domains": ["api.example.test"],
            "operations": ["latest", "search", "profile", "download"],
            "settings_fields": [
                {
                    "key": "category_filter",
                    "label": "分类过滤",
                    "type": "text",
                    "secret": false,
                    "default": "movies"
                },
                {
                    "key": "passkey",
                    "label": "RSS Passkey",
                    "type": "text",
                    "secret": true
                },
                {
                    "key": "site_pin",
                    "label": "站点 PIN",
                    "type": "password",
                    "secret": false
                }
            ],
            "script": r#"
function latest(ctx) {
  return search(ctx);
}
function search(ctx) {
  if (ctx.input.query === "__BOOM__") {
    throw new Error("script boom");
  }
  var url = absolute_url("/api/search?q=" + url_encode(ctx.input.query) + "&cat=" + url_encode(ctx.settings.category_filter || "") + "&pk=" + url_encode(ctx.settings.passkey || ""));
  var resp = http_get(url, { auth: "all" });
  var data = json_parse(resp.body);
  return data.items || [];
}
function profile(ctx) {
  var url = absolute_url("/api/profile?rss=" + url_encode(ctx.rss_url || ""));
  var resp = http_get(url, { auth: "all" });
  return json_parse(resp.body);
}
function download(ctx) {
  return { download_url: absolute_url("/download/" + ctx.input.torrent_id) };
}
"#
        })
    }

    #[tokio::test]
    async fn custom_pt_adapters_crud_view_settings_export_rollback_and_delete() {
        let (_dir, state, app, tok) = setup_test_app().await;

        // 1. AI instructions: raw markdown attachment vs ?format=json
        let (st, hdrs, raw_md) = call_raw(
            &app,
            "GET",
            "/api/pt/custom-adapters/ai-instructions",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            hdrs.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("text/markdown; charset=utf-8")
        );
        let disp = hdrs
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            disp.contains(r#"filename="Lux-PT-AI-Guide.md""#),
            "disp={disp}"
        );
        assert!(disp.contains("filename*=UTF-8''Lux-"), "disp={disp}");
        assert_eq!(std::str::from_utf8(&raw_md).unwrap(), AI_GUIDE_MARKDOWN);

        let (st, ai_json) = call_json(
            &app,
            "GET",
            "/api/pt/custom-adapters/ai-instructions?format=json",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ai_json["filename"], "Lux-自定义站点-AI适配说明.md");
        assert_eq!(ai_json["content"], AI_GUIDE_MARKDOWN);

        // 2. Import v1 package -> enabled=false, replaced=false, returns view with package_json
        let pkg_v1 = make_js_custom_adapter_pkg("mock-site", "1.0.0", "127.0.0.1");
        let (st, imp1) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters",
            Some(&tok),
            Some(json!({ "package_json": pkg_v1.to_string() })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "imp1={imp1}");
        assert_eq!(imp1["saved"], true);
        assert_eq!(imp1["replaced"], false);
        assert_eq!(imp1["id"], "mock-site");
        assert_eq!(imp1["enabled"], false);
        assert!(imp1["message"].as_str().unwrap().contains("默认停用"));
        assert_eq!(imp1["adapter"]["id"], "mock-site");
        assert_eq!(imp1["adapter"]["version"], "1.0.0");
        assert_eq!(imp1["adapter"]["has_rollback"], false);
        assert!(imp1["adapter"]["package_json"].is_string());

        // 3. PUT /settings: store non-secret + secret + password fields, preserve on ""/"********", clear on "__CLEAR__"
        let (st, set1) = call_json(
            &app,
            "PUT",
            "/api/pt/custom-adapters/mock-site/settings",
            Some(&tok),
            Some(json!({
                "settings": {
                    "category_filter": "4k-remux",
                    "passkey": "super-secret-passkey-123",
                    "site_pin": "pin-9999"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "set1={set1}");
        assert_eq!(set1["ok"], true);
        assert_eq!(set1["saved"], true);
        assert_eq!(set1["message"], "已保存自定义站点配置");
        // Secrets must NEVER appear in response JSON
        let set1_str = set1.to_string();
        assert!(!set1_str.contains("super-secret-passkey-123"));
        assert!(!set1_str.contains("pin-9999"));
        assert_eq!(set1["adapter"]["settings"]["category_filter"], "4k-remux");
        assert!(set1["adapter"]["settings"].get("passkey").is_none());
        assert!(set1["adapter"]["settings"].get("site_pin").is_none());
        let secret_keys: Vec<String> = set1["adapter"]["secret_set_keys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            secret_keys,
            vec!["passkey".to_owned(), "site_pin".to_owned()]
        );

        // Empty string and "********" preserve existing; "__CLEAR__" removes key
        let (st, set2) = call_json(
            &app,
            "PUT",
            "/api/pt/custom-adapters/mock-site/settings",
            Some(&tok),
            Some(json!({
                "settings": {
                    "category_filter": "",
                    "passkey": "********",
                    "site_pin": "__CLEAR__"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "set2={set2}");
        assert_eq!(set2["adapter"]["settings"]["category_filter"], "4k-remux");
        assert_eq!(set2["adapter"]["secret_set_keys"], json!(["passkey"]));
        // Verify raw DB still holds original passkey and deleted site_pin
        let raw_row = state
            .store
            .get_custom_pt_adapter("mock-site")
            .await
            .unwrap()
            .unwrap();
        let stored_map = parse_adapter_settings_json(&raw_row.settings_json);
        assert_eq!(
            stored_map.get("passkey").map(String::as_str),
            Some("super-secret-passkey-123")
        );
        assert_eq!(
            stored_map.get("category_filter").map(String::as_str),
            Some("4k-remux")
        );
        assert!(!stored_map.contains_key("site_pin"));

        // 4. GET /api/pt/custom-adapters returns { "adapters": [CustomPTAdapterView] }
        let (st, list_resp) =
            call_json(&app, "GET", "/api/pt/custom-adapters", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            list_resp.is_object(),
            "must wrap in object, never bare array"
        );
        let adapters = list_resp["adapters"].as_array().unwrap();
        assert_eq!(adapters.len(), 1);
        let view = &adapters[0];
        assert_eq!(view["id"], "mock-site");
        assert_eq!(view["version"], "1.0.0");
        assert_eq!(view["enabled"], false);
        assert_eq!(view["domains"], json!(["127.0.0.1"]));
        assert_eq!(view["network_domains"], json!(["cdn.example.test"]));
        assert_eq!(view["credential_domains"], json!(["api.example.test"]));
        assert_eq!(
            view["operations"],
            json!(["latest", "search", "profile", "download"])
        );
        assert_eq!(view["settings_fields"].as_array().unwrap().len(), 3);
        assert_eq!(view["settings"], json!({ "category_filter": "4k-remux" }));
        assert_eq!(view["secret_set_keys"], json!(["passkey"]));
        assert_eq!(view["has_rollback"], false);
        assert_eq!(view["previous_version"], "");
        assert!(view.get("package_json").is_none());
        assert!(!list_resp.to_string().contains("super-secret-passkey-123"));

        // 5. GET /export returns raw .hexgate-site.json directly parseable with parse_package_json
        let (st, exp_hdrs, exp_bytes) = call_raw(
            &app,
            "GET",
            "/api/pt/custom-adapters/mock-site/export",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            exp_hdrs
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(
            exp_hdrs
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some(r#"attachment; filename="mock-site.hexgate-site.json""#)
        );
        let exp_str = std::str::from_utf8(&exp_bytes).unwrap();
        assert!(!exp_str.contains("super-secret-passkey-123"));
        assert!(!exp_str.contains("4k-remux"));
        let reparsed =
            parse_package_json(&exp_bytes).expect("export must be directly re-importable");
        assert_eq!(reparsed.id, "mock-site");
        assert_eq!(reparsed.version, "1.0.0");

        // 6. POST /rollback returns 400 when no previous version exists, 404 when missing
        let (st, rb_missing) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/does-not-exist/rollback",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "rb_missing={rb_missing}");

        let (st, rb_none) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/mock-site/rollback",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "rb_none={rb_none}");
        assert!(
            rb_none["error"]
                .as_str()
                .unwrap()
                .contains("没有可回滚的历史版本")
        );

        // Import v2, enable it (verify 404 on missing + SSE broadcast + disk mirror), then rollback to v1
        let pkg_v2 = make_js_custom_adapter_pkg("mock-site", "2.0.0", "127.0.0.1");
        let (st, imp2) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters",
            Some(&tok),
            Some(json!({ "package": pkg_v2 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(imp2["replaced"], true);
        assert_eq!(imp2["enabled"], false);
        assert_eq!(imp2["adapter"]["version"], "2.0.0");
        assert_eq!(imp2["adapter"]["has_rollback"], true);
        assert_eq!(imp2["adapter"]["previous_version"], "1.0.0");

        let (st, _) = call_json(
            &app,
            "PUT",
            "/api/pt/custom-adapters/missing-id/enabled",
            Some(&tok),
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        let mut sse_rx = state.events.subscribe();
        let (st, en_resp) = call_json(
            &app,
            "PUT",
            "/api/pt/custom-adapters/mock-site/enabled",
            Some(&tok),
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "en_resp={en_resp}");
        assert_eq!(en_resp["ok"], true);
        assert_eq!(en_resp["enabled"], true);
        assert_eq!(en_resp["adapter"]["enabled"], true);
        let mirror_pkg = state.custom_adapters_dir().join("mock-site.json");
        let mirror_settings = state.custom_adapters_dir().join("mock-site.settings.json");
        assert!(mirror_pkg.exists(), "enabled adapter must mirror to disk");
        assert!(
            mirror_settings.exists(),
            "enabled adapter settings must mirror to disk"
        );
        let ev = tokio::time::timeout(Duration::from_secs(1), sse_rx.recv())
            .await
            .expect("SSE event expected")
            .unwrap();
        assert_eq!(ev.topic, "subscriptions");
        assert_eq!(ev.payload["action"], "custom_pt_adapter_toggled");
        assert_eq!(ev.payload["id"], "mock-site");
        assert_eq!(ev.payload["enabled"], true);

        let (st, rb_ok) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/mock-site/rollback",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "rb_ok={rb_ok}");
        assert_eq!(rb_ok["rolled_back"], true);
        assert_eq!(rb_ok["id"], "mock-site");
        assert_eq!(rb_ok["adapter"]["version"], "1.0.0");
        assert_eq!(rb_ok["adapter"]["enabled"], false);
        assert!(
            !mirror_pkg.exists(),
            "rollback disables adapter and removes mirrored json"
        );

        // 7. DELETE: 404 when missing; re-enable then delete cleans up disk mirror files
        let (st, del_missing) = call_json(
            &app,
            "DELETE",
            "/api/pt/custom-adapters/not-here",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "del_missing={del_missing}");

        let (st, _) = call_json(
            &app,
            "PUT",
            "/api/pt/custom-adapters/mock-site/enabled",
            Some(&tok),
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(mirror_pkg.exists());
        assert!(mirror_settings.exists());

        let (st, del_ok) = call_json(
            &app,
            "DELETE",
            "/api/pt/custom-adapters/mock-site",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "del_ok={del_ok}");
        assert_eq!(del_ok["deleted"], 1);
        assert_eq!(del_ok["id"], "mock-site");
        assert_eq!(del_ok["message"], "已删除自定义站点适配包");
        assert!(!mirror_pkg.exists(), "delete must remove <id>.json mirror");
        assert!(
            !mirror_settings.exists(),
            "delete must remove <id>.settings.json mirror"
        );
    }

    #[tokio::test]
    async fn custom_pt_adapter_preview_executes_js_flat_fields_fallback_and_errors() {
        let (_dir, state, app, tok) = setup_test_app().await;
        let state_key = std::sync::Arc::as_ptr(&state.config) as usize;
        test_allowed_local_preview_states()
            .lock()
            .unwrap()
            .insert(state_key);
        struct ClearLocalPreview(usize);
        impl Drop for ClearLocalPreview {
            fn drop(&mut self) {
                if let Ok(mut set) = test_allowed_local_preview_states().lock() {
                    set.remove(&self.0);
                }
            }
        }
        let _local_preview_guard = ClearLocalPreview(state_key);

        let mock_srv = Router::new()
            .route(
                "/api/search",
                get(
                    |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                        let cookie = headers
                            .get(header::COOKIE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let api_key = headers
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let query = q.get("q").cloned().unwrap_or_default();
                        let cat = q.get("cat").cloned().unwrap_or_default();
                        let pk = q.get("pk").cloned().unwrap_or_default();
                        Json(json!({
                            "items": [{
                                "torrent_id": "t-101",
                                "title": format!("{query} [{cat}]"),
                                "subtitle": format!("cookie={cookie}|key={api_key}|pk={pk}"),
                                "size_bytes": 1073741824,
                                "seeders": 42,
                                "free": true
                            }]
                        }))
                    },
                ),
            )
            .route(
                "/api/profile",
                get(
                    |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                        let cookie = headers
                            .get(header::COOKIE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let ua = headers
                            .get(header::USER_AGENT)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let rss = q.get("rss").cloned().unwrap_or_default();
                        Json(json!({
                            "username": format!("u:{cookie}|{auth}|{ua}|{rss}"),
                            "user_level": "Power User",
                            "uploaded_bytes": 5000000,
                            "downloaded_bytes": 1000000,
                            "ratio": 5.0,
                            "bonus": 1234.5,
                            "unread_messages": 2
                        }))
                    },
                ),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_srv).await;
        });
        let base_url = format!("http://{addr}");

        // Import JS adapter + save settings
        let pkg = make_js_custom_adapter_pkg("js-preview-site", "1.0.0", "127.0.0.1");
        let (st, _) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters",
            Some(&tok),
            Some(json!({ "package": pkg })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, _) = call_json(
            &app,
            "PUT",
            "/api/pt/custom-adapters/js-preview-site/settings",
            Some(&tok),
            Some(json!({
                "settings": {
                    "category_filter": "uhd",
                    "passkey": "saved-pk-77"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // 1. Flat request fields for search preview
        let (st, search_res) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/js-preview-site/preview",
            Some(&tok),
            Some(json!({
                "operation": "search",
                "query": "Dune",
                "base_url": base_url,
                "cookie": "sid=flat-cookie",
                "api_key": "flat-key"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "search_res={search_res}");
        assert_eq!(search_res["ok"], true);
        assert_eq!(search_res["operation"], "search");
        assert!(search_res["duration_ms"].is_u64());
        assert_eq!(search_res["count"], 1);
        assert_eq!(search_res["truncated"], false);
        let item = &search_res["items"][0];
        assert_eq!(item["torrent_id"], "t-101");
        assert_eq!(item["title"], "Dune [uhd]");
        assert_eq!(
            item["subtitle"],
            "cookie=sid=flat-cookie|key=flat-key|pk=saved-pk-77"
        );

        // 2. Saved PT instance credential auto-fallback for profile preview (omitting base_url, cookie, api_key)
        {
            let mut next = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("js-preview-site".into()),
            );
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String(ptcatalog::DRIVER_CUSTOM_SCRIPT.into()),
            );
            extra.insert(
                "authorization".into(),
                serde_yaml_ng::Value::String("Bearer inst-auth-9".into()),
            );
            extra.insert(
                "rss_url".into(),
                serde_yaml_ng::Value::String(format!("{base_url}/rss.xml")),
            );
            extra.insert(
                "user_agent".into(),
                serde_yaml_ng::Value::String("HexgateTestUA/1.0".into()),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-inst-preview".into(),
                name: "Saved Custom PT".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: base_url.clone(),
                token: "uid=inst-cookie-42".into(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        let (st, prof_res) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/js-preview-site/preview",
            Some(&tok),
            Some(json!({ "operation": "profile" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "prof_res={prof_res}");
        assert_eq!(prof_res["ok"], true);
        assert_eq!(prof_res["operation"], "profile");
        assert!(prof_res["duration_ms"].is_u64());
        assert_eq!(prof_res["profile"]["user_level"], "Power User");
        assert_eq!(prof_res["profile"]["ratio"], 5.0);
        assert_eq!(prof_res["profile"]["unread_messages"], 2);
        let uname = prof_res["profile"]["username"].as_str().unwrap();
        assert!(uname.contains("uid=inst-cookie-42"), "uname={uname}");
        assert!(uname.contains("Bearer inst-auth-9"), "uname={uname}");
        assert!(uname.contains("HexgateTestUA/1.0"), "uname={uname}");
        assert!(uname.contains("/rss.xml"), "uname={uname}");

        // 3. Read-only enforcement: download must return 403 { ok: false, error, duration_ms }
        let (st, dl_res) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/js-preview-site/preview",
            Some(&tok),
            Some(json!({
                "operation": "download",
                "base_url": base_url
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "dl_res={dl_res}");
        assert_eq!(dl_res["ok"], false);
        assert!(dl_res["error"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(dl_res["duration_ms"].is_u64());

        // 4. JS script runtime error must return 400 { ok: false, error, duration_ms }
        let (st, err_res) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/js-preview-site/preview",
            Some(&tok),
            Some(json!({
                "operation": "search",
                "query": "__BOOM__",
                "base_url": base_url
            })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "err_res={err_res}");
        assert_eq!(err_res["ok"], false);
        assert!(err_res["error"].as_str().unwrap().contains("script boom"));
        assert!(err_res["duration_ms"].is_u64());
    }

    #[tokio::test]
    async fn build_pt_source_from_instance_wires_custom_script_driver_end_to_end() {
        use hexgate_sources::ResourceSource;

        let (_dir, state, app, tok) = setup_test_app().await;

        let mock_srv = Router::new().route(
            "/api/search",
            get(
                |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let query = q.get("q").cloned().unwrap_or_default();
                    let pk = q.get("pk").cloned().unwrap_or_default();
                    Json(json!({
                        "items": [{
                            "torrent_id": "cs-77",
                            "title": format!("CustomJS:{query}|{auth}|{pk}"),
                            "size_bytes": 2048,
                            "seeders": 9
                        }]
                    }))
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_srv).await;
        });
        let base_url = format!("http://{addr}");

        // 1. Import + configure settings + enable stored adapter
        let pkg = make_js_custom_adapter_pkg("wired-site", "1.0.0", "127.0.0.1");
        let (st, _) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters",
            Some(&tok),
            Some(json!({ "package": pkg })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = call_json(
            &app,
            "PUT",
            "/api/pt/custom-adapters/wired-site/settings",
            Some(&tok),
            Some(json!({ "settings": { "passkey": "wired-pk" } })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = call_json(
            &app,
            "PUT",
            "/api/pt/custom-adapters/wired-site/enabled",
            Some(&tok),
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // 2. Build PtSource via `build_pt_source_from_instance` from stored adapter
        let mut extra = BTreeMap::new();
        extra.insert(
            "site_id".into(),
            serde_yaml_ng::Value::String("wired-site".into()),
        );
        extra.insert(
            "driver".into(),
            serde_yaml_ng::Value::String(ptcatalog::DRIVER_CUSTOM_SCRIPT.into()),
        );
        extra.insert(
            "authorization".into(),
            serde_yaml_ng::Value::String("Bearer custom-wired-tok".into()),
        );
        let inst = PluginInstanceConfig {
            id: "pt-wired".into(),
            name: "Wired Custom".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: base_url.clone(),
            token: "cookie-wired".into(),
            extra,
            ..Default::default()
        };
        let src = build_pt_source_from_instance(&state, &inst)
            .expect("custom_script instance must build PtSource");
        let resp = src
            .search_rich(&SearchQuery {
                keyword: "Interstellar".into(),
                ..Default::default()
            })
            .await
            .expect("custom_script search_rich must succeed");
        assert_eq!(resp.items.len(), 1);
        assert_eq!(resp.items[0].external_id, "cs-77");
        assert_eq!(
            resp.items[0].title,
            "CustomJS:Interstellar|Bearer custom-wired-tok|wired-pk"
        );
    }

    #[tokio::test]
    async fn p1_31_custom_pt_adapter_rollback_validates_previous_json_and_restores_all_metadata() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let pkg_v1 = make_js_custom_adapter_pkg("rb-site", "1.0.0", "v1.example.test");
        let (st, _) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters",
            Some(&tok),
            Some(json!({ "package": pkg_v1 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let pkg_v2 = make_js_custom_adapter_pkg("rb-site", "2.0.0", "v2.example.test");
        let (st, _) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters",
            Some(&tok),
            Some(json!({ "package": pkg_v2 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Verify current row has v2 metadata before rollback
        let before = state
            .store
            .get_custom_pt_adapter("rb-site")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.name, "Mock PT 2.0.0");
        assert_eq!(before.description, "Mock JS adapter v2.0.0");
        assert_eq!(before.version, "2.0.0");

        // Rollback must restore ALL metadata fields (name, description, version, domains), not just script blob
        let (st, rb) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/rb-site/rollback",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "rb={rb}");
        assert_eq!(rb["rolled_back"], true);
        assert_eq!(rb["adapter"]["name"], "Mock PT 1.0.0");
        assert_eq!(rb["adapter"]["description"], "Mock JS adapter v1.0.0");
        assert_eq!(rb["adapter"]["version"], "1.0.0");
        assert_eq!(rb["adapter"]["domains"], json!(["v1.example.test"]));
        assert_eq!(rb["adapter"]["enabled"], false);

        let after = state
            .store
            .get_custom_pt_adapter("rb-site")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.name, "Mock PT 1.0.0");
        assert_eq!(after.description, "Mock JS adapter v1.0.0");
        assert_eq!(after.version, "1.0.0");

        // Corrupt previous_package_json with invalid JSON -> rollback must reject with 400 and keep row untouched
        sqlx::query("UPDATE custom_pt_site_adapters SET previous_package_json = ? WHERE id = ?")
            .bind("{not-valid-json")
            .bind("rb-site")
            .execute(state.store.pool())
            .await
            .unwrap();
        let (st, bad_rb) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/rb-site/rollback",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "bad_rb={bad_rb}");
        assert!(
            bad_rb["error"]
                .as_str()
                .unwrap()
                .contains("历史版本校验失败")
        );
        let unchanged = state
            .store
            .get_custom_pt_adapter("rb-site")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.version, "1.0.0");
        assert_eq!(unchanged.name, "Mock PT 1.0.0");

        // Schema-invalid previous_package_json (missing required fields) -> must also reject with 400
        sqlx::query("UPDATE custom_pt_site_adapters SET previous_package_json = ? WHERE id = ?")
            .bind(r#"{"format_version":1,"id":"rb-site"}"#)
            .bind("rb-site")
            .execute(state.store.pool())
            .await
            .unwrap();
        let (st, bad_schema) = call_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/rb-site/rollback",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "bad_schema={bad_schema}");
    }

    #[tokio::test]
    async fn p1_31_build_pt_source_checks_custom_adapter_id_first_and_fails_fast_when_missing() {
        use hexgate_sources::ResourceSource;

        let (_dir, state, app, tok) = setup_test_app().await;

        let mock_srv = Router::new().route(
            "/api/search",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let query = q.get("q").cloned().unwrap_or_default();
                let cat = q.get("cat").cloned().unwrap_or_default();
                Json(json!({
                    "items": [{
                        "torrent_id": "t-custom",
                        "title": format!("{query}::{cat}"),
                        "size_bytes": 1024,
                        "seeders": 3
                    }]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_srv).await;
        });
        let base_url = format!("http://{addr}");

        // Import & enable two distinct adapters: alpha and beta
        for (aid, cat_val) in [
            ("adapter-alpha", "from-alpha"),
            ("adapter-beta", "from-beta"),
        ] {
            let pkg = make_js_custom_adapter_pkg(aid, "1.0.0", "127.0.0.1");
            let (st, _) = call_json(
                &app,
                "POST",
                "/api/pt/custom-adapters",
                Some(&tok),
                Some(json!({ "package": pkg })),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            let (st, _) = call_json(
                &app,
                "PUT",
                &format!("/api/pt/custom-adapters/{aid}/settings"),
                Some(&tok),
                Some(json!({ "settings": { "category_filter": cat_val } })),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            let (st, _) = call_json(
                &app,
                "PUT",
                &format!("/api/pt/custom-adapters/{aid}/enabled"),
                Some(&tok),
                Some(json!({ "enabled": true })),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
        }

        // Instance sets custom_adapter_id=adapter-alpha AND site_id=adapter-beta -> MUST choose adapter-alpha
        let mut extra = BTreeMap::new();
        extra.insert(
            "custom_adapter_id".into(),
            serde_yaml_ng::Value::String("adapter-alpha".into()),
        );
        extra.insert(
            "site_id".into(),
            serde_yaml_ng::Value::String("adapter-beta".into()),
        );
        extra.insert(
            "driver".into(),
            serde_yaml_ng::Value::String(ptcatalog::DRIVER_CUSTOM_SCRIPT.into()),
        );
        let inst = PluginInstanceConfig {
            id: "pt-custom-priority".into(),
            name: "Priority Custom".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: base_url.clone(),
            token: "cookie=1".into(),
            extra,
            ..Default::default()
        };
        let src = build_pt_source_from_instance(&state, &inst)
            .expect("custom_adapter_id should resolve adapter-alpha");
        let resp = src
            .search_rich(&SearchQuery {
                keyword: "Matrix".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(resp.items[0].title, "Matrix::from-alpha");

        // Missing custom_adapter_id must fast-fail (return None) instead of fabricating an empty stub
        let mut bad_extra = BTreeMap::new();
        bad_extra.insert(
            "custom_adapter_id".into(),
            serde_yaml_ng::Value::String("does-not-exist".into()),
        );
        bad_extra.insert(
            "site_id".into(),
            serde_yaml_ng::Value::String("adapter-beta".into()),
        );
        bad_extra.insert(
            "driver".into(),
            serde_yaml_ng::Value::String(ptcatalog::DRIVER_CUSTOM_SCRIPT.into()),
        );
        let missing_inst = PluginInstanceConfig {
            id: "pt-missing-custom".into(),
            name: "Missing Custom".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url,
            token: "cookie=1".into(),
            extra: bad_extra,
            ..Default::default()
        };
        assert!(
            build_pt_source_from_instance(&state, &missing_inst).is_none(),
            "missing custom PT adapter must fail fast rather than build an empty stub"
        );
    }

    #[tokio::test]
    async fn p1_32_cookie_sync_discovers_pt_rss_synchronously_and_catalog_exposes_sites() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let passkey_hex = "0123456789abcdef0123456789abcdef";
        let mock_pt = Router::new().route(
            "/usercp.php",
            get(move || async move { format!("<html><body>Passkey: {passkey_hex}</body></html>") }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pt_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_pt).await;
        });
        let pt_base_url = format!("http://{pt_addr}");

        // Configure PT instance (hdsky preset) pointing at local mock server + extension token
        let ext_token = "hgpt_test_ext_token_123456";
        {
            let mut next = state.config.read().clone();
            next.pt_cookie_sync.extension_sync_token = ext_token.into();
            let mut extra = BTreeMap::new();
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("hdsky".into()),
            );
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-hdsky".into(),
                name: "HDSky Local".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: pt_base_url.clone(),
                token: String::new(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // 1. Extension cookie push synchronously discovers and persists passkey + auto_rss_url
        let req = Request::builder()
            .method("POST")
            .uri("/api/pt/extension/cookies")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-sync-token", ext_token)
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "items": [{
                        "site_id": "hdsky",
                        "domain": "hdsky.me",
                        "cookie": "c_secure_uid=42; c_secure_pass=deadbeef"
                    }]
                }))
                .unwrap(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let ext_res: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(ext_res["updated"], 1, "ext_res={ext_res}");
        assert_eq!(ext_res["rss_discovered_count"], 1, "ext_res={ext_res}");
        let msg = ext_res["data"]["items"][0]["message"]
            .as_str()
            .unwrap_or("");
        assert!(msg.contains("已自动生成 RSS"), "msg={msg}");

        // Verify persisted passkey + auto_rss_url in config
        {
            let cfg = state.config.read();
            let inst = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "pt-hdsky")
                .unwrap();
            assert_eq!(pt_extra_str(inst, "passkey"), passkey_hex);
            let auto_rss = pt_extra_str(inst, "auto_rss_url");
            assert!(
                auto_rss.contains(&pt_base_url) && auto_rss.contains(passkey_hex),
                "auto_rss={auto_rss}"
            );
        }

        // 2. GET /api/pt/sites/catalog returns top-level `sites`, `site_config_dir`, and enriched flags
        let (st, cat) = call_json(&app, "GET", "/api/pt/sites/catalog", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "cat={cat}");
        assert!(cat["sites"].is_array(), "top-level sites array required");
        assert!(
            cat["site_config_dir"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        let hdsky = cat["sites"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "hdsky")
            .expect("hdsky preset must exist in catalog sites");
        assert_eq!(hdsky["configured"], true);
        assert_eq!(hdsky["instance_id"], "pt-hdsky");
        assert_eq!(hdsky["instance_name"], "HDSky Local");
        assert_eq!(hdsky["enabled"], true);
        assert_eq!(hdsky["has_token"], true);
        assert_eq!(hdsky["has_passkey"], true);
        assert_eq!(hdsky["has_auto_rss"], true);
        assert_eq!(hdsky["has_custom_rss"], false);
    }

    #[tokio::test]
    async fn p1_34_hexpool_apply_disconnect_soft_delete_and_config_sync_contracts() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let approve_flag = Arc::new(AtomicUsize::new(0));
        let approve_flag_srv = approve_flag.clone();
        let mock_gw = Router::new()
            .route(
                "/hexpool/v1/nodes/apply",
                post(|| async {
                    Json(json!({
                        "node_id": "node_abc",
                        "apply_secret": "sec_apply_1",
                        "status": "pending",
                        "message": "申请已提交，等待管理员审批"
                    }))
                }),
            )
            .route(
                "/hexpool/v1/nodes/apply-status",
                post(move || {
                    let flag = approve_flag_srv.clone();
                    async move {
                        if flag.load(Ordering::SeqCst) == 0 {
                            Json(json!({
                                "node_id": "node_abc",
                                "status": "pending",
                                "message": "审批中"
                            }))
                        } else {
                            Json(json!({
                                "node_id": "node_abc",
                                "status": "approved",
                                "node_token": "tok_approved_999",
                                "message": "已审批通过"
                            }))
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_gw).await;
        });
        let gw_url = format!("http://{gw_addr}");

        // (a) Re-apply clears stale node_token and returns top-level activated/status/message
        {
            let mut next = state.config.read().clone();
            next.hexpool.node_token = "stale_old_token".into();
            next.subscription.source_order =
                vec!["pt-mteam".into(), "hexpool".into(), "tg-1".into()];
            state.persist_config(None, next).unwrap();
        }
        let (st, apply_res) = call_json(
            &app,
            "POST",
            "/api/hexpool/apply",
            Some(&tok),
            Some(json!({ "pool_url": gw_url, "node_name": "MyNAS" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "apply_res={apply_res}");
        assert_eq!(apply_res["activated"], false);
        assert_eq!(apply_res["status"], "pending");
        assert_eq!(apply_res["message"], "申请已提交，等待管理员审批");
        assert!(
            state.config.read().hexpool.node_token.is_empty(),
            "stale node_token must be cleared on re-apply"
        );

        // GET /api/hexpool/apply/status (pending) -> top-level activated/status/message
        let (st, pending_st) =
            call_json(&app, "GET", "/api/hexpool/apply/status", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "pending_st={pending_st}");
        assert_eq!(pending_st["activated"], false);
        assert_eq!(pending_st["status"], "pending");
        assert_eq!(pending_st["message"], "审批中");

        // POST /api/hexpool/apply/status (approved) -> top-level activated=true, saves token & enables
        approve_flag.store(1, Ordering::SeqCst);
        let (st, approved_st) =
            call_json(&app, "POST", "/api/hexpool/apply/status", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "approved_st={approved_st}");
        assert_eq!(approved_st["activated"], true);
        assert_eq!(approved_st["status"], "approved");
        assert_eq!(approved_st["message"], "已审批通过");
        assert_eq!(state.config.read().hexpool.node_token, "tok_approved_999");
        assert!(state.config.read().hexpool.enabled);
        assert!(state.config.read().hexpool.assist_enabled);

        // (b) DELETE /api/hexpool/connection clears pool_url AND removes hexpool from source_order
        let (st, disc_res) =
            call_json(&app, "DELETE", "/api/hexpool/connection", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "disc_res={disc_res}");
        {
            let cfg = state.config.read();
            assert!(!cfg.hexpool.enabled);
            assert!(cfg.hexpool.pool_url.is_empty());
            assert!(cfg.hexpool.node_id.is_empty());
            assert!(cfg.hexpool.node_token.is_empty());
            assert_eq!(
                cfg.subscription.source_order,
                vec!["pt-mteam".to_owned(), "tg-1".to_owned()]
            );
        }

        // (c) DELETE /api/hexpool/published/{id} marks user_disabled=true so next scan does NOT re-publish
        let pure_sha1 = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD";
        let mock_drv = Arc::new(Mock115ScanDriver {
            account: "115".into(),
            files: vec![VfsFile {
                id: "f_keep".into(),
                name: "Oppenheimer.2023.2160p.REMUX.mkv".into(),
                path: "/Movies/Oppenheimer.2023.2160p.REMUX.mkv".into(),
                size: 300 * 1024 * 1024,
                is_dir: false,
                pick_code: "pc_opp_1".into(),
                sha1: pure_sha1.into(),
                ..Default::default()
            }],
        });
        {
            let mut next = state.config.read().clone();
            next.strm.tasks.push(StrmTaskConfig {
                name: "Movies".into(),
                storage_type: "115".into(),
                storage_name: "115".into(),
                path: "/Movies".into(),
                enabled: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }
        // Register mock 115 driver after persist_config (which rebuilds state.drivers from config)
        state.drivers.register("115", mock_drv);

        let (st, _) = call_json(&app, "POST", "/api/hexpool/sync", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK);
        let rows = state
            .store
            .list_hexpool_published_files(Some("115"), true, 50, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let pub_id = rows[0].id;

        let (st, del_pub) = call_json(
            &app,
            "DELETE",
            &format!("/api/hexpool/published/{pub_id}"),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "del_pub={del_pub}");
        assert_eq!(del_pub["user_disabled"], true);
        assert_eq!(del_pub["enabled"], false);

        // Re-scan MUST NOT re-publish the user_disabled file!
        let (st, rescan) = call_json(&app, "POST", "/api/hexpool/sync", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "rescan={rescan}");
        let row_after_rescan = state
            .store
            .get_hexpool_published_file(pub_id)
            .await
            .unwrap()
            .unwrap();
        assert!(row_after_rescan.user_disabled);
        assert!(!row_after_rescan.enabled);

        // Re-enable the file and configure a real 115 cookie account so persist_config keeps a
        // live "115" driver registered during PUT /api/hexpool/config's async sync/prune pass!
        state
            .store
            .set_hexpool_published_user_disabled(pub_id, false)
            .await
            .unwrap();
        {
            let mut next = state.config.read().clone();
            next.cookies.main_cookies.push(CookieAccount {
                name: "115".into(),
                cookie: "UID=30086_A1_1700000000; CID=c3; SEID=s3".into(),
                enabled: true,
                ..Default::default()
            });
            next.hexpool.pool_url = "https://old-pool.example".into();
            next.hexpool.node_id = "old_node".into();
            next.hexpool.node_token = "old_secret_tok".into();
            state.persist_config(None, next).unwrap();
        }

        let (st, put_cfg) = call_json(
            &app,
            "PUT",
            "/api/hexpool/config",
            Some(&tok),
            Some(json!({
                "enabled": true,
                "pool_url": "https://new-pool.example",
                "node_id": "new_node",
                "assist_enabled": false,
                "publish_driver": "115",
                "publish_mode": "manual",
                "publish_dirs": ["/Hack"],
                "exclude_dirs": [" /Movies\\ ", "/Movies", "/"]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "put_cfg={put_cfg}");
        assert_eq!(put_cfg["config"]["assist_enabled"], true);
        {
            let cfg = state.config.read();
            assert!(cfg.hexpool.assist_enabled);
            assert!(cfg.hexpool.publish_driver.is_empty());
            assert!(cfg.hexpool.publish_mode.is_empty());
            assert!(cfg.hexpool.publish_dirs.is_empty());
            assert!(cfg.hexpool.node_token.is_empty());
            assert_eq!(cfg.hexpool.exclude_dirs, vec!["/Movies".to_owned()]);
        }

        // Wait briefly for spawned async sync/prune to disable the excluded /Movies file
        let mut pruned = false;
        for _ in 0..40 {
            let enabled_rows = state
                .store
                .list_hexpool_published_files(Some("115"), true, 50, 0)
                .await
                .unwrap();
            if enabled_rows.is_empty() && !state.hexpool_telemetry_snapshot().sync_running {
                pruned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            pruned,
            "PUT /api/hexpool/config must asynchronously prune files under newly excluded paths"
        );
    }

    #[tokio::test]
    async fn p2_13_hexpool_async_receive_202_and_status_telemetry() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let recv_sha1 = "EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE";
        let mock_srv = Router::new()
            .route(
                "/hexpool/v1/resources",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let online_only = q.get("online_only").is_some_and(|v| v == "true");
                    Json(json!({
                        "items": [],
                        "total": if online_only { 85 } else { 120 },
                        "page": 1,
                        "page_size": 1
                    }))
                }),
            )
            .route(
                "/files/getid",
                get(|| async { Json(json!({ "state": true, "id": "9002" })) }),
            )
            .route(
                "/files/list",
                get(move || async move {
                    Json(json!({
                        "state": true,
                        "count": 1,
                        "data": [{
                            "fid": "777",
                            "n": "Arrival.2016.2160p.mkv",
                            "s": 1073741824_i64,
                            "pc": "pc_arr_1",
                            "sha": recv_sha1
                        }]
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_srv).await;
        });
        let base = format!("http://{addr}");

        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = true;
            next.hexpool.pool_url = base.clone();
            next.hexpool.node_token = "tok_live_1".into();
            state.persist_config(None, next).unwrap();
        }

        let cookies_cfg = CookiesConfig {
            main_cookies: vec![CookieAccount {
                name: "main115".into(),
                cookie: "UID=20086_A1_1700000000; CID=c2; SEID=s2".into(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        state
            .pool115
            .sync_cookies_config(&cookies_cfg, None)
            .unwrap();
        let drv115 = state.pool115.primary_driver().unwrap();
        drv115.client().set_api_endpoints(ApiEndpoints {
            dir_name_2_cid: format!("{base}/files/getid"),
            file_list: format!("{base}/files/list"),
            ..Default::default()
        });

        // 1. Default POST /api/hexpool/receive returns 202 Accepted with { task_id, task }
        let (st, rx_async) = call_json(
            &app,
            "POST",
            "/api/hexpool/receive",
            Some(&tok),
            Some(json!({
                "sha1": recv_sha1,
                "file_name": "Arrival.2016.2160p.mkv",
                "file_size": 1073741824_i64
            })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "rx_async={rx_async}");
        let tid = rx_async["task_id"].as_str().unwrap().to_owned();
        assert!(tid.starts_with("hp_rx_"));
        assert_eq!(rx_async["task"]["total"], 1);

        // Poll GET /api/hexpool/receive/{task_id} until completed
        let mut final_task = Value::Null;
        for _ in 0..40 {
            let (pst, poll) = call_json(
                &app,
                "GET",
                &format!("/api/hexpool/receive/{tid}"),
                Some(&tok),
                None,
            )
            .await;
            assert_eq!(pst, StatusCode::OK, "poll={poll}");
            if poll["task"]["running"] == false {
                final_task = poll["task"].clone();
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(final_task["running"], false, "final_task={final_task}");
        assert_eq!(final_task["completed"], 1);
        assert_eq!(final_task["succeeded"], 1);
        assert_eq!(final_task["failed"], 0);
        assert_eq!(final_task["results"][0]["existed"], true);
        assert!(
            final_task["ended_at"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );

        // Explicit ?sync=1 runs synchronously and returns 200 OK
        let (st, rx_sync) = call_json(
            &app,
            "POST",
            "/api/hexpool/receive?sync=1",
            Some(&tok),
            Some(json!({
                "sha1": recv_sha1,
                "file_name": "Arrival.2016.2160p.mkv",
                "file_size": 1073741824_i64
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "rx_sync={rx_sync}");
        assert_eq!(rx_sync["succeeded"], 1);
        assert_eq!(rx_sync["task"]["running"], false);

        // 2. GET /api/hexpool/status includes live pool counts + full sync & WS telemetry
        state.record_hexpool_ws_status(true, None);
        state.record_hexpool_ws_event();
        state.record_hexpool_sync_result(
            Some("transient warn"),
            Some(json!({ "scanned": 10, "upserted": 4 })),
        );

        let (st, hp_st) = call_json(&app, "GET", "/api/hexpool/status", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "hp_st={hp_st}");
        let s = &hp_st["status"];
        assert_eq!(s["pool_total_resources"], 120);
        assert_eq!(s["pool_online_resources"], 85);
        assert_eq!(s["ws_connected"], true);
        assert_eq!(s["ws_last_error"], "");
        assert!(s["ws_connected_at"].as_str().is_some_and(|v| !v.is_empty()));
        assert!(
            s["ws_last_event_at"]
                .as_str()
                .is_some_and(|v| !v.is_empty())
        );
        assert!(s["last_sync_at"].as_str().is_some_and(|v| !v.is_empty()));
        assert_eq!(s["last_sync_error"], "transient warn");
        assert_eq!(s["last_sync_summary"]["scanned"], 10);

        // 3. GET /api/hexpool/status?cached_only=1 returns cached counts immediately without blocking
        let started = Instant::now();
        let (st_fast, hp_fast) = call_json(
            &app,
            "GET",
            "/api/hexpool/status?cached_only=1",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_fast, StatusCode::OK, "hp_fast={hp_fast}");
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(hp_fast["status"]["pool_total_resources"], 120);
        assert_eq!(hp_fast["status"]["pool_online_resources"], 85);
    }

    struct MockExternalDownloader {
        id: String,
        kind: String,
    }

    #[async_trait]
    impl DownloaderClient for MockExternalDownloader {
        fn id(&self) -> &str {
            &self.id
        }
        fn kind(&self) -> &str {
            &self.kind
        }
        async fn list_tasks(&self) -> hexgate_core::Result<Vec<DownloaderTask>> {
            Ok(Vec::new())
        }
        async fn add_url(
            &self,
            _url: &str,
            _save_path: Option<&str>,
            _category: Option<&str>,
        ) -> hexgate_core::Result<()> {
            Ok(())
        }
        async fn get_version_and_free_space(&self) -> hexgate_core::Result<DownloaderStatus> {
            Ok(DownloaderStatus::default())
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

    #[tokio::test]
    async fn p2_14_list_downloaders_enriches_external_uds_downloader_metadata() {
        let (_dir, state, app, tok) = setup_test_app().await;

        {
            let mut next = state.config.read().clone();
            let mut aria_extra = BTreeMap::new();
            aria_extra.insert(
                "default_save_path".into(),
                serde_yaml_ng::Value::String("/downloads/aria2".into()),
            );
            aria_extra.insert(
                "default_category".into(),
                serde_yaml_ng::Value::String("anime".into()),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "dl-aria2-1".into(),
                name: "Home Aria2".into(),
                plugin_type: "aria2".into(),
                category: "downloader".into(),
                enabled: true,
                base_url: "http://127.0.0.1:6800/jsonrpc".into(),
                extra: aria_extra,
                ..Default::default()
            });

            let mut deluge_extra = BTreeMap::new();
            deluge_extra.insert(
                "rpc_url".into(),
                serde_yaml_ng::Value::String("http://127.0.0.1:8112/json".into()),
            );
            deluge_extra.insert(
                "save_path".into(),
                serde_yaml_ng::Value::String("/downloads/deluge".into()),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "dl-deluge-1".into(),
                name: "Seedbox Deluge".into(),
                plugin_type: "deluge".into(),
                category: "downloader".into(),
                enabled: true,
                base_url: String::new(),
                extra: deluge_extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }
        state.downloaders.insert(
            "dl-aria2-1".into(),
            Arc::new(MockExternalDownloader {
                id: "dl-aria2-1".into(),
                kind: "aria2".into(),
            }),
        );
        state.downloaders.insert(
            "dl-deluge-1".into(),
            Arc::new(MockExternalDownloader {
                id: "dl-deluge-1".into(),
                kind: "deluge".into(),
            }),
        );

        let (st, resp) = call_json(&app, "GET", "/api/downloaders", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "resp={resp}");
        let dls = resp["downloaders"].as_array().unwrap();
        let aria = dls
            .iter()
            .find(|d| d["id"] == "dl-aria2-1")
            .expect("aria2 downloader must be present");
        assert_eq!(aria["name"], "Home Aria2");
        assert_eq!(aria["kind"], "aria2");
        assert_eq!(aria["base_url"], "http://127.0.0.1:6800/jsonrpc");
        assert_eq!(aria["default_save_path"], "/downloads/aria2");
        assert_eq!(aria["default_category"], "anime");
        assert_eq!(aria["registered"], true);

        let deluge = dls
            .iter()
            .find(|d| d["id"] == "dl-deluge-1")
            .expect("deluge downloader must be present");
        assert_eq!(deluge["name"], "Seedbox Deluge");
        assert_eq!(deluge["kind"], "deluge");
        assert_eq!(deluge["base_url"], "http://127.0.0.1:8112/json");
        assert_eq!(deluge["default_save_path"], "/downloads/deluge");
        assert_eq!(deluge["registered"], true);
    }

    // =========================================================================
    // Wave 17 Stage 3D Regression Tests
    // =========================================================================

    #[tokio::test]
    async fn wave17_p1_25_mcp_subscriptions_discover_arg_order_and_year() {
        let recorded = Arc::new(parking_lot::Mutex::new(
            Vec::<(String, String, String)>::new(),
        ));
        let rec_movie = recorded.clone();
        let rec_tv = recorded.clone();

        let mock_tmdb = Router::new()
            .route(
                "/3/search/movie",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let rec = rec_movie.clone();
                    async move {
                        let query = q.get("query").cloned().unwrap_or_default();
                        let year = q.get("year").cloned().unwrap_or_default();
                        rec.lock().push(("movie".into(), query.clone(), year));
                        Json(json!({
                            "results": [{
                                "id": 27205,
                                "title": query,
                                "original_title": "Inception",
                                "release_date": "2010-07-16",
                                "poster_path": "/p.jpg"
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/3/search/tv",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let rec = rec_tv.clone();
                    async move {
                        let query = q.get("query").cloned().unwrap_or_default();
                        let year = q.get("first_air_date_year").cloned().unwrap_or_default();
                        rec.lock().push(("tv".into(), query.clone(), year));
                        Json(json!({
                            "results": [{
                                "id": 125988,
                                "name": query,
                                "original_name": "Silo",
                                "first_air_date": "2023-05-05",
                                "poster_path": "/s.jpg"
                            }]
                        }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_tmdb).await;
        });

        let tmdb = hexgate_organizer::TmdbClient::new("test-tmdb-key", "zh-CN")
            .with_base_urls(vec![format!("http://{addr}/3")]);

        // 1. Movie search passes (kind="movie", query="Inception", year=Some(2010))
        let res1 = execute_mcp_subscriptions_discover(
            &tmdb,
            &json!({ "query": "Inception", "kind": "movie", "year": 2010 }),
        )
        .await
        .expect("movie discover must succeed");
        assert_eq!(res1["results"].as_array().unwrap().len(), 1);
        assert_eq!(res1["results"][0]["tmdb_id"], 27205);

        // 2. TV search passes (kind="tv", query="Silo", year=Some(2023))
        let res2 = execute_mcp_subscriptions_discover(
            &tmdb,
            &json!({ "query": "Silo", "kind": "tv", "year": 2023 }),
        )
        .await
        .expect("tv discover must succeed");
        assert_eq!(res2["results"].as_array().unwrap().len(), 1);
        assert_eq!(res2["results"][0]["tmdb_id"], 125988);

        // 3. Omitting year does NOT pass hardcoded year=1
        let res3 =
            execute_mcp_subscriptions_discover(&tmdb, &json!({ "query": "Dune", "kind": "movie" }))
                .await
                .expect("no-year movie discover must succeed");
        assert_eq!(res3["results"].as_array().unwrap().len(), 1);

        let calls = recorded.lock().clone();
        assert_eq!(
            calls,
            vec![
                (
                    "movie".to_owned(),
                    "Inception".to_owned(),
                    "2010".to_owned()
                ),
                ("tv".to_owned(), "Silo".to_owned(), "2023".to_owned()),
                ("movie".to_owned(), "Dune".to_owned(), String::new()),
            ]
        );
    }

    #[tokio::test]
    async fn wave17_p1_30_mcp_share_transfer_execute_binds_snapshot_and_blocks_empty_locked_snapshot()
     {
        let (_dir, state, app, tok) = setup_test_app().await;

        let list_calls = Arc::new(AtomicUsize::new(0));
        let list_calls_srv = list_calls.clone();
        let mock_115 = Router::new()
            .route(
                "/files/getid",
                get(|| async { Json(json!({ "state": true, "id": "9100" })) }),
            )
            .route(
                "/files/list",
                get(move || {
                    let counter = list_calls_srv.clone();
                    async move {
                        let n = counter.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({ "state": true, "count": 0, "data": [] }))
                        } else {
                            Json(json!({
                                "state": true,
                                "count": 1,
                                "data": [{
                                    "fid": "701",
                                    "n": "Dune.2021.2160p.mkv",
                                    "s": 500_000_000_i64,
                                    "pc": "pc_dune_1",
                                    "sha": "1111111111111111111111111111111111111111"
                                }]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/share/snap",
                get(|| async {
                    Json(json!({
                        "state": true,
                        "data": {
                            "count": 1,
                            "shareinfo": { "share_title": "Dune 2021" },
                            "list": [{
                                "fid": "801",
                                "n": "Dune.2021.2160p.mkv",
                                "s": 500_000_000_i64,
                                "sha": "1111111111111111111111111111111111111111"
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/share/receive",
                post(|| async { Json(json!({ "state": true })) }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_115).await;
        });
        let base = format!("http://{addr}");

        let cookies_cfg = CookiesConfig {
            main_cookies: vec![CookieAccount {
                name: "main115".into(),
                cookie: "UID=40086_A1_1700000000; CID=c4; SEID=s4".into(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        state
            .pool115
            .sync_cookies_config(&cookies_cfg, None)
            .unwrap();
        let drv115 = state.pool115.primary_driver().unwrap();
        drv115.client().set_api_endpoints(ApiEndpoints {
            dir_name_2_cid: format!("{base}/files/getid"),
            file_list: format!("{base}/files/list"),
            share_snap: format!("{base}/share/snap"),
            share_receive: format!("{base}/share/receive"),
            ..Default::default()
        });

        // 1. Real share_transfer_execute persists snapshot AND binds snapshot -> pipeline_job_id
        let (st, resp) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 101,
                "method": "tools/call",
                "params": {
                    "name": "share_transfer_execute",
                    "arguments": {
                        "confirm": true,
                        "link": "https://115.com/s/sw123abc?password=abcd",
                        "tmdb_id": 438631,
                        "media_type": "movie"
                    }
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "resp={resp}");
        assert_eq!(resp["result"]["isError"], false, "resp={resp}");
        let payload: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let snap_id = payload["snapshot_id"].as_i64().unwrap();
        let job_id = payload["pipeline_job_id"].as_i64().unwrap();
        assert!(snap_id > 0, "payload={payload}");
        assert!(job_id > 0, "payload={payload}");
        assert_eq!(payload["status"], "pending");

        let snap = state
            .store
            .get_share_transfer_snapshot(snap_id)
            .await
            .unwrap()
            .expect("snapshot row must exist");
        assert_eq!(
            snap.pipeline_job_id, job_id,
            "bind_share_transfer_snapshot_pipeline must link snapshot to pipeline_job_id"
        );
        assert!(snap.top_level_json.contains("Dune.2021.2160p.mkv"));
        assert!(snap.files_json.contains("Dune.2021.2160p.mkv"));

        // 2. Empty locked snapshot MUST be blocked as needs_review(SNAPSHOT_MISSING)
        let cfg = state.config.read().clone();
        let (blocked_job_id, blocked_snap_id, blocked_status, blocked_err) =
            create_mcp_share_transfer_pipeline_job(
                &state,
                &cfg,
                "swempty00",
                "",
                "/转存",
                "main115",
                438631,
                "movie",
                &[],
                &[],
            )
            .await
            .expect("blocked job creation must succeed");
        assert_eq!(blocked_snap_id, 0);
        assert_eq!(blocked_status, "needs_review");
        assert_eq!(blocked_err, MEDIA_ERROR_SNAPSHOT_MISSING);

        let jobs = state.store.list_media_pipeline_jobs(20).await.unwrap();
        let blocked_job = jobs
            .into_iter()
            .find(|j| j.id == blocked_job_id)
            .expect("blocked pipeline job must be persisted");
        assert_eq!(blocked_job.status, "needs_review");
        assert_eq!(blocked_job.error_code, MEDIA_ERROR_SNAPSHOT_MISSING);
        assert_eq!(blocked_job.identity_mode, "locked");
        assert_eq!(blocked_job.snapshot_id, 0);
    }

    #[tokio::test]
    async fn wave17_p1_30_mcp_subscriptions_create_inits_wanted_and_shadow_reconciles() {
        let (_dir, state, app, tok) = setup_test_app().await;

        // Pre-seed media_items + 2 seasons + 1 Emby shadow episode (S01E01)
        let media_id = state
            .store
            .upsert_media_item(&MediaItemRow {
                id: 0,
                kind: "tv".into(),
                tmdb_id: 94997,
                imdb_id: "tt11198330".into(),
                douban_id: String::new(),
                title: "House of the Dragon".into(),
                original_title: "House of the Dragon".into(),
                year: 2022,
                status: "Returning Series".into(),
                release_date: "2022-08-21".into(),
                poster_path: String::new(),
                backdrop_path: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        state
            .store
            .upsert_media_seasons(
                media_id,
                &[
                    MediaSeasonRow {
                        id: 0,
                        media_item_id: media_id,
                        season_number: 1,
                        name: "Season 1".into(),
                        air_date: "2022-08-21".into(),
                        episode_count: 2,
                        episodes_json: "[]".into(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    },
                    MediaSeasonRow {
                        id: 0,
                        media_item_id: media_id,
                        season_number: 2,
                        name: "Season 2".into(),
                        air_date: "2024-06-16".into(),
                        episode_count: 2,
                        episodes_json: "[]".into(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    },
                ],
            )
            .await
            .unwrap();
        state
            .store
            .upsert_emby_shadow_episodes_batch(&[hexgate_db::EmbyShadowEpisodeRow {
                id: 0,
                item_id: "emby_hotd_s01e01".into(),
                series_id: "emby_hotd".into(),
                series_name: "House of the Dragon".into(),
                tmdb_id: 94997,
                season_number: 1,
                episode_number: 1,
                path: "/media/TV/House of the Dragon/Season 1/S01E01.strm".into(),
                emby_date_created: None,
                emby_date_last_saved: None,
                seen_at: Utc::now().to_rfc3339(),
                created_at: String::new(),
                updated_at: String::new(),
            }])
            .await
            .unwrap();

        let (st, resp) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 102,
                "method": "tools/call",
                "params": {
                    "name": "subscriptions_create",
                    "arguments": {
                        "kind": "tv",
                        "tmdb_id": 94997,
                        "title": "House of the Dragon"
                    }
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "resp={resp}");
        assert_eq!(resp["result"]["isError"], false, "resp={resp}");
        let payload: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["reused"], false);
        assert_eq!(
            payload["wanted_count"], 4,
            "all 2 seasons x 2 eps must be initialized"
        );
        let sub_id = payload["id"].as_i64().unwrap();

        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        assert_eq!(wanted.len(), 4);
        let s1e1 = wanted
            .iter()
            .find(|w| w.season_number == 1 && w.episode_number == 1)
            .expect("S01E01 wanted row");
        assert!(
            s1e1.emby_synced || s1e1.status == "fulfilled" || s1e1.status == "skipped",
            "S01E01 must be reconciled against Emby shadow library: status={}, emby_synced={}",
            s1e1.status,
            s1e1.emby_synced
        );
        let s2e2 = wanted
            .iter()
            .find(|w| w.season_number == 2 && w.episode_number == 2)
            .expect("S02E02 wanted row");
        assert_eq!(s2e2.status, "wanted");

        // Second call is idempotent and returns reused=true
        let (st2, resp2) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 103,
                "method": "tools/call",
                "params": {
                    "name": "subscriptions_create",
                    "arguments": { "kind": "tv", "tmdb_id": 94997 }
                }
            })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK);
        let payload2: Value =
            serde_json::from_str(resp2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload2["reused"], true);
        assert_eq!(payload2["id"], sub_id);
        assert_eq!(state.store.list_subscriptions().await.unwrap().len(), 1);
    }

    struct MockMcpSearchSource {
        id: String,
        candidates: Vec<CandidateInput>,
    }

    #[async_trait]
    impl hexgate_sources::ResourceSource for MockMcpSearchSource {
        fn id(&self) -> &str {
            &self.id
        }
        fn kind(&self) -> &str {
            "pt"
        }
        async fn search(&self, _query: &SearchQuery) -> hexgate_core::Result<Vec<CandidateInput>> {
            Ok(self.candidates.clone())
        }
    }

    struct RecordingDownloader {
        id: String,
        submitted: Arc<parking_lot::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl DownloaderClient for RecordingDownloader {
        fn id(&self) -> &str {
            &self.id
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
            self.submitted.lock().push(url.to_owned());
            Ok(())
        }
        async fn get_version_and_free_space(&self) -> hexgate_core::Result<DownloaderStatus> {
            Ok(DownloaderStatus::default())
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

    #[tokio::test]
    async fn wave17_p1_30_mcp_subscriptions_search_now_dispatches_real_candidates() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let submitted = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        state.downloaders.insert(
            "qb-main".into(),
            Arc::new(RecordingDownloader {
                id: "qb-main".into(),
                submitted: submitted.clone(),
            }),
        );
        {
            let mut next = state.config.read().clone();
            next.subscription.default_downloader_id = "qb-main".into();
            state.persist_config(None, next).unwrap();
        }
        // Re-insert mock downloader & source after persist_config rebuilds runtime registries
        state.downloaders.insert(
            "qb-main".into(),
            Arc::new(RecordingDownloader {
                id: "qb-main".into(),
                submitted: submitted.clone(),
            }),
        );
        state.sources.insert(
            "pt-mock".into(),
            Arc::new(MockMcpSearchSource {
                id: "pt-mock".into(),
                candidates: vec![CandidateInput {
                    fingerprint: "pt-mock:inception-2010-2160p".into(),
                    source_instance_id: "pt-mock".into(),
                    source_kind: "pt".into(),
                    external_id: "ext-101".into(),
                    title: "Inception.2010.2160p.UHD.BluRay.HEVC.CHS-Group".into(),
                    download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
                        .into(),
                    receive_code: String::new(),
                    size_bytes: 12 * 1024 * 1024 * 1024,
                    seeders: Some(42),
                    hit_and_run: Some(false),
                    download_factor: Some(0.0),
                    ..Default::default()
                }],
            }),
        );

        let (st, created) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 104,
                "method": "tools/call",
                "params": {
                    "name": "subscriptions_create",
                    "arguments": { "kind": "movie", "tmdb_id": 27205, "title": "Inception" }
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "created={created}");
        let created_payload: Value =
            serde_json::from_str(created["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let sub_id = created_payload["id"].as_i64().unwrap();

        let (st2, search_res) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 105,
                "method": "tools/call",
                "params": {
                    "name": "subscriptions_search_now",
                    "arguments": { "id": sub_id }
                }
            })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "search_res={search_res}");
        assert_eq!(
            search_res["result"]["isError"], false,
            "search_res={search_res}"
        );
        let payload: Value =
            serde_json::from_str(search_res["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(payload["searched_sources"], 1);
        assert_eq!(payload["candidates_found"], 1);
        assert!(
            payload["delivered_count"].as_u64().unwrap_or(0) >= 1,
            "subscriptions_search_now must execute real dispatch, got {payload}"
        );
        assert_eq!(submitted.lock().len(), 1);
        assert!(
            !state.is_subscription_searching(sub_id),
            "RAII guard must release searching lock after completion"
        );
    }

    #[tokio::test]
    async fn wave17_p1_38_39_hexpool_disabled_config_gate_empty_scope_unpublish_and_no_500_truncation()
     {
        let (_dir, state, app, tok) = setup_test_app().await;

        let revoked_shas = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let revoked_srv = revoked_shas.clone();
        let mock_gw = Router::new().route(
            "/hexpool/v1/resources/batch-delete",
            post(move |Json(body): Json<Value>| {
                let revoked = revoked_srv.clone();
                async move {
                    let shas: Vec<String> = body["sha1s"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let n = shas.len();
                    revoked.lock().extend(shas);
                    Json(json!({ "deleted": n }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_gw).await;
        });
        let gw_url = format!("http://{gw_addr}");

        // (a) PUT /api/hexpool/config with enabled=false MUST NOT trigger sync
        let (st, put_disabled) = call_json(
            &app,
            "PUT",
            "/api/hexpool/config",
            Some(&tok),
            Some(json!({
                "enabled": false,
                "pool_url": gw_url,
                "node_id": "node_dis",
                "node_token": "tok_dis",
                "exclude_dirs": ["/Movies"]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "put_disabled={put_disabled}");
        tokio::time::sleep(Duration::from_millis(80)).await;
        let tel = state.hexpool_telemetry_snapshot();
        assert!(!tel.sync_running);
        assert!(
            tel.last_sync_at.is_none(),
            "enabled=false must never spawn sync"
        );
        assert!(revoked_shas.lock().is_empty());

        // (b) Seed 520 enabled published files (>500 old cap!) + 1 user_disabled tombstone
        let mut seed_rows = Vec::with_capacity(521);
        for i in 0..520_usize {
            seed_rows.push(HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115".into(),
                sha1: format!("{i:040X}"),
                file_size: 100 * 1024 * 1024,
                file_name: format!("Movie.{i:03}.2024.1080p.mkv"),
                file_path: format!("/Movies/Movie.{i:03}.2024.1080p.mkv"),
                pick_code: format!("pc_{i:04}"),
                media_type: "movie".into(),
                tmdb_id: 0,
                tmdb_title: format!("Movie {i}"),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "1080P".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "scan".into(),
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            });
        }
        state
            .services
            .hexpool
            .publish_files(&seed_rows)
            .await
            .unwrap();
        let tombstone_row = state
            .store
            .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115".into(),
                sha1: "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF".into(),
                file_size: 100 * 1024 * 1024,
                file_name: "OptOut.2024.1080p.mkv".into(),
                file_path: "/Movies/OptOut.2024.1080p.mkv".into(),
                pick_code: "pc_optout".into(),
                media_type: "movie".into(),
                tmdb_id: 0,
                tmdb_title: "OptOut".into(),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "1080P".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "scan".into(),
                enabled: false,
                user_disabled: true,
                updated_at: String::new(),
            })
            .await
            .unwrap();
        state
            .store
            .set_hexpool_published_user_disabled(tombstone_row.id, true)
            .await
            .unwrap();

        // Configure 1 STRM task under /Movies, then exclude /Movies -> empty effective roots
        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = true;
            next.hexpool.pool_url = gw_url.clone();
            next.hexpool.node_token = "tok_live_unpub".into();
            next.hexpool.exclude_dirs = vec!["/Movies".into()];
            next.strm.tasks.push(StrmTaskConfig {
                name: "Movies".into(),
                storage_type: "115".into(),
                storage_name: "115".into(),
                path: "/Movies".into(),
                enabled: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        let (st, sync_res) = call_json(&app, "POST", "/api/hexpool/sync", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "sync_res={sync_res}");
        assert_eq!(
            sync_res["removed"], 520,
            "all 520 rows must be pruned locally"
        );
        assert_eq!(
            sync_res["gateway_revoked"], 520,
            "all 520 SHA1s must be revoked on gateway without 500-row cap"
        );
        assert_eq!(revoked_shas.lock().len(), 520);
        assert!(
            state
                .store
                .list_all_hexpool_published_files("", true)
                .await
                .unwrap()
                .is_empty()
        );
        // Tombstone row (user_disabled=1) must be preserved
        let kept_tombstone = state
            .store
            .get_hexpool_published_file(tombstone_row.id)
            .await
            .unwrap()
            .expect("user_disabled tombstone must survive full unpublish");
        assert!(kept_tombstone.user_disabled);
    }

    #[tokio::test]
    async fn wave17_p1_40_hexpool_receive_respects_auto_pipeline_caches_dir_and_retries_429() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let sha1 = "1111111111111111111111111111111111111111";
        let sha2 = "2222222222222222222222222222222222222222";
        let sha3 = "3333333333333333333333333333333333333333";

        let getid_hits = Arc::new(AtomicUsize::new(0));
        let list_hits = Arc::new(AtomicUsize::new(0));
        let getid_srv = getid_hits.clone();
        let list_srv = list_hits.clone();

        let mock_115 = Router::new()
            .route(
                "/files/getid",
                get(move || {
                    let c = getid_srv.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "state": true, "id": "9200" }))
                    }
                }),
            )
            .route(
                "/files/list",
                get(move || {
                    let c = list_srv.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "state": true,
                            "count": 3,
                            "data": [
                                { "fid": "f1", "n": "Ep01.mkv", "s": 100_000_000_i64, "pc": "pc1", "sha": sha1 },
                                { "fid": "f2", "n": "Ep02.mkv", "s": 100_000_000_i64, "pc": "pc2", "sha": sha2 },
                                { "fid": "f3", "n": "Ep03.mkv", "s": 100_000_000_i64, "pc": "pc3", "sha": sha3 }
                            ]
                        }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_115).await;
        });
        let base = format!("http://{addr}");

        // Explicitly disable `hexpool.auto_pipeline` even though organizer task & auto_generate_strm are ON
        {
            let mut next = state.config.read().clone();
            next.hexpool.auto_pipeline = false;
            next.organizer.share_transfer.auto_generate_strm = true;
            next.organizer.tasks.push(OrganizerTaskConfig {
                name: "Cloud Org".into(),
                enabled: true,
                task_type: "cloud".into(),
                source_path: "/HexPoolInbox".into(),
                auto_generate_strm: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        let cookies_cfg = CookiesConfig {
            main_cookies: vec![CookieAccount {
                name: "main115".into(),
                cookie: "UID=50086_A1_1700000000; CID=c5; SEID=s5".into(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        state
            .pool115
            .sync_cookies_config(&cookies_cfg, None)
            .unwrap();
        let drv115 = state.pool115.primary_driver().unwrap();
        drv115.client().set_api_endpoints(ApiEndpoints {
            dir_name_2_cid: format!("{base}/files/getid"),
            file_list: format!("{base}/files/list"),
            ..Default::default()
        });

        let (st, rx) = call_json(
            &app,
            "POST",
            "/api/hexpool/receive?sync=1",
            Some(&tok),
            Some(json!({
                "receive_dir": "/HexPoolInbox",
                "items": [
                    { "sha1": sha1, "file_name": "Ep01.mkv", "file_size": 100_000_000_i64 },
                    { "sha1": sha2, "file_name": "Ep02.mkv", "file_size": 100_000_000_i64 },
                    { "sha1": sha3, "file_name": "Ep03.mkv", "file_size": 100_000_000_i64 }
                ]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "rx={rx}");
        assert_eq!(rx["succeeded"], 3);
        assert_eq!(rx["existed"], 3);
        assert_eq!(
            getid_hits.load(Ordering::SeqCst),
            1,
            "batch receive must cache target dir CID once per (driver, dir)"
        );
        assert_eq!(
            list_hits.load(Ordering::SeqCst),
            1,
            "batch receive must cache target dir file listing once per (driver, dir)"
        );
        assert!(
            state
                .store
                .list_media_pipeline_jobs(20)
                .await
                .unwrap()
                .is_empty(),
            "cfg.hexpool.auto_pipeline=false must NOT enqueue automatic pipeline jobs"
        );

        // Verify rate-limit classifier covers RateLimited, HTTP 429, and RATE_LIMITED text
        assert!(is_hexpool_receive_rate_limited(&HexError::RateLimited(
            "slow down".into()
        )));
        assert!(is_hexpool_receive_rate_limited(&HexError::Upstream {
            code: 429,
            message: "too many requests".into(),
        }));
        assert!(is_hexpool_receive_rate_limited(&HexError::Upstream {
            code: 7,
            message: "challenge rejected (RATE_LIMITED)".into(),
        }));
        assert!(!is_hexpool_receive_rate_limited(&HexError::NotFound(
            "missing".into()
        )));
    }

    struct MockWebDavStrmDriver {
        name: String,
        files: Vec<VfsFile>,
    }

    #[async_trait]
    impl StorageDriver for MockWebDavStrmDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::WebDav
        }
        fn account_name(&self) -> &str {
            &self.name
        }
        async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
            Ok(VfsFile {
                id: path.to_owned(),
                name: path.rsplit('/').next().unwrap_or("root").into(),
                path: path.to_owned(),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
            Ok(self.files.clone())
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _file_type: Option<u8>,
        ) -> hexgate_core::Result<Vec<VfsFile>> {
            Ok(self.files.clone())
        }
        async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn move_files(
            &self,
            _target_dir_id: &str,
            _file_ids: &[String],
        ) -> hexgate_core::Result<()> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(
            &self,
            _renames: &HashMap<String, String>,
        ) -> hexgate_core::Result<()> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn resolve_download(
            &self,
            _pick_code: &str,
            _user_agent: &str,
        ) -> hexgate_core::Result<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn upload_file(
            &self,
            _local_path: &FsPath,
            _remote_dir_id: &str,
            _remote_name: &str,
        ) -> hexgate_core::Result<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn list_changes(
            &self,
            _page: usize,
            _limit: usize,
        ) -> hexgate_core::Result<Vec<BehaviorEvent>> {
            Ok(Vec::new())
        }
        async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    #[tokio::test]
    async fn wave17_p2_secret_mask_sentinels_mcp_health_and_strm_task_run_options() {
        let (dir, state, app, tok) = setup_test_app().await;

        // 1. Both "••••••••" and "********" preserve secrets across HexPool & PT cookie-sync routes
        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = false;
            next.hexpool.pool_url = "https://pool.local".into();
            next.hexpool.node_id = "node_1".into();
            next.hexpool.node_token = "real_node_token".into();
            next.hexpool.apply_secret = "real_apply_secret".into();
            next.hexpool.callback_secret = "real_cb_secret".into();
            next.pt_cookie_sync.cookiecloud_password = "real_cc_password".into();
            next.pt_cookie_sync.extension_sync_token = "real_ext_token".into();
            state.persist_config(None, next).unwrap();
        }

        let (st, _) = call_json(
            &app,
            "PUT",
            "/api/hexpool/config",
            Some(&tok),
            Some(json!({
                "enabled": false,
                "pool_url": "https://pool.local",
                "node_id": "node_1",
                "node_token": "••••••••",
                "apply_secret": "••••••••",
                "callback_secret": "••••••••"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        {
            let cfg = state.config.read();
            assert_eq!(cfg.hexpool.node_token, "real_node_token");
            assert_eq!(cfg.hexpool.apply_secret, "real_apply_secret");
            assert_eq!(cfg.hexpool.callback_secret, "real_cb_secret");
        }

        let (st, _) = call_json(
            &app,
            "PUT",
            "/api/pt/cookie-sync/config",
            Some(&tok),
            Some(json!({
                "cookiecloud_password": "••••••••",
                "extension_sync_token": "********"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        {
            let cfg = state.config.read();
            assert_eq!(cfg.pt_cookie_sync.cookiecloud_password, "real_cc_password");
            assert_eq!(cfg.pt_cookie_sync.extension_sync_token, "real_ext_token");
        }

        // 2. MCP subscriptions_health strictly returns "error" / "warn" / "ok"
        let (st, h_err) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 201,
                "method": "tools/call",
                "params": { "name": "subscriptions_health", "arguments": {} }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let p_err: Value =
            serde_json::from_str(h_err["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(p_err["status"], "error");

        {
            let mut next = state.config.read().clone();
            next.organizer.tmdb_api_key = "tmdb_key_ok".into();
            state.persist_config(None, next).unwrap();
        }
        let global_strm_dir = dir.path().join("global_strm");
        let webdav_drv = Arc::new(MockWebDavStrmDriver {
            name: "my-webdav".into(),
            files: vec![VfsFile {
                id: "/Movies/Matrix.1999.mkv".into(),
                name: "Matrix.1999.mkv".into(),
                path: "/Movies/Matrix.1999.mkv".into(),
                size: 1_500_000_000,
                is_dir: false,
                ..Default::default()
            }],
        });
        state.drivers.register("my-webdav", webdav_drv.clone());

        let (_, h_warn) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 202,
                "method": "tools/call",
                "params": { "name": "subscriptions_health", "arguments": {} }
            })),
        )
        .await;
        let p_warn: Value =
            serde_json::from_str(h_warn["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(p_warn["status"], "warn");

        {
            let mut next = state.config.read().clone();
            next.emby.url = "http://127.0.0.1:8096".into();
            next.emby.api_key = "emby_key_ok".into();
            next.system.host = "http://10.0.0.5:2083".into();
            next.strm.output_dir = global_strm_dir.to_string_lossy().to_string();
            next.strm.tasks.push(StrmTaskConfig {
                name: "WebDAV Movies".into(),
                storage_type: "115".into(), // default legacy value — must be resolved to webdav!
                storage_name: "my-webdav".into(),
                path: "/Movies".into(),
                output_dir: String::new(), // empty — must inherit global strm.output_dir!
                enabled: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }
        state.drivers.register("my-webdav", webdav_drv);
        state.sources.insert(
            "pt-health".into(),
            Arc::new(MockMcpSearchSource {
                id: "pt-health".into(),
                candidates: Vec::new(),
            }),
        );

        let (_, h_ok) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 203,
                "method": "tools/call",
                "params": { "name": "subscriptions_health", "arguments": {} }
            })),
        )
        .await;
        let p_ok: Value =
            serde_json::from_str(h_ok["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(p_ok["status"], "ok");

        // 3. MCP strm_task_run passes system_host, account_key, baseline_task_key,
        //    resolve_effective_task_for_driver (webdav), and global effective_output_dir
        let (st_run, run_res) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 204,
                "method": "tools/call",
                "params": { "name": "strm_task_run", "arguments": { "index": 0 } }
            })),
        )
        .await;
        assert_eq!(st_run, StatusCode::OK, "run_res={run_res}");
        assert_eq!(run_res["result"]["isError"], false, "run_res={run_res}");
        let run_payload: Value =
            serde_json::from_str(run_res["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(run_payload["triggered"], true);
        assert_eq!(run_payload["storage_type"], "webdav");
        assert_eq!(
            run_payload["effective_output_dir"],
            global_strm_dir.to_string_lossy().as_ref()
        );
        assert_eq!(run_payload["system_host"], "http://10.0.0.5:2083");
        assert!(
            run_payload["account_key"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(
            run_payload["baseline_task_key"]
                .as_str()
                .is_some_and(|s| s.contains("WebDAV Movies"))
        );

        // Wait for async STRM generation to write Matrix.1999.strm in global_strm_dir
        // (task_root "/Movies" is stripped first by `resolve_strm_output_path`).
        let expected_strm = global_strm_dir.join("Matrix.1999.strm");
        let mut strm_content = String::new();
        for _ in 0..40 {
            if let Ok(text) = std::fs::read_to_string(&expected_strm) {
                strm_content = text;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            !strm_content.is_empty(),
            "expected STRM file at {}",
            expected_strm.display()
        );
        assert!(
            strm_content.starts_with("http://10.0.0.5:2083"),
            "STRM URL must inherit system_host: {strm_content}"
        );
        assert!(
            strm_content.contains("storage=my-webdav"),
            "non-115 STRM URL must contain storage=my-webdav via resolve_effective_task_for_driver: {strm_content}"
        );
    }

    #[test]
    fn wave18_d6_p0_1_mask_secret_preview_utf8_cjk_no_panic() {
        assert_eq!(mask_secret_preview(""), "");
        assert_eq!(mask_secret_preview("   "), "");
        assert_eq!(mask_secret_preview("中文令牌测试"), "****");
        assert_eq!(mask_secret_preview("中文令牌测试12345"), "中文令牌****2345");
        assert_eq!(mask_secret_preview("12345678"), "****");
        assert_eq!(mask_secret_preview("123456789"), "1234****6789");
    }

    #[test]
    fn wave18_d5_p1_2_hexpool_respects_strm_task_hexpool_exclude() {
        let mut cfg = hexgate_core::HexgateConfig::default();
        cfg.strm.tasks.push(StrmTaskConfig {
            name: "Shared Movies".into(),
            storage_type: "115".into(),
            storage_name: "115".into(),
            path: "/Movies/Shared".into(),
            enabled: true,
            hexpool_exclude: false,
            ..Default::default()
        });
        cfg.strm.tasks.push(StrmTaskConfig {
            name: "Private Movies".into(),
            storage_type: "115".into(),
            storage_name: "115".into(),
            path: "/Movies/Private".into(),
            enabled: true,
            hexpool_exclude: true,
            ..Default::default()
        });

        let (share_scopes, excluded_scopes) = build_hexpool_share_scopes(&cfg);
        assert_eq!(share_scopes.len(), 1);
        assert_eq!(share_scopes[0]["path"], "/Movies/Shared");
        assert_eq!(share_scopes[0]["excluded"], false);
        assert_eq!(excluded_scopes.len(), 1);
        assert_eq!(excluded_scopes[0]["path"], "/Movies/Private");
        assert_eq!(excluded_scopes[0]["excluded"], true);

        let roots = collect_hexpool_scan_roots(&cfg, &[]);
        assert_eq!(roots, vec!["/Movies/Shared".to_owned()]);
    }

    #[tokio::test]
    async fn wave18_d5_p1_3_hexpool_challenge_rejects_when_disabled() {
        let (_dir, state, app, _tok) = setup_test_app().await;

        let cb_secret = "cb-secret-wave18-test";
        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = false;
            next.hexpool.assist_enabled = true;
            next.hexpool.callback_secret = cb_secret.into();
            state.persist_config(None, next).unwrap();
        }

        let payload = serde_json::to_vec(&json!({
            "request_id": "req-disabled-1",
            "sha1": "A".repeat(40),
            "sign_check": "0-1023"
        }))
        .unwrap();
        let ts = Utc::now().timestamp();
        let sig = hexgate_services::compute_webhook_signature(cb_secret, ts, &payload);

        let req = Request::builder()
            .method("POST")
            .uri("/api/hexpool/callback/challenge")
            .header(header::CONTENT_TYPE, "application/json")
            .header(HEXPOOL_HEADER_TIMESTAMP, ts.to_string())
            .header(HEXPOOL_HEADER_SIGNATURE, sig.clone())
            .body(Body::from(payload.clone()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["error_code"], ERR_CODE_ASSIST_DISABLED);

        // Also reject when enabled=true but assist_enabled=false
        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = true;
            next.hexpool.assist_enabled = false;
            next.hexpool.callback_secret = cb_secret.into();
            state.persist_config(None, next).unwrap();
        }
        let req2 = Request::builder()
            .method("POST")
            .uri("/api/hexpool/callback/challenge")
            .header(header::CONTENT_TYPE, "application/json")
            .header(HEXPOOL_HEADER_TIMESTAMP, ts.to_string())
            .header(HEXPOOL_HEADER_SIGNATURE, sig)
            .body(Body::from(payload))
            .unwrap();
        let resp2 = app.clone().oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body2: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp2.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body2["ok"], false);
        assert_eq!(body2["error_code"], ERR_CODE_ASSIST_DISABLED);
    }

    #[tokio::test]
    async fn wave18_d5_p2_6_hexpool_toggle_published_skips_remote_unpublish_if_other_row_enabled() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let revoked_shas = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let revoked_srv = revoked_shas.clone();
        let mock_gw = Router::new().route(
            "/hexpool/v1/resources/batch-delete",
            post(move |Json(body): Json<Value>| {
                let revoked = revoked_srv.clone();
                async move {
                    let shas: Vec<String> = body["sha1s"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let n = shas.len();
                    revoked.lock().extend(shas);
                    Json(json!({ "deleted": n }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_gw).await;
        });

        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = true;
            next.hexpool.pool_url = format!("http://{gw_addr}");
            next.hexpool.node_id = "node_dup".into();
            next.hexpool.node_token = "tok_dup".into();
            state.persist_config(None, next).unwrap();
        }

        let dup_sha1 = "0123456789ABCDEF0123456789ABCDEF01234567";
        let row1 = state
            .store
            .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115-acct-a".into(),
                sha1: dup_sha1.into(),
                file_size: 200 * 1024 * 1024,
                file_name: "Dup.Movie.2024.1080p.mkv".into(),
                file_path: "/Movies/Copy1/Dup.Movie.2024.1080p.mkv".into(),
                pick_code: "pc_dup_1".into(),
                media_type: "movie".into(),
                tmdb_id: 1001,
                tmdb_title: "Dup Movie".into(),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "1080P".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "scan".into(),
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let row2 = state
            .store
            .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115-acct-b".into(),
                sha1: dup_sha1.into(),
                file_size: 200 * 1024 * 1024,
                file_name: "Dup.Movie.2024.1080p.mkv".into(),
                file_path: "/Movies/Copy2/Dup.Movie.2024.1080p.mkv".into(),
                pick_code: "pc_dup_2".into(),
                media_type: "movie".into(),
                tmdb_id: 1001,
                tmdb_title: "Dup Movie".into(),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "1080P".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "scan".into(),
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert_ne!(row1.id, row2.id);

        // Disabling only the first row MUST NOT call remote unpublish_batch while row2 is still enabled
        let (st1, body1) = call_json(
            &app,
            "PUT",
            &format!("/api/hexpool/published/{}", row1.id),
            Some(&tok),
            Some(json!({ "enabled": false })),
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "body1={body1}");
        assert!(
            revoked_shas.lock().is_empty(),
            "remote unpublish_batch must NOT be called while another enabled row holds the same SHA1"
        );

        // Disabling the last remaining enabled row MUST call remote unpublish_batch
        let (st2, body2) = call_json(
            &app,
            "PUT",
            &format!("/api/hexpool/published/{}", row2.id),
            Some(&tok),
            Some(json!({ "enabled": false })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "body2={body2}");
        assert_eq!(revoked_shas.lock().as_slice(), &[dup_sha1.to_owned()]);
    }

    struct BytesRecordingDownloader {
        id: String,
        added_bytes: Arc<parking_lot::Mutex<Vec<Vec<u8>>>>,
        added_urls: Arc<parking_lot::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl DownloaderClient for BytesRecordingDownloader {
        fn id(&self) -> &str {
            &self.id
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
            self.added_urls.lock().push(url.to_owned());
            Ok(())
        }
        async fn add_torrent_bytes(
            &self,
            torrent_bytes: &[u8],
            _opts: &AddTorrentOptions,
        ) -> hexgate_core::Result<SubmitTorrentResult> {
            self.added_bytes.lock().push(torrent_bytes.to_vec());
            let meta = parse_torrent_metadata(torrent_bytes)?;
            Ok(SubmitTorrentResult {
                info_hash: meta.info_hash,
                name: meta.name,
                already_exists: false,
            })
        }
        async fn add_url_with_options(
            &self,
            url: &str,
            _opts: &AddTorrentOptions,
        ) -> hexgate_core::Result<SubmitTorrentResult> {
            self.added_urls.lock().push(url.to_owned());
            Ok(SubmitTorrentResult {
                info_hash: extract_magnet_info_hash(url).unwrap_or_default(),
                name: String::new(),
                already_exists: false,
            })
        }
        async fn get_version_and_free_space(&self) -> hexgate_core::Result<DownloaderStatus> {
            Ok(DownloaderStatus::default())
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

    #[tokio::test]
    async fn wave18_d4_p1_9_downloader_submit_fetches_torrent_bytes_server_side() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let (torrent_bytes, expected_hash) = hexgate_sources::bencode::build_probe_torrent(
            "Wave18.Test.Movie.2024.1080p",
            16 * 1024,
            &[hexgate_sources::bencode::ProbeTorrentFile {
                name: "movie.mkv".into(),
                payload: hexgate_sources::bencode::build_probe_file_payload("wave18", 0, 16 * 1024),
            }],
        );
        let torrent_bytes_mteam = torrent_bytes.clone();
        let torrent_bytes_http = torrent_bytes.clone();

        let mteam_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mteam_addr = mteam_listener.local_addr().unwrap();
        let mteam_base = format!("http://{mteam_addr}");
        let dl_url_mteam = format!("{mteam_base}/dl/778899.torrent");

        let mock_mteam = Router::new()
            .route(
                "/api/torrent/genDlToken",
                post(move || {
                    let u = dl_url_mteam.clone();
                    async move { Json(json!({ "code": "0", "data": u })) }
                }),
            )
            .route(
                "/dl/778899.torrent",
                get(move || {
                    let b = torrent_bytes_mteam.clone();
                    async move { ([(header::CONTENT_TYPE, "application/x-bittorrent")], b) }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(mteam_listener, mock_mteam).await;
        });

        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_base = format!("http://{http_addr}");
        let redirect_magnet =
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=Redirected";

        let mock_http =
            Router::new()
                .route(
                    "/download.php",
                    get(move || {
                        let b = torrent_bytes_http.clone();
                        async move { ([(header::CONTENT_TYPE, "application/x-bittorrent")], b) }
                    }),
                )
                .route(
                    "/redirect-magnet.torrent",
                    get(move || async move {
                        (StatusCode::FOUND, [(header::LOCATION, redirect_magnet)])
                    }),
                );
        tokio::spawn(async move {
            let _ = axum::serve(http_listener, mock_http).await;
        });

        {
            let mut next = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String(DRIVER_MTEAM_API.into()),
            );
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("mteam".into()),
            );
            extra.insert(
                "api_url".into(),
                serde_yaml_ng::Value::String(mteam_base.clone()),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "mteam-wave18".into(),
                plugin_type: "pt".into(),
                name: "M-Team Wave18".into(),
                enabled: true,
                base_url: mteam_base.clone(),
                token: "mock-mteam-key".into(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        let added_bytes = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
        let added_urls = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        state.downloaders.insert(
            "qb-wave18".into(),
            Arc::new(BytesRecordingDownloader {
                id: "qb-wave18".into(),
                added_bytes: added_bytes.clone(),
                added_urls: added_urls.clone(),
            }),
        );

        // 1. hexgate-payload:// resolving to mteam-id://778899 MUST fetch .torrent bytes via M-Team PT plugin
        let mteam_tok = state.issue_payload_token("mteam-id://778899".into());
        let (st1, res1) = call_json(
            &app,
            "POST",
            "/api/downloaders/qb-wave18/submit",
            Some(&tok),
            Some(json!({ "payload_token": mteam_tok })),
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "res1={res1}");
        assert_eq!(
            res1["info_hash"].as_str().unwrap().to_ascii_lowercase(),
            expected_hash.to_ascii_lowercase()
        );
        assert_eq!(added_bytes.lock().len(), 1);
        assert_eq!(added_bytes.lock()[0], torrent_bytes);
        assert!(
            added_urls.lock().is_empty(),
            "mteam-id:// must NEVER be passed directly to add_url_with_options"
        );

        // 2. hexgate-payload:// resolving to HTTP download.php?passkey=secret MUST fetch .torrent bytes server-side
        let http_tok =
            state.issue_payload_token(format!("{http_base}/download.php?id=42&passkey=secret"));
        let (st2, res2) = call_json(
            &app,
            "POST",
            "/api/downloaders/qb-wave18/submit",
            Some(&tok),
            Some(json!({ "url": http_tok })),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "res2={res2}");
        assert_eq!(added_bytes.lock().len(), 2);
        assert_eq!(added_bytes.lock()[1], torrent_bytes);
        assert!(
            added_urls.lock().is_empty(),
            "passkey .torrent URL must NEVER be passed directly to add_url_with_options"
        );

        // 3. HTTP .torrent URL redirecting to magnet:? falls back to add_url_with_options(magnet)
        let (st3, res3) = call_json(
            &app,
            "POST",
            "/api/downloaders/qb-wave18/submit",
            Some(&tok),
            Some(json!({ "url": format!("{http_base}/redirect-magnet.torrent") })),
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "res3={res3}");
        assert_eq!(added_bytes.lock().len(), 2);
        assert_eq!(added_urls.lock().as_slice(), &[redirect_magnet.to_owned()]);
    }

    #[tokio::test]
    async fn wave19_d5_p1_2_manual_hexpool_sync_preserves_multi_account_roots_and_prunes_removed_drivers()
     {
        let (_dir, state, app, tok) = setup_test_app().await;

        let upserted_shas = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let revoked_shas = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let up_srv = upserted_shas.clone();
        let rev_srv = revoked_shas.clone();

        let mock_gw = Router::new()
            .route(
                "/hexpool/v1/resources/batch-upsert",
                post(move |Json(body): Json<Value>| {
                    let up = up_srv.clone();
                    async move {
                        let shas: Vec<String> = body["items"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v["sha1"].as_str())
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let n = shas.len();
                        up.lock().extend(shas);
                        Json(json!({ "upserted": n, "skipped": 0 }))
                    }
                }),
            )
            .route(
                "/hexpool/v1/resources/batch-delete",
                post(move |Json(body): Json<Value>| {
                    let rev = rev_srv.clone();
                    async move {
                        let shas: Vec<String> = body["sha1s"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let n = shas.len();
                        rev.lock().extend(shas);
                        Json(json!({ "deleted": n }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_gw).await;
        });

        let sha_a = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let sha_b = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let sha_shared = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";
        let sha_removed = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD";

        // Seed published rows for a removed 115 account (one unique SHA1 + one shared with acct-a)
        for (sha, name, pc) in [
            (sha_removed, "Removed.Movie.2023.1080p.mkv", "pc_rem_1"),
            (sha_shared, "Shared.Movie.2024.1080p.mkv", "pc_rem_2"),
        ] {
            state
                .store
                .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                    id: 0,
                    driver_name: "115-removed".into(),
                    sha1: sha.into(),
                    file_size: 200 * 1024 * 1024,
                    file_name: name.into(),
                    file_path: format!("/Old/{name}"),
                    pick_code: pc.into(),
                    media_type: "movie".into(),
                    tmdb_id: 0,
                    tmdb_title: name.into(),
                    tmdb_year: 2024,
                    season: 0,
                    episode: 0,
                    quality: "1080P".into(),
                    source: "WEB-DL".into(),
                    video_codec: "HEVC".into(),
                    publish_origin: "scan".into(),
                    enabled: true,
                    user_disabled: false,
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }

        // Configure two distinct 115 accounts' STRM roots + remote gateway
        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = true;
            next.hexpool.pool_url = format!("http://{gw_addr}");
            next.hexpool.node_id = "node_multi".into();
            next.hexpool.node_token = "tok_multi".into();
            next.hexpool.min_file_size_mb = 50;
            next.strm.tasks.push(StrmTaskConfig {
                name: "AcctA Movies".into(),
                storage_type: "115".into(),
                storage_name: "115-acct-a".into(),
                path: "/MoviesA".into(),
                enabled: true,
                ..Default::default()
            });
            next.strm.tasks.push(StrmTaskConfig {
                name: "AcctB Series".into(),
                storage_type: "115".into(),
                storage_name: "115-acct-b".into(),
                path: "/SeriesB".into(),
                enabled: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // Mount separate mock 115 drivers for each account after persist_config
        state.drivers.register(
            "115-acct-a",
            Arc::new(Mock115ScanDriver {
                account: "115-acct-a".into(),
                files: vec![
                    VfsFile {
                        id: "fa1".into(),
                        name: "Dune.2021.2160p.mkv".into(),
                        path: "/MoviesA/Dune.2021.2160p.mkv".into(),
                        size: 250 * 1024 * 1024,
                        is_dir: false,
                        pick_code: "pc_a_1".into(),
                        sha1: sha_a.into(),
                        ..Default::default()
                    },
                    VfsFile {
                        id: "fa2".into(),
                        name: "Shared.Movie.2024.1080p.mkv".into(),
                        path: "/MoviesA/Shared.Movie.2024.1080p.mkv".into(),
                        size: 200 * 1024 * 1024,
                        is_dir: false,
                        pick_code: "pc_a_2".into(),
                        sha1: sha_shared.into(),
                        ..Default::default()
                    },
                ],
            }),
        );
        state.drivers.register(
            "115-acct-b",
            Arc::new(Mock115ScanDriver {
                account: "115-acct-b".into(),
                files: vec![VfsFile {
                    id: "fb1".into(),
                    name: "Show.S01E01.1080p.mkv".into(),
                    path: "/SeriesB/Show.S01E01.1080p.mkv".into(),
                    size: 180 * 1024 * 1024,
                    is_dir: false,
                    pick_code: "pc_b_1".into(),
                    sha1: sha_b.into(),
                    ..Default::default()
                }],
            }),
        );

        let (st, scan) = call_json(&app, "POST", "/api/hexpool/sync", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "scan={scan}");
        assert_eq!(
            scan["scanned"], 3,
            "both 115 accounts must be scanned: {scan}"
        );
        assert_eq!(
            scan["upserted"], 3,
            "all 3 files across 2 accounts upserted: {scan}"
        );
        assert_eq!(
            scan["removed"], 2,
            "removed driver's 2 stale rows must be pruned: {scan}"
        );
        assert_eq!(
            scan["scan_reports"].as_array().map(Vec::len),
            Some(2),
            "must emit per-driver scan reports: {scan}"
        );

        let acct_a_rows = state
            .store
            .list_all_hexpool_published_files("115-acct-a", true)
            .await
            .unwrap();
        let acct_b_rows = state
            .store
            .list_all_hexpool_published_files("115-acct-b", true)
            .await
            .unwrap();
        let removed_rows = state
            .store
            .list_all_hexpool_published_files("115-removed", false)
            .await
            .unwrap();
        assert_eq!(acct_a_rows.len(), 2, "acct-a must keep its 2 files");
        assert_eq!(
            acct_b_rows.len(),
            1,
            "acct-b must keep its 1 file under 115-acct-b"
        );
        assert_eq!(acct_b_rows[0].sha1, sha_b);
        assert!(
            removed_rows.is_empty(),
            "removed driver rows must be pruned locally"
        );

        let rev = revoked_shas.lock().clone();
        assert_eq!(
            rev,
            vec![sha_removed.to_owned()],
            "must revoke only unreferenced SHA1 from removed driver, not SHA1 still held by acct-a"
        );
        let up = upserted_shas.lock().clone();
        assert!(up.contains(&sha_a.to_owned()));
        assert!(up.contains(&sha_b.to_owned()));
        assert!(up.contains(&sha_shared.to_owned()));
    }

    #[tokio::test]
    async fn wave19_d5_p1_3_hexpool_receive_skips_auto_pipeline_when_existed() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let sha_existed = "1111111111111111111111111111111111111111";
        let sha_fresh = "2222222222222222222222222222222222222222";

        let mock_115 = Router::new()
            .route(
                "/files/getid",
                get(|| async { Json(json!({ "state": true, "id": "9300" })) }),
            )
            .route(
                "/files/list",
                get(move || async move {
                    Json(json!({
                        "state": true,
                        "count": 1,
                        "data": [
                            { "fid": "f_ex", "n": "AlreadyHere.2024.1080p.mkv", "s": 200_000_000_i64, "pc": "pc_ex", "sha": sha_existed }
                        ]
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_115).await;
        });
        let base = format!("http://{addr}");

        {
            let mut next = state.config.read().clone();
            next.hexpool.auto_pipeline = true;
            next.organizer.tasks.push(OrganizerTaskConfig {
                name: "Cloud Org".into(),
                enabled: true,
                task_type: "cloud".into(),
                source_path: "/HexPoolInbox".into(),
                auto_generate_strm: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        let cookies_cfg = CookiesConfig {
            main_cookies: vec![CookieAccount {
                name: "main115".into(),
                cookie: "UID=60086_A1_1700000000; CID=c6; SEID=s6".into(),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        state
            .pool115
            .sync_cookies_config(&cookies_cfg, None)
            .unwrap();
        let drv115 = state.pool115.primary_driver().unwrap();
        drv115.client().set_api_endpoints(ApiEndpoints {
            dir_name_2_cid: format!("{base}/files/getid"),
            file_list: format!("{base}/files/list"),
            ..Default::default()
        });

        // 1. HTTP POST /api/hexpool/receive?sync=1 with auto_pipeline=true on an existing SHA1
        let (st, rx) = call_json(
            &app,
            "POST",
            "/api/hexpool/receive?sync=1",
            Some(&tok),
            Some(json!({
                "sha1": sha_existed,
                "file_name": "AlreadyHere.2024.1080p.mkv",
                "file_size": 200_000_000_i64,
                "receive_dir": "/HexPoolInbox",
                "media_type": "movie",
                "tmdb_id": 99901,
                "tmdb_title": "Already Here",
                "auto_pipeline": true
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "rx={rx}");
        assert_eq!(rx["existed"], 1);
        assert!(
            state
                .store
                .list_media_pipeline_jobs(20)
                .await
                .unwrap()
                .is_empty(),
            "POST /api/hexpool/receive must NOT enqueue auto-organize pipeline when outcome.status == existed"
        );

        // 2. Mixed batch ["existed", "success"] -> ONLY "success" enqueues a pipeline job
        let job_ids = enqueue_hexpool_receive_pipelines(
            &state,
            &[
                HexPoolReceiveItemMeta {
                    sha1: sha_existed.into(),
                    file_size: 200_000_000_i64,
                    file_name: "AlreadyHere.2024.1080p.mkv".into(),
                    media_type: "movie".into(),
                    tmdb_id: 99901,
                    tmdb_title: "Already Here".into(),
                    ..Default::default()
                },
                HexPoolReceiveItemMeta {
                    sha1: sha_fresh.into(),
                    file_size: 300_000_000_i64,
                    file_name: "FreshMovie.2024.2160p.mkv".into(),
                    media_type: "movie".into(),
                    tmdb_id: 99902,
                    tmdb_title: "Fresh Movie".into(),
                    ..Default::default()
                },
            ],
            &ReceiveBatchResult {
                total: 2,
                succeeded: 2,
                existed: 1,
                failed: 0,
                outcomes: vec![
                    hexgate_services::ReceiveItemOutcome {
                        sha1: sha_existed.into(),
                        file_name: "AlreadyHere.2024.1080p.mkv".into(),
                        status: "existed".into(),
                        existed: true,
                        pick_code: "pc_ex".into(),
                        error_message: String::new(),
                        latency_ms: 5,
                    },
                    hexgate_services::ReceiveItemOutcome {
                        sha1: sha_fresh.into(),
                        file_name: "FreshMovie.2024.2160p.mkv".into(),
                        status: "success".into(),
                        existed: false,
                        pick_code: "pc_new".into(),
                        error_message: String::new(),
                        latency_ms: 15,
                    },
                ],
            },
            "main115",
            "/HexPoolInbox",
            Some(true),
        )
        .await;
        assert_eq!(job_ids.len(), 1);
        let jobs = state.store.list_media_pipeline_jobs(20).await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].tmdb_id, 99902);
        assert_eq!(jobs[0].canonical_title, "Fresh Movie");
    }

    #[tokio::test]
    async fn wave19_d5_p1_4_hexpool_published_toggle_and_delete_abort_on_gateway_error() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let upsert_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits = Arc::new(AtomicUsize::new(0));
        let up_srv = upsert_hits.clone();
        let del_srv = delete_hits.clone();

        let failing_gw = Router::new()
            .route(
                "/hexpool/v1/resources/batch-upsert",
                post(move || {
                    let c = up_srv.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "gateway upsert down" })),
                        )
                    }
                }),
            )
            .route(
                "/hexpool/v1/resources/batch-delete",
                post(move || {
                    let c = del_srv.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "gateway delete down" })),
                        )
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, failing_gw).await;
        });

        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = true;
            next.hexpool.pool_url = format!("http://{gw_addr}");
            next.hexpool.node_id = "node_fail".into();
            next.hexpool.node_token = "tok_fail".into();
            state.persist_config(None, next).unwrap();
        }

        let row_enabled = state
            .store
            .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115".into(),
                sha1: "EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE".into(),
                file_size: 200 * 1024 * 1024,
                file_name: "Enabled.Movie.2024.1080p.mkv".into(),
                file_path: "/Movies/Enabled.Movie.2024.1080p.mkv".into(),
                pick_code: "pc_en_1".into(),
                media_type: "movie".into(),
                tmdb_id: 2001,
                tmdb_title: "Enabled Movie".into(),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "1080P".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "scan".into(),
                enabled: true,
                user_disabled: false,
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let row_disabled = state
            .store
            .upsert_hexpool_published_file(&HexPoolPublishedFileRow {
                id: 0,
                driver_name: "115".into(),
                sha1: "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF".into(),
                file_size: 200 * 1024 * 1024,
                file_name: "Disabled.Movie.2024.1080p.mkv".into(),
                file_path: "/Movies/Disabled.Movie.2024.1080p.mkv".into(),
                pick_code: "pc_dis_1".into(),
                media_type: "movie".into(),
                tmdb_id: 2002,
                tmdb_title: "Disabled Movie".into(),
                tmdb_year: 2024,
                season: 0,
                episode: 0,
                quality: "1080P".into(),
                source: "WEB-DL".into(),
                video_codec: "HEVC".into(),
                publish_origin: "scan".into(),
                enabled: false,
                user_disabled: true,
                updated_at: String::new(),
            })
            .await
            .unwrap();
        state
            .store
            .set_hexpool_published_user_disabled(row_disabled.id, true)
            .await
            .unwrap();

        // 1. PUT disable with failing gateway -> returns 502 and leaves DB row enabled=true, user_disabled=false
        let (st1, body1) = call_json(
            &app,
            "PUT",
            &format!("/api/hexpool/published/{}", row_enabled.id),
            Some(&tok),
            Some(json!({ "enabled": false })),
        )
        .await;
        assert_eq!(st1, StatusCode::BAD_GATEWAY, "body1={body1}");
        assert_eq!(delete_hits.load(Ordering::SeqCst), 1);
        let after1 = state
            .store
            .get_hexpool_published_file(row_enabled.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            after1.enabled,
            "local DB must remain enabled after gateway disable failure"
        );
        assert!(
            !after1.user_disabled,
            "local DB must remain user_disabled=false after gateway disable failure"
        );

        // 2. PUT re-enable with failing gateway -> returns 502 and leaves DB row enabled=false, user_disabled=true
        let (st2, body2) = call_json(
            &app,
            "PUT",
            &format!("/api/hexpool/published/{}", row_disabled.id),
            Some(&tok),
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st2, StatusCode::BAD_GATEWAY, "body2={body2}");
        assert_eq!(upsert_hits.load(Ordering::SeqCst), 1);
        let after2 = state
            .store
            .get_hexpool_published_file(row_disabled.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !after2.enabled,
            "local DB must remain enabled=false after gateway re-enable failure"
        );
        assert!(
            after2.user_disabled,
            "local DB must remain user_disabled=true after gateway re-enable failure"
        );

        // 3. DELETE with failing gateway -> returns 502 and leaves DB row enabled=true, user_disabled=false
        let (st3, body3) = call_json(
            &app,
            "DELETE",
            &format!("/api/hexpool/published/{}", row_enabled.id),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st3, StatusCode::BAD_GATEWAY, "body3={body3}");
        assert_eq!(delete_hits.load(Ordering::SeqCst), 2);
        let after3 = state
            .store
            .get_hexpool_published_file(row_enabled.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            after3.enabled,
            "local DB must remain enabled after gateway delete failure"
        );
        assert!(
            !after3.user_disabled,
            "local DB must remain user_disabled=false after gateway delete failure"
        );
    }

    #[cfg(unix)]
    fn encode_base64_for_test(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave19_d4_p1_7_downloader_submit_invokes_external_uds_source_payload_rpc() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let (torrent_bytes, expected_hash) = hexgate_sources::bencode::build_probe_torrent(
            "Wave19.UDS.External.Source.2025.1080p",
            16 * 1024,
            &[hexgate_sources::bencode::ProbeTorrentFile {
                name: "movie.mkv".into(),
                payload: hexgate_sources::bencode::build_probe_file_payload(
                    "wave19uds",
                    0,
                    16 * 1024,
                ),
            }],
        );
        let payload_b64 = encode_base64_for_test(&torrent_bytes);
        let expected_hash_srv = expected_hash.clone();

        let rpc_calls = Arc::new(parking_lot::Mutex::new(
            Vec::<(String, String, String)>::new(),
        ));
        let rpc_calls_srv = rpc_calls.clone();

        let uds_router = Router::new()
            .route(
                "/v1/health",
                get(|| async {
                    Json(json!({
                        "status": "ok",
                        "plugin_id": "mockextsrc",
                        "api_version": "vfs.v1",
                        "boot_id": "boot-wave19-1",
                        "instances": 1
                    }))
                }),
            )
            .route(
                "/v1/manifest",
                get(|| async {
                    Json(json!({
                        "id": "mockextsrc",
                        "category": "source",
                        "display_name": "Mock External Source",
                        "version": "1.0.0",
                        "api_version": "vfs.v1",
                        "capabilities": ["source_search", "source_payload"]
                    }))
                }),
            )
            .route(
                "/v1/instances/{id}",
                put(|Path(id): Path<String>, Json(_cfg): Json<Value>| async move {
                    Json(json!({ "ok": true, "instance_id": id }))
                }),
            )
            .route(
                "/v1/instances/{id}/source/payload",
                post(
                    move |Path(id): Path<String>,
                          Json(req): Json<crate::pluginhost::PluginSourcePayloadRequest>| {
                        let calls = rpc_calls_srv.clone();
                        let b64 = payload_b64.clone();
                        let hash = expected_hash_srv.clone();
                        async move {
                            calls.lock().push((id, req.external_id, req.download_url));
                            Json(json!({
                                "kind": "torrent",
                                "payload_b64": b64,
                                "info_hash": hash
                            }))
                        }
                    },
                ),
            );

        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let sock_tmp = tempfile::tempdir_in(base).unwrap();
        let sock_path = sock_tmp.path().join("w19_src.sock");
        let _ = std::fs::remove_file(&sock_path);
        let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind mock source UDS");
        let uds_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, uds_router).await;
        });

        state
            .plugin_host
            .attach_socket("mockextsrc", &sock_path)
            .await
            .expect("attach external source UDS");

        {
            let mut next = state.config.read().clone();
            next.plugins.instances.push(PluginInstanceConfig {
                id: "ext-src-1".into(),
                plugin_type: "mockextsrc".into(),
                category: "source".into(),
                name: "External Source 1".into(),
                enabled: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }
        assert!(
            state.sources.contains_key("ext-src-1"),
            "external UDS source instance must be registered in state.sources"
        );

        let added_bytes = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
        let added_urls = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        state.downloaders.insert(
            "qb-uds".into(),
            Arc::new(BytesRecordingDownloader {
                id: "qb-uds".into(),
                added_bytes: added_bytes.clone(),
                added_urls: added_urls.clone(),
            }),
        );

        let ext_url = "https://uds-only-tracker.invalid/dl/999.torrent";
        let (st, res) = call_json(
            &app,
            "POST",
            "/api/downloaders/qb-uds/submit",
            Some(&tok),
            Some(json!({
                "source_id": "ext-src-1",
                "external_id": "ext-item-999",
                "url": ext_url
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "res={res}");
        assert_eq!(
            res["info_hash"].as_str().unwrap().to_ascii_lowercase(),
            expected_hash.to_ascii_lowercase()
        );
        assert_eq!(
            rpc_calls.lock().as_slice(),
            &[(
                "ext-src-1".to_owned(),
                "ext-item-999".to_owned(),
                ext_url.to_owned(),
            )],
            "external UDS source plugin /v1/instances/{{id}}/source/payload RPC must be invoked"
        );
        assert_eq!(added_bytes.lock().len(), 1);
        assert_eq!(added_bytes.lock()[0], torrent_bytes);
        assert!(added_urls.lock().is_empty());

        uds_handle.abort();
    }

    #[tokio::test]
    async fn wave19_d4_p2_4_pt_rss_run_records_per_site_item_count() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let mock_rss = Router::new()
            .route(
                "/rss-a.xml",
                get(|| async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
                    <rss version="2.0">
                      <channel>
                        <title>SiteA</title>
                        <item>
                          <title>Movie.A1.2024.1080p.WEB-DL</title>
                          <guid>https://site-a.local/details.php?id=1</guid>
                          <link>https://site-a.local/details.php?id=1</link>
                          <enclosure url="https://site-a.local/download.php?id=1" length="1000000000" type="application/x-bittorrent"/>
                        </item>
                        <item>
                          <title>Movie.A2.2024.1080p.WEB-DL</title>
                          <guid>https://site-a.local/details.php?id=2</guid>
                          <link>https://site-a.local/details.php?id=2</link>
                          <enclosure url="https://site-a.local/download.php?id=2" length="1000000000" type="application/x-bittorrent"/>
                        </item>
                        <item>
                          <title>Movie.A3.2024.1080p.WEB-DL</title>
                          <guid>https://site-a.local/details.php?id=3</guid>
                          <link>https://site-a.local/details.php?id=3</link>
                          <enclosure url="https://site-a.local/download.php?id=3" length="1000000000" type="application/x-bittorrent"/>
                        </item>
                      </channel>
                    </rss>"#
                }),
            )
            .route(
                "/rss-b.xml",
                get(|| async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
                    <rss version="2.0">
                      <channel>
                        <title>SiteB</title>
                        <item>
                          <title>Movie.B1.2024.2160p.WEB-DL</title>
                          <guid>https://site-b.local/details.php?id=9</guid>
                          <link>https://site-b.local/details.php?id=9</link>
                          <enclosure url="https://site-b.local/download.php?id=9" length="2000000000" type="application/x-bittorrent"/>
                        </item>
                      </channel>
                    </rss>"#
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_rss).await;
        });
        let base = format!("http://{addr}");

        {
            let mut next = state.config.read().clone();
            let mut extra_a = BTreeMap::new();
            extra_a.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("site_a".into()),
            );
            extra_a.insert(
                "rss_url".into(),
                serde_yaml_ng::Value::String(format!("{base}/rss-a.xml")),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-site-a".into(),
                name: "Site A".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: base.clone(),
                extra: extra_a,
                ..Default::default()
            });

            let mut extra_b = BTreeMap::new();
            extra_b.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("site_b".into()),
            );
            extra_b.insert(
                "rss_url".into(),
                serde_yaml_ng::Value::String(format!("{base}/rss-b.xml")),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-site-b".into(),
                name: "Site B".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: base,
                extra: extra_b,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        let (st, run_res) = call_json(
            &app,
            "POST",
            "/api/pt/rss/run",
            Some(&tok),
            Some(json!({ "discover_missing": false })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "run_res={run_res}");
        assert_eq!(run_res["summary"]["fetched_sites"], 2);
        assert_eq!(run_res["summary"]["total_fetched"], 4);

        let sites = run_res["sites"].as_array().expect("sites array");
        let site_a = sites
            .iter()
            .find(|s| s["instance_id"] == "pt-site-a")
            .expect("site A status");
        let site_b = sites
            .iter()
            .find(|s| s["instance_id"] == "pt-site-b")
            .expect("site B status");
        assert_eq!(site_a["last_item_count"], 3, "site_a={site_a}");
        assert_eq!(
            site_b["last_item_count"], 1,
            "site B must record its own per-site item count (1), not cumulative total_fetched (4): {site_b}"
        );

        let (st_get, status_res) =
            call_json(&app, "GET", "/api/pt/rss/status", Some(&tok), None).await;
        assert_eq!(st_get, StatusCode::OK);
        let status_b = status_res["sites"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["instance_id"] == "pt-site-b")
            .unwrap();
        assert_eq!(status_b["last_item_count"], 1);
    }

    #[tokio::test]
    async fn wave21_b2_d4_p2_1_and_p2_2_remote_source_proxy_and_uds_resolver_export() {
        let sys_proxy = "http://127.0.0.1:7890";

        // 1. D4-P2-1: `build_remote_source_instance_json` delegates to unified builder:
        //    empty `proxy_url: ""` stays direct when use_proxy=false, inherits system.proxy when use_proxy=true.
        let mut extra_pub = BTreeMap::new();
        extra_pub.insert("proxy_url".into(), serde_yaml_ng::Value::String("".into()));
        let inst_pub = PluginInstanceConfig {
            id: "ext-src-pub".into(),
            name: "Ext Public".into(),
            plugin_type: "ext_pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://public-tracker.example.com".into(),
            extra: extra_pub,
            ..Default::default()
        };
        let cfg_pub_default =
            build_remote_source_instance_json(&inst_pub, "ext-src-pub", "ext_pt", sys_proxy);
        assert_eq!(cfg_pub_default["extra"]["proxy_url"], "");
        assert!(cfg_pub_default["extra"].get("_proxy_source").is_none());

        let inst_pub_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..inst_pub
        };
        let cfg_pub = build_remote_source_instance_json(
            &inst_pub_proxied,
            "ext-src-pub",
            "ext_pt",
            sys_proxy,
        );
        assert_eq!(cfg_pub["extra"]["proxy_url"], sys_proxy);
        assert_eq!(cfg_pub["extra"]["_proxy_source"], "system");

        let mut extra_priv = BTreeMap::new();
        extra_priv.insert("proxy_url".into(), serde_yaml_ng::Value::String("".into()));
        extra_priv.insert(
            "url".into(),
            serde_yaml_ng::Value::String("http://nas.local:9117".into()),
        );
        let inst_priv = PluginInstanceConfig {
            id: "ext-src-priv".into(),
            name: "Ext Local".into(),
            plugin_type: "ext_pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: String::new(),
            extra: extra_priv,
            ..Default::default()
        };
        let cfg_priv =
            build_remote_source_instance_json(&inst_priv, "ext-src-priv", "ext_pt", sys_proxy);
        assert_eq!(cfg_priv["extra"]["proxy_url"], "");
        assert!(cfg_priv["extra"].get("_proxy_source").is_none());

        // 2. D4-P2-2: Verify `pub(crate)` exports `resolve_external_uds_source_for_payload`
        //    (preserving signature) and `convert_source_payload_to_downloader_payload`.
        let (_dir, state, _app, _tok) = setup_test_app().await;
        let cfg = state.config_snapshot();
        let resolved: Option<RemoteSourceClient> = resolve_external_uds_source_for_payload(
            &state,
            &cfg,
            "nonexistent-uds-source",
            "https://example.com/1.torrent",
            sys_proxy,
        );
        assert!(resolved.is_none());

        let converted = convert_source_payload_to_downloader_payload(
            SourcePayload {
                kind: "magnet".into(),
                magnet: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                info_hash: String::new(),
                ..Default::default()
            },
            "外置源插件",
        )
        .expect("magnet payload should convert");
        match converted {
            DownloaderFetchedPayload::Magnet { info_hash, url } => {
                assert_eq!(info_hash, "0123456789abcdef0123456789abcdef01234567");
                assert!(url.starts_with("magnet:?"));
            }
            DownloaderFetchedPayload::Torrent { .. } => panic!("expected magnet payload"),
        }
    }

    #[tokio::test]
    async fn wave22_b4_pt_keepalive_status_bidirectional_interop() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let ka_hits = Arc::new(AtomicUsize::new(0));
        let ck_hits = Arc::new(AtomicUsize::new(0));
        let ka_hits_srv = ka_hits.clone();
        let ck_hits_srv = ck_hits.clone();

        let mock_pt = Router::new()
            .route(
                "/index.php",
                get(move || {
                    let hits = ka_hits_srv.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>Welcome back, <a href=\"userdetails.php?id=42\">Tester</a> | <a href=\"logout.php\">Logout</a></body></html>"
                    }
                }),
            )
            .route(
                "/attendance.php",
                get(move || {
                    let hits = ck_hits_srv.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>这是您的第 5 次签到，已连续签到 5 天，本次签到获得 20 魔力值</body></html>"
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_pt).await;
        });
        let base_url = format!("http://{addr}");

        // 0. Verify legacy `"items": [...]` payload migrates seamlessly into `"sites"` map.
        let legacy_future = (Utc::now() + chrono::Duration::days(5)).to_rfc3339();
        let legacy_payload = json!({
            "summary": { "total": 1, "ok": 1 },
            "last_run_at": "2026-01-01T00:00:00Z",
            "items": [{
                "instance_id": "pt-legacy",
                "site_id": "hdsky",
                "last_keepalive_at": "2026-01-01T00:00:00Z",
                "last_keepalive_status": "ok",
                "next_keepalive_at": legacy_future,
                "last_checkin_date": "2026-01-01",
                "checkin_streak": 9
            }]
        });
        state
            .store
            .set_internal_state_json("pt_keepalive_status", &legacy_payload.to_string())
            .await
            .unwrap();
        let migrated = load_pt_keepalive_persisted_state(&state).await;
        assert!(migrated.sites.contains_key("pt-legacy"));
        assert_eq!(migrated.sites["pt-legacy"].checkin_streak, 9);
        assert_eq!(migrated.sites["pt-legacy"].next_keepalive_at, legacy_future);

        // Configure primary live PT site with keepalive + auto_checkin enabled
        // (use `ourbits`, which supports standard NexusPHP `/index.php` keepalive and `/attendance.php` checkin).
        {
            let mut next = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("ourbits".into()),
            );
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            extra.insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));
            extra.insert(
                "keepalive_interval_days".into(),
                serde_yaml_ng::Value::Number(3.into()),
            );
            extra.insert("auto_checkin".into(), serde_yaml_ng::Value::Bool(true));
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-interop".into(),
                name: "InteropPT".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: base_url.clone(),
                token: "c_secure_uid=42; c_secure_pass=xyz".into(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // 1. Scheduler due sweep runs keepalive + checkin and persists unified `sites` schema.
        let (ka1, ck1) = crate::scheduler::run_pt_keepalive_sweep_due(&state).await;
        assert_eq!(ka1, 1);
        assert_eq!(ck1, 1);
        assert_eq!(ka_hits.load(Ordering::SeqCst), 1);
        assert_eq!(ck_hits.load(Ordering::SeqCst), 1);

        // Add a second uninitialized PT instance so GET /api/pt/keepalive/status triggers `dirty=true`
        // and re-saves `pt_keepalive_status` — previously this overwrote scheduler's `"items"`!
        {
            let mut next = state.config.read().clone();
            let mut extra2 = BTreeMap::new();
            extra2.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("mteam".into()),
            );
            extra2.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("mteam_api".into()),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-mteam-panel".into(),
                name: "M-Team Panel".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: "https://api.m-team.cc".into(),
                token: "key".into(),
                extra: extra2,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // 2. GET /api/pt/keepalive/status reads full scheduler state AND saves without wiping it.
        let (st, panel) =
            call_json(&app, "GET", "/api/pt/keepalive/status", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "panel={panel}");
        let interop_item = panel["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["instance_id"] == "pt-interop")
            .expect("pt-interop item in panel status");
        assert_eq!(interop_item["last_keepalive_status"], "ok");
        assert!(
            !interop_item["last_keepalive_at"]
                .as_str()
                .unwrap_or("")
                .is_empty()
        );
        assert!(
            !interop_item["next_keepalive_at"]
                .as_str()
                .unwrap_or("")
                .is_empty()
        );
        assert!(
            !interop_item["last_checkin_date"]
                .as_str()
                .unwrap_or("")
                .is_empty()
        );
        assert_eq!(interop_item["total_keepalives"], 1);
        assert_eq!(interop_item["total_checkins"], 1);

        // 3. Next scheduler due sweep MUST respect `next_keepalive_at` and `last_checkin_date`!
        let (ka2, ck2) = crate::scheduler::run_pt_keepalive_sweep_due(&state).await;
        assert_eq!(
            ka2, 0,
            "must not re-trigger keepalive before next_keepalive_at"
        );
        assert_eq!(
            ck2, 0,
            "must not re-trigger checkin on same last_checkin_date"
        );
        assert_eq!(ka_hits.load(Ordering::SeqCst), 1);
        assert_eq!(ck_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wave22_b4_pt_rss_autofill_state_bidirectional_interop() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let feed_stage = Arc::new(AtomicUsize::new(1));
        let feed_stage_srv = feed_stage.clone();
        let mock_rss = Router::new().route(
            "/feed.xml",
            get(move || {
                let stage = feed_stage_srv.load(Ordering::SeqCst);
                async move {
                    let extra_item = if stage >= 2 {
                        r#"<item>
                          <title>Interstellar.2014.2160p.UHD.BluRay</title>
                          <guid>https://interop-pt.local/details.php?id=303</guid>
                          <link>https://interop-pt.local/details.php?id=303</link>
                          <enclosure url="https://interop-pt.local/download.php?id=303&amp;passkey=secret999" length="30000000000" type="application/x-bittorrent"/>
                        </item>"#
                    } else {
                        ""
                    };
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
                        <rss version="2.0">
                          <channel>
                            <title>InteropPT</title>
                            <item>
                              <title>Arrival.2016.2160p.WEB-DL</title>
                              <guid>https://interop-pt.local/details.php?id=101</guid>
                              <link>https://interop-pt.local/details.php?id=101</link>
                              <enclosure url="https://interop-pt.local/download.php?id=101&amp;passkey=secret999" length="12000000000" type="application/x-bittorrent"/>
                            </item>
                            <item>
                              <title>Blade.Runner.2049.2160p.WEB-DL</title>
                              <guid>https://interop-pt.local/details.php?id=202</guid>
                              <link>https://interop-pt.local/details.php?id=202</link>
                              <enclosure url="https://interop-pt.local/download.php?id=202&amp;passkey=secret999" length="18000000000" type="application/x-bittorrent"/>
                            </item>
                            {extra_item}
                          </channel>
                        </rss>"#
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_rss).await;
        });
        let base_url = format!("http://{addr}");

        {
            let mut next = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("interop_pt".into()),
            );
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            extra.insert(
                "rss_url".into(),
                serde_yaml_ng::Value::String(format!("{base_url}/feed.xml?passkey=secret999")),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-rss-interop".into(),
                name: "InteropPT".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: base_url.clone(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // 1. Scheduler pass writes unified `PtRssPersistedState` (`sites`, `items`, `seen_keys`, `last_run_at`).
        let sched_1 = crate::scheduler::run_pt_rss_autofill_pass(&state)
            .await
            .unwrap();
        assert_eq!(sched_1["fetched_items"], 2);
        assert_eq!(sched_1["new_items"], 2);

        // 2. GET /api/pt/rss/status reads scheduler state with ZERO `.unwrap_or_default()` loss!
        let (st, status_1) = call_json(&app, "GET", "/api/pt/rss/status", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "status_1={status_1}");
        assert_eq!(status_1["items"].as_array().unwrap().len(), 2);
        assert_eq!(status_1["summary"]["seen_keys_count"], 2);
        assert!(
            !status_1["summary"]["last_run_at"]
                .as_str()
                .unwrap_or("")
                .is_empty()
        );
        let site_st = &status_1["sites"][0];
        assert_eq!(site_st["instance_id"], "pt-rss-interop");
        assert_eq!(site_st["last_item_count"], 2);
        assert_eq!(site_st["last_new_count"], 2);
        assert_eq!(site_st["last_status"], "ok");
        assert!(
            !status_1["items"][0]["torrent_url"]
                .as_str()
                .unwrap_or("")
                .contains("secret999"),
            "cached RSS item URLs must redact passkey"
        );

        // 3. POST /api/pt/rss/run sees scheduler's `seen_keys` and skips duplicates!
        let (st, run_1) = call_json(
            &app,
            "POST",
            "/api/pt/rss/run",
            Some(&tok),
            Some(json!({ "discover_missing": false })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "run_1={run_1}");
        assert_eq!(run_1["summary"]["new_items"], 0);
        assert_eq!(run_1["summary"]["duplicates_skipped"], 2);
        assert_eq!(run_1["items"].as_array().unwrap().len(), 2);

        // 4. New item arrives: POST /api/pt/rss/run ingests item #3, then scheduler pass MUST deduplicate it
        //    and preserve all 3 cached items in `pt_rss_autofill_state`.
        feed_stage.store(2, Ordering::SeqCst);
        let (st, run_2) = call_json(
            &app,
            "POST",
            "/api/pt/rss/run",
            Some(&tok),
            Some(json!({ "discover_missing": false })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "run_2={run_2}");
        assert_eq!(run_2["summary"]["new_items"], 1);
        assert_eq!(run_2["items"].as_array().unwrap().len(), 3);

        let sched_2 = crate::scheduler::run_pt_rss_autofill_pass(&state)
            .await
            .unwrap();
        assert_eq!(sched_2["fetched_items"], 3);
        assert_eq!(
            sched_2["new_items"], 0,
            "scheduler must read API-written seen_keys and not re-dispatch item #3"
        );

        let (st, status_2) = call_json(&app, "GET", "/api/pt/rss/status", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(status_2["items"].as_array().unwrap().len(), 3);
        assert_eq!(status_2["summary"]["seen_keys_count"], 3);
    }

    #[tokio::test]
    async fn wave23_b4_pt_keepalive_extra_cookie_status_and_run() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let ka_hits = Arc::new(AtomicUsize::new(0));
        let ka_hits_srv = ka_hits.clone();
        let mock_pt = Router::new().route(
            "/index.php",
            get(move |headers: HeaderMap| {
                let hits = ka_hits_srv.clone();
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if cookie.contains("c_secure_uid=88") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>Welcome back, <a href=\"userdetails.php?id=88\">ExtraCookieUser</a> | <a href=\"logout.php\">Logout</a></body></html>"
                    } else {
                        "<html><body><form action=\"takelogin.php\">Login</form></body></html>"
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_pt).await;
        });
        let base_url = format!("http://{addr}");

        // Configure PT instance with empty `inst.token` and cookie stored only in `extra.cookie`.
        {
            let mut next = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("ourbits".into()),
            );
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            extra.insert(
                "cookie".into(),
                serde_yaml_ng::Value::String("c_secure_uid=88; c_secure_pass=secret".into()),
            );
            extra.insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-extra-cookie".into(),
                name: "ExtraCookiePT".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url,
                token: String::new(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // 1. GET /api/pt/keepalive/status must detect `extra.cookie` (`has_cookie: true`).
        let (st, status_resp) =
            call_json(&app, "GET", "/api/pt/keepalive/status", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "status_resp={status_resp}");
        let item = status_resp["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["instance_id"] == "pt-extra-cookie")
            .expect("pt-extra-cookie present in keepalive status");
        assert_eq!(item["has_cookie"], true);
        assert_eq!(item["has_credential"], true);
        assert_ne!(item["health"], "no_cookie");

        // 2. POST /api/pt/keepalive/run must execute keepalive using `extra.cookie` and persist state.
        let (st, run_resp) = call_json(
            &app,
            "POST",
            "/api/pt/keepalive/run",
            Some(&tok),
            Some(json!({ "instance_id": "pt-extra-cookie" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "run_resp={run_resp}");
        assert_eq!(run_resp["executed"], 1);
        assert_eq!(ka_hits.load(Ordering::SeqCst), 1);

        let persisted = load_pt_keepalive_persisted_state(&state).await;
        let rec = persisted
            .sites
            .get("pt-extra-cookie")
            .expect("persisted keepalive record for pt-extra-cookie");
        assert_eq!(rec.last_keepalive_status, "ok");
        assert!(!rec.next_keepalive_at.is_empty());
        assert_eq!(rec.total_keepalives, 1);
    }

    #[tokio::test]
    async fn wave23_b4_load_pt_rss_config_parse_and_clamp() {
        let (_dir, state, _app, _tok) = setup_test_app().await;

        // 1. No DB entry: falls back to subscription feed_poll_interval_minutes (clamped to [5, 1440]).
        {
            let mut next = state.config.read().clone();
            next.subscription.feed_poll_interval_minutes = 45;
            state.persist_config(None, next).unwrap();
        }
        let cfg_default = load_pt_rss_config(&state).await;
        assert!(cfg_default.enabled);
        assert!(cfg_default.auto_discover);
        assert!(cfg_default.redact_passkey);
        assert_eq!(cfg_default.poll_interval_minutes, 45);
        assert_eq!(cfg_default.max_items_per_site, 50);
        assert_eq!(cfg_default.max_cached_items, 300);

        // 2. Lower-bound clamping + custom flags preserved.
        state
            .store
            .set_internal_state_json(
                PT_RSS_CONFIG_KEY,
                &json!({
                    "enabled": false,
                    "auto_discover": false,
                    "poll_interval_minutes": 1,
                    "max_items_per_site": 0,
                    "max_cached_items": 2,
                    "redact_passkey": false
                })
                .to_string(),
            )
            .await
            .unwrap();
        let cfg_low = load_pt_rss_config(&state).await;
        assert!(!cfg_low.enabled);
        assert!(!cfg_low.auto_discover);
        assert!(!cfg_low.redact_passkey);
        assert_eq!(cfg_low.poll_interval_minutes, 5);
        assert_eq!(cfg_low.max_items_per_site, 1);
        assert_eq!(cfg_low.max_cached_items, 10);

        // 3. Upper-bound clamping.
        state
            .store
            .set_internal_state_json(
                PT_RSS_CONFIG_KEY,
                &json!({
                    "poll_interval_minutes": 99999,
                    "max_items_per_site": 9999,
                    "max_cached_items": 99999
                })
                .to_string(),
            )
            .await
            .unwrap();
        let cfg_high = load_pt_rss_config(&state).await;
        assert!(cfg_high.enabled);
        assert_eq!(cfg_high.poll_interval_minutes, 1440);
        assert_eq!(cfg_high.max_items_per_site, 200);
        assert_eq!(cfg_high.max_cached_items, 1000);

        // 4. Corrupt JSON gracefully falls back to clamped defaults.
        state
            .store
            .set_internal_state_json(PT_RSS_CONFIG_KEY, "{not valid json")
            .await
            .unwrap();
        let cfg_corrupt = load_pt_rss_config(&state).await;
        assert!(cfg_corrupt.enabled);
        assert_eq!(cfg_corrupt.poll_interval_minutes, 15);
        assert_eq!(cfg_corrupt.max_items_per_site, 50);
        assert_eq!(cfg_corrupt.max_cached_items, 300);
    }

    #[tokio::test]
    async fn wave24_b5_pt_keepalive_run_single_apikey_only_returns_no_cookie_without_http() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let http_hits = Arc::new(AtomicUsize::new(0));
        let hits_ka = http_hits.clone();
        let hits_ck = http_hits.clone();
        let mock_pt = Router::new()
            .route(
                "/index.php",
                get(move || {
                    let hits = hits_ka.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>must never be hit</body></html>"
                    }
                }),
            )
            .route(
                "/attendance.php",
                get(move || {
                    let hits = hits_ck.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>must never be hit</body></html>"
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_pt).await;
        });

        {
            let mut next = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("ourbits".into()),
            );
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            extra.insert(
                "api_key".into(),
                serde_yaml_ng::Value::String("api-key-only-secret".into()),
            );
            extra.insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));
            extra.insert("auto_checkin".into(), serde_yaml_ng::Value::Bool(true));
            next.plugins.instances.push(PluginInstanceConfig {
                id: "pt-single-apikey-only".into(),
                name: "SingleApiKeyOnlyPT".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: format!("http://{addr}"),
                token: String::new(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // 1. Single-site keepalive (`mode: "auto"`) must return & persist `no_cookie` with zero HTTP hits.
        let (st_ka, resp_ka) = call_json(
            &app,
            "POST",
            "/api/pt/keepalive/pt-single-apikey-only/run",
            Some(&tok),
            Some(json!({ "mode": "auto" })),
        )
        .await;
        assert_eq!(st_ka, StatusCode::OK, "resp_ka={resp_ka}");
        assert_eq!(resp_ka["ok"], false, "resp_ka={resp_ka}");
        assert_eq!(resp_ka["data"]["keepalive_status"], "no_cookie");
        assert_eq!(resp_ka["data"]["checkin_ran"], false);
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);

        let persisted_ka = load_pt_keepalive_persisted_state(&state).await;
        let rec_ka = persisted_ka
            .sites
            .get("pt-single-apikey-only")
            .expect("persisted record after keepalive");
        assert_eq!(rec_ka.last_keepalive_status, "no_cookie");
        assert_eq!(rec_ka.status, "no_cookie");

        // 2. Single-site explicit checkin (`mode: "checkin"`) must also return & persist `no_cookie` with zero HTTP hits.
        let (st_ck, resp_ck) = call_json(
            &app,
            "POST",
            "/api/pt/keepalive/pt-single-apikey-only/run",
            Some(&tok),
            Some(json!({ "mode": "checkin" })),
        )
        .await;
        assert_eq!(st_ck, StatusCode::OK, "resp_ck={resp_ck}");
        assert_eq!(resp_ck["ok"], false, "resp_ck={resp_ck}");
        assert_eq!(resp_ck["data"]["checkin_status"], "no_cookie");
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);

        let persisted_ck = load_pt_keepalive_persisted_state(&state).await;
        let rec_ck = persisted_ck
            .sites
            .get("pt-single-apikey-only")
            .expect("persisted record after checkin");
        assert_eq!(rec_ck.last_checkin_status, "no_cookie");
    }

    #[tokio::test]
    async fn wave24_b5_pt_keepalive_status_dirty_merge_preserves_concurrent_updates() {
        let (_dir, state, app, tok) = setup_test_app().await;

        let mk_pt_inst = |id: &str| {
            let mut extra = BTreeMap::new();
            extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("ourbits".into()),
            );
            extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            PluginInstanceConfig {
                id: id.into(),
                name: format!("Site {id}"),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: "https://pt.example.invalid".into(),
                token: "c_secure_uid=1; c_secure_pass=abc".into(),
                extra,
                ..Default::default()
            }
        };

        // Configure two PT instances, but persist only `pt-site-a` initially so `pt-site-b` triggers `dirty == true`.
        {
            let mut next = state.config.read().clone();
            next.plugins.instances.push(mk_pt_inst("pt-site-a"));
            next.plugins.instances.push(mk_pt_inst("pt-site-b"));
            state.persist_config(None, next).unwrap();
        }
        {
            let mut initial = load_pt_keepalive_persisted_state(&state).await;
            let rec = ensure_persisted_site_entry(
                &mut initial,
                "pt-site-a",
                "ourbits",
                "2026-12-25T10:00:00Z",
            );
            rec.last_keepalive_status = "ok".into();
            rec.status = "ok".into();
            rec.total_keepalives = 1;
            initial.last_run_at = "2026-12-25T10:00:00Z".into();
            save_pt_keepalive_persisted_state(&state, &mut initial).await;
        }

        // 1. Hold `pt_keepalive_lock` while issuing `GET /api/pt/keepalive/status` so the handler
        //    reads the stale snapshot (`total_keepalives == 1`, missing `pt-site-b`) unlocked and
        //    blocks on the lock before merging.
        let lock_guard = state.pt_keepalive_lock.lock().await;
        let app_clone = app.clone();
        let tok_clone = tok.clone();
        let status_task = tokio::spawn(async move {
            call_json(
                &app_clone,
                "GET",
                "/api/pt/keepalive/status",
                Some(&tok_clone),
                None,
            )
            .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // Simulate a concurrent keepalive + checkin write completing while holding the lock.
        {
            let mut concurrent = load_pt_keepalive_persisted_state(&state).await;
            let rec = ensure_persisted_site_entry(
                &mut concurrent,
                "pt-site-a",
                "ourbits",
                "2026-12-26T22:00:00Z",
            );
            rec.last_keepalive_status = "ok".into();
            rec.last_keepalive_at = "2026-12-26T22:00:00Z".into();
            rec.total_keepalives = 2;
            rec.last_checkin_status = "ok".into();
            rec.last_checkin_date = "2026-12-26".into();
            rec.total_checkins = 1;
            concurrent.keepalive_runs = 5;
            concurrent.last_run_at = "2026-12-26T22:00:00Z".into();
            save_pt_keepalive_persisted_state(&state, &mut concurrent).await;
        }
        drop(lock_guard);

        let (st, status_resp) = status_task.await.unwrap();
        assert_eq!(st, StatusCode::OK, "status_resp={status_resp}");

        let persisted_after = load_pt_keepalive_persisted_state(&state).await;
        assert_eq!(persisted_after.keepalive_runs, 5);
        assert_eq!(persisted_after.last_run_at, "2026-12-26T22:00:00Z");

        let rec_a = persisted_after
            .sites
            .get("pt-site-a")
            .expect("pt-site-a must remain persisted");
        assert_eq!(
            rec_a.total_keepalives, 2,
            "concurrent keepalive result must not be clobbered by stale dirty status merge"
        );
        assert_eq!(rec_a.total_checkins, 1);
        assert_eq!(rec_a.last_checkin_status, "ok");
        assert!(
            persisted_after.sites.contains_key("pt-site-b"),
            "missing site pt-site-b must be merged and persisted"
        );

        let item_a = status_resp["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["instance_id"] == "pt-site-a")
            .expect("pt-site-a in response");
        assert_eq!(item_a["total_keepalives"], 2);
        assert_eq!(item_a["total_checkins"], 1);

        // 2. Deterministic direct check: merging a stale candidate map with an old `pt-site-a`
        //    and a brand-new `pt-site-c` must preserve `pt-site-a` and only add `pt-site-c`.
        let mut stale_candidates = BTreeMap::new();
        stale_candidates.insert(
            "pt-site-a".to_owned(),
            PtKeepaliveSitePersisted {
                instance_id: "pt-site-a".into(),
                site_id: "ourbits".into(),
                total_keepalives: 0,
                total_checkins: 0,
                last_keepalive_status: "stale".into(),
                ..Default::default()
            },
        );
        stale_candidates.insert(
            "pt-site-c".to_owned(),
            PtKeepaliveSitePersisted {
                instance_id: "pt-site-c".into(),
                site_id: "ourbits".into(),
                status: "new".into(),
                ..Default::default()
            },
        );
        let (merged_state, _, _) =
            merge_and_save_pt_keepalive_missing_sites_locked(&state, &stale_candidates).await;
        assert_eq!(merged_state.sites["pt-site-a"].total_keepalives, 2);
        assert_eq!(merged_state.sites["pt-site-a"].last_keepalive_status, "ok");
        assert!(merged_state.sites.contains_key("pt-site-c"));
    }

    #[tokio::test]
    async fn wave25_d2_pt_rss_and_generic_torrent_fetch_bypass_proxy_for_local_urls() {
        let mut inst = PluginInstanceConfig {
            id: "pt-local-rss".into(),
            name: "LocalPT".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://public.pt.example".into(),
            ..Default::default()
        };

        // 1. Local/private RSS URL must bypass global proxy with explicit "direct"
        assert_eq!(
            effective_proxy_for_pt_rss(
                &inst,
                "http://127.0.0.1:9117/api/v2.0/indexers/all/results/torznab",
                "http://198.51.100.10:7890"
            )
            .as_deref(),
            Some("direct")
        );
        assert_eq!(
            effective_proxy_for_pt_rss(
                &inst,
                "http://192.168.1.50:8080/rss.xml",
                "http://198.51.100.10:7890"
            )
            .as_deref(),
            Some("direct")
        );
        // Public RSS URL defaults to direct (None) when use_proxy=false, inherits global proxy when use_proxy=true
        assert_eq!(
            effective_proxy_for_pt_rss(
                &inst,
                "https://tracker.example.com/rss.php",
                "http://198.51.100.10:7890"
            ),
            None
        );
        let inst_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..inst.clone()
        };
        assert_eq!(
            effective_proxy_for_pt_rss(
                &inst_proxied,
                "https://tracker.example.com/rss.php",
                "http://198.51.100.10:7890"
            )
            .as_deref(),
            Some("http://198.51.100.10:7890")
        );
        // Instance-level proxy_url overrides local bypass when explicitly configured
        inst.extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://10.0.0.2:7890".into()),
        );
        assert_eq!(
            effective_proxy_for_pt_rss(
                &inst,
                "http://127.0.0.1:9117/rss",
                "http://198.51.100.10:7890"
            )
            .as_deref(),
            Some("http://10.0.0.2:7890")
        );

        // 2. Generic torrent fetch: private/local URLs force "direct"; public defaults to direct (None)
        assert_eq!(
            effective_proxy_for_generic_torrent_fetch(
                "http://127.0.0.1:8080/download.torrent",
                "http://198.51.100.10:7890"
            ),
            Some("direct")
        );
        assert_eq!(
            effective_proxy_for_generic_torrent_fetch(
                "https://tracker.example.com/download.torrent",
                "direct"
            ),
            None
        );
        assert_eq!(
            effective_proxy_for_generic_torrent_fetch(
                "https://tracker.example.com/download.torrent",
                "http://198.51.100.10:7890"
            ),
            None
        );

        // 3. End-to-end check: fetching from localhost succeeds even with unreachable global proxy configured
        let app = Router::new().route(
            "/local.torrent",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(
                        header::LOCATION,
                        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                    )],
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (_dir, state, _, _) = setup_test_app().await;
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "http://127.0.0.1:1".into();
        }
        let fetched = fetch_downloader_torrent_payload(
            &state,
            "",
            "",
            &format!("http://{addr}/local.torrent"),
        )
        .await
        .expect("local torrent URL must bypass unreachable global system.proxy");
        match fetched {
            DownloaderFetchedPayload::Magnet { info_hash, .. } => {
                assert_eq!(info_hash, "0123456789abcdef0123456789abcdef01234567");
            }
            _ => panic!("expected Magnet redirect"),
        }
    }

    #[test]
    fn wave26_d4_custom_adapter_preview_isolates_explicit_credentials_and_local_cookiecloud_bypasses_proxy()
     {
        // 1a. Explicit `extra["api_key"]` + Cookie in `inst.token` preserves explicit `api_key`
        //     separately from `cookie` instead of overwriting `api_key` with `inst.token`.
        let mut inst_mixed = PluginInstanceConfig {
            id: "pt-custom-mixed".into(),
            name: "CustomMixed".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://custom.pt.example".into(),
            token: "uid=100; pass=cookie_secret".into(),
            ..Default::default()
        };
        inst_mixed.extra.insert(
            "api_key".into(),
            serde_yaml_ng::Value::String("explicit-api-key-123".into()),
        );
        let mut req_mixed = AdapterPreviewReq::default();
        apply_instance_fallback_credentials_for_adapter_preview(&inst_mixed, &mut req_mixed);
        assert_eq!(req_mixed.base_url, "https://custom.pt.example");
        assert_eq!(req_mixed.credentials.api_key, "explicit-api-key-123");
        assert_eq!(req_mixed.credentials.cookie, "uid=100; pass=cookie_secret");

        // 1b. `auth_type: "api_key"` with `inst.token` NEVER copies `inst.token` into `cookie`.
        let mut inst_apikey = PluginInstanceConfig {
            id: "pt-custom-apikey".into(),
            name: "CustomApiKey".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            token: "secret-api-token-only".into(),
            ..Default::default()
        };
        inst_apikey.extra.insert(
            "auth_type".into(),
            serde_yaml_ng::Value::String("api_key".into()),
        );
        let mut req_apikey = AdapterPreviewReq::default();
        apply_instance_fallback_credentials_for_adapter_preview(&inst_apikey, &mut req_apikey);
        assert_eq!(req_apikey.credentials.api_key, "secret-api-token-only");
        assert!(
            req_apikey.credentials.cookie.is_empty(),
            "api_key auth_type must never copy inst.token into cookie"
        );

        // 1c. `driver: "mteam_api"` with `inst.token` NEVER copies `inst.token` into `cookie`.
        let mut inst_mteam = PluginInstanceConfig {
            id: "pt-mteam-driver".into(),
            plugin_type: "pt".into(),
            token: "mteam-api-key-xyz".into(),
            ..Default::default()
        };
        inst_mteam.extra.insert(
            "driver".into(),
            serde_yaml_ng::Value::String("mteam_api".into()),
        );
        let mut req_mteam = AdapterPreviewReq::default();
        apply_instance_fallback_credentials_for_adapter_preview(&inst_mteam, &mut req_mteam);
        assert_eq!(req_mteam.credentials.api_key, "mteam-api-key-xyz");
        assert!(req_mteam.credentials.cookie.is_empty());

        // 1d. `auth_type: "cookie"` with `inst.token` NEVER copies `inst.token` into `api_key`.
        let mut inst_cookie_only = PluginInstanceConfig {
            id: "pt-cookie-only".into(),
            plugin_type: "pt".into(),
            token: "uid=200; pass=only_cookie".into(),
            ..Default::default()
        };
        inst_cookie_only.extra.insert(
            "auth_type".into(),
            serde_yaml_ng::Value::String("cookie".into()),
        );
        let mut req_cookie_only = AdapterPreviewReq::default();
        apply_instance_fallback_credentials_for_adapter_preview(
            &inst_cookie_only,
            &mut req_cookie_only,
        );
        assert_eq!(
            req_cookie_only.credentials.cookie,
            "uid=200; pass=only_cookie"
        );
        assert!(
            req_cookie_only.credentials.api_key.is_empty(),
            "cookie auth_type must never copy inst.token into api_key"
        );

        // 1e. Explicit `extra["cookie"]` without `auth_type` must not copy `inst.token` into `api_key`.
        let mut inst_explicit_cookie = PluginInstanceConfig {
            id: "pt-explicit-cookie".into(),
            plugin_type: "pt".into(),
            token: "legacy-token".into(),
            ..Default::default()
        };
        inst_explicit_cookie.extra.insert(
            "cookie".into(),
            serde_yaml_ng::Value::String("uid=300; pass=explicit".into()),
        );
        let mut req_explicit_cookie = AdapterPreviewReq::default();
        apply_instance_fallback_credentials_for_adapter_preview(
            &inst_explicit_cookie,
            &mut req_explicit_cookie,
        );
        assert_eq!(
            req_explicit_cookie.credentials.cookie,
            "uid=300; pass=explicit"
        );
        assert!(req_explicit_cookie.credentials.api_key.is_empty());

        // 2. CookieCloud proxy resolution: private/local defaults to `Some("direct")`, public defaults to None (direct),
        //    and opting in with `use_proxy=true` routes through `system.proxy`.
        assert_eq!(
            effective_proxy_for_cookiecloud(
                "http://127.0.0.1:8088",
                false,
                "http://198.51.100.10:7890"
            ),
            Some("direct")
        );
        assert_eq!(
            effective_proxy_for_cookiecloud(
                "http://192.168.1.50:8088",
                false,
                "http://198.51.100.10:7890"
            ),
            Some("direct")
        );
        assert_eq!(
            effective_proxy_for_cookiecloud(
                "http://localhost:8088",
                false,
                "http://198.51.100.10:7890"
            ),
            Some("direct")
        );
        assert_eq!(
            effective_proxy_for_cookiecloud(
                "https://cookiecloud.example.com",
                false,
                "http://198.51.100.10:7890"
            ),
            None
        );
        assert_eq!(
            effective_proxy_for_cookiecloud(
                "https://cookiecloud.example.com",
                true,
                "http://198.51.100.10:7890"
            ),
            Some("http://198.51.100.10:7890")
        );
        assert_eq!(
            effective_proxy_for_cookiecloud("https://cookiecloud.example.com", true, "   "),
            None
        );
    }

    #[tokio::test]
    async fn wave27_d4_keepalive_policy_and_pt_source_proxy_for_api_key_and_local_sites() {
        let presets = ptcatalog::builtin_presets();

        // 1. Non-preset API-Key (`auth_type` in apikey/api_key/token) & Torznab sites must all
        //    resolve to `manual_only` and NEVER treat `inst.token` as a browser Cookie.
        for auth_val in ["apikey", "api_key", "token"] {
            let mut extra = BTreeMap::new();
            extra.insert(
                "auth_type".into(),
                serde_yaml_ng::Value::String(auth_val.into()),
            );
            extra.insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));
            extra.insert("auto_checkin".into(), serde_yaml_ng::Value::Bool(true));
            let inst = PluginInstanceConfig {
                id: format!("pt-nonpreset-{auth_val}"),
                name: format!("Custom API {auth_val}"),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: "https://custom-api.example.invalid".into(),
                token: "secret-api-token-never-cookie".into(),
                extra,
                ..Default::default()
            };
            let policy = resolve_pt_keepalive_policy(&inst, &presets);
            assert!(policy.is_api_key_site, "auth_type={auth_val}");
            assert_eq!(
                policy.keepalive_mode,
                ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY,
                "auth_type={auth_val}"
            );
            assert!(!policy.keepalive_enabled);
            assert!(!policy.checkin_supported);
            assert!(!policy.auto_checkin);
            assert!(
                !pt_instance_has_cookie(&inst, &policy),
                "inst.token must not be treated as cookie for auth_type={auth_val}"
            );
        }

        let torznab_inst_policy = PluginInstanceConfig {
            id: "pt-torznab-check".into(),
            name: "Local Jackett".into(),
            plugin_type: "torznab".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://127.0.0.1:9117/api/v2.0/indexers/all/results/torznab".into(),
            token: "jackett-api-key".into(),
            ..Default::default()
        };
        let tz_policy = resolve_pt_keepalive_policy(&torznab_inst_policy, &presets);
        assert!(tz_policy.is_api_key_site);
        assert_eq!(
            tz_policy.keepalive_mode,
            ptcatalog::KEEPALIVE_MODE_MANUAL_ONLY
        );
        assert!(!tz_policy.keepalive_enabled);
        assert!(!tz_policy.checkin_supported);
        assert!(!pt_instance_has_cookie(&torznab_inst_policy, &tz_policy));

        // 2. Proxy resolution: explicit instance proxy > use_proxy=true (global proxy) > private/local ("direct") > default direct ("").
        assert_eq!(
            effective_proxy_for_pt_source(&torznab_inst_policy, "http://198.51.100.10:7890"),
            "direct"
        );
        let mut public_inst = PluginInstanceConfig {
            id: "pt-public".into(),
            plugin_type: "pt".into(),
            base_url: "https://tracker.example.com".into(),
            ..Default::default()
        };
        assert_eq!(
            effective_proxy_for_pt_source(&public_inst, "http://198.51.100.10:7890"),
            ""
        );
        public_inst.use_proxy = true;
        assert_eq!(
            effective_proxy_for_pt_source(&public_inst, "http://198.51.100.10:7890"),
            "http://198.51.100.10:7890"
        );
        public_inst.use_proxy = false;
        public_inst.base_url = "http://192.168.1.50:8080".into();
        assert_eq!(
            effective_proxy_for_pt_source(&public_inst, "http://198.51.100.10:7890"),
            "direct"
        );
        public_inst.extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://10.0.0.2:7890".into()),
        );
        assert_eq!(
            effective_proxy_for_pt_source(&public_inst, "http://198.51.100.10:7890"),
            "http://10.0.0.2:7890"
        );

        // 3. End-to-end HTTP checks: keepalive routes skip API-key & Torznab sites without HTTP;
        //    `build_pt_source_from_instance` & `build_pt_source_for_downloader_submit` bypass
        //    unreachable global proxy for local URLs and NEVER send `inst.token` as `Cookie`.
        let (_dir, state, app, tok) = setup_test_app().await;
        let ka_hits = Arc::new(AtomicUsize::new(0));
        let cookie_leaks = Arc::new(AtomicUsize::new(0));
        let ka_hits_idx = ka_hits.clone();
        let ka_hits_att = ka_hits.clone();
        let leaks_dl = cookie_leaks.clone();
        let mock_pt = Router::new()
            .route(
                "/index.php",
                get(move || {
                    let hits = ka_hits_idx.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html>must never be called for api-key sites</html>"
                    }
                }),
            )
            .route(
                "/attendance.php",
                get(move || {
                    let hits = ka_hits_att.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html>must never be called for api-key sites</html>"
                    }
                }),
            )
            .route(
                "/dl.torrent",
                get(move |headers: HeaderMap| {
                    let leaks = leaks_dl.clone();
                    async move {
                        if headers.get(header::COOKIE).is_some() {
                            leaks.fetch_add(1, Ordering::SeqCst);
                        }
                        (
                            StatusCode::FOUND,
                            [(
                                header::LOCATION,
                                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                            )],
                        )
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_pt).await;
        });

        let mut apikey_extra = BTreeMap::new();
        apikey_extra.insert(
            "auth_type".into(),
            serde_yaml_ng::Value::String("api_key".into()),
        );
        apikey_extra.insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));
        apikey_extra.insert("auto_checkin".into(), serde_yaml_ng::Value::Bool(true));
        let apikey_inst = PluginInstanceConfig {
            id: "pt-nonpreset-apikey".into(),
            name: "NonPresetApiKey".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: format!("http://{addr}"),
            token: "secret-token-must-not-be-cookie".into(),
            extra: apikey_extra,
            ..Default::default()
        };
        let torznab_inst = PluginInstanceConfig {
            id: "pt-torznab-api".into(),
            name: "LocalTorznab".into(),
            plugin_type: "torznab".into(),
            category: "source".into(),
            enabled: true,
            base_url: format!("http://{addr}"),
            token: "torznab-secret-key".into(),
            ..Default::default()
        };
        {
            let mut next = state.config.read().clone();
            next.system.proxy = "http://127.0.0.1:1".into();
            next.plugins.instances.push(apikey_inst.clone());
            next.plugins.instances.push(torznab_inst.clone());
            state.persist_config(None, next).unwrap();
        }

        // Batch keepalive run skips both instances (0 executed, 0 HTTP hits).
        let (st_run, resp_run) = call_json(
            &app,
            "POST",
            "/api/pt/keepalive/run",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_run, StatusCode::OK, "resp_run={resp_run}");
        assert_eq!(resp_run["executed"], 0);
        assert_eq!(ka_hits.load(Ordering::SeqCst), 0);

        // Single keepalive run returns `manual_only` for both `keepalive` & `auto` modes.
        for mode in ["keepalive", "auto"] {
            let (st_s, resp_s) = call_json(
                &app,
                "POST",
                "/api/pt/keepalive/pt-nonpreset-apikey/run",
                Some(&tok),
                Some(json!({ "mode": mode })),
            )
            .await;
            assert_eq!(st_s, StatusCode::OK, "mode={mode} resp={resp_s}");
            assert_eq!(resp_s["data"]["keepalive_status"], "manual_only");
        }
        let (st_tz, resp_tz) = call_json(
            &app,
            "POST",
            "/api/pt/keepalive/pt-torznab-api/run",
            Some(&tok),
            Some(json!({ "mode": "keepalive" })),
        )
        .await;
        assert_eq!(st_tz, StatusCode::OK, "resp_tz={resp_tz}");
        assert_eq!(resp_tz["data"]["keepalive_status"], "manual_only");
        assert_eq!(ka_hits.load(Ordering::SeqCst), 0);

        // Status endpoint reports `manual_only` and `has_cookie: false` (never conflating token).
        let (st_status, resp_status) =
            call_json(&app, "GET", "/api/pt/keepalive/status", Some(&tok), None).await;
        assert_eq!(st_status, StatusCode::OK, "resp_status={resp_status}");
        let item_ak = resp_status["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["instance_id"] == "pt-nonpreset-apikey")
            .expect("pt-nonpreset-apikey in status");
        assert_eq!(item_ak["keepalive_mode"], "manual_only");
        assert_eq!(item_ak["has_cookie"], false);
        assert_eq!(item_ak["has_credential"], true);

        // Both `build_pt_source_from_instance` and `build_pt_source_for_downloader_submit` must
        // pass `auth_type` (zero Cookie leak) and bypass the unreachable global proxy for local URL.
        let src_main = build_pt_source_from_instance(&state, &apikey_inst)
            .expect("build_pt_source_from_instance");
        let payload_main = src_main
            .fetch_torrent_payload(&format!("http://{addr}/dl.torrent"), "")
            .await
            .expect("local PT fetch must bypass unreachable global proxy");
        assert_eq!(payload_main.kind, "magnet");

        let state_dir = state.data_dir().join("plugins").join("state");
        let src_submit = build_pt_source_for_downloader_submit(
            &state,
            &apikey_inst,
            &state_dir,
            "http://127.0.0.1:1",
        )
        .expect("build_pt_source_for_downloader_submit");
        let payload_submit = src_submit
            .fetch_torrent_payload(&format!("http://{addr}/dl.torrent"), "")
            .await
            .expect("downloader submit local PT fetch must bypass unreachable global proxy");
        assert_eq!(payload_submit.kind, "magnet");

        assert_eq!(
            cookie_leaks.load(Ordering::SeqCst),
            0,
            "auth_type=api_key must never leak inst.token as HTTP Cookie header"
        );
    }

    #[tokio::test]
    async fn wave27_d4_custom_adapter_preview_strips_mask_merges_partial_override_and_inline_inst()
    {
        // 1. `merge_flat_preview_credentials` strips mask sentinels from flat fields, nested
        //    credentials, and nested settings while preserving real non-mask values.
        let mut masked_req = AdapterPreviewReq {
            cookie: "********".into(),
            authorization: "••••••••".into(),
            api_key: "********".into(),
            passkey: "••••••••".into(),
            rss_url: "********".into(),
            credentials: AdapterCredentials {
                cookie: "********".into(),
                authorization: "••••••••".into(),
                api_key: "••••••••".into(),
                passkey: "********".into(),
                rss_url: "••••••••".into(),
                user_agent: "KeepUA/1.0".into(),
                settings: BTreeMap::from([
                    ("api_secret".into(), "********".into()),
                    ("alt_secret".into(), "••••••••".into()),
                    ("region".into(), "hk".into()),
                ]),
            },
            ..Default::default()
        };
        merge_flat_preview_credentials(&mut masked_req);
        assert!(masked_req.credentials.cookie.is_empty());
        assert!(masked_req.credentials.authorization.is_empty());
        assert!(masked_req.credentials.api_key.is_empty());
        assert!(masked_req.credentials.passkey.is_empty());
        assert!(masked_req.credentials.rss_url.is_empty());
        assert_eq!(masked_req.credentials.user_agent, "KeepUA/1.0");
        assert!(!masked_req.credentials.settings.contains_key("api_secret"));
        assert!(!masked_req.credentials.settings.contains_key("alt_secret"));
        assert_eq!(
            masked_req
                .credentials
                .settings
                .get("region")
                .map(String::as_str),
            Some("hk")
        );

        // Top-level mask must never clobber a real nested credential.
        let mut keep_real_req = AdapterPreviewReq {
            cookie: "********".into(),
            credentials: AdapterCredentials {
                cookie: "real-nested-cookie".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        merge_flat_preview_credentials(&mut keep_real_req);
        assert_eq!(keep_real_req.credentials.cookie, "real-nested-cookie");

        // 2. Partial override still fills missing metadata & explicit opposite-side credentials,
        //    and NEVER cross-contaminates `inst.token` into the opposite field.
        let mut inst_full = PluginInstanceConfig {
            id: "pt-partial-inst".into(),
            plugin_type: "pt".into(),
            base_url: "https://preview.example.com".into(),
            token: "legacy-token-should-not-cross-pollute".into(),
            ..Default::default()
        };
        inst_full.extra.insert(
            "api_key".into(),
            serde_yaml_ng::Value::String("saved-api-key".into()),
        );
        inst_full.extra.insert(
            "passkey".into(),
            serde_yaml_ng::Value::String("saved-passkey".into()),
        );
        inst_full.extra.insert(
            "rss_url".into(),
            serde_yaml_ng::Value::String("https://preview.example.com/rss.php".into()),
        );
        inst_full.extra.insert(
            "user_agent".into(),
            serde_yaml_ng::Value::String("SavedUA/2.0".into()),
        );
        inst_full.extra.insert(
            "authorization".into(),
            serde_yaml_ng::Value::String("Bearer saved-auth".into()),
        );
        let mut partial_cookie_req = AdapterPreviewReq {
            cookie: "override-cookie".into(),
            ..Default::default()
        };
        merge_flat_preview_credentials(&mut partial_cookie_req);
        apply_instance_fallback_credentials_for_adapter_preview(
            &inst_full,
            &mut partial_cookie_req,
        );
        assert_eq!(partial_cookie_req.base_url, "https://preview.example.com");
        assert_eq!(partial_cookie_req.credentials.cookie, "override-cookie");
        assert_eq!(partial_cookie_req.credentials.api_key, "saved-api-key");
        assert_eq!(partial_cookie_req.credentials.passkey, "saved-passkey");
        assert_eq!(
            partial_cookie_req.credentials.rss_url,
            "https://preview.example.com/rss.php"
        );
        assert_eq!(partial_cookie_req.credentials.user_agent, "SavedUA/2.0");
        assert_eq!(
            partial_cookie_req.credentials.authorization,
            "Bearer saved-auth"
        );

        // Partial `api_key` override on an unspecified `auth_type` instance with only `inst.token`
        // must NOT copy `inst.token` into `cookie`.
        let mut inst_ambiguous = PluginInstanceConfig {
            id: "pt-ambiguous-inst".into(),
            plugin_type: "pt".into(),
            base_url: "https://ambiguous.example.com".into(),
            token: "ambiguous-legacy-token".into(),
            ..Default::default()
        };
        inst_ambiguous.extra.insert(
            "passkey".into(),
            serde_yaml_ng::Value::String("pk-ambiguous".into()),
        );
        let mut partial_apikey_req = AdapterPreviewReq {
            api_key: "override-api-key".into(),
            ..Default::default()
        };
        merge_flat_preview_credentials(&mut partial_apikey_req);
        apply_instance_fallback_credentials_for_adapter_preview(
            &inst_ambiguous,
            &mut partial_apikey_req,
        );
        assert_eq!(partial_apikey_req.base_url, "https://ambiguous.example.com");
        assert_eq!(partial_apikey_req.credentials.api_key, "override-api-key");
        assert!(
            partial_apikey_req.credentials.cookie.is_empty(),
            "partial api_key override must never copy legacy inst.token into cookie"
        );
        assert_eq!(partial_apikey_req.credentials.passkey, "pk-ambiguous");

        // 3. End-to-end HTTP preview: both `/api/pt/adapters/{id}/preview` (partial override +
        //    mask stripping) and `/api/pt/adapters/preview` (inline preview matching instance +
        //    stored settings + proxy/TLS inheritance).
        let (_dir, state, app, tok) = setup_test_app().await;
        let pkg_json = json!({
            "format_version": 1,
            "id": "wave27-preview-site",
            "name": "Wave27 Preview Site",
            "version": "1.0.0",
            "domains": ["preview.example.com"],
            "operations": ["latest"],
            "settings_fields": [
                { "key": "region", "label": "Region", "default": "default-region" },
                { "key": "api_secret", "label": "API Secret", "secret": true }
            ],
            "script": "function latest(ctx) { return [{ torrent_id: 't1', title: ctx.base_url + '|' + ctx.rss_url + '|' + (ctx.settings.region || '') + '|' + (ctx.settings.api_secret || ''), download_url: 'https://preview.example.com/dl/t1.torrent' }]; }"
        })
        .to_string();
        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .upsert_custom_pt_adapter(&CustomPtAdapterRow {
                id: "wave27-preview-site".into(),
                name: "Wave27 Preview Site".into(),
                version: "1.0.0".into(),
                description: String::new(),
                enabled: true,
                package_json: pkg_json.clone(),
                previous_package_json: String::new(),
                previous_version: String::new(),
                settings_json: json!({
                    "region": "stored-hk",
                    "api_secret": "real-stored-secret"
                })
                .to_string(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
            })
            .await
            .unwrap();

        {
            let mut next = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "custom_adapter_id".into(),
                serde_yaml_ng::Value::String("wave27-preview-site".into()),
            );
            extra.insert(
                "rss_url".into(),
                serde_yaml_ng::Value::String("https://preview.example.com/rss.php".into()),
            );
            extra.insert(
                "proxy_url".into(),
                serde_yaml_ng::Value::String("http://10.0.0.5:7890".into()),
            );
            next.plugins.instances.push(PluginInstanceConfig {
                id: "inst-wave27-preview".into(),
                name: "Wave27 Preview Inst".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url: "https://preview.example.com".into(),
                insecure_tls: true,
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        let matched = find_matched_pt_instance_for_adapter(&state, "wave27-preview-site")
            .expect("matched PT instance for inline preview");
        assert!(matched.insecure_tls);
        assert_eq!(
            effective_proxy_for_pt_rss(
                &matched,
                "https://preview.example.com",
                "http://198.51.100.10:7890"
            )
            .as_deref(),
            Some("http://10.0.0.5:7890")
        );
        assert!(
            build_pt_adapter_preview_http_client(
                &state,
                Some(&matched),
                "https://preview.example.com"
            )
            .is_some()
        );

        // By-ID preview with partial `cookie` override + masked setting sentinel:
        // must still inherit `base_url` / `rss_url` from `matched_inst` AND stored `api_secret`.
        let (st_by_id, resp_by_id) = call_json(
            &app,
            "POST",
            "/api/pt/adapters/wave27-preview-site/preview",
            Some(&tok),
            Some(json!({
                "operation": "latest",
                "cookie": "caller-override-cookie",
                "credentials": {
                    "settings": { "api_secret": "********" }
                }
            })),
        )
        .await;
        assert_eq!(st_by_id, StatusCode::OK, "resp_by_id={resp_by_id}");
        assert_eq!(resp_by_id["ok"], true, "resp_by_id={resp_by_id}");
        assert_eq!(
            resp_by_id["items"][0]["title"],
            "https://preview.example.com|https://preview.example.com/rss.php|stored-hk|real-stored-secret"
        );

        // Inline preview with `package_json`, masked cookie/secret, and explicit `region` override:
        // must match `matched_inst` by `pkg.id`, inherit `base_url` / `rss_url` + stored `api_secret`,
        // and honor the explicit `region` override.
        let (st_inline, resp_inline) = call_json(
            &app,
            "POST",
            "/api/pt/adapters/preview",
            Some(&tok),
            Some(json!({
                "package_json": pkg_json,
                "operation": "latest",
                "cookie": "********",
                "credentials": {
                    "settings": {
                        "region": "inline-us",
                        "api_secret": "••••••••"
                    }
                }
            })),
        )
        .await;
        assert_eq!(st_inline, StatusCode::OK, "resp_inline={resp_inline}");
        assert_eq!(resp_inline["ok"], true, "resp_inline={resp_inline}");
        assert_eq!(
            resp_inline["items"][0]["title"],
            "https://preview.example.com|https://preview.example.com/rss.php|inline-us|real-stored-secret"
        );
    }

    #[tokio::test]
    async fn wave27_d4_mcp_search_respects_source_ids_and_d6_open115_budget_key() {
        let (_dir, state, app, tok) = setup_test_app().await;

        // 1. Mock HexPool gateway to observe whether `subscriptions_search_now` calls it.
        let hexpool_hits = Arc::new(AtomicUsize::new(0));
        let hp_hits_srv = hexpool_hits.clone();
        let mock_hp = Router::new().route(
            "/hexpool/v1/resources",
            get(move || {
                let hits = hp_hits_srv.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "items": [{
                            "sha1": "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
                            "file_size": 8_589_934_592_i64,
                            "file_name": "Inception.2010.2160p.HexPool.mkv",
                            "media_type": "movie",
                            "tmdb_id": 27205,
                            "online_holders_count": 3
                        }],
                        "total": 1,
                        "page": 1,
                        "page_size": 50
                    }))
                }
            }),
        );
        let hp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hp_addr = hp_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(hp_listener, mock_hp).await;
        });

        {
            let mut next = state.config.read().clone();
            next.hexpool.enabled = true;
            next.hexpool.pool_url = format!("http://{hp_addr}");
            next.hexpool.node_token = "hp-wave27-token".into();
            next.cookies.daily_budget = 888;
            next.open_platform.client_id = "client-w27".into();

            let mut acc_with_uid = hexgate_core::config::OpenPlatformAccount {
                name: "OpenMain".into(),
                user_id: "123456".into(),
                enabled: true,
                role: "main".into(),
                access_token: "open-tok-1".into(),
                ..Default::default()
            };
            acc_with_uid.extra.insert(
                "daily_budget".into(),
                serde_yaml_ng::Value::Number(1500_u64.into()),
            );
            let acc_without_uid = hexgate_core::config::OpenPlatformAccount {
                name: "OpenNoUid".into(),
                user_id: String::new(),
                enabled: true,
                role: "open".into(),
                access_token: "open-tok-2".into(),
                ..Default::default()
            };
            next.open_platform.accounts.push(acc_with_uid);
            next.open_platform.accounts.push(acc_without_uid);
            state.persist_config(None, next).unwrap();
        }

        // Create movie subscription via MCP.
        let (st_c, created) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 2701,
                "method": "tools/call",
                "params": {
                    "name": "subscriptions_create",
                    "arguments": { "kind": "movie", "tmdb_id": 27205, "title": "Inception" }
                }
            })),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK, "created={created}");
        let created_payload: Value =
            serde_json::from_str(created["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let sub_id = created_payload["id"].as_i64().unwrap();

        // Insert two stored resource_candidates: one from `PT-Allowed`, one from `pt-blocked`.
        let now_iso = Utc::now().to_rfc3339();
        state
            .store
            .upsert_resource_candidate(&hexgate_db::ResourceCandidateRow {
                fingerprint: "stored:pt-allowed:inception".into(),
                source_instance_id: "PT-Allowed".into(),
                source_kind: "pt".into(),
                title: "Inception.2010.2160p.UHD.Allowed".into(),
                download_url: "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                tmdb_id: 27205,
                size_bytes: 12_000_000_000,
                seeders: Some(25),
                download_factor: Some(0.0),
                hit_and_run: Some(false),
                observed_at: now_iso.clone(),
                last_seen_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        state
            .store
            .upsert_resource_candidate(&hexgate_db::ResourceCandidateRow {
                fingerprint: "stored:pt-blocked:inception".into(),
                source_instance_id: "pt-blocked".into(),
                source_kind: "pt".into(),
                title: "Inception.2010.2160p.UHD.Blocked".into(),
                download_url: "magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                tmdb_id: 27205,
                size_bytes: 12_000_000_000,
                seeders: Some(50),
                download_factor: Some(0.0),
                hit_and_run: Some(false),
                observed_at: now_iso.clone(),
                last_seen_at: now_iso.clone(),
                created_at: now_iso.clone(),
                updated_at: now_iso,
                ..Default::default()
            })
            .await
            .unwrap();

        // Case A: `source_ids_json = ["pt-allowed"]` -> only `PT-Allowed` stored candidate is
        // included; `pt-blocked` is filtered out and remote HexPool is NOT queried.
        sqlx::query("UPDATE subscriptions SET source_ids_json = ? WHERE id = ?")
            .bind(r#"["pt-allowed"]"#)
            .bind(sub_id)
            .execute(state.store.pool())
            .await
            .unwrap();
        let (st_a, res_a) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 2702,
                "method": "tools/call",
                "params": {
                    "name": "subscriptions_search_now",
                    "arguments": { "id": sub_id }
                }
            })),
        )
        .await;
        assert_eq!(st_a, StatusCode::OK, "res_a={res_a}");
        assert_eq!(res_a["result"]["isError"], false, "res_a={res_a}");
        let payload_a: Value =
            serde_json::from_str(res_a["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload_a["candidates_found"], 1, "payload_a={payload_a}");
        assert_eq!(
            hexpool_hits.load(Ordering::SeqCst),
            0,
            "HexPool must not be queried when source_ids_json excludes hexpool"
        );

        // Case B: `source_ids_json = ["HexPool"]` -> stored PT candidates are excluded and
        // remote HexPool IS queried (case-insensitively).
        sqlx::query("UPDATE subscriptions SET source_ids_json = ? WHERE id = ?")
            .bind(r#"["HexPool"]"#)
            .bind(sub_id)
            .execute(state.store.pool())
            .await
            .unwrap();
        let (st_b, res_b) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 2703,
                "method": "tools/call",
                "params": {
                    "name": "subscriptions_search_now",
                    "arguments": { "id": sub_id }
                }
            })),
        )
        .await;
        assert_eq!(st_b, StatusCode::OK, "res_b={res_b}");
        assert_eq!(res_b["result"]["isError"], false, "res_b={res_b}");
        let payload_b: Value =
            serde_json::from_str(res_b["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hexpool_hits.load(Ordering::SeqCst), 1);
        assert_eq!(payload_b["candidates_found"], 1, "payload_b={payload_b}");

        // 2. D6-P2-1: MCP `accounts_budget_status` reuses `open115_quota_key_and_budget` for
        //    Open115 accounts (`uid:<user_id>` / `open:<name>` + per-account or global budget).
        let (st_bud, res_bud) = call_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&tok),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 2704,
                "method": "tools/call",
                "params": {
                    "name": "accounts_budget_status",
                    "arguments": {}
                }
            })),
        )
        .await;
        assert_eq!(st_bud, StatusCode::OK, "res_bud={res_bud}");
        assert_eq!(res_bud["result"]["isError"], false, "res_bud={res_bud}");
        let bud_payload: Value =
            serde_json::from_str(res_bud["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let accounts = bud_payload["accounts"].as_array().expect("accounts array");
        let acc_main = accounts
            .iter()
            .find(|a| a["name"] == "OpenMain")
            .expect("OpenMain in accounts_budget_status");
        assert_eq!(acc_main["quota_key"], "uid:123456");
        assert_eq!(acc_main["daily_budget"], 1500);

        let acc_no_uid = accounts
            .iter()
            .find(|a| a["name"] == "OpenNoUid")
            .expect("OpenNoUid in accounts_budget_status");
        assert_eq!(acc_no_uid["quota_key"], "open:OpenNoUid");
        assert_eq!(acc_no_uid["daily_budget"], 888);
    }

    #[tokio::test]
    async fn embedded_lux_mcp_system_overview_reports_emby_configured() {
        let (_dir, state, _app, _tok) = setup_test_app().await;

        let standalone = dispatch_mcp_tool(&state, "system_overview", &json!({}))
            .await
            .expect("standalone overview");
        assert_eq!(standalone["embedded_in_lux"], false);
        assert_eq!(standalone["emby_configured"], false);

        state.set_embedded_in_lux(true);

        let embedded = dispatch_mcp_tool(&state, "system_overview", &json!({}))
            .await
            .expect("embedded overview");
        assert_eq!(embedded["embedded_in_lux"], true);
        assert_eq!(embedded["emby_configured"], true);
    }
}
