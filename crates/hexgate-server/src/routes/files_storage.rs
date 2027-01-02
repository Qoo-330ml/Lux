//! Storages, unified multi-driver file manager (local multi-root + cloud drivers + 115),
//! streaming cross-driver `bridge-copy`, cross-account `115/rapid-transfer`, manual organize,
//! share transfers, and delayed pending deletions recycle bin.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path as StdPath, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use dashmap::DashMap;
use hexgate_core::config::{DEFAULT_TRANSFER_INBOX_DIR, OpenPlatformAccount, PluginInstanceConfig};
use hexgate_core::{
    HexError, HexgateConfig, StorageDriver, VfsFile, VfsKind, normalize_cloud_path,
};
use hexgate_db::{
    MediaPipelineJobRow, PendingDeletionRow, ShareTransferOriginalNameRow,
    ShareTransferSnapshotRow, TransferLogQuery, TransferLogRow, binding_scope_for_strm_task,
};
use hexgate_organizer::{
    LocalOrganizer, LocalOrganizerOptions, OrganizeRunOptions, OrganizerEngine,
};
use hexgate_p115::{Driver115, sha1_range_from_download_url};
use hexgate_services::{
    P115RapidTransferRequest, TransferCancelToken, TransferEndpoint, TransferProgress,
    normalize_storage_id,
};
use hexgate_strm::{
    StrmRunOptions, resolve_effective_task_for_driver, resolve_strm_output_path,
    scoped_baseline_task_key_for_task,
};
use hexgate_subscription::{extract_115_share_code, inspect_resource_links};
use hexgate_upload::TaskKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::AdminAuth;
use crate::pluginhost::RemoteVfsDriver;
use crate::routes::{api_err, api_ok, verify_scoped_token_or_admin};
use crate::state::{
    AppState, collect_allowed_local_deletion_roots, resolve_safe_local_deletion_path,
};

// =============================================================================
// Runtime Tracking for Bridge Copy & 115 Rapid Transfer Tasks
// =============================================================================

#[derive(Debug, Clone, Default, Serialize)]
struct RapidTransferStatus {
    running: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    task_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    source_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    target_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    method_used: String,
    total: usize,
    processed: usize,
    transferred: usize,
    existed: usize,
    failed: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ended_at: Option<String>,
}

#[derive(Default)]
struct RapidTransferRuntime {
    status: RapidTransferStatus,
    cancel: Option<TransferCancelToken>,
}

#[derive(Debug, Clone, Default, Serialize)]
struct BridgeCopyStatus {
    task_id: String,
    running: bool,
    phase: String,
    current_file: String,
    files_done: usize,
    files_total: usize,
    bytes_done: u64,
    bytes_total: u64,
    bytes_copied: u64,
    downloaded: usize,
    uploaded: usize,
    copied: usize,
    rapid: usize,
    existed: usize,
    skipped: usize,
    failed: usize,
    dirs_created: usize,
    source_deleted: bool,
    failures: Vec<String>,
    cancelled: bool,
    message: String,
    started_at: Option<String>,
    ended_at: Option<String>,
}

const BRIDGE_COPY_FINISHED_TTL: Duration = Duration::from_secs(60 * 60);
const MAX_BRIDGE_COPY_FINISHED_TASKS: usize = 100;

struct BridgeCopyEntry {
    status: BridgeCopyStatus,
    cancel: TransferCancelToken,
    created_at: Instant,
    finished_at: Option<Instant>,
}

static RAPID_TRANSFER_STATE: OnceLock<Mutex<RapidTransferRuntime>> = OnceLock::new();
static BRIDGE_COPY_TASKS: OnceLock<DashMap<String, BridgeCopyEntry>> = OnceLock::new();
static LATEST_BRIDGE_TASK_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn rapid_state() -> &'static Mutex<RapidTransferRuntime> {
    RAPID_TRANSFER_STATE.get_or_init(|| Mutex::new(RapidTransferRuntime::default()))
}

fn bridge_tasks() -> &'static DashMap<String, BridgeCopyEntry> {
    BRIDGE_COPY_TASKS.get_or_init(DashMap::new)
}

/// Evict finished bridge-copy tasks past `finished_ttl` and trim oldest finished tasks beyond
/// `max_finished` (aligned with `state.hexpool_receive_tasks`, never evicting running tasks).
fn prune_bridge_tasks_in(
    tasks: &DashMap<String, BridgeCopyEntry>,
    now: Instant,
    finished_ttl: Duration,
    max_finished: usize,
) {
    tasks.retain(|_, entry| {
        if entry.status.running {
            return true;
        }
        let completed_at = entry.finished_at.unwrap_or(entry.created_at);
        now.saturating_duration_since(completed_at) <= finished_ttl
    });

    let mut finished: Vec<(String, Instant)> = tasks
        .iter()
        .filter(|e| !e.value().status.running)
        .map(|e| {
            let ts = e.value().finished_at.unwrap_or(e.value().created_at);
            (e.key().clone(), ts)
        })
        .collect();
    if finished.len() > max_finished {
        finished.sort_by_key(|(_, ts)| *ts);
        let to_evict = finished.len() - max_finished;
        for (old_key, _) in finished.into_iter().take(to_evict) {
            tasks.remove(&old_key);
        }
    }
}

fn latest_bridge_id() -> &'static Mutex<Option<String>> {
    LATEST_BRIDGE_TASK_ID.get_or_init(|| Mutex::new(None))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        // Storage management
        .route("/api/storages", get(list_storages))
        .route("/api/storages/test", post(test_storage))
        .route("/api/storages/folders", get(list_storage_folders))
        .route("/api/delete-storage/{name}", delete(delete_storage))
        // Share transfer (public webhook + authed)
        .route(
            "/api/share-transfer",
            get(public_share_transfer_get).post(public_share_transfer_post),
        )
        .route(
            "/api/organizer/share-transfer",
            get(files_share_transfer_get).post(files_share_transfer),
        )
        // Unified File Manager roots & legacy endpoints
        .route("/api/files/roots", get(files_roots))
        .route("/api/files/list", get(files_list))
        .route("/api/files/mkdir", post(files_mkdir))
        .route("/api/files/rename", post(files_rename))
        .route("/api/files/move", post(files_move))
        .route("/api/files/copy", post(files_copy))
        .route("/api/files/delete", post(files_delete))
        .route("/api/files/share-transfer", post(files_share_transfer))
        .route("/api/files/offline", post(files_offline))
        .route("/api/files/space", get(files_space))
        .route("/api/files/cache/clear", post(files_clear_cache))
        .route("/api/files/cache", delete(files_clear_cache))
        .route("/api/files/transfer-logs", get(list_file_transfer_logs))
        // Cross-driver Bridge Copy / Move, Organize & 115 Rapid Transfer
        .route("/api/files/bridge-copy", post(files_bridge_copy))
        .route("/api/files/bridge-move", post(files_bridge_move))
        .route(
            "/api/files/bridge-copy/status",
            get(files_bridge_copy_status_latest),
        )
        .route(
            "/api/files/bridge-copy/{task_id}/status",
            get(files_bridge_copy_status_by_id),
        )
        .route(
            "/api/files/bridge-copy/cancel",
            post(files_bridge_copy_cancel_latest),
        )
        .route(
            "/api/files/bridge-copy/{task_id}/cancel",
            post(files_bridge_copy_cancel_by_id),
        )
        .route("/api/files/organize", post(files_organize))
        .route("/api/files/115/rapid-transfer", post(files_rapid_transfer))
        .route(
            "/api/files/115/rapid-transfer/status",
            get(files_rapid_transfer_status),
        )
        .route(
            "/api/files/115/rapid-transfer/cancel",
            post(files_rapid_transfer_cancel),
        )
        // Go-parity source-scoped File Manager endpoints
        .route("/api/files/{source}/list", get(files_list_scoped))
        .route("/api/files/{source}/mkdir", post(files_mkdir_scoped))
        .route("/api/files/{source}/rename", post(files_rename_scoped))
        .route("/api/files/{source}/move", post(files_move_scoped))
        .route("/api/files/{source}/copy", post(files_copy_scoped))
        .route("/api/files/{source}/delete", post(files_delete_scoped))
        .route("/api/files/{source}", delete(files_delete_scoped))
        // Pending Deletions Recycle Bin
        .route("/api/deletions/pending", get(list_pending_deletions))
        .route("/api/deletions/pending/purge", post(purge_due_deletions))
        .route(
            "/api/deletions/pending/purge-due",
            post(purge_due_deletions),
        )
        .route(
            "/api/deletions/pending/{id}/restore",
            post(restore_pending_deletion),
        )
        .route(
            "/api/deletions/pending/{id}/purge",
            post(purge_single_deletion),
        )
}

// =============================================================================
// Storage Management
// =============================================================================

async fn list_storages(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let default_storage = cfg.subscription.default_storage_id.trim().to_owned();
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    for inst in &cfg.plugins.instances {
        let effective_category = state
            .plugin_host
            .resolve_external_category(&inst.plugin_type)
            .unwrap_or_else(|| inst.normalized_category().to_owned());
        if effective_category != "storage" {
            continue;
        }
        let id = if inst.id.trim().is_empty() {
            inst.name.trim().to_owned()
        } else {
            inst.id.trim().to_owned()
        };
        let name = if inst.name.trim().is_empty() {
            id.clone()
        } else {
            inst.name.trim().to_owned()
        };
        if id.is_empty() || !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let host = reqwest::Url::parse(inst.base_url.trim())
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        let account_label = match (!inst.username.trim().is_empty(), !host.is_empty()) {
            (true, true) => format!("{} @ {}", inst.username.trim(), host),
            (true, false) => inst.username.trim().to_owned(),
            (false, true) => host,
            (false, false) => inst.root_path.trim().to_owned(),
        };
        let is_default = inst.enabled
            && !default_storage.is_empty()
            && (default_storage.eq_ignore_ascii_case(&id)
                || default_storage.eq_ignore_ascii_case(&name));
        items.push(json!({
            "id": id,
            "name": name,
            "type": inst.plugin_type,
            "enabled": inst.enabled,
            "base_url": inst.base_url,
            "root_path": inst.root_path,
            "username": inst.username,
            "account_label": account_label,
            "is_default": is_default,
            "stream_mode": inst.stream_mode,
            "insecure_tls": inst.insecure_tls,
            "use_proxy": inst.use_proxy,
        }));
    }

    // Group logical main 115 accounts by UID
    let mut main_groups: BTreeMap<String, (String, String, Vec<String>)> = BTreeMap::new();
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
        let group_key = if !uid.is_empty() {
            format!("uid:{uid}")
        } else {
            format!("name:{}", name.to_ascii_lowercase())
        };
        let entry = main_groups
            .entry(group_key)
            .or_insert_with(|| (name.clone(), uid.clone(), Vec::new()));
        if !entry.2.contains(&name) {
            entry.2.push(name);
        }
    }

    for (_, (name, uid, aliases)) in main_groups {
        if !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let count = aliases.len();
        let account_label = match (!uid.is_empty(), count > 1) {
            (true, true) => format!("UID {uid} · {count}终端"),
            (true, false) => format!("UID {uid}"),
            (false, true) => format!("{count}个终端"),
            (false, false) => String::new(),
        };
        let is_default = !default_storage.is_empty()
            && (default_storage.eq_ignore_ascii_case(&name)
                || aliases
                    .iter()
                    .any(|a| default_storage.eq_ignore_ascii_case(a)));
        items.push(json!({
            "id": name,
            "name": name,
            "type": "115",
            "enabled": true,
            "uid": uid,
            "cookie_count": count,
            "account_label": account_label,
            "is_default": is_default,
            "aliases": aliases,
        }));
    }

    // Include any runtime-registered drivers not already represented
    for drv in state.drivers.list() {
        if seen.insert(drv.name.to_ascii_lowercase()) {
            items.push(json!({
                "id": drv.name,
                "name": drv.name,
                "type": drv.kind.as_str(),
                "enabled": true,
            }));
        }
    }

    api_ok(json!({ "storages": items }))
}

#[derive(Deserialize, Default)]
struct TestStorageReq {
    #[serde(default)]
    id: String,
    #[serde(default, alias = "name", alias = "driver_name")]
    storage: String,
    #[serde(
        default,
        rename = "type",
        alias = "plugin_type",
        alias = "plugin_id",
        alias = "kind"
    )]
    storage_type: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    root_path: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    cookie: String,
    #[serde(default)]
    stream_mode: String,
    #[serde(default)]
    insecure_tls: bool,
    #[serde(default)]
    use_proxy: bool,
    #[serde(default)]
    extra: BTreeMap<String, Value>,
}

fn json_extra_str(extra: &BTreeMap<String, Value>, key: &str) -> String {
    extra
        .get(key)
        .and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_owned()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
}

fn build_plugin_instance_from_test_req(
    req: &TestStorageReq,
    canonical_type: &str,
) -> PluginInstanceConfig {
    let mut yaml_extra: BTreeMap<String, serde_yaml_ng::Value> = BTreeMap::new();
    for (k, v) in &req.extra {
        if let Ok(yv) = serde_yaml_ng::to_value(v) {
            yaml_extra.insert(k.clone(), yv);
        }
    }
    let name = if !req.storage.trim().is_empty() {
        req.storage.trim().to_owned()
    } else if !req.id.trim().is_empty() {
        req.id.trim().to_owned()
    } else {
        canonical_type.to_owned()
    };
    let id = if !req.id.trim().is_empty() {
        req.id.trim().to_owned()
    } else {
        name.clone()
    };
    PluginInstanceConfig {
        id,
        plugin_type: canonical_type.to_owned(),
        category: if req.category.trim().is_empty() {
            "storage".to_owned()
        } else {
            req.category.trim().to_owned()
        },
        name,
        enabled: req.enabled,
        base_url: req.base_url.trim().to_owned(),
        root_path: req.root_path.trim().to_owned(),
        username: req.username.trim().to_owned(),
        password: req.password.clone(),
        token: req.token.trim().to_owned(),
        stream_mode: req.stream_mode.trim().to_owned(),
        insecure_tls: req.insecure_tls,
        use_proxy: req.use_proxy,
        extra: yaml_extra,
        ..Default::default()
    }
}

fn effective_proxy_for_storage_test<'a>(
    base_url: &str,
    use_proxy: bool,
    global_proxy: Option<&'a str>,
) -> Option<&'a str> {
    if use_proxy {
        return global_proxy.map(str::trim).filter(|s| !s.is_empty());
    }
    if crate::state::is_private_or_local_base_url(base_url) {
        Some("direct")
    } else {
        None
    }
}

fn effective_proxy_for_115_cookie_test(
    extra: &BTreeMap<String, Value>,
    use_proxy: bool,
    global_proxy: Option<&str>,
) -> Option<String> {
    let instance_proxy = {
        let p = json_extra_str(extra, "proxy_url");
        if !p.is_empty() {
            p
        } else {
            json_extra_str(extra, "proxy")
        }
    };
    if !instance_proxy.is_empty() {
        return Some(instance_proxy);
    }
    if use_proxy {
        return global_proxy
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    None
}

async fn test_ephemeral_driver(
    drv: Arc<dyn StorageDriver>,
    display_name: &str,
    canonical_type: &str,
) -> Response {
    match drv.get_dir_by_path("/").await {
        Ok(root_dir) => match drv.list_dir(&root_dir.id).await {
            Ok(entries) => api_ok(json!({
                "ok": true,
                "name": display_name,
                "type": canonical_type,
                "root_entries": entries.len(),
            })),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, format!("连接失败: {e}")),
        },
        Err(e) => api_err(StatusCode::BAD_GATEWAY, format!("连接失败: {e}")),
    }
}

async fn test_storage(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<TestStorageReq>,
) -> Response {
    let raw_kind = req.storage_type.trim().to_ascii_lowercase();
    let display_name = if !req.storage.trim().is_empty() {
        req.storage.trim().to_owned()
    } else if !req.id.trim().is_empty() {
        req.id.trim().to_owned()
    } else {
        raw_kind.clone()
    };

    // 1. Ad-hoc ephemeral test when an explicit storage driver type is provided (full Go parity).
    if !raw_kind.is_empty() {
        let canonical_type = match raw_kind.as_str() {
            "webdav" => "webdav",
            "openlist" | "alist" => "openlist",
            "123pan" | "pan123" => "123pan",
            "alipan" | "aliyun" | "aliyunpan" => "alipan",
            "cloud189" | "189" | "tianyi" => "cloud189",
            "guangya" | "guangyapan" | "cloud139" | "139" => "guangyapan",
            "local" | "localfs" => "local",
            "115" | "p115" => "115",
            other => other,
        };
        let inst = build_plugin_instance_from_test_req(&req, canonical_type);
        let state_dir =
            (!req.id.trim().is_empty()).then(|| state.data_dir().join("plugins").join("state"));

        // External UDS storage plugin override if known for this type (supports self-healing
        // restart via RemoteVfsDriver -> PluginHost::ensure_client even if process crashed/stopped).
        if state
            .plugin_host
            .resolve_external_category(canonical_type)
            .is_some_and(|cat| cat.eq_ignore_ascii_case("storage"))
        {
            let mut probe_inst = inst.clone();
            probe_inst.enabled = true;
            let cfg_json = state.build_remote_plugin_instance_config_json(
                &probe_inst,
                &probe_inst.id,
                canonical_type,
            );
            let drv: Arc<dyn StorageDriver> = Arc::new(RemoteVfsDriver::new(
                state.plugin_host.clone(),
                canonical_type,
                format!("__probe_{}", Uuid::now_v7().simple()),
                cfg_json,
                Some(Arc::new(state.services.filemanager.host_policies().clone())),
            ));
            return test_ephemeral_driver(drv, &display_name, canonical_type).await;
        }

        let cfg = state.config_snapshot();
        let global_proxy = (!cfg.system.proxy.trim().is_empty()).then_some(cfg.system.proxy.trim());
        let plugin_proxy = crate::state::resolve_plugin_effective_proxy(&inst, global_proxy);
        let plugin_proxy_opt = plugin_proxy.as_deref();

        match canonical_type {
            "webdav" => {
                let effective_base_url = inst.base_url.trim();
                if effective_base_url.is_empty() {
                    return api_err(StatusCode::BAD_GATEWAY, "连接失败: base_url 不能为空");
                }
                let mut wd_cfg = hexgate_drivers::WebDavConfig::from_plugin_instance(&inst);
                if let Some(proxy) = effective_proxy_for_storage_test(
                    effective_base_url,
                    inst.wants_system_proxy(),
                    global_proxy,
                ) {
                    wd_cfg = wd_cfg.with_proxy_fallback(Some(proxy));
                }
                let drv: Arc<dyn StorageDriver> =
                    Arc::new(hexgate_drivers::WebDavDriver::new_with_config(wd_cfg));
                return test_ephemeral_driver(drv, &display_name, canonical_type).await;
            }
            "openlist" => {
                let effective_base_url = inst.base_url.trim();
                if effective_base_url.is_empty() {
                    return api_err(StatusCode::BAD_GATEWAY, "连接失败: base_url 不能为空");
                }
                let mut ol_cfg = hexgate_drivers::OpenListConfig::from_plugin_instance(&inst);
                if let Some(proxy) = effective_proxy_for_storage_test(
                    effective_base_url,
                    inst.wants_system_proxy(),
                    global_proxy,
                ) {
                    ol_cfg = ol_cfg.with_proxy_fallback(Some(proxy));
                }
                let drv: Arc<dyn StorageDriver> =
                    Arc::new(hexgate_drivers::OpenListDriver::new_with_config(ol_cfg));
                return test_ephemeral_driver(drv, &display_name, canonical_type).await;
            }
            "123pan" => {
                let drv: Arc<dyn StorageDriver> =
                    Arc::new(hexgate_drivers::Pan123Driver::new_with_config(
                        hexgate_drivers::Pan123Config::from_plugin_instance(&inst, state_dir)
                            .with_proxy_fallback(plugin_proxy_opt),
                    ));
                return test_ephemeral_driver(drv, &display_name, canonical_type).await;
            }
            "alipan" => {
                let drv: Arc<dyn StorageDriver> =
                    Arc::new(hexgate_drivers::AlipanDriver::new_with_config(
                        hexgate_drivers::AlipanConfig::from_plugin_instance(&inst, state_dir)
                            .with_proxy_fallback(plugin_proxy_opt),
                    ));
                return test_ephemeral_driver(drv, &display_name, canonical_type).await;
            }
            "cloud189" => {
                let drv: Arc<dyn StorageDriver> =
                    Arc::new(hexgate_drivers::Cloud189Driver::new_with_config(
                        hexgate_drivers::Cloud189Config::from_plugin_instance(&inst, state_dir)
                            .with_proxy_fallback(plugin_proxy_opt),
                    ));
                return test_ephemeral_driver(drv, &display_name, canonical_type).await;
            }
            "guangyapan" => {
                let drv: Arc<dyn StorageDriver> =
                    Arc::new(hexgate_drivers::GuangyaDriver::new_with_config(
                        hexgate_drivers::GuangyaConfig::from_plugin_instance(&inst, state_dir)
                            .with_proxy_fallback(plugin_proxy_opt),
                    ));
                return test_ephemeral_driver(drv, &display_name, canonical_type).await;
            }
            "local" => {
                let root_dir = if !req.root_path.trim().is_empty() {
                    req.root_path.trim().to_owned()
                } else if !req.base_url.trim().is_empty() {
                    req.base_url.trim().to_owned()
                } else {
                    let from_extra = json_extra_str(&req.extra, "root_dir");
                    if !from_extra.is_empty() {
                        from_extra
                    } else {
                        json_extra_str(&req.extra, "path")
                    }
                };
                if root_dir.is_empty() || !StdPath::new(&root_dir).is_dir() {
                    return api_err(
                        StatusCode::BAD_GATEWAY,
                        format!("连接失败: 本地目录不存在或无效: {root_dir}"),
                    );
                }
                let drv: Arc<dyn StorageDriver> = Arc::new(hexgate_drivers::LocalFsDriver::new(
                    display_name.clone(),
                    root_dir,
                ));
                return test_ephemeral_driver(drv, &display_name, canonical_type).await;
            }
            "115" => {
                let cookie = if !req.cookie.trim().is_empty() {
                    req.cookie.trim().to_owned()
                } else {
                    let extra_cookie = json_extra_str(&req.extra, "cookie");
                    if !extra_cookie.is_empty() {
                        extra_cookie
                    } else if req.token.contains('=') {
                        req.token.trim().to_owned()
                    } else {
                        String::new()
                    }
                };
                if !cookie.is_empty() {
                    let proxy = effective_proxy_for_115_cookie_test(
                        &req.extra,
                        inst.wants_system_proxy(),
                        global_proxy,
                    );
                    let qps = cfg.cookies.qps.max(0.5);
                    let drv = match Driver115::new_with_pacer_registry(
                        display_name.clone(),
                        &cookie,
                        proxy.as_deref(),
                        state.budgets.clone(),
                        Some(state.pool115.pacers()),
                        qps,
                        qps,
                        0,
                    ) {
                        Ok(d) => Arc::new(d) as Arc<dyn StorageDriver>,
                        Err(e) => {
                            return api_err(StatusCode::BAD_GATEWAY, format!("连接失败: {e}"));
                        }
                    };
                    return test_ephemeral_driver(drv, &display_name, canonical_type).await;
                }

                let open_access = {
                    let from_extra = json_extra_str(&req.extra, "access_token");
                    if !from_extra.is_empty() {
                        from_extra
                    } else if !req.token.trim().is_empty() && !req.token.contains('=') {
                        req.token.trim().to_owned()
                    } else {
                        String::new()
                    }
                };
                if !open_access.is_empty() {
                    let cfg = state.config_snapshot();
                    let mut acc = OpenPlatformAccount {
                        name: display_name.clone(),
                        user_id: json_extra_str(&req.extra, "user_id"),
                        enabled: true,
                        access_token: open_access,
                        refresh_token: json_extra_str(&req.extra, "refresh_token"),
                        ..Default::default()
                    };
                    for (k, v) in &inst.extra {
                        acc.extra.insert(k.clone(), v.clone());
                    }
                    let custom_base = if !req.base_url.trim().is_empty() {
                        req.base_url.trim().to_owned()
                    } else {
                        let from_api = json_extra_str(&req.extra, "api_base");
                        if !from_api.is_empty() {
                            from_api
                        } else {
                            json_extra_str(&req.extra, "base_url")
                        }
                    };
                    if !custom_base.is_empty() {
                        acc.extra.insert(
                            "api_base".into(),
                            serde_yaml_ng::Value::String(custom_base.clone()),
                        );
                        if json_extra_str(&req.extra, "auth_base").is_empty() {
                            acc.extra.insert(
                                "auth_base".into(),
                                serde_yaml_ng::Value::String(custom_base),
                            );
                        }
                    }
                    let client = match state.build_open115_client(&acc, &cfg) {
                        Ok(c) => c,
                        Err(e) => {
                            return api_err(StatusCode::BAD_GATEWAY, format!("连接失败: {e}"));
                        }
                    };
                    return match client.user_info().await {
                        Ok(info) => api_ok(json!({
                            "ok": true,
                            "name": display_name,
                            "type": "115",
                            "user_id": info.user_id,
                            "user_name": info.user_name,
                            "space": info.space,
                            "root_entries": 0,
                        })),
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, format!("连接失败: {e}")),
                    };
                }

                // Fallback to an already-registered 115 driver if no ad-hoc credential was passed
                let target_name =
                    resolve_managed_cloud_storage(&state, "115", &req.storage, &req.id);
                if let Some(drv) = resolve_cloud_driver(&state, &target_name) {
                    return test_ephemeral_driver(drv, &display_name, canonical_type).await;
                }
                return api_err(
                    StatusCode::BAD_GATEWAY,
                    "连接失败: 缺少 115 Cookie/Token 且未找到已注册的 115 驱动",
                );
            }
            _ => {
                // Unknown explicit type: only allow if an exact registered driver exists by name
                let lookup = resolve_managed_cloud_storage(&state, "", &req.storage, &req.id);
                if !lookup.is_empty()
                    && !lookup.eq_ignore_ascii_case("115")
                    && let Some(drv) = state.drivers.get(&lookup)
                {
                    return test_ephemeral_driver(drv, &display_name, canonical_type).await;
                }
                return api_err(
                    StatusCode::BAD_GATEWAY,
                    format!("连接失败: 不支持的存储驱动类型: {canonical_type}"),
                );
            }
        }
    }

    // 2. Legacy test by existing registered storage name
    let target_storage = resolve_managed_cloud_storage(&state, "", &req.storage, &req.id);
    match state.services.filemanager.space_info(&target_storage).await {
        Ok(info) => api_ok(json!({ "ok": true, "name": display_name, "space": info })),
        Err(_) => match state.services.filemanager.list(&target_storage, "/").await {
            Ok(entries) => api_ok(json!({
                "ok": true,
                "name": display_name,
                "root_entries": entries.len(),
            })),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        },
    }
}

async fn list_storage_folders(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<StoragePathQuery>,
) -> Response {
    let raw_storage = q.effective_storage();
    let storage = resolve_managed_cloud_storage(&state, "cloud", &raw_storage, "");
    let clean_path = clean_rel_path(&q.path);
    let lookup_path = if clean_path.is_empty() {
        "/".to_owned()
    } else {
        format!("/{clean_path}")
    };

    let current = match state
        .services
        .filemanager
        .stat(&storage, &lookup_path)
        .await
    {
        Ok(f) => f,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, format!("目录不存在: {e}")),
    };
    let listing = match state
        .services
        .filemanager
        .list_with_cache(&storage, &lookup_path, q.is_refresh())
        .await
    {
        Ok(list) => list,
        Err(e) => return api_err(StatusCode::BAD_GATEWAY, format!("读取目录失败: {e}")),
    };

    let mut folders: Vec<Value> = listing
        .entries
        .into_iter()
        .filter(|e| e.is_dir)
        .map(|f| {
            let child_path = if clean_path.is_empty() {
                f.name.clone()
            } else {
                format!("{clean_path}/{}", f.name)
            };
            json!({
                "id": f.id,
                "name": f.name,
                "path": child_path,
            })
        })
        .collect();
    folders.sort_by(|a, b| {
        let na = a["name"].as_str().unwrap_or("").to_ascii_lowercase();
        let nb = b["name"].as_str().unwrap_or("").to_ascii_lowercase();
        na.cmp(&nb)
    });

    let driver_type = resolve_cloud_driver(&state, &storage)
        .map(|d| d.kind().as_str().to_owned())
        .unwrap_or_else(|| "115".to_owned());

    api_ok(json!({
        "path": clean_path,
        "id": current.id,
        "driver_name": storage,
        "driver_type": driver_type,
        "cached": listing.cached,
        "cache_source": listing.cache_source,
        "folders": folders,
    }))
}

async fn delete_storage(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Response {
    let target = name.trim().to_owned();
    if target.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "storage name is required");
    }

    let mut cfg = state.config_snapshot();
    let mut removed_aliases: Vec<String> = vec![target.clone()];
    let mut removed_count = 0usize;

    cfg.plugins.instances.retain(|inst| {
        if inst.normalized_category() != "storage" {
            return true;
        }
        let id = inst.id.trim();
        let inst_name = inst.name.trim();
        let matches = (!id.is_empty() && id.eq_ignore_ascii_case(&target))
            || (!inst_name.is_empty() && inst_name.eq_ignore_ascii_case(&target));
        if matches {
            if !id.is_empty() && !removed_aliases.iter().any(|a| a.eq_ignore_ascii_case(id)) {
                removed_aliases.push(id.to_owned());
            }
            if !inst_name.is_empty()
                && !removed_aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(inst_name))
            {
                removed_aliases.push(inst_name.to_owned());
            }
            removed_count += 1;
            false
        } else {
            true
        }
    });

    if removed_count == 0 {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("未找到可删除的插件存储实例: {target}"),
        );
    }

    if let Err(e) = state.persist_config(None, cfg) {
        return api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("persist config failed: {e}"),
        );
    }

    for alias in &removed_aliases {
        state.drivers.unregister(alias);
        let _ = state.services.filemanager.clear_remote_cache(alias).await;
    }
    state.clear_non115_url_cache();
    state.emby_source_cache.retain(|_, (cached_src, _)| {
        let lower = cached_src.to_ascii_lowercase();
        !removed_aliases.iter().any(|alias| {
            let a = alias.to_ascii_lowercase();
            lower.starts_with(&format!("path:{a}:")) || lower.starts_with(&format!("pc:{a}:"))
        })
    });

    api_ok(json!({
        "deleted": target,
        "removed_config_instances": removed_count,
    }))
}

// =============================================================================
// File Manager Roots, List & Search
// =============================================================================

fn clean_rel_path(raw: &str) -> String {
    raw.trim().replace('\\', "/").trim_matches('/').to_owned()
}

fn format_managed_cloud_file(f: VfsFile, parent_rel: &str, parent_id: &str) -> Value {
    let rel_path = if !f.path.trim().is_empty() {
        clean_rel_path(&f.path)
    } else if parent_rel.is_empty() {
        f.name.clone()
    } else {
        format!("{parent_rel}/{}", f.name)
    };
    let pid = if !f.parent_id.trim().is_empty() {
        f.parent_id
    } else {
        parent_id.to_owned()
    };
    let modified_at = f.modified_at.map(|dt| dt.timestamp()).unwrap_or(0);
    json!({
        "id": f.id,
        "name": f.name,
        "path": rel_path,
        "parent_id": pid,
        "is_dir": f.is_dir,
        "size": f.size,
        "modified_at": modified_at,
        "pick_code": f.pick_code,
        "sha1": f.sha1,
    })
}

/// Known QR-scanned 115 terminal/app labels in longest-first order (1:1 with Go `gcfg.Strip115CookieAppSuffix`).
const KNOWN_115_APP_SUFFIXES: &[&str] = &[
    "115 Android",
    "115 iOS",
    "115 iPad",
    "115 客户端",
    "115 桌面端",
    "微信小程序",
    "支付宝小程序",
    "QAndroid",
    "Android",
    "网页版",
    "iOS",
    "TV",
];

fn extract_115_cookie_uid_loose(cookie: &str) -> String {
    for part in cookie.split(';') {
        if let Some((k, v)) = part.trim().split_once('=')
            && k.trim().eq_ignore_ascii_case("uid")
        {
            let raw = v.trim();
            if raw.is_empty() {
                continue;
            }
            let head = raw.split('_').next().unwrap_or("").trim();
            if !head.is_empty() {
                return head.to_owned();
            }
        }
    }
    String::new()
}

fn strip_115_cookie_app_suffix(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_lowercase();
    for suffix in KNOWN_115_APP_SUFFIXES {
        let lower_suffix = suffix.to_lowercase();
        if !lower.ends_with(&lower_suffix) {
            continue;
        }
        let prefix_len = trimmed.len().saturating_sub(suffix.len());
        if prefix_len == 0 || !trimmed.is_char_boundary(prefix_len) {
            continue;
        }
        let before = &trimmed[..prefix_len];
        if !before.ends_with(' ') && !before.ends_with('\t') {
            continue;
        }
        let cleaned = before.trim();
        if !cleaned.is_empty() {
            return cleaned.to_owned();
        }
    }
    trimmed.to_owned()
}

#[derive(Debug, Clone)]
struct Logical115AccountSummary {
    id: String,
    name: String,
    primary_raw_name: String,
    role: &'static str,
    uid: String,
    cookie_count: usize,
    raw_names: Vec<String>,
    aliases: Vec<String>,
}

/// Deduplicate active main + guest 115 cookies by 115 UID (1:1 with Go `Config.LogicalAll115Accounts`).
/// If the same UID appears in both main and guest cookies, it is represented once under `"admin"`.
fn logical_all_115_accounts(cfg: &HexgateConfig) -> Vec<Logical115AccountSummary> {
    struct Slot<'a> {
        entry: &'a hexgate_core::config::CookieAccount,
        role: &'static str,
        all_idx: usize,
        main_idx: Option<usize>,
        guest_idx: Option<usize>,
    }

    let mut slots: Vec<Slot<'_>> =
        Vec::with_capacity(cfg.cookies.main_cookies.len() + cfg.cookies.guest_cookies.len());
    let mut active_idx = 0usize;
    for (i, entry) in cfg.cookies.main_cookies.iter().enumerate() {
        if !entry.enabled || entry.cookie.trim().is_empty() {
            continue;
        }
        slots.push(Slot {
            entry,
            role: "admin",
            all_idx: active_idx,
            main_idx: Some(i),
            guest_idx: None,
        });
        active_idx += 1;
    }
    for (i, entry) in cfg.cookies.guest_cookies.iter().enumerate() {
        if !entry.enabled || entry.cookie.trim().is_empty() {
            continue;
        }
        slots.push(Slot {
            entry,
            role: "guest",
            all_idx: active_idx,
            main_idx: None,
            guest_idx: Some(i),
        });
        active_idx += 1;
    }

    if slots.is_empty() {
        return Vec::new();
    }

    struct GroupBuilder {
        id: String,
        role: &'static str,
        uid: String,
        cookie_count: usize,
        first_main_idx: Option<usize>,
        first_guest_idx: Option<usize>,
        raw_names: Vec<String>,
        aliases: Vec<String>,
        alias_set: HashSet<String>,
    }

    fn add_alias(gb: &mut GroupBuilder, value: &str) {
        let v = value.trim();
        if v.is_empty() {
            return;
        }
        if gb.alias_set.insert(v.to_lowercase()) {
            gb.aliases.push(v.to_owned());
        }
    }

    let mut groups: Vec<GroupBuilder> = Vec::with_capacity(slots.len());
    let mut by_uid: HashMap<String, usize> = HashMap::new();

    for slot in &slots {
        let uid = extract_115_cookie_uid_loose(&slot.entry.cookie);
        if !uid.is_empty()
            && let Some(&gidx) = by_uid.get(&uid)
        {
            let existing = &mut groups[gidx];
            existing.cookie_count += 1;
            let raw = slot.entry.name.trim();
            if !raw.is_empty() {
                existing.raw_names.push(raw.to_owned());
                add_alias(existing, raw);
            }
            add_alias(existing, &format!("cookie:{}", slot.all_idx));
            if let Some(midx) = slot.main_idx {
                add_alias(existing, &format!("cookie:{midx}"));
                add_alias(existing, &format!("cookie#{}", midx + 1));
            }
            continue;
        }

        let id = if !uid.is_empty() {
            format!("cookie:uid:{uid}")
        } else {
            format!("cookie:{}", slot.all_idx)
        };
        let mut gb = GroupBuilder {
            id: id.clone(),
            role: slot.role,
            uid: uid.clone(),
            cookie_count: 1,
            first_main_idx: slot.main_idx,
            first_guest_idx: slot.guest_idx,
            raw_names: Vec::new(),
            aliases: Vec::new(),
            alias_set: HashSet::new(),
        };
        let raw = slot.entry.name.trim();
        if !raw.is_empty() {
            gb.raw_names.push(raw.to_owned());
            add_alias(&mut gb, raw);
        }
        add_alias(&mut gb, &id);
        add_alias(&mut gb, &format!("cookie:{}", slot.all_idx));
        if let Some(midx) = slot.main_idx {
            add_alias(&mut gb, &format!("cookie:{midx}"));
            add_alias(&mut gb, &format!("cookie#{}", midx + 1));
            add_alias(&mut gb, &format!("admin#{}", slot.all_idx + 1));
            if raw.is_empty() {
                add_alias(&mut gb, &format!("主账号 #{}", midx + 1));
            }
        }
        if let Some(gidx) = slot.guest_idx {
            add_alias(&mut gb, &format!("guest#{}", gidx + 1));
            if raw.is_empty() {
                add_alias(&mut gb, &format!("客号 #{}", gidx + 1));
                add_alias(&mut gb, &format!("游客账号 #{}", gidx + 1));
            }
        }
        if !uid.is_empty() {
            add_alias(&mut gb, &format!("uid:{uid}"));
            add_alias(&mut gb, &format!("cookie:uid:{uid}"));
            by_uid.insert(uid, groups.len());
        }
        groups.push(gb);
    }

    // Include disabled sibling cookie names sharing the same UID as aliases
    for entry in cfg
        .cookies
        .main_cookies
        .iter()
        .chain(cfg.cookies.guest_cookies.iter())
    {
        if entry.enabled && !entry.cookie.trim().is_empty() {
            continue;
        }
        let uid = extract_115_cookie_uid_loose(&entry.cookie);
        if uid.is_empty() {
            continue;
        }
        if let Some(&gidx) = by_uid.get(&uid) {
            let gb = &mut groups[gidx];
            let raw = entry.name.trim();
            if !raw.is_empty() {
                add_alias(gb, raw);
                let stripped = strip_115_cookie_app_suffix(raw);
                if !stripped.is_empty() {
                    add_alias(gb, &stripped);
                }
            }
        }
    }

    let mut role_counts: HashMap<&'static str, usize> = HashMap::new();
    let mut name_role_counts: HashMap<String, usize> = HashMap::new();
    let mut stripped_names: Vec<String> = Vec::with_capacity(groups.len());
    let mut raw_primary_names: Vec<String> = Vec::with_capacity(groups.len());
    let mut legacy_group_aliases: Vec<Option<String>> = Vec::with_capacity(groups.len());

    for gb in &groups {
        let rc = role_counts.entry(gb.role).or_insert(0);
        *rc += 1;
        let role_idx = *rc;
        let raw_primary = gb.raw_names.first().cloned().unwrap_or_default();
        let (candidate, legacy_alias) = {
            let s = strip_115_cookie_app_suffix(&raw_primary);
            if !s.is_empty() {
                (s, None)
            } else if gb.role == "guest" {
                let slot_num = gb.first_guest_idx.map(|i| i + 1).unwrap_or(role_idx);
                (
                    format!("客号 #{slot_num}"),
                    Some(format!("访客账号 #{role_idx}")),
                )
            } else {
                let slot_num = gb.first_main_idx.map(|i| i + 1).unwrap_or(role_idx);
                (
                    format!("主账号 #{slot_num}"),
                    Some(format!("管理员账号 #{role_idx}")),
                )
            }
        };
        *name_role_counts
            .entry(format!("{}:{}", gb.role, candidate.to_lowercase()))
            .or_insert(0) += 1;
        stripped_names.push(candidate);
        raw_primary_names.push(raw_primary);
        legacy_group_aliases.push(legacy_alias);
    }

    let mut out = Vec::with_capacity(groups.len());
    for (i, mut gb) in groups.into_iter().enumerate() {
        let mut display_name = stripped_names[i].clone();
        let collision_key = format!("{}:{}", gb.role, display_name.to_lowercase());
        if name_role_counts.get(&collision_key).copied().unwrap_or(0) > 1 {
            if !raw_primary_names[i].is_empty()
                && !raw_primary_names[i].eq_ignore_ascii_case(&display_name)
            {
                display_name = raw_primary_names[i].clone();
            } else if !gb.uid.is_empty() {
                display_name = format!("{display_name} (UID {})", gb.uid);
            }
        }
        let primary_raw = if raw_primary_names[i].is_empty() {
            display_name.clone()
        } else {
            raw_primary_names[i].clone()
        };
        add_alias(&mut gb, &display_name);
        add_alias(&mut gb, &primary_raw);
        if let Some(ref legacy) = legacy_group_aliases[i] {
            add_alias(&mut gb, legacy);
        }
        out.push(Logical115AccountSummary {
            id: gb.id,
            name: display_name,
            primary_raw_name: primary_raw,
            role: gb.role,
            uid: gb.uid,
            cookie_count: gb.cookie_count,
            raw_names: gb.raw_names,
            aliases: gb.aliases,
        });
    }
    out
}

fn is_115_storage_type(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "115" | "p115" | "115open" | "p115open" | "dual115"
    )
}

fn normalize_storage_plugin_type(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "alist" | "openlist" => "openlist".to_owned(),
        "webdav" => "webdav".to_owned(),
        "115" | "p115" => "115".to_owned(),
        "aliyun" | "alipan" | "aliyunpan" => "alipan".to_owned(),
        "pan123" | "123pan" => "123pan".to_owned(),
        "189" | "cloud189" | "tianyi" => "cloud189".to_owned(),
        "guangya" | "guangyapan" | "cloud139" | "139" => "guangyapan".to_owned(),
        other => other.to_owned(),
    }
}

async fn files_roots(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cfg = state.config_snapshot();
    let local_roots: Vec<Value> = state
        .services
        .filemanager
        .local()
        .roots()
        .into_iter()
        .map(|r| json!({ "name": r.name }))
        .collect();

    let mut accounts_115 = Vec::new();
    let mut cloud_storages = Vec::new();
    let mut seen_keys = HashSet::new();

    // 1. Deduplicated logical 115 accounts (main + guest grouped by 115 UID, matching Go)
    let logical_115 = logical_all_115_accounts(&cfg);
    for acc in &logical_115 {
        seen_keys.insert(acc.id.to_lowercase());
        seen_keys.insert(acc.name.to_lowercase());
        seen_keys.insert(acc.primary_raw_name.to_lowercase());
        for raw in &acc.raw_names {
            seen_keys.insert(raw.to_lowercase());
        }
        for alias in &acc.aliases {
            seen_keys.insert(alias.to_lowercase());
        }
        accounts_115.push(json!({
            "id": acc.id,
            "name": acc.name,
            "role": acc.role,
            "uid": acc.uid,
            "cookie_count": acc.cookie_count,
            "aliases": acc.aliases,
        }));
        cloud_storages.push(json!({
            "id": acc.id,
            "name": acc.name,
            "driver_name": acc.name,
            "role": acc.role,
            "type": "115",
            "uid": acc.uid,
            "cookie_count": acc.cookie_count,
            "aliases": acc.aliases,
        }));
    }

    // 2. Configured non-115 storage plugin instances (NEVER list the "115" plugin twice)
    let mut has_115_entry = !accounts_115.is_empty();
    for inst in cfg
        .plugins
        .instances
        .iter()
        .filter(|i| i.enabled && i.normalized_category() == "storage")
    {
        if is_115_storage_type(&inst.plugin_type) {
            continue;
        }
        let raw_id = inst.id.trim();
        let raw_name = inst.name.trim();
        let name = if !raw_name.is_empty() {
            raw_name.to_owned()
        } else if !raw_id.is_empty() {
            raw_id.to_owned()
        } else {
            continue;
        };
        let storage_id = format!("storage:{name}");
        if !seen_keys.insert(storage_id.to_lowercase()) {
            continue;
        }
        seen_keys.insert(name.to_lowercase());
        if !raw_id.is_empty() {
            seen_keys.insert(raw_id.to_lowercase());
            seen_keys.insert(format!("storage:{raw_id}").to_lowercase());
        }
        let norm_type = normalize_storage_plugin_type(&inst.plugin_type);
        cloud_storages.push(json!({
            "id": storage_id,
            "name": name,
            "driver_name": name,
            "type": norm_type,
            "base_url": inst.base_url,
            "stream_mode": inst.stream_mode,
        }));
    }

    // 3. Any remaining runtime-only drivers (skipping Local, already-seen plugin aliases,
    //    and duplicate 115 drivers once 115 accounts or a 115 entry already exist).
    let runtime_drivers = state.drivers.list();
    for drv in &runtime_drivers {
        if drv.kind == VfsKind::Local {
            continue;
        }
        let is_115 =
            matches!(drv.kind, VfsKind::P115 | VfsKind::P115Open) || is_115_storage_type(&drv.name);
        if is_115 {
            if has_115_entry {
                continue;
            }
            has_115_entry = true;
        }
        let norm_name = normalize_storage_id(&drv.name);
        if norm_name.is_empty() {
            continue;
        }
        let low = norm_name.to_lowercase();
        if seen_keys.contains(&low) || seen_keys.contains(&format!("storage:{low}")) {
            continue;
        }
        seen_keys.insert(low);
        cloud_storages.push(json!({
            "id": if is_115 { norm_name.to_owned() } else { format!("storage:{norm_name}") },
            "name": norm_name,
            "driver_name": norm_name,
            "type": drv.kind.as_str(),
        }));
    }

    api_ok(json!({
        "local_roots": local_roots,
        "accounts_115": accounts_115,
        "cloud_storages": cloud_storages,
        "roots": runtime_drivers,
    }))
}

#[derive(Deserialize, Default)]
struct StoragePathQuery {
    #[serde(default)]
    storage: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    refresh: Option<String>,
    #[serde(default)]
    force_refresh: Option<String>,
}

fn parse_query_bool_opt(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"))
}

impl StoragePathQuery {
    fn effective_storage(&self) -> String {
        if !self.driver_name.trim().is_empty() {
            self.driver_name.trim().to_owned()
        } else if !self.storage.trim().is_empty() {
            self.storage.trim().to_owned()
        } else {
            String::new()
        }
    }

    fn is_refresh(&self) -> bool {
        parse_query_bool_opt(self.refresh.as_deref())
            || parse_query_bool_opt(self.force_refresh.as_deref())
    }
}

fn resolve_local_root_name(state: &AppState, requested: &str) -> String {
    let trimmed = requested.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    state
        .services
        .filemanager
        .local()
        .roots()
        .first()
        .map(|r| r.name.clone())
        .unwrap_or_default()
}

/// Determine whether a single-segment target token is a cloud directory ID rather than a relative
/// folder name (covering 115/123pan numeric IDs, Cloud189 negative root `-11`, Guangya UUIDs,
/// Aliyun/Alipan 24–64 char hex `file_id`s, and Alipan/Guangya `"root"`).
fn looks_like_cloud_dir_id(raw: &str, kind: Option<VfsKind>) -> bool {
    let t = raw.trim();
    if t.is_empty() || t.contains('/') || t.contains('\\') {
        return false;
    }
    if matches!(
        kind,
        Some(VfsKind::OpenList | VfsKind::WebDav | VfsKind::Local)
    ) {
        return false;
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(rest) = t.strip_prefix('-')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if Uuid::parse_str(t).is_ok() {
        return true;
    }
    if t.len() >= 24 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if t.eq_ignore_ascii_case("root") && matches!(kind, Some(VfsKind::Alipan | VfsKind::Guangya)) {
        return true;
    }
    false
}

/// Resolve cloud storage name consistently: strips `storage:` / `plugin:` prefixes and maps
/// logical 115 account IDs/aliases (`cookie:uid:...`, stripped display names) or plugin display
/// names to the active registered driver key.
fn resolve_managed_cloud_storage(
    state: &AppState,
    source: &str,
    driver_name: &str,
    storage: &str,
) -> String {
    let raw = if !driver_name.trim().is_empty() {
        driver_name.trim()
    } else if !storage.trim().is_empty() {
        storage.trim()
    } else {
        let src = source.trim();
        if src.is_empty() || src.eq_ignore_ascii_case("cloud") {
            "115"
        } else {
            src
        }
    };

    let clean = normalize_storage_id(raw).trim();
    if clean.is_empty() || clean.eq_ignore_ascii_case("cloud") {
        return "115".to_owned();
    }
    if state.drivers.get(clean).is_some() {
        return clean.to_owned();
    }
    if let Some(drv115) = state.pool115.driver_by_name(clean) {
        let acct = drv115.account_name().trim();
        if !acct.is_empty() {
            return acct.to_owned();
        }
        return clean.to_owned();
    }

    let cfg = state.config_snapshot();
    for acc in logical_all_115_accounts(&cfg) {
        let matched = acc.id.eq_ignore_ascii_case(clean)
            || acc.name.eq_ignore_ascii_case(clean)
            || acc.primary_raw_name.eq_ignore_ascii_case(clean)
            || (!acc.uid.is_empty() && acc.uid.eq_ignore_ascii_case(clean))
            || acc.aliases.iter().any(|a| a.eq_ignore_ascii_case(clean));
        if matched {
            for candidate in std::iter::once(acc.primary_raw_name.as_str())
                .chain(acc.raw_names.iter().map(String::as_str))
            {
                if state.pool115.driver_by_name(candidate).is_some()
                    || state.drivers.get(candidate).is_some()
                {
                    return candidate.to_owned();
                }
            }
            if !acc.uid.is_empty() {
                let uid_ref = format!("cookie:uid:{}", acc.uid);
                if let Some(drv115) = state.pool115.driver_by_name(&uid_ref) {
                    let acct = drv115.account_name().trim();
                    if !acct.is_empty() {
                        return acct.to_owned();
                    }
                    return uid_ref;
                }
            }
            return acc.primary_raw_name;
        }
    }

    for inst in &cfg.plugins.instances {
        if !inst.enabled || inst.normalized_category() != "storage" {
            continue;
        }
        let id = inst.id.trim();
        let name = inst.name.trim();
        if (!id.is_empty() && id.eq_ignore_ascii_case(clean))
            || (!name.is_empty() && name.eq_ignore_ascii_case(clean))
        {
            if !name.is_empty() && state.drivers.get(name).is_some() {
                return name.to_owned();
            }
            if !id.is_empty() && state.drivers.get(id).is_some() {
                return id.to_owned();
            }
            return if !name.is_empty() {
                name.to_owned()
            } else {
                id.to_owned()
            };
        }
    }

    clean.to_owned()
}

/// Unified driver resolution matching `FileManagerService::resolve_driver` (stripping `storage:` /
/// `plugin:` / `115:` prefixes, consulting `DriverRegistry`, `Pool115`, and logical 115 accounts).
fn resolve_cloud_driver(state: &AppState, storage_name: &str) -> Option<Arc<dyn StorageDriver>> {
    let resolved = resolve_managed_cloud_storage(state, "cloud", storage_name, "");
    let trimmed = resolved.trim();
    if trimmed.is_empty() {
        return state.drivers.default_115().or_else(|| {
            state
                .pool115
                .primary_driver()
                .map(|d| d as Arc<dyn StorageDriver>)
        });
    }
    if let Some(d) = state.drivers.get(trimmed) {
        return Some(d);
    }
    let clean = normalize_storage_id(trimmed);
    if clean != trimmed
        && let Some(d) = state.drivers.get(clean)
    {
        return Some(d);
    }
    let pool_name = clean
        .strip_prefix("115:")
        .or_else(|| clean.strip_prefix("p115:"))
        .or_else(|| clean.strip_prefix("P115:"))
        .unwrap_or(clean)
        .trim();
    if pool_name != clean
        && let Some(d) = state.drivers.get(pool_name)
    {
        return Some(d);
    }
    if clean.eq_ignore_ascii_case("115")
        || clean.eq_ignore_ascii_case("p115")
        || clean.eq_ignore_ascii_case("dual115")
        || clean.eq_ignore_ascii_case("115open")
    {
        return state.drivers.default_115().or_else(|| {
            state
                .pool115
                .primary_driver()
                .map(|d| d as Arc<dyn StorageDriver>)
        });
    }
    if let Some(d) = state.resolve_115_driver_strict(pool_name) {
        return Some(d as Arc<dyn StorageDriver>);
    }
    None
}

async fn files_list(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<StoragePathQuery>,
) -> Response {
    let raw_storage = q.effective_storage();
    if !q.query.trim().is_empty() && raw_storage.is_empty() {
        return match state
            .services
            .filemanager
            .search_all_drivers(&q.query, 50)
            .await
        {
            Ok(hits) => api_ok(
                json!({ "hits": hits, "files": hits.iter().map(|h| &h.entry).collect::<Vec<_>>() }),
            ),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }

    let storage = resolve_managed_cloud_storage(&state, "cloud", &raw_storage, "");
    let driver_kind = resolve_cloud_driver(&state, &storage).map(|d| d.kind());
    let path_trimmed = q.path.trim();
    let path = if path_trimmed.is_empty() {
        "/".to_owned()
    } else if looks_like_cloud_dir_id(path_trimmed, driver_kind) {
        path_trimmed.to_owned()
    } else {
        normalize_cloud_path(path_trimmed)
    };
    let listing = match state
        .services
        .filemanager
        .list_with_cache(&storage, &path, q.is_refresh())
        .await
    {
        Ok(l) => l,
        Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    };
    let query_lower = q.query.trim().to_ascii_lowercase();
    let files: Vec<VfsFile> = if query_lower.is_empty() {
        listing.entries
    } else {
        listing
            .entries
            .into_iter()
            .filter(|f| {
                f.name.to_ascii_lowercase().contains(&query_lower)
                    || f.path.to_ascii_lowercase().contains(&query_lower)
            })
            .collect()
    };
    api_ok(json!({
        "files": files,
        "cached": listing.cached,
        "cache_source": listing.cache_source,
        "current_id": listing.dir_id,
        "updated_at": listing.updated_at,
    }))
}

async fn files_list_scoped(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(source): Path<String>,
    Query(q): Query<StoragePathQuery>,
) -> Response {
    let src_lower = source.trim().to_ascii_lowercase();

    // Cross-driver search via `/api/files/all/list?query=...` or `/api/files/search/list?query=...`
    if matches!(src_lower.as_str(), "all" | "search") && !q.query.trim().is_empty() {
        return match state
            .services
            .filemanager
            .search_all_drivers(&q.query, 50)
            .await
        {
            Ok(hits) => api_ok(json!({ "source": source, "hits": hits })),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }

    // Local multi-root file listing
    if src_lower == "local" {
        let root_name = resolve_local_root_name(&state, &q.root);
        return match state
            .services
            .filemanager
            .local()
            .list(&root_name, &q.path, &q.query)
        {
            Ok(entries) => {
                let files: Vec<Value> = entries
                    .into_iter()
                    .map(|e| {
                        json!({
                            "id": e.path,
                            "name": e.name,
                            "path": e.path,
                            "is_dir": e.is_dir,
                            "size": e.size,
                            "modified_at": e.modified_at,
                        })
                    })
                    .collect();
                api_ok(json!({ "source": "local", "root": root_name, "files": files }))
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    // Cloud / 115 / named driver listing (with optional `?query=` filter)
    let storage = resolve_managed_cloud_storage(&state, &source, &q.driver_name, &q.storage);
    let driver_opt = resolve_cloud_driver(&state, &storage);
    let driver_kind = driver_opt.as_ref().map(|d| d.kind());
    let path_trimmed = q.path.trim();
    let is_raw_dir_id = looks_like_cloud_dir_id(path_trimmed, driver_kind);
    let clean_path = if is_raw_dir_id {
        String::new()
    } else {
        clean_rel_path(path_trimmed)
    };
    let lookup_path = if is_raw_dir_id {
        path_trimmed.to_owned()
    } else if clean_path.is_empty() {
        "/".to_owned()
    } else {
        format!("/{clean_path}")
    };

    let listing = match state
        .services
        .filemanager
        .list_with_cache(&storage, &lookup_path, q.is_refresh())
        .await
    {
        Ok(list) => list,
        Err(e) => return api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    };

    let query_lower = q.query.trim().to_ascii_lowercase();
    let mut files: Vec<VfsFile> = if query_lower.is_empty() {
        listing.entries
    } else {
        listing
            .entries
            .into_iter()
            .filter(|f| {
                f.name.to_ascii_lowercase().contains(&query_lower)
                    || f.path.to_ascii_lowercase().contains(&query_lower)
            })
            .collect()
    };
    files.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });

    let formatted: Vec<Value> = files
        .into_iter()
        .map(|f| format_managed_cloud_file(f, &clean_path, &listing.dir_id))
        .collect();
    let storage_type = driver_opt
        .map(|d| d.kind().as_str().to_owned())
        .unwrap_or_else(|| "115".to_owned());

    api_ok(json!({
        "source": source,
        "driver_name": storage,
        "storage_type": storage_type,
        "current_id": listing.dir_id,
        "cached": listing.cached,
        "cache_source": listing.cache_source,
        "updated_at": listing.updated_at,
        "files": formatted,
    }))
}

#[derive(Deserialize, Default)]
struct ClearCacheQuery {
    #[serde(default)]
    storage: String,
    #[serde(default)]
    driver_name: String,
}

async fn files_clear_cache(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ClearCacheQuery>,
    body: Bytes,
) -> Response {
    let body_q: ClearCacheQuery = serde_json::from_slice(&body).unwrap_or_default();
    let raw_storage = if !q.driver_name.trim().is_empty() {
        q.driver_name.trim().to_owned()
    } else if !q.storage.trim().is_empty() {
        q.storage.trim().to_owned()
    } else if !body_q.driver_name.trim().is_empty() {
        body_q.driver_name.trim().to_owned()
    } else if !body_q.storage.trim().is_empty() {
        body_q.storage.trim().to_owned()
    } else {
        "115".to_owned()
    };
    let storage = resolve_managed_cloud_storage(&state, "cloud", &raw_storage, "");
    let canonical_storage = state
        .services
        .filemanager
        .resolve_canonical_driver_key(&storage);

    match state
        .services
        .filemanager
        .clear_remote_cache(&storage)
        .await
    {
        Ok(cleared) => api_ok(json!({
            "ok": true,
            "storage": canonical_storage,
            "cleared": cleared,
            "message": format!("已清除存储「{canonical_storage}」的目录缓存"),
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct TransferLogsQuery {
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

async fn list_file_transfer_logs(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<TransferLogsQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let has_filter = q.path.as_deref().is_some_and(|s| !s.trim().is_empty())
        || q.status.as_deref().is_some_and(|s| !s.trim().is_empty());

    if has_filter {
        let page = q.page.unwrap_or(1).max(1);
        let offset = (page - 1) * limit;
        return match state
            .store
            .query_transfer_logs(&TransferLogQuery {
                path: q.path,
                status: q.status,
                page: Some(page),
                limit: Some(limit.min(200)),
            })
            .await
        {
            Ok((logs, total)) => api_ok(json!({
                "logs": logs,
                "items": logs,
                "data": logs,
                "total": total,
                "limit": limit.min(200),
                "offset": offset,
            })),
            Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    let offset = q
        .offset
        .unwrap_or_else(|| q.page.map(|p| (p.max(1) - 1) * limit).unwrap_or(0))
        .max(0);
    match state.store.list_transfer_logs(limit, offset).await {
        Ok(logs) => {
            let total = state
                .store
                .query_transfer_logs(&TransferLogQuery {
                    page: Some(1),
                    limit: Some(1),
                    ..Default::default()
                })
                .await
                .map(|(_, t)| t)
                .unwrap_or(logs.len() as i64);
            api_ok(json!({
                "logs": logs,
                "items": logs,
                "data": logs,
                "total": total,
                "limit": limit,
                "offset": offset,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// File Mutations (mkdir, rename, move, copy, delete) — Go & Rust Field Compat
// =============================================================================

#[derive(Deserialize)]
struct MkdirReq {
    #[serde(default)]
    storage: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    parent_id: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    name: String,
}

async fn files_mkdir(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<MkdirReq>,
) -> Response {
    let source = if !req.root.trim().is_empty() {
        "local"
    } else {
        "cloud"
    };
    files_mkdir_inner(&state, source, req).await
}

async fn files_mkdir_scoped(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(source): Path<String>,
    Json(req): Json<MkdirReq>,
) -> Response {
    files_mkdir_inner(&state, &source, req).await
}

async fn files_mkdir_inner(state: &AppState, source: &str, req: MkdirReq) -> Response {
    if source.trim().eq_ignore_ascii_case("local") {
        let root = resolve_local_root_name(state, &req.root);
        let (parent, name) = if !req.name.trim().is_empty() {
            (req.path.clone(), req.name.trim().to_owned())
        } else {
            let clean = clean_rel_path(&req.path);
            match clean.rsplit_once('/') {
                Some((p, n)) => (p.to_owned(), n.to_owned()),
                None => (String::new(), clean),
            }
        };
        return match state
            .services
            .filemanager
            .local()
            .mkdir(&root, &parent, &name)
        {
            Ok(()) => {
                state.emit_system_log(
                    "info",
                    "file",
                    format!("已在本地「{root}」新建目录「{name}」"),
                    None,
                );
                api_ok(json!({ "ok": true, "message": "新建目录完成" }))
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    let storage = resolve_managed_cloud_storage(state, source, &req.driver_name, &req.storage);
    let driver_opt = resolve_cloud_driver(state, &storage);
    let driver_kind = driver_opt.as_ref().map(|d| d.kind());

    // Direct parent dir-ID mkdir (supports explicit `parent_id`, OR non-slash cloud dir IDs in
    // `path` such as Aliyun 40-char hex IDs, Guangya UUIDs, or Cloud189 `-11`), routed cleanly
    // through `resolve_cloud_driver` (never bypassing driver/storage: resolution).
    let direct_parent_id = if !req.parent_id.trim().is_empty()
        && !req.name.trim().is_empty()
        && req.path.trim().is_empty()
    {
        let pid = req.parent_id.trim();
        if pid == "0" && matches!(driver_kind, Some(VfsKind::OpenList | VfsKind::WebDav)) {
            Some("/".to_owned())
        } else {
            Some(pid.to_owned())
        }
    } else if req.parent_id.trim().is_empty()
        && !req.name.trim().is_empty()
        && looks_like_cloud_dir_id(req.path.trim(), driver_kind)
    {
        Some(req.path.trim().to_owned())
    } else {
        None
    };

    if let Some(parent_id) = direct_parent_id {
        let Some(driver) = driver_opt else {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("storage driver not found: {storage}"),
            );
        };
        return match driver.mkdir(&parent_id, req.name.trim()).await {
            Ok(id) => {
                let _ = state
                    .services
                    .filemanager
                    .clear_remote_cache(&storage)
                    .await;
                state.emit_system_log(
                    "info",
                    "file",
                    format!("已在存储「{storage}」新建目录「{}」", req.name.trim()),
                    None,
                );
                api_ok(json!({ "id": id, "ok": true, "message": "新建目录完成" }))
            }
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }

    let target_path = if !req.name.trim().is_empty() {
        let base = clean_rel_path(&req.path);
        if base.is_empty() {
            format!("/{}", req.name.trim())
        } else {
            format!("/{}/{}", base, req.name.trim())
        }
    } else {
        normalize_cloud_path(&req.path)
    };

    match state
        .services
        .filemanager
        .mkdir(&storage, &target_path)
        .await
    {
        Ok(id) => {
            let _ = state
                .services
                .filemanager
                .clear_remote_cache(&storage)
                .await;
            state.emit_system_log(
                "info",
                "file",
                format!("已在存储「{storage}」新建目录「{target_path}」"),
                None,
            );
            api_ok(json!({ "id": id, "ok": true, "message": "新建目录完成" }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct RenameReq {
    #[serde(default)]
    storage: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    file_id: String,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    path: String,
    #[serde(default, alias = "name")]
    new_name: String,
}

async fn files_rename(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<RenameReq>,
) -> Response {
    let source = if !req.root.trim().is_empty() {
        "local"
    } else {
        "cloud"
    };
    files_rename_inner(&state, source, req).await
}

async fn files_rename_scoped(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(source): Path<String>,
    Json(req): Json<RenameReq>,
) -> Response {
    files_rename_inner(&state, &source, req).await
}

async fn files_rename_inner(state: &AppState, source: &str, req: RenameReq) -> Response {
    let new_name = req.new_name.trim();
    if new_name.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "新名称不能为空");
    }
    if source.trim().eq_ignore_ascii_case("local") {
        let root = resolve_local_root_name(state, &req.root);
        return match state
            .services
            .filemanager
            .local()
            .rename(&root, &req.path, new_name)
        {
            Ok(()) => {
                state.emit_system_log(
                    "info",
                    "file",
                    format!("已将本地「{}」重命名为「{new_name}」", req.path),
                    None,
                );
                api_ok(json!({ "ok": true, "message": "重命名完成" }))
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    let storage = resolve_managed_cloud_storage(state, source, &req.driver_name, &req.storage);
    let target_id = if !req.file_id.trim().is_empty() {
        req.file_id.trim().to_owned()
    } else if let Some(first) = req.ids.iter().find(|s| !s.trim().is_empty()) {
        first.trim().to_owned()
    } else if !req.path.trim().is_empty() {
        normalize_cloud_path(&req.path)
    } else {
        return api_err(StatusCode::BAD_REQUEST, "未选择要重命名的文件");
    };

    match state
        .services
        .filemanager
        .rename(&storage, &target_id, new_name)
        .await
    {
        Ok(()) => {
            let _ = state
                .services
                .filemanager
                .clear_remote_cache(&storage)
                .await;
            state.emit_system_log(
                "info",
                "file",
                format!("已将存储「{storage}」中的项目重命名为「{new_name}」"),
                None,
            );
            api_ok(json!({ "ok": true, "message": "重命名完成" }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct MoveCopyReq {
    #[serde(default)]
    storage: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    file_ids: Vec<String>,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default, alias = "target_dir", alias = "destination")]
    target_dir_id: String,
}

impl MoveCopyReq {
    fn cloud_refs(&self) -> Vec<String> {
        let from_ids: Vec<String> = if !self.file_ids.is_empty() {
            self.file_ids.clone()
        } else {
            self.ids.clone()
        };
        let clean_ids: Vec<String> = from_ids
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if !clean_ids.is_empty() {
            return clean_ids;
        }
        self.paths
            .iter()
            .map(|p| normalize_cloud_path(p))
            .filter(|p| !p.is_empty() && p != "/")
            .collect()
    }
}

async fn files_move(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<MoveCopyReq>,
) -> Response {
    let source = if !req.root.trim().is_empty() {
        "local"
    } else {
        "cloud"
    };
    files_transfer_inner(&state, source, req, true).await
}

async fn files_move_scoped(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(source): Path<String>,
    Json(req): Json<MoveCopyReq>,
) -> Response {
    files_transfer_inner(&state, &source, req, true).await
}

async fn files_copy(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<MoveCopyReq>,
) -> Response {
    let source = if !req.root.trim().is_empty() {
        "local"
    } else {
        "cloud"
    };
    files_transfer_inner(&state, source, req, false).await
}

async fn files_copy_scoped(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(source): Path<String>,
    Json(req): Json<MoveCopyReq>,
) -> Response {
    files_transfer_inner(&state, &source, req, false).await
}

async fn files_transfer_inner(
    state: &AppState,
    source: &str,
    req: MoveCopyReq,
    is_move: bool,
) -> Response {
    let action_cn = if is_move { "移动" } else { "复制" };
    if source.trim().eq_ignore_ascii_case("local") {
        let root = resolve_local_root_name(state, &req.root);
        let paths = if !req.paths.is_empty() {
            req.paths.clone()
        } else {
            req.file_ids.clone()
        };
        if paths.is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "未选择文件");
        }
        let res = if is_move {
            state
                .services
                .filemanager
                .local()
                .move_paths(&root, &paths, &req.target_dir_id)
        } else {
            state
                .services
                .filemanager
                .local()
                .copy(&root, &paths, &req.target_dir_id)
        };
        return match res {
            Ok(()) => {
                state.emit_system_log(
                    "info",
                    "file",
                    format!(
                        "已将本地 {} 个项目{action_cn}至「{}」",
                        paths.len(),
                        req.target_dir_id
                    ),
                    None,
                );
                api_ok(json!({ "ok": true, "message": format!("{action_cn}完成") }))
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    let storage = resolve_managed_cloud_storage(state, source, &req.driver_name, &req.storage);
    let refs = req.cloud_refs();
    if refs.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "未选择文件");
    }
    let driver_opt = resolve_cloud_driver(state, &storage);
    let driver_kind = driver_opt.as_ref().map(|d| d.kind());
    let raw_target = req.target_dir_id.trim();
    let target_dir = if raw_target.is_empty()
        || raw_target == "/"
        || (raw_target == "0" && matches!(driver_kind, Some(VfsKind::OpenList | VfsKind::WebDav)))
    {
        if let Some(ref drv) = driver_opt
            && matches!(
                drv.kind(),
                VfsKind::Alipan | VfsKind::Cloud189 | VfsKind::Guangya
            )
        {
            match drv.get_dir_by_path("/").await {
                Ok(root) if !root.id.trim().is_empty() => root.id,
                _ => "/".to_owned(),
            }
        } else {
            "/".to_owned()
        }
    } else if raw_target.contains('/') || raw_target.starts_with('/') {
        normalize_cloud_path(raw_target)
    } else if looks_like_cloud_dir_id(raw_target, driver_kind) {
        // Cloud directory IDs (115/123pan numeric, Cloud189 `-11`, Aliyun hex, Guangya UUID,
        // Alipan/Guangya `root`) pass straight through without prepending `/`.
        raw_target.to_owned()
    } else {
        format!("/{raw_target}")
    };

    let res = if is_move {
        state
            .services
            .filemanager
            .move_files(&storage, &refs, &target_dir)
            .await
    } else {
        state
            .services
            .filemanager
            .copy_files(&storage, &refs, &target_dir)
            .await
    };
    match res {
        Ok(()) => {
            let _ = state
                .services
                .filemanager
                .clear_remote_cache(&storage)
                .await;
            state.emit_system_log(
                "info",
                "file",
                format!(
                    "已将存储「{storage}」中的 {} 个项目{action_cn}至「{target_dir}」",
                    refs.len()
                ),
                None,
            );
            api_ok(json!({ "ok": true, "message": format!("{action_cn}完成") }))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DeleteFilesReq {
    #[serde(default)]
    storage: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    file_ids: Vec<String>,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    immediate: Option<bool>,
    #[serde(default)]
    reason: String,
}

async fn files_delete(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<DeleteFilesReq>,
) -> Response {
    let source = if !req.root.trim().is_empty() {
        "local"
    } else {
        "cloud"
    };
    // Legacy `/api/files/delete` defaults to immediate=false unless specified, preserving recycle bin behavior.
    let immediate = req.immediate.unwrap_or(false);
    files_delete_inner(&state, source, req, immediate).await
}

async fn files_delete_scoped(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(source): Path<String>,
    Json(req): Json<DeleteFilesReq>,
) -> Response {
    // Go file manager `DELETE /api/files/{source}` deletes immediately unless caller explicitly asks for delayed mode.
    let immediate = req.immediate.unwrap_or(true);
    files_delete_inner(&state, &source, req, immediate).await
}

async fn files_delete_inner(
    state: &AppState,
    source: &str,
    req: DeleteFilesReq,
    immediate: bool,
) -> Response {
    if source.trim().eq_ignore_ascii_case("local") {
        let root = resolve_local_root_name(state, &req.root);
        let paths = if !req.paths.is_empty() {
            req.paths.clone()
        } else {
            req.file_ids.clone()
        };
        if paths.is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "未选择文件");
        }
        return match state.services.filemanager.local().delete(&root, &paths) {
            Ok(()) => {
                state.emit_system_log(
                    "info",
                    "file",
                    format!("已从本地「{root}」删除 {} 个项目", paths.len()),
                    None,
                );
                api_ok(json!({ "deleted": paths.len(), "message": "删除完成" }))
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    let storage = resolve_managed_cloud_storage(state, source, &req.driver_name, &req.storage);
    let refs: Vec<String> = {
        let primary = if !req.file_ids.is_empty() {
            req.file_ids
        } else {
            req.ids
        };
        let clean: Vec<String> = primary
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if !clean.is_empty() {
            clean
        } else {
            req.paths
                .into_iter()
                .map(|p| normalize_cloud_path(&p))
                .filter(|p| !p.is_empty() && p != "/")
                .collect()
        }
    };
    if refs.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "未选择文件");
    }

    if immediate {
        match state
            .services
            .filemanager
            .delete_immediate(&storage, &refs)
            .await
        {
            Ok(()) => {
                let _ = state
                    .services
                    .filemanager
                    .clear_remote_cache(&storage)
                    .await;
                state.emit_system_log(
                    "info",
                    "file",
                    format!("已从存储「{storage}」删除 {} 个项目", refs.len()),
                    None,
                );
                api_ok(json!({ "deleted": refs.len(), "message": "删除完成" }))
            }
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        }
    } else {
        let mut ids = Vec::new();
        for fid in &refs {
            if let Ok(id) = state
                .services
                .filemanager
                .schedule_deletion(&storage, fid, "", "", 0, &req.reason, 24)
                .await
            {
                ids.push(id);
            }
        }
        api_ok(json!({ "queued": ids, "message": "已加入延迟删除回收站" }))
    }
}

// =============================================================================
// Cross-Driver Streaming Bridge Copy (+ Progress & Cancel via runtime_tasks)
// =============================================================================

#[derive(Debug, Clone, Deserialize)]
struct SourceItemInput {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    size: i64,
    #[serde(default)]
    pick_code: String,
    #[serde(default)]
    sha1: String,
}

#[derive(Deserialize)]
struct BridgeCopyReq {
    // Direct Rust endpoint pair (optional)
    #[serde(default)]
    src: Option<TransferEndpoint>,
    #[serde(default)]
    dst: Option<TransferEndpoint>,
    #[serde(default)]
    is_dir: Option<bool>,
    #[serde(default, rename = "async", alias = "async_mode")]
    async_mode: bool,
    #[serde(default, rename = "move", alias = "move_source")]
    move_source: bool,
    // Go frontend file manager bridge-copy / bridge-move contract
    #[serde(default)]
    source: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    source_root: String,
    #[serde(default)]
    target_root: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    source_driver_name: String,
    #[serde(default)]
    target_driver_name: String,
    #[serde(default)]
    source_ids: Vec<String>,
    #[serde(default)]
    source_items: Vec<SourceItemInput>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    destination: String,
}

struct BridgePair {
    src: TransferEndpoint,
    dst: TransferEndpoint,
    is_dir: Option<bool>,
    is_download: bool,
    src_label: String,
    dst_label: String,
    item_path: String,
    src_cloud_storage: Option<String>,
    dst_cloud_storage: Option<String>,
}

fn endpoint_label(ep: &TransferEndpoint) -> (String, String, Option<String>) {
    match ep {
        TransferEndpoint::Local { root, path } => (format!("local:{root}"), path.clone(), None),
        TransferEndpoint::Cloud {
            storage,
            path,
            file_name,
            ..
        } => {
            let p = if !path.trim().is_empty() {
                path.clone()
            } else {
                file_name.clone()
            };
            (storage.clone(), p, Some(storage.clone()))
        }
    }
}

fn build_bridge_pairs(state: &AppState, req: &BridgeCopyReq) -> Result<Vec<BridgePair>, String> {
    if let (Some(src), Some(dst)) = (req.src.clone(), req.dst.clone()) {
        let is_download = matches!(
            (&src, &dst),
            (
                TransferEndpoint::Cloud { .. },
                TransferEndpoint::Local { .. }
            )
        );
        let (src_label, item_path, src_cloud_storage) = endpoint_label(&src);
        let (dst_label, _, dst_cloud_storage) = endpoint_label(&dst);
        return Ok(vec![BridgePair {
            src,
            dst,
            is_dir: req.is_dir,
            is_download,
            src_label,
            dst_label,
            item_path,
            src_cloud_storage,
            dst_cloud_storage,
        }]);
    }

    let src_local = req.source.trim().eq_ignore_ascii_case("local");
    let dst_local = req.target.trim().eq_ignore_ascii_case("local");
    if req.source.trim().is_empty() || req.target.trim().is_empty() {
        return Err("缺少 source 或 target 参数".into());
    }
    if src_local && dst_local {
        return Err("本地同来源复制请直接粘贴".into());
    }

    let mut pairs = Vec::new();
    match (src_local, dst_local) {
        (false, true) => {
            let src_storage = resolve_managed_cloud_storage(
                state,
                &req.source,
                &req.source_driver_name,
                &req.driver_name,
            );
            let dst_root = resolve_local_root_name(
                state,
                if !req.target_root.trim().is_empty() {
                    &req.target_root
                } else {
                    &req.root
                },
            );
            let dst_path = clean_rel_path(&req.destination);
            if !req.source_items.is_empty() {
                for item in &req.source_items {
                    let cloud_path = if !item.path.trim().is_empty() {
                        normalize_cloud_path(&item.path)
                    } else {
                        item.id.clone()
                    };
                    let item_path = cloud_path.clone();
                    pairs.push(BridgePair {
                        src: TransferEndpoint::Cloud {
                            storage: src_storage.clone(),
                            path: cloud_path,
                            pick_code: item.pick_code.clone(),
                            file_name: item.name.clone(),
                        },
                        dst: TransferEndpoint::Local {
                            root: dst_root.clone(),
                            path: dst_path.clone(),
                        },
                        is_dir: Some(item.is_dir),
                        is_download: true,
                        src_label: src_storage.clone(),
                        dst_label: format!("local:{dst_root}"),
                        item_path,
                        src_cloud_storage: Some(src_storage.clone()),
                        dst_cloud_storage: None,
                    });
                }
            } else {
                for id in &req.source_ids {
                    pairs.push(BridgePair {
                        src: TransferEndpoint::Cloud {
                            storage: src_storage.clone(),
                            path: id.clone(),
                            pick_code: String::new(),
                            file_name: String::new(),
                        },
                        dst: TransferEndpoint::Local {
                            root: dst_root.clone(),
                            path: dst_path.clone(),
                        },
                        is_dir: req.is_dir,
                        is_download: true,
                        src_label: src_storage.clone(),
                        dst_label: format!("local:{dst_root}"),
                        item_path: id.clone(),
                        src_cloud_storage: Some(src_storage.clone()),
                        dst_cloud_storage: None,
                    });
                }
            }
        }
        (true, false) => {
            let src_root = resolve_local_root_name(
                state,
                if !req.source_root.trim().is_empty() {
                    &req.source_root
                } else {
                    &req.root
                },
            );
            let dst_storage = resolve_managed_cloud_storage(
                state,
                &req.target,
                &req.target_driver_name,
                &req.driver_name,
            );
            let dst_path = if req.destination.trim().is_empty() {
                "/".to_owned()
            } else {
                normalize_cloud_path(&req.destination)
            };
            for p in &req.paths {
                let clean_p = clean_rel_path(p);
                pairs.push(BridgePair {
                    src: TransferEndpoint::Local {
                        root: src_root.clone(),
                        path: clean_p.clone(),
                    },
                    dst: TransferEndpoint::Cloud {
                        storage: dst_storage.clone(),
                        path: dst_path.clone(),
                        pick_code: String::new(),
                        file_name: String::new(),
                    },
                    is_dir: req.is_dir,
                    is_download: false,
                    src_label: format!("local:{src_root}"),
                    dst_label: dst_storage.clone(),
                    item_path: clean_p,
                    src_cloud_storage: None,
                    dst_cloud_storage: Some(dst_storage.clone()),
                });
            }
        }
        (false, false) => {
            let src_storage = resolve_managed_cloud_storage(
                state,
                &req.source,
                &req.source_driver_name,
                &req.driver_name,
            );
            let dst_storage = resolve_managed_cloud_storage(
                state,
                &req.target,
                &req.target_driver_name,
                &req.driver_name,
            );
            if src_storage.eq_ignore_ascii_case(&dst_storage) {
                return Err("同一存储内复制请直接粘贴".into());
            }
            let dst_path = if req.destination.trim().is_empty() {
                "/".to_owned()
            } else {
                normalize_cloud_path(&req.destination)
            };
            if !req.source_items.is_empty() {
                for item in &req.source_items {
                    let cloud_path = if !item.path.trim().is_empty() {
                        normalize_cloud_path(&item.path)
                    } else {
                        item.id.clone()
                    };
                    let item_path = cloud_path.clone();
                    pairs.push(BridgePair {
                        src: TransferEndpoint::Cloud {
                            storage: src_storage.clone(),
                            path: cloud_path,
                            pick_code: item.pick_code.clone(),
                            file_name: item.name.clone(),
                        },
                        dst: TransferEndpoint::Cloud {
                            storage: dst_storage.clone(),
                            path: dst_path.clone(),
                            pick_code: String::new(),
                            file_name: item.name.clone(),
                        },
                        is_dir: Some(item.is_dir),
                        is_download: false,
                        src_label: src_storage.clone(),
                        dst_label: dst_storage.clone(),
                        item_path,
                        src_cloud_storage: Some(src_storage.clone()),
                        dst_cloud_storage: Some(dst_storage.clone()),
                    });
                }
            } else {
                for id in &req.source_ids {
                    pairs.push(BridgePair {
                        src: TransferEndpoint::Cloud {
                            storage: src_storage.clone(),
                            path: id.clone(),
                            pick_code: String::new(),
                            file_name: String::new(),
                        },
                        dst: TransferEndpoint::Cloud {
                            storage: dst_storage.clone(),
                            path: dst_path.clone(),
                            pick_code: String::new(),
                            file_name: String::new(),
                        },
                        is_dir: req.is_dir,
                        is_download: false,
                        src_label: src_storage.clone(),
                        dst_label: dst_storage.clone(),
                        item_path: id.clone(),
                        src_cloud_storage: Some(src_storage.clone()),
                        dst_cloud_storage: Some(dst_storage.clone()),
                    });
                }
            }
        }
        (true, true) => unreachable!(),
    }

    if pairs.is_empty() {
        return Err("未选择源文件".into());
    }
    Ok(pairs)
}

async fn execute_bridge_copy_batch(
    state: AppState,
    task_id: String,
    pairs: Vec<BridgePair>,
    move_source: bool,
    cancel_tok: TransferCancelToken,
    handle: hexgate_upload::TaskHandle,
) -> BridgeCopyStatus {
    let staging_dir = state.data_dir().join(".tmp").join("bridge-staging");
    let total_files = pairs.len();
    handle.set_total(total_files, 0);

    let mut downloaded = 0usize;
    let mut uploaded = 0usize;
    let mut copied = 0usize;
    let mut rapid = 0usize;
    let mut existed = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut dirs_created = 0usize;
    let mut bytes_copied = 0u64;
    let mut source_deleted = false;
    let mut cancelled = false;
    let mut failures = Vec::new();
    let mut invalidated_storages: HashSet<String> = HashSet::new();

    for (idx, pair) in pairs.into_iter().enumerate() {
        if cancel_tok.is_cancelled() || handle.is_cancelled() {
            cancel_tok.cancel();
            cancelled = true;
            break;
        }
        let tid_cb = task_id.clone();
        let handle_cb = handle.clone();
        let cancel_cb = cancel_tok.clone();
        let progress_cb = move |p: TransferProgress| {
            if handle_cb.is_cancelled() {
                cancel_cb.cancel();
            }
            handle_cb.update_progress(
                idx + p.files_done,
                total_files.max(p.files_total),
                p.bytes_done,
                p.bytes_total,
                p.current_file.clone(),
                p.message.clone(),
            );
            if let Some(mut entry) = bridge_tasks().get_mut(&tid_cb) {
                entry.status.phase = p.phase;
                entry.status.current_file = p.current_file;
                entry.status.files_done = idx + p.files_done;
                entry.status.files_total = total_files.max(p.files_total);
                entry.status.bytes_done = p.bytes_done;
                entry.status.bytes_total = p.bytes_total;
                entry.status.message = p.message;
            }
        };

        let res = match (move_source, pair.is_dir) {
            (true, Some(is_dir)) => {
                state
                    .services
                    .filemanager
                    .bridge_move_item(
                        &pair.src,
                        is_dir,
                        &pair.dst,
                        Some(&staging_dir),
                        Some(&cancel_tok),
                        Some(progress_cb),
                    )
                    .await
            }
            (true, None) => {
                state
                    .services
                    .filemanager
                    .bridge_move(
                        &pair.src,
                        &pair.dst,
                        Some(&staging_dir),
                        Some(&cancel_tok),
                        Some(progress_cb),
                    )
                    .await
            }
            (false, Some(is_dir)) => {
                state
                    .services
                    .filemanager
                    .bridge_copy_item(
                        &pair.src,
                        is_dir,
                        &pair.dst,
                        Some(&staging_dir),
                        Some(&cancel_tok),
                        Some(progress_cb),
                    )
                    .await
            }
            (false, None) => {
                state
                    .services
                    .filemanager
                    .bridge_copy(
                        &pair.src,
                        &pair.dst,
                        Some(&staging_dir),
                        Some(&cancel_tok),
                        Some(progress_cb),
                    )
                    .await
            }
        };

        match res {
            Ok(r) => {
                copied += r.copied;
                rapid += r.rapid;
                existed += r.existed;
                skipped += r.skipped;
                failed += r.failed;
                dirs_created += r.dirs_created;
                bytes_copied = bytes_copied.saturating_add(r.bytes_copied);
                source_deleted = source_deleted || r.source_deleted;
                failures.extend(r.failures);
                let item_transferred = r.files_copied.max(r.copied + r.rapid);
                if pair.is_download {
                    downloaded += item_transferred;
                } else {
                    uploaded += item_transferred;
                }
                if let Some(dst_st) = pair.dst_cloud_storage {
                    invalidated_storages.insert(dst_st);
                }
                if move_source
                    && r.source_deleted
                    && let Some(src_st) = pair.src_cloud_storage
                {
                    invalidated_storages.insert(src_st);
                }

                let log_status = if r.cancelled {
                    "cancelled"
                } else if r.failed > 0
                    && item_transferred == 0
                    && r.existed == 0
                    && r.dirs_created == 0
                {
                    "failed"
                } else if r.failed > 0 {
                    "partial"
                } else {
                    "completed"
                };
                let _ = state
                    .store
                    .insert_transfer_log(&TransferLogRow {
                        id: 0,
                        path: pair.item_path.clone(),
                        src: pair.src_label.clone(),
                        dst: pair.dst_label.clone(),
                        status: log_status.to_owned(),
                        size: r.bytes_copied as i64,
                        created_at: String::new(),
                        updated_at: String::new(),
                    })
                    .await;

                if r.cancelled {
                    cancelled = true;
                    break;
                }
            }
            Err(e) => {
                failed += 1;
                failures.push(e.to_string());
                let _ = state
                    .store
                    .insert_transfer_log(&TransferLogRow {
                        id: 0,
                        path: pair.item_path.clone(),
                        src: pair.src_label.clone(),
                        dst: pair.dst_label.clone(),
                        status: "failed".to_owned(),
                        size: 0,
                        created_at: String::new(),
                        updated_at: String::new(),
                    })
                    .await;
            }
        }
    }

    for st in invalidated_storages {
        let _ = state.services.filemanager.clear_remote_cache(&st).await;
    }

    let op_cn = if move_source {
        "跨来源移动"
    } else {
        "跨来源复制"
    };
    let ended_at = Utc::now().to_rfc3339();
    let any_success = downloaded + uploaded + copied + rapid + existed + dirs_created > 0;
    let msg = if cancelled {
        format!("{op_cn}已取消")
    } else if failed > 0 {
        format!("{op_cn}完成，失败 {failed} 个")
    } else {
        format!("{op_cn}完成")
    };

    if cancelled {
        handle.mark_cancelled(&msg);
    } else if failed > 0 && !any_success {
        handle.fail(failures.join("; "));
    } else {
        handle.complete(&msg);
    }

    let final_status = if let Some(mut entry) = bridge_tasks().get_mut(&task_id) {
        entry.status.running = false;
        entry.finished_at = Some(Instant::now());
        entry.status.phase = if cancelled {
            "cancelled".into()
        } else if failed > 0 && !any_success {
            "failed".into()
        } else {
            "completed".into()
        };
        entry.status.files_done = downloaded + uploaded;
        entry.status.bytes_copied = bytes_copied;
        entry.status.downloaded = downloaded;
        entry.status.uploaded = uploaded;
        entry.status.copied = copied;
        entry.status.rapid = rapid;
        entry.status.existed = existed;
        entry.status.skipped = skipped;
        entry.status.failed = failed;
        entry.status.dirs_created = dirs_created;
        entry.status.source_deleted = source_deleted;
        entry.status.failures = failures.clone();
        entry.status.cancelled = cancelled;
        entry.status.message = msg.clone();
        entry.status.ended_at = Some(ended_at);
        entry.status.clone()
    } else {
        BridgeCopyStatus {
            task_id: task_id.clone(),
            running: false,
            bytes_copied,
            downloaded,
            uploaded,
            copied,
            rapid,
            existed,
            skipped,
            failed,
            dirs_created,
            source_deleted,
            failures,
            cancelled,
            message: msg.clone(),
            ended_at: Some(ended_at),
            ..Default::default()
        }
    };

    state.emit_system_log(
        if failed > 0 { "warn" } else { "info" },
        "file",
        format!(
            "{op_cn}结束：复制 {} 项、秒传 {} 项、已存在 {} 项、跳过 {} 项、新建目录 {} 个、失败 {} 项",
            final_status.copied,
            final_status.rapid,
            final_status.existed,
            final_status.skipped,
            final_status.dirs_created,
            final_status.failed
        ),
        Some(json!({
            "task_id": task_id,
            "move": move_source,
            "source_deleted": final_status.source_deleted,
            "cancelled": final_status.cancelled,
        })),
    );
    final_status
}

async fn run_bridge_transfer(state: AppState, req: BridgeCopyReq) -> Response {
    let pairs = match build_bridge_pairs(&state, &req) {
        Ok(p) => p,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e),
    };
    let move_source = req.move_source;
    let label = if move_source {
        "bridge-move"
    } else {
        "bridge-copy"
    };

    let task_id = format!("bridge_{}", &Uuid::now_v7().simple().to_string()[..12]);
    let handle = match state
        .runtime_tasks
        .start(&task_id, TaskKind::Upload, label, None)
    {
        Ok(h) => h,
        Err(e) => return api_err(StatusCode::CONFLICT, e.to_string()),
    };
    let cancel_tok = TransferCancelToken::new();
    let now_inst = Instant::now();
    let now_iso = Utc::now().to_rfc3339();
    prune_bridge_tasks_in(
        bridge_tasks(),
        now_inst,
        BRIDGE_COPY_FINISHED_TTL,
        MAX_BRIDGE_COPY_FINISHED_TASKS,
    );
    bridge_tasks().insert(
        task_id.clone(),
        BridgeCopyEntry {
            status: BridgeCopyStatus {
                task_id: task_id.clone(),
                running: true,
                phase: "starting".into(),
                files_total: pairs.len(),
                started_at: Some(now_iso),
                ..Default::default()
            },
            cancel: cancel_tok.clone(),
            created_at: now_inst,
            finished_at: None,
        },
    );
    if let Ok(mut g) = latest_bridge_id().lock() {
        *g = Some(task_id.clone());
    }

    if req.async_mode {
        let st = state.clone();
        let tid = task_id.clone();
        tokio::spawn(async move {
            let _ =
                execute_bridge_copy_batch(st, tid, pairs, move_source, cancel_tok, handle).await;
        });
        return api_ok(json!({
            "task_id": task_id,
            "running": true,
            "message": if move_source { "跨来源移动任务已启动" } else { "跨来源复制任务已启动" },
        }));
    }

    let result = execute_bridge_copy_batch(
        state,
        task_id.clone(),
        pairs,
        move_source,
        cancel_tok,
        handle,
    )
    .await;
    let any_success = result.downloaded
        + result.uploaded
        + result.copied
        + result.rapid
        + result.existed
        + result.dirs_created
        > 0;
    if result.failed > 0 && !any_success && !result.cancelled {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": result.failures.first().cloned().unwrap_or_else(|| "跨来源传输失败".into()),
                "task_id": task_id,
                "copied": result.copied,
                "rapid": result.rapid,
                "existed": result.existed,
                "skipped": result.skipped,
                "failed": result.failed,
                "dirs_created": result.dirs_created,
                "source_deleted": result.source_deleted,
                "failures": result.failures,
            })),
        )
            .into_response();
    }
    api_ok(json!({
        "task_id": task_id,
        "message": result.message,
        "downloaded": result.downloaded,
        "uploaded": result.uploaded,
        "copied": result.copied,
        "rapid": result.rapid,
        "normal": result.uploaded.saturating_sub(result.rapid),
        "existed": result.existed,
        "skipped": result.skipped,
        "failed": result.failed,
        "dirs_created": result.dirs_created,
        "bytes_copied": result.bytes_copied,
        "source_deleted": result.source_deleted,
        "failures": result.failures,
        "cancelled": result.cancelled,
    }))
}

async fn files_bridge_copy(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<BridgeCopyReq>,
) -> Response {
    run_bridge_transfer(state, req).await
}

async fn files_bridge_move(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(mut req): Json<BridgeCopyReq>,
) -> Response {
    req.move_source = true;
    run_bridge_transfer(state, req).await
}

async fn files_bridge_copy_status_latest(_auth: AdminAuth) -> Response {
    let tid = latest_bridge_id().lock().ok().and_then(|g| g.clone());
    let Some(tid) = tid else {
        return api_ok(BridgeCopyStatus::default());
    };
    match bridge_tasks().get(&tid) {
        Some(entry) => api_ok(entry.status.clone()),
        None => api_ok(BridgeCopyStatus::default()),
    }
}

async fn files_bridge_copy_status_by_id(_auth: AdminAuth, Path(task_id): Path<String>) -> Response {
    match bridge_tasks().get(&task_id) {
        Some(entry) => api_ok(entry.status.clone()),
        None => api_err(StatusCode::NOT_FOUND, "bridge copy task not found"),
    }
}

async fn files_bridge_copy_cancel_latest(
    _auth: AdminAuth,
    State(state): State<AppState>,
) -> Response {
    let tid = latest_bridge_id().lock().ok().and_then(|g| g.clone());
    let Some(tid) = tid else {
        return api_err(StatusCode::NOT_FOUND, "没有运行中的跨来源复制任务");
    };
    cancel_bridge_task(&state, &tid)
}

async fn files_bridge_copy_cancel_by_id(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(task_id): Path<String>,
) -> Response {
    cancel_bridge_task(&state, &task_id)
}

fn cancel_bridge_task(state: &AppState, task_id: &str) -> Response {
    let Some(entry) = bridge_tasks().get(task_id) else {
        return api_err(StatusCode::NOT_FOUND, "bridge copy task not found");
    };
    entry.cancel.cancel();
    let _ = state.runtime_tasks.cancel(task_id);
    api_ok(json!({ "cancelled": true, "task_id": task_id, "message": "已发送取消信号" }))
}

// =============================================================================
// Manual Organize from File Manager
// =============================================================================

#[derive(Deserialize)]
struct OrganizeFilesReq {
    #[serde(default)]
    source: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    task_index: Option<usize>,
    #[serde(default)]
    root: String,
    #[serde(default)]
    source_root: String,
    #[serde(default)]
    driver_name: String,
    #[serde(default)]
    source_driver_name: String,
    #[serde(default)]
    source_path: String,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    source_ids: Vec<String>,
    #[serde(default)]
    source_items: Vec<SourceItemInput>,
    #[serde(default)]
    dry_run: Option<bool>,
    #[serde(default)]
    auto_generate_strm: Option<bool>,
}

fn path_under_cloud_root(path: &str, root: &str) -> bool {
    let norm_path = normalize_cloud_path(path);
    let norm_root = normalize_cloud_path(root);
    if norm_root == "/" {
        return true;
    }
    norm_path == norm_root || norm_path.starts_with(&format!("{norm_root}/"))
}

fn common_local_ancestor(paths: &[PathBuf]) -> Option<PathBuf> {
    let first = paths.first()?;
    let mut base = if first.is_dir() && paths.len() == 1 {
        first.clone()
    } else {
        first.parent().unwrap_or(first).to_path_buf()
    };
    for p in paths.iter().skip(1) {
        let target = if p.is_dir() {
            p.as_path()
        } else {
            p.parent().unwrap_or(p.as_path())
        };
        while !target.starts_with(&base) {
            if let Some(parent) = base.parent() {
                base = parent.to_path_buf();
            } else {
                break;
            }
        }
    }
    Some(base)
}

fn common_cloud_ancestor(paths: &[String]) -> Option<String> {
    let first = paths.first()?;
    let norm_first = normalize_cloud_path(first);
    let mut parts: Vec<&str> = norm_first
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    for p in paths.iter().skip(1) {
        let norm = normalize_cloud_path(p);
        let cur: Vec<&str> = norm
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let mut keep = 0usize;
        while keep < parts.len() && keep < cur.len() && parts[keep] == cur[keep] {
            keep += 1;
        }
        parts.truncate(keep);
    }
    if parts.is_empty() {
        Some("/".to_owned())
    } else {
        Some(format!("/{}", parts.join("/")))
    }
}

fn matching_strm_tasks_for_organizer(
    state: &AppState,
    cfg: &HexgateConfig,
    task_opt: Option<&hexgate_core::OrganizerTaskConfig>,
    driver_name: &str,
    organized_paths: &[String],
) -> Vec<(usize, hexgate_core::StrmTaskConfig)> {
    if let Some(task) = task_opt
        && let Some(explicit_idx) = task.explicit_strm_task_index()
    {
        return cfg
            .strm
            .tasks
            .get(explicit_idx)
            .filter(|t| !t.path.trim().is_empty())
            .cloned()
            .map(|t| vec![(explicit_idx, t)])
            .unwrap_or_default();
    }

    let mut matched = Vec::new();
    for (idx, strm_task) in cfg.strm.tasks.iter().enumerate() {
        if !strm_task.enabled || strm_task.path.trim().is_empty() {
            continue;
        }
        if !crate::state::strm_task_matches_organizer_driver(state, strm_task, driver_name) {
            continue;
        }
        let path_matches = organized_paths
            .iter()
            .any(|p| path_under_cloud_root(p, &strm_task.path))
            || task_opt.is_some_and(|ot| {
                (!ot.movie_dest_path.trim().is_empty()
                    && path_under_cloud_root(&ot.movie_dest_path, &strm_task.path))
                    || (!ot.tv_dest_path.trim().is_empty()
                        && path_under_cloud_root(&ot.tv_dest_path, &strm_task.path))
            });
        if path_matches {
            matched.push((idx, strm_task.clone()));
        }
    }
    matched
}

async fn trigger_targeted_strm_for_paths(
    state: &AppState,
    cfg: &HexgateConfig,
    task_opt: Option<&hexgate_core::OrganizerTaskConfig>,
    driver_name: &str,
    organized_paths: &[String],
) -> usize {
    if organized_paths.is_empty() {
        return 0;
    }
    let targets =
        matching_strm_tasks_for_organizer(state, cfg, task_opt, driver_name, organized_paths);
    if targets.is_empty() {
        return 0;
    }

    let mut total_written = 0usize;
    let mut local_strm_paths = Vec::new();
    let mut seen_local = HashSet::new();

    for (idx, strm_task) in targets {
        let pref_drv = if !strm_task.storage_name.trim().is_empty() {
            strm_task.storage_name.as_str()
        } else {
            driver_name
        };
        let Some(driver) = resolve_cloud_driver(state, pref_drv) else {
            continue;
        };
        let effective_strm_task = resolve_effective_task_for_driver(&strm_task, driver.as_ref());
        let scope = binding_scope_for_strm_task(idx);
        let binding_gen = state
            .store
            .get_binding_generation(&scope)
            .await
            .unwrap_or(1);
        let acct_key = crate::state::resolve_strm_account_key(
            state,
            cfg,
            &effective_strm_task,
            driver.as_ref(),
        );
        let effective_out = cfg.strm.effective_output_dir(&effective_strm_task);
        let scoped_key = scoped_baseline_task_key_for_task(
            &acct_key,
            &effective_strm_task.name,
            &effective_strm_task.path,
            &effective_out,
        );
        let opts = StrmRunOptions {
            account_key: Some(acct_key),
            baseline_task_key: Some(scoped_key),
            system_host: cfg.system.host.clone(),
            ..Default::default()
        };
        if let Ok(report) = state
            .strm
            .apply_targeted_paths_with_options(
                driver,
                &cfg.strm,
                &effective_strm_task,
                organized_paths,
                binding_gen,
                opts,
            )
            .await
        {
            total_written += report.strm_written;
            let output_root = PathBuf::from(&effective_out);
            let task_root = normalize_cloud_path(&effective_strm_task.path);
            for obs in &report.observed_files {
                if let Ok(Some((_, local_p))) = resolve_strm_output_path(
                    &output_root,
                    &obs.path,
                    &task_root,
                    effective_strm_task.strip_prefix,
                ) {
                    let s = local_p.to_string_lossy().into_owned();
                    if seen_local.insert(s.clone()) {
                        local_strm_paths.push(s);
                    }
                }
            }
        }
    }

    if total_written > 0 {
        notify_media_servers_best_effort(state, cfg, &local_strm_paths, &[]).await;
    }
    total_written
}

async fn notify_media_servers_best_effort(
    state: &AppState,
    _cfg: &HexgateConfig,
    added_paths: &[String],
    removed_paths: &[String],
) {
    state
        .notify_media_servers_paths(added_paths, removed_paths)
        .await;
}

async fn files_organize(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<OrganizeFilesReq>,
) -> Response {
    let cfg = state.config_snapshot();
    let effective_source = if !req.source.trim().is_empty() {
        req.source.trim()
    } else {
        req.target.trim()
    };
    let source_is_local = effective_source.eq_ignore_ascii_case("local");
    let task_index = req.task_index.unwrap_or(0);
    let task_opt = cfg.organizer.tasks.get(task_index).cloned();

    let shared_tmdb = state
        .shared_tmdb_client()
        .unwrap_or_else(|| Arc::new(state.tmdb_client()));
    let shared_douban = state.shared_douban_client();

    if source_is_local {
        let Some(mut task) = task_opt else {
            return api_err(StatusCode::BAD_REQUEST, "未找到对应的本地整理任务");
        };
        if !task.task_type.eq_ignore_ascii_case("local") {
            return api_err(StatusCode::BAD_REQUEST, "请选择本地整理任务");
        }
        if let Some(dr) = req.dry_run {
            task.dry_run = dr;
        }
        let root_name = resolve_local_root_name(
            &state,
            if !req.source_root.trim().is_empty() {
                &req.source_root
            } else {
                &req.root
            },
        );

        let mut selected_rel_paths: Vec<String> = req
            .paths
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if selected_rel_paths.is_empty() {
            for item in &req.source_items {
                if !item.path.trim().is_empty() {
                    selected_rel_paths.push(item.path.trim().to_owned());
                }
            }
        }
        if selected_rel_paths.is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "未选择要整理的本地文件或目录");
        }

        let mut resolved_local_paths = Vec::with_capacity(selected_rel_paths.len());
        for rel in &selected_rel_paths {
            match state
                .services
                .filemanager
                .local()
                .resolve_item_path(&root_name, rel)
            {
                Ok(resolved) => resolved_local_paths.push(resolved),
                Err(e) => {
                    return api_err(
                        StatusCode::BAD_REQUEST,
                        format!("无法解析本地路径 {rel}: {e}"),
                    );
                }
            }
        }

        if let Some(common_dir) = common_local_ancestor(&resolved_local_paths) {
            task.source_path = common_dir.to_string_lossy().into_owned();
        }
        let only_paths: HashSet<String> = resolved_local_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let local_org = LocalOrganizer::new(
            state.store.clone(),
            state.events.clone(),
            shared_tmdb,
            shared_douban,
        )
        .with_naming_policy(cfg.organizer.naming.clone());
        let local_opts = LocalOrganizerOptions {
            only_source_paths: Some(only_paths),
            skip_metadata_scrape: state.should_skip_duplicate_metadata_scrape(),
            ..Default::default()
        };
        return match local_org
            .run_task(task_index, &task, &cfg.movie, &cfg.tv, None, &local_opts)
            .await
        {
            Ok(rep) => {
                if !task.dry_run && !rep.strm_paths.is_empty() {
                    notify_media_servers_best_effort(&state, &cfg, &rep.strm_paths, &[]).await;
                }
                state.emit_system_log(
                    "info",
                    "organizer",
                    format!(
                        "已在文件管理中完成本地整理任务「{}」（成功 {} / 失败 {}）",
                        task.name, rep.succeeded, rep.failed
                    ),
                    None,
                );
                api_ok(json!({
                    "message": "识别整理完成",
                    "strm_paths": rep.strm_paths,
                    "report": rep,
                }))
            }
            Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    // Cloud organize
    if let Some(ref task) = task_opt
        && task.task_type.eq_ignore_ascii_case("local")
    {
        return api_err(StatusCode::BAD_REQUEST, "请选择云端整理任务");
    }

    let storage = resolve_managed_cloud_storage(
        &state,
        effective_source,
        if !req.source_driver_name.trim().is_empty() {
            &req.source_driver_name
        } else if !req.driver_name.trim().is_empty() {
            &req.driver_name
        } else {
            task_opt
                .as_ref()
                .map(|t| t.driver_name.as_str())
                .unwrap_or("")
        },
        "",
    );
    let Some(driver) = resolve_cloud_driver(&state, &storage) else {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("未找到云端存储驱动: {storage}"),
        );
    };

    // Extract strict selective item filters (`only_source_paths` & `only_source_ids`) so sibling
    // unselected files in the parent directory are NEVER organized.
    let mut only_paths: HashSet<String> = HashSet::new();
    let mut only_ids: HashSet<String> = HashSet::new();
    let mut selected_dirs_or_parents: Vec<String> = Vec::new();
    let req_parent_norm = if !req.source_path.trim().is_empty() {
        Some(normalize_cloud_path(&req.source_path))
    } else {
        None
    };

    for id in &req.source_ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            only_ids.insert(trimmed.to_owned());
        }
    }
    for p in &req.paths {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            let norm = normalize_cloud_path(trimmed);
            only_paths.insert(norm.clone());
            let parent = norm
                .rsplit_once('/')
                .map(|(par, _)| if par.is_empty() { "/" } else { par })
                .unwrap_or("/");
            selected_dirs_or_parents.push(parent.to_owned());
        }
    }
    for item in &req.source_items {
        let id_trimmed = item.id.trim();
        if !id_trimmed.is_empty() {
            only_ids.insert(id_trimmed.to_owned());
        }
        let item_path = if !item.path.trim().is_empty() {
            Some(normalize_cloud_path(&item.path))
        } else if !item.name.trim().is_empty() {
            let base = req_parent_norm.as_deref().unwrap_or("/");
            let joined = if base == "/" {
                format!("/{}", item.name.trim())
            } else {
                format!("{base}/{}", item.name.trim())
            };
            Some(normalize_cloud_path(&joined))
        } else {
            None
        };
        if let Some(norm) = item_path {
            only_paths.insert(norm.clone());
            if item.is_dir {
                selected_dirs_or_parents.push(norm);
            } else {
                let parent = norm
                    .rsplit_once('/')
                    .map(|(par, _)| if par.is_empty() { "/" } else { par })
                    .unwrap_or("/");
                selected_dirs_or_parents.push(parent.to_owned());
            }
        }
    }

    let source_dir = if req.source_items.len() == 1 && req.source_items[0].is_dir {
        selected_dirs_or_parents
            .first()
            .cloned()
            .or(req_parent_norm)
            .unwrap_or_else(|| "/".to_owned())
    } else if let Some(ref sp) = req_parent_norm {
        sp.clone()
    } else if let Some(common) = common_cloud_ancestor(&selected_dirs_or_parents) {
        common
    } else if let Some(ref t) = task_opt
        && !t.source_path.trim().is_empty()
    {
        normalize_cloud_path(&t.source_path)
    } else {
        return api_err(StatusCode::BAD_REQUEST, "请指定要整理的源目录或文件");
    };

    let dry_run = req
        .dry_run
        .or_else(|| task_opt.as_ref().map(|t| t.dry_run))
        .unwrap_or(false);
    let task_name = task_opt
        .as_ref()
        .map(|t| t.name.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "file_manager_manual".to_owned());

    let mut engine = OrganizerEngine::new(
        state.store.clone(),
        state.events.clone(),
        cfg.organizer.clone(),
    )
    .with_policies(cfg.movie.clone(), cfg.tv.clone())
    .with_douban_client(shared_douban)
    .with_shared_inbox_cache(state.organizer_inbox_cache.clone());
    if let Some(tmdb) = state.shared_tmdb_client() {
        engine = engine.with_tmdb_client(tmdb);
    }

    let opts = OrganizeRunOptions {
        task_index: task_index as i64,
        task_config: task_opt.clone(),
        movie_policy: Some(cfg.movie.clone()),
        tv_policy: Some(cfg.tv.clone()),
        min_video_size_mb: task_opt.as_ref().map(|t| t.min_video_size_mb).unwrap_or(0),
        only_source_paths: (!only_paths.is_empty()).then_some(only_paths),
        only_source_ids: (!only_ids.is_empty()).then_some(only_ids),
        ..Default::default()
    };

    match engine
        .organize_with_options(driver, &task_name, &source_dir, dry_run, opts)
        .await
    {
        Ok(rep) => {
            if !dry_run && rep.succeeded > 0 {
                let _ = state
                    .services
                    .filemanager
                    .clear_remote_cache(&storage)
                    .await;
            }
            let should_auto_strm = req
                .auto_generate_strm
                .unwrap_or_else(|| task_opt.as_ref().is_some_and(|t| t.auto_generate_strm));
            let strm_generated = if should_auto_strm && !dry_run && !rep.strm_paths.is_empty() {
                trigger_targeted_strm_for_paths(
                    &state,
                    &cfg,
                    task_opt.as_ref(),
                    &storage,
                    &rep.strm_paths,
                )
                .await
            } else {
                0
            };
            state.emit_system_log(
                "info",
                "organizer",
                format!(
                    "已在文件管理中完成云端整理「{task_name}」（成功 {} / 失败 {} / 联动 STRM {}）",
                    rep.succeeded, rep.failed, strm_generated
                ),
                None,
            );
            api_ok(json!({
                "message": "识别整理完成",
                "strm_paths": rep.strm_paths,
                "strm_generated": strm_generated,
                "report": rep,
            }))
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

// =============================================================================
// Cross-Account 115 Rapid Transfer (Async + runtime_tasks + Cancel)
// =============================================================================

#[derive(Deserialize, Default)]
struct RapidTransferReq {
    #[serde(default, alias = "source_account")]
    source_driver_name: String,
    #[serde(default, alias = "target_account")]
    target_driver_name: String,
    #[serde(default)]
    source_path: String,
    #[serde(default)]
    source_ids: Vec<String>,
    #[serde(default)]
    source_items: Vec<SourceItemInput>,
    #[serde(default)]
    files: Vec<SourceItemInput>,
    #[serde(default, alias = "target_dir_path")]
    destination: String,
    #[serde(default, rename = "async", alias = "async_mode")]
    async_mode: Option<bool>,
}

fn strip_115_account_prefix(raw: &str) -> String {
    let mut s = raw.trim();
    loop {
        if let Some(rest) = s
            .strip_prefix("storage:")
            .or_else(|| s.strip_prefix("STORAGE:"))
            .or_else(|| s.strip_prefix("plugin:"))
            .or_else(|| s.strip_prefix("PLUGIN:"))
            .or_else(|| s.strip_prefix("115:"))
            .or_else(|| s.strip_prefix("p115:"))
            .or_else(|| s.strip_prefix("P115:"))
        {
            s = rest.trim();
        } else {
            return s.to_owned();
        }
    }
}

fn extract_uid_from_cookie_str(cookie: &str) -> Option<String> {
    for part in cookie.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("uid")
        {
            let numeric = v.trim().split('_').next().unwrap_or("").trim();
            if !numeric.is_empty() && numeric.bytes().all(|b| b.is_ascii_digit()) {
                return Some(numeric.to_owned());
            }
        }
    }
    None
}

fn resolve_115_account_uid(state: &AppState, account_name: &str) -> Option<String> {
    let clean = strip_115_account_prefix(account_name);
    if clean.is_empty() {
        return None;
    }

    // 1. Live pool115 authoritative resolution (supports exact slot name, cookie:uid:<uid>,
    //    uid:<uid>, and terminal-suffix-stripped logical names)
    if let Some(uid) = state.pool115.resolve_uid_by_account_ref(&clean) {
        return Some(uid);
    }

    let explicit_uid_ref = clean
        .strip_prefix("cookie:uid:")
        .or_else(|| clean.strip_prefix("COOKIE:UID:"))
        .or_else(|| clean.strip_prefix("uid:"))
        .or_else(|| clean.strip_prefix("UID:"))
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));

    // 2. Configured main & guest 115 cookies in config.yaml
    let cfg = state.config.read();
    for (idx, c) in cfg.cookies.main_cookies.iter().enumerate() {
        let is_unnamed = c.name.trim().is_empty();
        let label = if is_unnamed {
            format!("主账号 #{}", idx + 1)
        } else {
            c.name.trim().to_owned()
        };
        let fallback_id = format!("115-main-{}", idx + 1);
        let legacy_admin_label = format!("管理员账号 #{}", idx + 1);
        let legacy_admin_id = format!("admin#{}", idx + 1);
        let uid_str = c
            .uid()
            .map(|u| u.to_string())
            .or_else(|| extract_uid_from_cookie_str(&c.cookie));
        if (label.eq_ignore_ascii_case(&clean)
            || fallback_id.eq_ignore_ascii_case(&clean)
            || (is_unnamed
                && (legacy_admin_label.eq_ignore_ascii_case(&clean)
                    || legacy_admin_id.eq_ignore_ascii_case(&clean)))
            || uid_str.as_deref() == Some(clean.as_str())
            || (explicit_uid_ref.is_some() && uid_str.as_deref() == explicit_uid_ref))
            && let Some(u) = uid_str
        {
            return Some(u);
        }
    }
    for (idx, c) in cfg.cookies.guest_cookies.iter().enumerate() {
        let is_unnamed = c.name.trim().is_empty();
        let label = if is_unnamed {
            format!("客号 #{}", idx + 1)
        } else {
            c.name.trim().to_owned()
        };
        let fallback_id = format!("115-guest-{}", idx + 1);
        let legacy_guest_label = format!("访客账号 #{}", idx + 1);
        let legacy_visitor_label = format!("游客账号 #{}", idx + 1);
        let legacy_guest_id = format!("guest#{}", idx + 1);
        let uid_str = c
            .uid()
            .map(|u| u.to_string())
            .or_else(|| extract_uid_from_cookie_str(&c.cookie));
        if (label.eq_ignore_ascii_case(&clean)
            || fallback_id.eq_ignore_ascii_case(&clean)
            || (is_unnamed
                && (legacy_guest_label.eq_ignore_ascii_case(&clean)
                    || legacy_visitor_label.eq_ignore_ascii_case(&clean)
                    || legacy_guest_id.eq_ignore_ascii_case(&clean)))
            || uid_str.as_deref() == Some(clean.as_str())
            || (explicit_uid_ref.is_some() && uid_str.as_deref() == explicit_uid_ref))
            && let Some(u) = uid_str
        {
            return Some(u);
        }
    }

    // 3. Plugin instances of type 115
    for inst in &cfg.plugins.instances {
        if !inst.plugin_type.eq_ignore_ascii_case("115")
            && !inst.plugin_type.eq_ignore_ascii_case("p115")
        {
            continue;
        }
        if inst.id.eq_ignore_ascii_case(&clean) || inst.name.eq_ignore_ascii_case(&clean) {
            if let Some(u) = extract_uid_from_cookie_str(&inst.token) {
                return Some(u);
            }
            if let Some(cookie_val) = inst.extra.get("cookie").and_then(|v| v.as_str())
                && let Some(u) = extract_uid_from_cookie_str(cookie_val)
            {
                return Some(u);
            }
        }
    }

    None
}

async fn resolve_rapid_transfer_files(
    state: &AppState,
    req: &RapidTransferReq,
) -> Result<Vec<VfsFile>, String> {
    if !req.files.is_empty() {
        return Ok(req
            .files
            .iter()
            .map(|item| VfsFile {
                id: item.id.clone(),
                name: item.name.clone(),
                path: item.path.clone(),
                size: item.size,
                is_dir: item.is_dir,
                pick_code: item.pick_code.clone(),
                sha1: item.sha1.clone(),
                ..Default::default()
            })
            .collect());
    }
    let clean_src = strip_115_account_prefix(&req.source_driver_name);
    if clean_src.is_empty() {
        return Err("请指定源 115 账号".into());
    }
    let src_driver = state
        .resolve_115_driver_strict(&clean_src)
        .ok_or_else(|| format!("未找到源 115 账号: {}", req.source_driver_name))?;

    let dir_path = if req.source_path.trim().is_empty() {
        "/".to_owned()
    } else {
        normalize_cloud_path(&req.source_path)
    };
    let dir_children: Vec<VfsFile> = match src_driver.get_dir_by_path(&dir_path).await {
        Ok(d) => src_driver.list_dir(&d.id).await.unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    let mut out = Vec::new();
    if !req.source_items.is_empty() {
        for item in &req.source_items {
            if let Some(found) = dir_children
                .iter()
                .find(|c| (!item.id.is_empty() && c.id == item.id) || c.name == item.name)
            {
                out.push(found.clone());
            } else {
                out.push(VfsFile {
                    id: item.id.clone(),
                    name: item.name.clone(),
                    path: item.path.clone(),
                    size: item.size,
                    is_dir: item.is_dir,
                    pick_code: item.pick_code.clone(),
                    sha1: item.sha1.clone(),
                    ..Default::default()
                });
            }
        }
    } else {
        for id in &req.source_ids {
            if let Some(found) = dir_children.iter().find(|c| c.id == *id) {
                out.push(found.clone());
            } else {
                out.push(VfsFile {
                    id: id.clone(),
                    ..Default::default()
                });
            }
        }
    }

    if out.is_empty() {
        return Err("未选择要跨账号转存的 115 文件".into());
    }
    Ok(out)
}

struct RapidExecOutcome {
    method_used: String,
    total_items: usize,
    transferred: usize,
    existed: usize,
    failed: usize,
    bytes_total: i64,
    cancelled: bool,
    failures: Vec<String>,
    message: String,
}

const RAPID_FALLBACK_MAX_DEPTH: usize = 32;
const UA_115_DISK_RAPID: &str = "Mozilla/5.0 115disk/30.5.1";

async fn rapid_transfer_single_file_sha1(
    http: &reqwest::Client,
    source: &Driver115,
    target: &Driver115,
    file: &VfsFile,
    target_dir_id: &str,
    target_children: &mut Vec<VfsFile>,
) -> Result<bool, String> {
    if let Some(existing) = target_children.iter().find(|c| c.name == file.name) {
        if !existing.is_dir
            && !file.sha1.trim().is_empty()
            && existing.sha1.trim().eq_ignore_ascii_case(file.sha1.trim())
        {
            return Ok(true); // existed
        }
        return Err(format!("目标目录已存在同名冲突项: {}", file.name));
    }
    if file.size <= 0 || file.sha1.trim().is_empty() {
        return Err(format!("源文件缺少大小或 SHA-1，无法秒传: {}", file.name));
    }

    let init = target
        .rapid_upload_single(
            file.size as u64,
            &file.name,
            target_dir_id,
            file.sha1.trim(),
            "",
            "",
        )
        .await
        .map_err(|e| e.to_string())?;

    if init.status == 2 {
        target_children.push(file.clone());
        return Ok(false);
    }
    if init.status == 7 {
        if file.pick_code.trim().is_empty() {
            return Err(format!("115 秒传二次校验缺少 pick_code: {}", file.name));
        }
        let dl = source
            .resolve_download(&file.pick_code, UA_115_DISK_RAPID)
            .await
            .map_err(|e| format!("获取源文件校验流失败: {e}"))?;
        let sign_val = sha1_range_from_download_url(http, &dl.url, &dl.headers, &init.sign_check)
            .await
            .map_err(|e| format!("计算范围 SHA-1 失败: {e}"))?;
        let retry = target
            .rapid_upload_single(
                file.size as u64,
                &file.name,
                target_dir_id,
                file.sha1.trim(),
                &init.sign_key,
                &sign_val,
            )
            .await
            .map_err(|e| e.to_string())?;
        if retry.status != 2 {
            return Err(format!(
                "115 二次校验秒传未命中 {} (status={})",
                file.name, retry.status
            ));
        }
        target_children.push(file.clone());
        return Ok(false);
    }

    Err(format!(
        "115 SHA-1 秒传未命中 {} (status={})",
        file.name, init.status
    ))
}

/// Recursive directory SHA-1 rapid-transfer fallback used when 115 chat-transfer fails (e.g.
/// daily send limit `43400012`) on selections containing folders.
async fn rapid_transfer_recursive_sha1_fallback(
    state: &AppState,
    source_account: &str,
    target_account: &str,
    files: &[VfsFile],
    target_dir_path: &str,
    cancel: &TransferCancelToken,
    handle: &hexgate_upload::TaskHandle,
) -> Result<RapidExecOutcome, String> {
    let clean_src = strip_115_account_prefix(source_account);
    let clean_dst = strip_115_account_prefix(target_account);
    let source = state
        .resolve_115_driver_strict(&clean_src)
        .ok_or_else(|| format!("未找到源 115 账号: {source_account}"))?;
    let target = state
        .resolve_115_driver_strict(&clean_dst)
        .ok_or_else(|| format!("未找到目标 115 账号: {target_account}"))?;

    let base_dir_id = target
        .ensure_dir_path(target_dir_path)
        .await
        .map_err(|e| format!("创建目标目录失败: {e}"))?;
    let mut target_dir_ids: HashMap<String, String> = HashMap::new();
    target_dir_ids.insert(target_dir_path.to_owned(), base_dir_id.clone());
    let mut target_children_cache: HashMap<String, Vec<VfsFile>> = HashMap::new();
    let mut visited_src_dirs: HashSet<String> = HashSet::new();

    // BFS queue: (src_dir_id, target_cloud_path, depth)
    let mut dir_queue: VecDeque<(String, String, usize)> = VecDeque::new();
    // Flat file queue: (VfsFile, target_cloud_path)
    let mut file_queue: Vec<(VfsFile, String)> = Vec::new();

    for f in files {
        if f.is_dir {
            let sub_target = if target_dir_path == "/" {
                format!("/{}", f.name.trim_matches('/'))
            } else {
                format!(
                    "{}/{}",
                    target_dir_path.trim_end_matches('/'),
                    f.name.trim_matches('/')
                )
            };
            let src_dir_id = if !f.id.trim().is_empty() {
                f.id.clone()
            } else if !f.path.trim().is_empty() {
                source
                    .get_dir_by_path(&normalize_cloud_path(&f.path))
                    .await
                    .map(|d| d.id)
                    .map_err(|e| format!("解析源目录 {} 失败: {e}", f.path))?
            } else {
                return Err(format!("源目录缺少 ID 与路径: {}", f.name));
            };
            if visited_src_dirs.insert(src_dir_id.clone()) {
                dir_queue.push_back((src_dir_id, sub_target, 0));
            }
        } else {
            file_queue.push((f.clone(), target_dir_path.to_owned()));
        }
    }

    let mut total_items = file_queue.len();
    let mut transferred = 0usize;
    let mut existed = 0usize;
    let mut failed = 0usize;
    let mut bytes_total = 0i64;
    let mut failures = Vec::new();

    // Expand all directories recursively (up to depth 32, cycle-protected)
    while let Some((src_dir_id, dst_path, depth)) = dir_queue.pop_front() {
        if cancel.is_cancelled() || handle.is_cancelled() {
            cancel.cancel();
            return Ok(RapidExecOutcome {
                method_used: "sha1_rapid_recursive".into(),
                total_items,
                transferred,
                existed,
                failed,
                bytes_total,
                cancelled: true,
                failures,
                message: "任务已取消".into(),
            });
        }
        if !target_dir_ids.contains_key(&dst_path) {
            let ensured = target
                .ensure_dir_path(&dst_path)
                .await
                .map_err(|e| format!("创建目标子目录 {dst_path} 失败: {e}"))?;
            target_dir_ids.insert(dst_path.clone(), ensured);
        }
        let entries = match source.list_dir(&src_dir_id).await {
            Ok(list) => list,
            Err(e) => {
                failed += 1;
                failures.push(format!("读取源目录 {dst_path} 失败: {e}"));
                continue;
            }
        };
        for child in entries {
            if child.is_dir {
                if depth >= RAPID_FALLBACK_MAX_DEPTH {
                    continue;
                }
                if visited_src_dirs.insert(child.id.clone()) {
                    let child_dst = format!(
                        "{}/{}",
                        dst_path.trim_end_matches('/'),
                        child.name.trim_matches('/')
                    );
                    dir_queue.push_back((child.id, child_dst, depth + 1));
                }
            } else {
                total_items += 1;
                file_queue.push((child, dst_path.clone()));
            }
        }
    }

    handle.set_total(total_items, 0);
    if let Ok(mut g) = rapid_state().lock() {
        g.status.total = total_items;
    }

    for (idx, (file, dst_path)) in file_queue.into_iter().enumerate() {
        if cancel.is_cancelled() || handle.is_cancelled() {
            cancel.cancel();
            return Ok(RapidExecOutcome {
                method_used: "sha1_rapid_recursive".into(),
                total_items,
                transferred,
                existed,
                failed,
                bytes_total,
                cancelled: true,
                failures,
                message: "任务已取消".into(),
            });
        }

        let dst_dir_id = if let Some(id) = target_dir_ids.get(&dst_path) {
            id.clone()
        } else {
            match target.ensure_dir_path(&dst_path).await {
                Ok(id) => {
                    target_dir_ids.insert(dst_path.clone(), id.clone());
                    id
                }
                Err(e) => {
                    failed += 1;
                    failures.push(format!("{}: {e}", file.name));
                    continue;
                }
            }
        };

        if !target_children_cache.contains_key(&dst_dir_id) {
            let children = target.list_dir(&dst_dir_id).await.unwrap_or_default();
            target_children_cache.insert(dst_dir_id.clone(), children);
        }
        let children = target_children_cache.entry(dst_dir_id.clone()).or_default();

        handle.update_progress(
            idx,
            total_items,
            bytes_total.max(0) as u64,
            0,
            file.name.clone(),
            format!("递归 SHA-1 秒传 {}", file.name),
        );

        match rapid_transfer_single_file_sha1(
            source.client().http_client(),
            &source,
            &target,
            &file,
            &dst_dir_id,
            children,
        )
        .await
        {
            Ok(true) => {
                existed += 1;
            }
            Ok(false) => {
                transferred += 1;
                bytes_total = bytes_total.saturating_add(file.size.max(0));
            }
            Err(err) => {
                failed += 1;
                failures.push(format!("{}: {err}", file.name));
            }
        }

        if let Ok(mut g) = rapid_state().lock() {
            g.status.processed = transferred + existed + failed;
            g.status.transferred = transferred;
            g.status.existed = existed;
            g.status.failed = failed;
        }
    }

    let _ = state
        .services
        .filemanager
        .clear_remote_cache(target_account)
        .await;
    let message = format!(
        "转存完成（sha1_rapid_recursive）：成功 {transferred}，已存在 {existed}，失败 {failed}"
    );
    Ok(RapidExecOutcome {
        method_used: "sha1_rapid_recursive".into(),
        total_items,
        transferred,
        existed,
        failed,
        bytes_total,
        cancelled: false,
        failures,
        message,
    })
}

async fn execute_rapid_transfer_job(
    state: AppState,
    transfer_req: P115RapidTransferRequest,
    cancel_tok: TransferCancelToken,
    handle: hexgate_upload::TaskHandle,
) -> Result<RapidExecOutcome, String> {
    let total = transfer_req.files.len();
    let has_dirs = transfer_req.files.iter().any(|f| f.is_dir);
    let files_bytes: i64 = transfer_req.files.iter().map(|f| f.size.max(0)).sum();
    let handle_cb = handle.clone();
    let cancel_cb = cancel_tok.clone();

    let primary_res = state
        .services
        .filemanager
        .p115_rapid_transfer(
            &transfer_req,
            Some(&cancel_tok),
            Some(move |p: TransferProgress| {
                if handle_cb.is_cancelled() {
                    cancel_cb.cancel();
                }
                handle_cb.update_progress(
                    p.files_done,
                    p.files_total.max(total),
                    p.bytes_done,
                    p.bytes_total,
                    p.current_file.clone(),
                    p.message.clone(),
                );
                if let Ok(mut g) = rapid_state().lock() {
                    g.status.processed = p.files_done;
                    if p.files_total > 0 {
                        g.status.total = p.files_total;
                    }
                    if !p.message.is_empty() {
                        g.status.message = p.message;
                    }
                }
            }),
        )
        .await;

    let outcome_res = match primary_res {
        Ok(outcome) => {
            let msg = if outcome.cancelled {
                "任务已取消".to_owned()
            } else {
                format!(
                    "转存完成（{}）：成功 {}，已存在 {}",
                    outcome.method_used, outcome.transferred, outcome.existed
                )
            };
            Ok(RapidExecOutcome {
                method_used: outcome.method_used,
                total_items: outcome.total_items,
                transferred: outcome.transferred,
                existed: outcome.existed,
                failed: 0,
                bytes_total: files_bytes,
                cancelled: outcome.cancelled,
                failures: Vec::new(),
                message: msg,
            })
        }
        Err(e) if has_dirs && !cancel_tok.is_cancelled() => {
            // Chat transfer failed (e.g. 43400012 daily send limit) on folder selection ->
            // recursively walk directories and SHA-1 instant-transfer every file instead of rejecting!
            if let Ok(mut g) = rapid_state().lock() {
                g.status.message = format!("聊天转存失败，切换目录递归 SHA-1 秒传回退: {e}");
            }
            rapid_transfer_recursive_sha1_fallback(
                &state,
                &transfer_req.source_account,
                &transfer_req.target_account,
                &transfer_req.files,
                &transfer_req.target_dir_path,
                &cancel_tok,
                &handle,
            )
            .await
        }
        Err(e) => Err(e.to_string()),
    };

    let ended_at = Utc::now().to_rfc3339();
    let log_path = transfer_req
        .files
        .first()
        .map(|f| {
            if !f.path.trim().is_empty() {
                f.path.clone()
            } else if !f.name.trim().is_empty() {
                f.name.clone()
            } else {
                transfer_req.target_dir_path.clone()
            }
        })
        .unwrap_or_else(|| transfer_req.target_dir_path.clone());

    match outcome_res {
        Ok(outcome) => {
            if outcome.cancelled {
                handle.mark_cancelled(&outcome.message);
            } else if outcome.failed > 0 && outcome.transferred == 0 && outcome.existed == 0 {
                handle.fail(outcome.failures.join("; "));
            } else {
                handle.complete(&outcome.message);
            }
            if let Ok(mut g) = rapid_state().lock() {
                g.status.running = false;
                g.status.method_used = outcome.method_used.clone();
                g.status.total = outcome.total_items;
                g.status.processed = outcome.transferred + outcome.existed + outcome.failed;
                g.status.transferred = outcome.transferred;
                g.status.existed = outcome.existed;
                g.status.failed = outcome.failed;
                g.status.message = outcome.message.clone();
                g.status.ended_at = Some(ended_at);
                g.cancel = None;
            }
            let _ = state
                .services
                .filemanager
                .clear_remote_cache(&transfer_req.target_account)
                .await;
            let status_str = if outcome.cancelled {
                "cancelled"
            } else if outcome.failed > 0 && outcome.transferred == 0 && outcome.existed == 0 {
                "failed"
            } else if outcome.failed > 0 {
                "partial"
            } else {
                "completed"
            };
            let _ = state
                .store
                .insert_transfer_log(&TransferLogRow {
                    id: 0,
                    path: log_path,
                    src: transfer_req.source_account.clone(),
                    dst: transfer_req.target_account.clone(),
                    status: status_str.to_owned(),
                    size: outcome.bytes_total,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await;
            state.emit_system_log(
                if outcome.failed > 0 {
                    "warn"
                } else {
                    "success"
                },
                "file",
                outcome.message.clone(),
                None,
            );
            Ok(outcome)
        }
        Err(err_msg) => {
            handle.fail(&err_msg);
            if let Ok(mut g) = rapid_state().lock() {
                g.status.running = false;
                g.status.failed = g.status.failed.max(1);
                g.status.message = err_msg.clone();
                g.status.ended_at = Some(ended_at);
                g.cancel = None;
            }
            let _ = state
                .store
                .insert_transfer_log(&TransferLogRow {
                    id: 0,
                    path: log_path,
                    src: transfer_req.source_account.clone(),
                    dst: transfer_req.target_account.clone(),
                    status: "failed".to_owned(),
                    size: 0,
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await;
            state.emit_system_log(
                "error",
                "file",
                format!("115 跨账号秒传失败: {err_msg}"),
                None,
            );
            Err(err_msg)
        }
    }
}

async fn files_rapid_transfer(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<RapidTransferReq>,
) -> Response {
    let source_name = req.source_driver_name.trim().to_owned();
    let target_name = req.target_driver_name.trim().to_owned();
    if source_name.is_empty() || target_name.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "请指定源账号与目标账号");
    }
    if source_name.eq_ignore_ascii_case(&target_name) {
        return api_err(StatusCode::BAD_REQUEST, "同一账号内复制请直接粘贴");
    }

    // Same-UID guard: reject transfers when two account names/terminals resolve to the same 115 UID!
    if let (Some(src_uid), Some(dst_uid)) = (
        resolve_115_account_uid(&state, &source_name),
        resolve_115_account_uid(&state, &target_name),
    ) && !src_uid.is_empty()
        && src_uid == dst_uid
    {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("源账号与目标账号属于同一个 115 账号（UID {src_uid}），无需跨账号秒传"),
        );
    }

    // Strict account existence guard (P0-2): explicit unknown 115 account names must fail
    // immediately rather than silently falling back to the primary account.
    let clean_src = strip_115_account_prefix(&source_name);
    let clean_dst = strip_115_account_prefix(&target_name);
    if state.resolve_115_driver_strict(&clean_src).is_none() {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("未找到源 115 账号: {source_name}"),
        );
    }
    if state.resolve_115_driver_strict(&clean_dst).is_none() {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("未找到目标 115 账号: {target_name}"),
        );
    }

    let files = match resolve_rapid_transfer_files(&state, &req).await {
        Ok(f) => f,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e),
    };

    let task_id = "p115_rapid_transfer".to_owned();
    let handle =
        match state
            .runtime_tasks
            .start(&task_id, TaskKind::Upload, "115-rapid-transfer", None)
        {
            Ok(h) => h,
            Err(_) => return api_err(StatusCode::CONFLICT, "已有跨账号秒传任务正在运行"),
        };

    let cancel_tok = TransferCancelToken::new();
    let now_iso = Utc::now().to_rfc3339();
    let total = files.len();
    let has_folder = files.iter().any(|f| f.is_dir);
    let run_async = req.async_mode.unwrap_or(has_folder);
    handle.set_total(total, 0);

    if let Ok(mut guard) = rapid_state().lock() {
        guard.cancel = Some(cancel_tok.clone());
        guard.status = RapidTransferStatus {
            running: true,
            task_id: task_id.clone(),
            source_name: source_name.clone(),
            target_name: target_name.clone(),
            method_used: String::new(),
            total,
            processed: 0,
            transferred: 0,
            existed: 0,
            failed: 0,
            message: "跨账号转存任务已启动".into(),
            started_at: Some(now_iso),
            ended_at: None,
        };
    }

    let target_dir_path = if req.destination.trim().is_empty() {
        "/".to_owned()
    } else {
        normalize_cloud_path(&req.destination)
    };
    let transfer_req = P115RapidTransferRequest {
        source_account: source_name.clone(),
        target_account: target_name.clone(),
        files,
        target_dir_path,
        chat_base_url: None,
    };

    if run_async {
        let st = state.clone();
        tokio::spawn(async move {
            let _ = execute_rapid_transfer_job(st, transfer_req, cancel_tok, handle).await;
        });
        return api_ok(json!({
            "task_id": task_id,
            "running": true,
            "message": "跨账号复制任务已启动，可在页面查看进度",
        }));
    }

    // Synchronous fast path for single/flat file transfers (or explicit `async: false`)
    match execute_rapid_transfer_job(state, transfer_req, cancel_tok, handle).await {
        Ok(outcome) => {
            if outcome.failed > 0 && outcome.transferred == 0 && outcome.existed == 0 {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": outcome.failures.first().cloned().unwrap_or_else(|| outcome.message.clone()),
                        "task_id": task_id,
                        "method_used": outcome.method_used,
                        "transferred": outcome.transferred,
                        "existed": outcome.existed,
                        "failed": outcome.failed,
                        "failures": outcome.failures,
                    })),
                )
                    .into_response();
            }
            api_ok(json!({
                "task_id": task_id,
                "running": false,
                "method_used": outcome.method_used,
                "total": outcome.total_items,
                "transferred": outcome.transferred,
                "existed": outcome.existed,
                "failed": outcome.failed,
                "failures": outcome.failures,
                "cancelled": outcome.cancelled,
                "message": outcome.message,
            }))
        }
        Err(err) => api_err(StatusCode::BAD_REQUEST, err),
    }
}

async fn files_rapid_transfer_status(_auth: AdminAuth) -> Response {
    let status = rapid_state()
        .lock()
        .map(|g| g.status.clone())
        .unwrap_or_default();
    api_ok(status)
}

async fn files_rapid_transfer_cancel(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let cancelled = {
        let Ok(mut g) = rapid_state().lock() else {
            return api_err(StatusCode::INTERNAL_SERVER_ERROR, "状态锁异常");
        };
        if !g.status.running {
            return api_err(StatusCode::CONFLICT, "没有运行中的跨账号秒传任务");
        }
        if let Some(ref tok) = g.cancel {
            tok.cancel();
        }
        g.status.message = "正在取消任务...".into();
        true
    };
    let _ = state.runtime_tasks.cancel("p115_rapid_transfer");
    api_ok(json!({ "cancelled": cancelled, "message": "已发送取消信号" }))
}

// =============================================================================
// Share Transfers, Offline, Space & Pending Deletions Recycle Bin
// =============================================================================

#[derive(Deserialize, Default)]
struct ShareTransferReq {
    #[serde(default, alias = "storage_id", alias = "driver_name")]
    storage: String,
    #[serde(default, alias = "share_code", alias = "url", alias = "share_url")]
    link: String,
    #[serde(default)]
    receive_code: String,
    #[serde(default, alias = "save_path")]
    target_dir: String,
    #[serde(default, alias = "key", alias = "token")]
    api_key: String,
    #[serde(default)]
    subscription_id: i64,
    #[serde(default)]
    tmdb_id: i64,
    #[serde(default)]
    media_type: String,
    #[serde(default, alias = "season")]
    season_number: Option<i64>,
    #[serde(default)]
    media_request_id: i64,
    #[serde(default, alias = "title")]
    canonical_title: String,
    #[serde(default)]
    original_title: String,
    #[serde(default, alias = "media_year")]
    year: i64,
    #[serde(default)]
    start_episode_number: i64,
    #[serde(default)]
    total_episode_count: i64,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    correlation_id: String,
    #[serde(default)]
    overwrite_existing: bool,
    #[serde(default, alias = "selected_file_ids")]
    file_ids: Vec<String>,
    #[serde(default, alias = "selected_file_names")]
    file_names: Vec<String>,
}

fn merge_share_transfer_req(
    mut base: ShareTransferReq,
    body: ShareTransferReq,
) -> ShareTransferReq {
    if !body.storage.trim().is_empty() {
        base.storage = body.storage;
    }
    if !body.link.trim().is_empty() {
        base.link = body.link;
    }
    if !body.receive_code.trim().is_empty() {
        base.receive_code = body.receive_code;
    }
    if !body.target_dir.trim().is_empty() {
        base.target_dir = body.target_dir;
    }
    if !body.api_key.trim().is_empty() {
        base.api_key = body.api_key;
    }
    if body.subscription_id > 0 {
        base.subscription_id = body.subscription_id;
    }
    if body.tmdb_id > 0 {
        base.tmdb_id = body.tmdb_id;
    }
    if !body.media_type.trim().is_empty() {
        base.media_type = body.media_type;
    }
    if body.season_number.is_some() {
        base.season_number = body.season_number;
    }
    if body.media_request_id > 0 {
        base.media_request_id = body.media_request_id;
    }
    if !body.canonical_title.trim().is_empty() {
        base.canonical_title = body.canonical_title;
    }
    if !body.original_title.trim().is_empty() {
        base.original_title = body.original_title;
    }
    if body.year > 0 {
        base.year = body.year;
    }
    if body.start_episode_number > 0 {
        base.start_episode_number = body.start_episode_number;
    }
    if body.total_episode_count > 0 {
        base.total_episode_count = body.total_episode_count;
    }
    if !body.origin.trim().is_empty() {
        base.origin = body.origin;
    }
    if !body.correlation_id.trim().is_empty() {
        base.correlation_id = body.correlation_id;
    }
    if body.overwrite_existing {
        base.overwrite_existing = true;
    }
    if !body.file_ids.is_empty() {
        base.file_ids = body.file_ids;
    }
    if !body.file_names.is_empty() {
        base.file_names = body.file_names;
    }
    base
}

fn parse_form_urlencoded_share_req(body: &[u8]) -> Option<ShareTransferReq> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if text.is_empty() || text.starts_with('{') {
        return None;
    }
    let mut req = ShareTransferReq::default();
    let mut any = false;
    for pair in text.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let key = urlencoding::decode(k).ok()?.into_owned();
        let val = urlencoding::decode(&v.replace('+', " "))
            .ok()?
            .trim()
            .to_owned();
        any = true;
        match key.as_str() {
            "link" | "share_code" | "url" | "share_url" => req.link = val,
            "receive_code" | "pwd" | "password" => req.receive_code = val,
            "storage" | "storage_id" | "driver_name" => req.storage = val,
            "target_dir" | "save_path" => req.target_dir = val,
            "key" | "api_key" | "token" => req.api_key = val,
            "subscription_id" => req.subscription_id = val.parse().unwrap_or(0),
            "tmdb_id" => req.tmdb_id = val.parse().unwrap_or(0),
            "media_type" => req.media_type = val,
            "season_number" | "season" => req.season_number = val.parse().ok(),
            "media_request_id" => req.media_request_id = val.parse().unwrap_or(0),
            "canonical_title" | "title" => req.canonical_title = val,
            "original_title" => req.original_title = val,
            "year" | "media_year" => req.year = val.parse().unwrap_or(0),
            "start_episode_number" => req.start_episode_number = val.parse().unwrap_or(0),
            "total_episode_count" => req.total_episode_count = val.parse().unwrap_or(0),
            "origin" => req.origin = val,
            "correlation_id" => req.correlation_id = val,
            "overwrite_existing" => {
                req.overwrite_existing =
                    matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            }
            _ => {}
        }
    }
    any.then_some(req)
}

fn parse_share_link_and_code(raw_link: &str, explicit_code: &str) -> Option<(String, String)> {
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
    // Bare share code fallback (alphanumeric token without scheme/slashes)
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

async fn ensure_cloud_dir_id_fs(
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

/// Match Go `drivers/115/actions.go::isShareAlreadyReceived` tolerance for already-received shares.
fn is_share_already_received_error(err: &HexError) -> bool {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    msg.contains("文件已接收")
        || msg.contains("已接收")
        || msg.contains("已经转存过")
        || msg.contains("已转存")
        || msg.contains("4200045")
        || msg.contains("4100024")
        || lower.contains("already received")
        || lower.contains("already_received")
}

async fn execute_share_transfer_pipeline(
    state: &AppState,
    req: &ShareTransferReq,
    enforce_enabled_switch: bool,
) -> Response {
    let cfg = state.config_snapshot();
    if enforce_enabled_switch && !cfg.organizer.share_transfer.enabled {
        return api_err(StatusCode::FORBIDDEN, "分享转存未启用");
    }

    let Some((share_code, receive_code)) = parse_share_link_and_code(&req.link, &req.receive_code)
    else {
        return api_err(StatusCode::BAD_REQUEST, "缺少有效的 115 分享链接或分享码");
    };

    // Resolve destination directory: NEVER default to root "0"; use configured share-transfer inbox or "/HexGate收件箱".
    let save_path = {
        let requested = req.target_dir.trim();
        if !requested.is_empty() && requested != "0" && requested != "/" {
            if requested.starts_with('/') {
                normalize_cloud_path(requested)
            } else {
                requested.to_owned()
            }
        } else if !cfg.organizer.share_transfer.save_path.trim().is_empty() {
            normalize_cloud_path(&cfg.organizer.share_transfer.save_path)
        } else {
            DEFAULT_TRANSFER_INBOX_DIR.to_owned()
        }
    };

    // Locate matching cloud organizer task & linked STRM tasks
    let matched_org = cfg
        .organizer
        .tasks
        .iter()
        .enumerate()
        .find(|(_, t)| {
            t.enabled
                && !t.task_type.eq_ignore_ascii_case("local")
                && !t.source_path.trim().is_empty()
                && path_under_cloud_root(&save_path, &t.source_path)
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

    let storage_name = if !req.storage.trim().is_empty() {
        req.storage.trim().to_owned()
    } else if let Some(t) = org_task_opt
        && !t.driver_name.trim().is_empty()
    {
        t.driver_name.trim().to_owned()
    } else if !cfg.subscription.default_storage_id.trim().is_empty() {
        cfg.subscription.default_storage_id.trim().to_owned()
    } else {
        "115".to_owned()
    };

    let Some(driver) = resolve_cloud_driver(state, &storage_name) else {
        return api_err(
            StatusCode::BAD_GATEWAY,
            format!("未找到支持分享转存的存储驱动: {storage_name}"),
        );
    };

    let dir_id = match ensure_cloud_dir_id_fs(driver.as_ref(), &save_path).await {
        Ok(id) => id,
        Err(e) => {
            return api_err(
                StatusCode::BAD_GATEWAY,
                format!("解析/创建转存收件箱目录 {save_path} 失败: {e}"),
            );
        }
    };

    // Snapshot existing top-level child names before transfer so we can diff newly received entries.
    let before_names: HashSet<String> = driver
        .list_dir(&dir_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.name)
        .collect();

    let file_ids_opt = (!req.file_ids.is_empty()).then_some(req.file_ids.as_slice());
    let mut already_received = false;
    if let Err(e) = driver
        .receive_share_selective(&share_code, &receive_code, &dir_id, file_ids_opt)
        .await
    {
        if is_share_already_received_error(&e) {
            already_received = true;
            state.emit_system_log(
                "info",
                "organizer",
                format!("分享链接（{share_code}）此前已接收过，将继续推进后续整理与入库流程"),
                Some(json!({
                    "action": "share.already_received",
                    "share_code": share_code,
                    "save_path": save_path,
                })),
            );
        } else {
            return api_err(StatusCode::BAD_GATEWAY, format!("分享转存失败: {e}"));
        }
    }

    let current_entries: Vec<VfsFile> = driver.list_dir(&dir_id).await.unwrap_or_default();
    let mut after_entries: Vec<VfsFile> = current_entries
        .iter()
        .filter(|f| !before_names.contains(&f.name))
        .cloned()
        .collect();
    let mut after_names: Vec<String> = after_entries.iter().map(|f| f.name.clone()).collect();

    // When 115 reported "already received", target entries already existed in `before_names`.
    // Recover top-level names from explicit `file_names` or share listing so downstream snapshot
    // and organizer/STRM pipelines still proceed cleanly (matching Go `resolveShareTransferTopLevel`).
    if already_received && after_names.is_empty() {
        let mut expected_names: Vec<String> = req
            .file_names
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if expected_names.is_empty()
            && let Ok(share_items) = driver
                .list_share_files(&share_code, &receive_code, "0")
                .await
        {
            let id_filter: HashSet<&str> = req
                .file_ids
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            for item in share_items {
                if !id_filter.is_empty() && !id_filter.contains(item.id.trim()) {
                    continue;
                }
                let name = item.name.trim();
                if !name.is_empty() && !expected_names.iter().any(|n| n == name) {
                    expected_names.push(name.to_owned());
                }
            }
        }
        if !expected_names.is_empty() {
            let expected_low: HashSet<String> =
                expected_names.iter().map(|s| s.to_lowercase()).collect();
            after_entries = current_entries
                .into_iter()
                .filter(|f| expected_low.contains(&f.name.to_lowercase()))
                .collect();
            after_names = if !after_entries.is_empty() {
                after_entries.iter().map(|f| f.name.clone()).collect()
            } else {
                expected_names
            };
        }
    }

    // Record original share-transfer file names (including nested files up to 3 levels deep)
    // into `share_transfer_original_names` so Organizer deduplication works end-to-end.
    let mut orig_rows: Vec<ShareTransferOriginalNameRow> = Vec::new();
    let mut walk_queue: VecDeque<(String, String, usize)> = VecDeque::new();
    let mut visited_dirs: HashSet<String> = HashSet::new();
    for entry in &after_entries {
        let entry_path = if !entry.path.trim().is_empty() {
            normalize_cloud_path(&entry.path)
        } else {
            format!(
                "{}/{}",
                save_path.trim_end_matches('/'),
                entry.name.trim_matches('/')
            )
        };
        if !entry.name.trim().is_empty() {
            orig_rows.push(ShareTransferOriginalNameRow {
                id: 0,
                original_name: entry.name.clone(),
                normalized_name: String::new(),
                original_path: entry_path.clone(),
                share_code: share_code.clone(),
                save_path: save_path.clone(),
                created_at: String::new(),
                updated_at: String::new(),
            });
        }
        if entry.is_dir && !entry.id.trim().is_empty() && visited_dirs.insert(entry.id.clone()) {
            walk_queue.push_back((entry.id.clone(), entry_path, 1));
        }
    }
    while let Some((sub_id, sub_path, depth)) = walk_queue.pop_front() {
        if orig_rows.len() >= 500 || depth > 3 {
            break;
        }
        if let Ok(children) = driver.list_dir(&sub_id).await {
            for child in children {
                if orig_rows.len() >= 500 {
                    break;
                }
                let child_path = format!(
                    "{}/{}",
                    sub_path.trim_end_matches('/'),
                    child.name.trim_matches('/')
                );
                if !child.name.trim().is_empty() {
                    orig_rows.push(ShareTransferOriginalNameRow {
                        id: 0,
                        original_name: child.name.clone(),
                        normalized_name: String::new(),
                        original_path: child_path.clone(),
                        share_code: share_code.clone(),
                        save_path: save_path.clone(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    });
                }
                if child.is_dir
                    && depth < 3
                    && !child.id.trim().is_empty()
                    && visited_dirs.insert(child.id.clone())
                {
                    walk_queue.push_back((child.id, child_path, depth + 1));
                }
            }
        }
    }
    for fname in &req.file_names {
        let trimmed = fname.trim();
        if !trimmed.is_empty() {
            orig_rows.push(ShareTransferOriginalNameRow {
                id: 0,
                original_name: trimmed.to_owned(),
                normalized_name: String::new(),
                original_path: format!("{}/{}", save_path.trim_end_matches('/'), trimmed),
                share_code: share_code.clone(),
                save_path: save_path.clone(),
                created_at: String::new(),
                updated_at: String::new(),
            });
        }
    }
    if !orig_rows.is_empty() {
        let _ = state
            .store
            .batch_record_share_transfer_original_names(&orig_rows)
            .await;
    }

    let _ = state
        .services
        .filemanager
        .clear_remote_cache(&storage_name)
        .await;
    let total_received_size: i64 = after_entries.iter().map(|f| f.size.max(0)).sum();
    let _ = state
        .store
        .insert_transfer_log(&TransferLogRow {
            id: 0,
            path: save_path.clone(),
            src: format!("115_share:{share_code}"),
            dst: storage_name.clone(),
            status: "completed".to_owned(),
            size: total_received_size,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await;

    let strm_indexes: Vec<i64> =
        matching_strm_tasks_for_organizer(state, &cfg, org_task_opt, &storage_name, &[])
            .into_iter()
            .map(|(i, _)| i as i64)
            .collect();
    let auto_organize = cfg.organizer.share_transfer.auto_organize;
    let auto_generate_strm = cfg.organizer.share_transfer.auto_generate_strm
        || org_task_opt.is_some_and(|t| t.auto_generate_strm);

    let snapshot_id = state
        .store
        .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
            share_code: share_code.clone(),
            receive_code: receive_code.clone(),
            save_path: save_path.clone(),
            task_index: org_task_index,
            top_level_json: serde_json::to_string(&after_names).unwrap_or_else(|_| "[]".into()),
            files_json: "[]".into(),
            status: "pending".into(),
            ..Default::default()
        })
        .await
        .unwrap_or(0);

    let media_type = {
        let mt = req.media_type.trim().to_ascii_lowercase();
        if mt == "movie" || mt == "tv" {
            mt
        } else {
            String::new()
        }
    };
    let corr_id = if !req.correlation_id.trim().is_empty() {
        req.correlation_id.trim().to_owned()
    } else {
        format!("share_{}_{}", share_code, Uuid::now_v7().simple())
    };
    let stage = if auto_organize {
        "organize"
    } else if auto_generate_strm {
        "strm"
    } else {
        "completed"
    };
    let status = if auto_organize || auto_generate_strm {
        "pending"
    } else {
        "done"
    };

    let pipeline_job_id = match state
        .store
        .create_media_pipeline_job(&MediaPipelineJobRow {
            id: 0,
            correlation_id: corr_id,
            identity_mode: if req.tmdb_id > 0 { "locked" } else { "infer" }.into(),
            origin: if req.origin.trim().is_empty() {
                "share_transfer".into()
            } else {
                req.origin.trim().to_owned()
            },
            subscription_id: req.subscription_id,
            media_request_id: req.media_request_id,
            media_type,
            tmdb_id: req.tmdb_id,
            canonical_title: req.canonical_title.trim().to_owned(),
            original_title: if !req.original_title.trim().is_empty() {
                req.original_title.trim().to_owned()
            } else {
                req.canonical_title.trim().to_owned()
            },
            media_year: req.year,
            season_number: req.season_number,
            start_episode_number: req.start_episode_number,
            total_episode_count: req.total_episode_count.max(1),
            organizer_task_index: org_task_index,
            strm_task_indexes_json: serde_json::to_string(&strm_indexes)
                .unwrap_or_else(|_| "[]".into()),
            auto_organize,
            auto_generate_strm,
            overwrite_existing: req.overwrite_existing,
            snapshot_id,
            stage: stage.into(),
            status: status.into(),
            error_code: String::new(),
            error_message: String::new(),
            attempts: 0,
            last_attempt_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
    {
        Ok(id) => id,
        Err(e) => {
            return api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("创建媒体流水线任务失败: {e}"),
            );
        }
    };

    state.emit_topic_event(
        "downloads",
        json!({
            "action": "share_transferred",
            "share_code": share_code,
            "save_path": save_path,
            "pipeline_job_id": pipeline_job_id,
        }),
    );
    let log_narrative = if already_received {
        format!(
            "分享资源（{share_code}）已存在于「{save_path}」，已跳过重复转存并创建流水线 #{pipeline_job_id}"
        )
    } else {
        format!("分享转存（{share_code}）已入库至「{save_path}」，已创建流水线 #{pipeline_job_id}")
    };
    state.emit_system_log(
        "success",
        "organizer",
        log_narrative,
        Some(json!({
            "share_code": share_code,
            "save_path": save_path,
            "pipeline_job_id": pipeline_job_id,
            "snapshot_id": snapshot_id,
            "already_received": already_received,
        })),
    );

    api_ok(json!({
        "ok": true,
        "message": "分享转存已接收，后续识别整理/STRM 将在后台执行",
        "pipeline_job_id": pipeline_job_id,
        "snapshot_id": snapshot_id,
        "save_path": save_path,
        "already_received": already_received,
        "data": {
            "share_code": share_code,
            "receive_code": receive_code,
            "save_path": save_path,
            "received_file_ids": req.file_ids,
            "top_level": after_names,
            "already_received": already_received,
            "organizer_task": org_task_index,
            "strm_tasks": strm_indexes,
            "pipeline_job_id": pipeline_job_id,
        }
    }))
}

async fn files_share_transfer(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<ShareTransferReq>,
) -> Response {
    execute_share_transfer_pipeline(&state, &req, true).await
}

async fn files_share_transfer_get(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(req): Query<ShareTransferReq>,
) -> Response {
    execute_share_transfer_pipeline(&state, &req, true).await
}

fn extract_share_transfer_header_key<'a>(
    headers: &'a HeaderMap,
    explicit_key: &'a str,
) -> Option<&'a str> {
    let trimmed = explicit_key.trim();
    if !trimmed.is_empty() {
        return Some(trimmed);
    }
    headers
        .get("x-hexgate-share-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

async fn public_share_transfer_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(req): Query<ShareTransferReq>,
) -> Response {
    let key = extract_share_transfer_header_key(&headers, &req.api_key);
    if let Err(resp) = verify_scoped_token_or_admin(
        &state,
        &headers,
        key,
        hexgate_core::HostApiTokenScope::ShareTransfer,
    )
    .await
    {
        return resp;
    }
    execute_share_transfer_pipeline(&state, &req, true).await
}

async fn public_share_transfer_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query_req): Query<ShareTransferReq>,
    body: Bytes,
) -> Response {
    let parsed_body: Option<ShareTransferReq> = if body.is_empty() {
        Some(ShareTransferReq::default())
    } else if let Ok(r) = serde_json::from_slice::<ShareTransferReq>(&body) {
        Some(r)
    } else {
        parse_form_urlencoded_share_req(&body)
    };

    let Some(body_req) = parsed_body else {
        let key = extract_share_transfer_header_key(&headers, &query_req.api_key);
        if let Err(resp) = verify_scoped_token_or_admin(
            &state,
            &headers,
            key,
            hexgate_core::HostApiTokenScope::ShareTransfer,
        )
        .await
        {
            return resp;
        }
        return api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid share-transfer payload",
        );
    };

    let merged = merge_share_transfer_req(query_req, body_req);
    let key = extract_share_transfer_header_key(&headers, &merged.api_key);
    if let Err(resp) = verify_scoped_token_or_admin(
        &state,
        &headers,
        key,
        hexgate_core::HostApiTokenScope::ShareTransfer,
    )
    .await
    {
        return resp;
    }
    execute_share_transfer_pipeline(&state, &merged, true).await
}

#[derive(Deserialize)]
struct OfflineReq {
    #[serde(default)]
    storage: String,
    url: String,
    #[serde(default)]
    target_dir_id: String,
}

async fn files_offline(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<OfflineReq>,
) -> Response {
    match state
        .services
        .filemanager
        .add_offline(&req.storage, &req.url, &req.target_dir_id)
        .await
    {
        Ok(hash) => api_ok(json!({ "info_hash": hash })),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn files_space(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<StoragePathQuery>,
) -> Response {
    let storage = q.effective_storage();
    match state.services.filemanager.space_info(&storage).await {
        Ok(info) => api_ok(info),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn list_pending_deletions(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.list_pending_deletions(200).await {
        Ok(rows) => api_ok(rows),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct PurgeDueQuery {
    #[serde(default)]
    force: Option<String>,
}

#[derive(Deserialize, Default)]
struct PurgeDueBody {
    #[serde(default)]
    force: Option<bool>,
}

fn parse_force_flag(query_val: Option<&str>, body_val: Option<bool>) -> bool {
    if body_val.unwrap_or(false) {
        return true;
    }
    query_val
        .map(str::trim)
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
}

fn strip_pickcode_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    const PREFIX: &str = "pickcode:";
    if trimmed.len() >= PREFIX.len()
        && trimmed.is_char_boundary(PREFIX.len())
        && trimmed[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
    {
        Some(trimmed[PREFIX.len()..].trim())
    } else {
        None
    }
}

fn resolve_115_driver_for_deletion(state: &AppState, driver_name: &str) -> Option<Arc<Driver115>> {
    let resolved = resolve_managed_cloud_storage(state, "cloud", driver_name, "");
    let clean = strip_115_account_prefix(&resolved);
    state.resolve_115_driver_strict(&clean)
}

async fn resolve_remote_file_id_by_cloud_path(
    driver: &Arc<dyn StorageDriver>,
    raw_path: &str,
) -> Result<String, HexError> {
    let norm = normalize_cloud_path(raw_path);
    match norm.rsplit_once('/') {
        Some((parent, name)) if !name.is_empty() => {
            let parent_dir = if parent.is_empty() { "/" } else { parent };
            let dir = driver.get_dir_by_path(parent_dir).await?;
            match driver.search_file_in_dir(&dir.id, name).await? {
                Some(f) if !f.id.trim().is_empty() => Ok(f.id.trim().to_owned()),
                _ => Err(HexError::NotFound(format!(
                    "failed to resolve remote_file_id from remote_path: {norm}"
                ))),
            }
        }
        _ => Err(HexError::InvalidInput(format!(
            "invalid remote_path without filename: {}",
            raw_path.trim()
        ))),
    }
}

async fn resolve_pending_deletion_remote_target(
    state: &AppState,
    driver: &Arc<dyn StorageDriver>,
    item: &PendingDeletionRow,
) -> Result<(String, Option<String>), HexError> {
    let raw_remote = item.remote_path.trim();
    if let Some(pc) = strip_pickcode_prefix(raw_remote) {
        if pc.is_empty() {
            return Err(HexError::InvalidInput(format!(
                "invalid empty pickcode in remote_path: {raw_remote}"
            )));
        }
        // 1. Local remote_file_cache (zero API requests)
        if let Ok(Some(cached)) = state.store.get_remote_file_by_pick_code(pc).await
            && !cached.file_id.trim().is_empty()
        {
            let real_path = (!cached.path.trim().is_empty()
                && strip_pickcode_prefix(&cached.path).is_none())
            .then(|| cached.path.trim().to_owned());
            return Ok((cached.file_id.trim().to_owned(), real_path));
        }
        // 2. Local files table (zero API requests)
        if let Ok(Some(file_row)) = state.store.get_file_by_pick_code(pc).await
            && !file_row.fid.trim().is_empty()
        {
            let real_path = (!file_row.path.trim().is_empty()
                && strip_pickcode_prefix(&file_row.path).is_none())
            .then(|| file_row.path.trim().to_owned());
            return Ok((file_row.fid.trim().to_owned(), real_path));
        }
        // 3. 115 / 115 Open: prefer zero-request offline base-36 pickcode decode first
        if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
            if let Some(fid) = hexgate_core::pick_code_to_id_string(pc) {
                return Ok((fid, None));
            }
            // 4. Only if offline decode failed and driver is cookie P115, fall back to 115 API
            if driver.kind() == VfsKind::P115
                && let Some(d115) = resolve_115_driver_for_deletion(state, &item.driver_name)
            {
                match d115.get_file_info_by_pick_code(pc).await {
                    Ok(vf) if !vf.id.trim().is_empty() => {
                        let real_path = (!vf.path.trim().is_empty()
                            && strip_pickcode_prefix(&vf.path).is_none())
                        .then(|| vf.path.trim().to_owned());
                        return Ok((vf.id.trim().to_owned(), real_path));
                    }
                    Ok(_) => {}
                    Err(err) if err.is_rate_limited_or_risk() || err.is_auth() => {
                        return Err(err);
                    }
                    Err(err) => {
                        tracing::warn!(
                            driver = %item.driver_name,
                            pick_code = %pc,
                            error = %err,
                            "115 get_file_info_by_pick_code failed; falling back to local path mapping"
                        );
                    }
                }
            }
        }
        // 5. Local path_pickcode reverse lookup -> resolve via cloud path
        if let Ok(Some(mapped_path)) = state.store.get_path_by_pickcode(pc).await
            && !mapped_path.trim().is_empty()
            && strip_pickcode_prefix(&mapped_path).is_none()
        {
            let fid = resolve_remote_file_id_by_cloud_path(driver, &mapped_path).await?;
            return Ok((fid, Some(mapped_path)));
        }
        return Err(HexError::NotFound(format!(
            "failed to resolve remote_file_id from pickcode: {pc}"
        )));
    }

    let fid = resolve_remote_file_id_by_cloud_path(driver, raw_remote).await?;
    Ok((fid, None))
}

#[derive(Debug, Default)]
struct DeletionArtifactSnapshot {
    candidate_strm_paths: Vec<String>,
    pre_existing_safe_strms: Vec<String>,
    cache_driver_keys: Vec<String>,
    effective_cloud_path: Option<String>,
    pick_codes: HashSet<String>,
    extra_remote_file_ids: HashSet<String>,
}

#[derive(Debug, Default)]
struct DeletionArtifactCleanupOutcome {
    removed_strms: Vec<String>,
    explicit_local_errors: Vec<String>,
}

fn is_strm_file_path(path: &str) -> bool {
    StdPath::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
}

fn local_path_contains_exact(local_path: &str, target: &str) -> bool {
    let trimmed_target = target.trim();
    if trimmed_target.is_empty() {
        return false;
    }
    let target_path = StdPath::new(trimmed_target);
    local_path
        .split('|')
        .any(|p| !p.trim().is_empty() && StdPath::new(p.trim()) == target_path)
}

async fn snapshot_deletion_artifacts(
    state: &AppState,
    cfg: &HexgateConfig,
    item: &PendingDeletionRow,
    allowed_roots: &[PathBuf],
) -> DeletionArtifactSnapshot {
    let mut candidate_strm_paths = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut push_strm = |p: String| {
        let trimmed = p.trim();
        if !trimmed.is_empty() && seen_paths.insert(trimmed.to_owned()) {
            candidate_strm_paths.push(trimmed.to_owned());
        }
    };

    for part in item.local_path.split('|') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            push_strm(trimmed.to_owned());
        }
    }

    let canonical_driver = state
        .services
        .filemanager
        .resolve_canonical_driver_key(&item.driver_name);
    let mut cache_driver_keys: Vec<String> = Vec::with_capacity(2);
    if !canonical_driver.trim().is_empty() {
        cache_driver_keys.push(canonical_driver.clone());
    }
    let raw_driver = item.driver_name.trim();
    if !raw_driver.is_empty()
        && !cache_driver_keys
            .iter()
            .any(|k| k.eq_ignore_ascii_case(raw_driver))
    {
        cache_driver_keys.push(raw_driver.to_owned());
    }

    let mut pick_codes: HashSet<String> = HashSet::new();
    let mut extra_remote_file_ids: HashSet<String> = HashSet::new();
    let mut effective_cloud_path: Option<String> = None;

    let remote_trimmed = item.remote_path.trim();
    if !remote_trimmed.is_empty() {
        if let Some(pc) = strip_pickcode_prefix(remote_trimmed) {
            if !pc.is_empty() {
                pick_codes.insert(pc.to_owned());
                if let Ok(Some(mapped)) = state.store.get_path_by_pickcode(pc).await
                    && !mapped.trim().is_empty()
                    && strip_pickcode_prefix(&mapped).is_none()
                {
                    effective_cloud_path = Some(mapped);
                }
                if let Ok(Some(rf)) = state.store.get_remote_file_by_pick_code(pc).await {
                    if !rf.file_id.trim().is_empty() {
                        extra_remote_file_ids.insert(rf.file_id);
                    }
                    if effective_cloud_path.is_none()
                        && !rf.path.trim().is_empty()
                        && strip_pickcode_prefix(&rf.path).is_none()
                    {
                        effective_cloud_path = Some(rf.path);
                    }
                }
                if let Ok(Some(file_row)) = state.store.get_file_by_pick_code(pc).await {
                    if !file_row.fid.trim().is_empty() {
                        extra_remote_file_ids.insert(file_row.fid);
                    }
                    if effective_cloud_path.is_none()
                        && !file_row.path.trim().is_empty()
                        && strip_pickcode_prefix(&file_row.path).is_none()
                    {
                        effective_cloud_path = Some(file_row.path);
                    }
                }
            }
        } else {
            effective_cloud_path = Some(remote_trimmed.to_owned());
        }
    }

    if !item.remote_file_id.trim().is_empty() {
        let fid = item.remote_file_id.trim();
        for drv_key in &cache_driver_keys {
            if let Ok(Some(rf)) = state.store.get_remote_file_by_remote_id(drv_key, fid).await {
                if !rf.pick_code.trim().is_empty() {
                    pick_codes.insert(rf.pick_code);
                }
                if effective_cloud_path.is_none()
                    && !rf.path.trim().is_empty()
                    && strip_pickcode_prefix(&rf.path).is_none()
                {
                    effective_cloud_path = Some(rf.path);
                }
            }
        }
        if let Ok(Some(file_row)) = state.store.get_file_by_fid(fid).await {
            if !file_row.pick_code.trim().is_empty() {
                pick_codes.insert(file_row.pick_code);
            }
            if effective_cloud_path.is_none()
                && !file_row.path.trim().is_empty()
                && strip_pickcode_prefix(&file_row.path).is_none()
            {
                effective_cloud_path = Some(file_row.path);
            }
        }
    }

    if let Some(ref cloud_path_raw) = effective_cloud_path {
        let norm_remote = normalize_cloud_path(cloud_path_raw);
        let no_leading = norm_remote.trim_start_matches('/');

        for strm_task in &cfg.strm.tasks {
            if !item.driver_name.trim().is_empty()
                && !strm_task.storage_name.trim().is_empty()
                && !strm_task
                    .storage_name
                    .trim()
                    .eq_ignore_ascii_case(item.driver_name.trim())
                && !strm_task
                    .storage_name
                    .trim()
                    .eq_ignore_ascii_case(&canonical_driver)
                && (canonical_driver.trim().is_empty()
                    || !state
                        .services
                        .filemanager
                        .resolve_canonical_driver_key(&strm_task.storage_name)
                        .eq_ignore_ascii_case(&canonical_driver))
            {
                continue;
            }
            let out_dir = cfg.strm.effective_output_dir(strm_task);
            if out_dir.trim().is_empty() {
                continue;
            }
            let output_root = PathBuf::from(&out_dir);
            let task_root = normalize_cloud_path(&strm_task.path);
            if let Ok(Some((_, local_p))) = resolve_strm_output_path(
                &output_root,
                &norm_remote,
                &task_root,
                strm_task.strip_prefix,
            ) {
                push_strm(local_p.to_string_lossy().into_owned());
            }
        }

        // Collect any cached pick_code BEFORE cache rows are deleted or invalidated.
        for p in [&norm_remote, no_leading] {
            if let Ok(Some(pc)) = state.store.get_pickcode_by_path(p, 0).await
                && !pc.trim().is_empty()
            {
                pick_codes.insert(pc);
            }
            for drv_key in &cache_driver_keys {
                if let Ok(Some(rf)) = state.store.get_remote_file_by_path(drv_key, p).await
                    && !rf.pick_code.trim().is_empty()
                {
                    pick_codes.insert(rf.pick_code);
                }
            }
        }
        if let Ok(Some(file_row)) = state.store.get_file_by_path(&norm_remote).await
            && !file_row.pick_code.trim().is_empty()
        {
            pick_codes.insert(file_row.pick_code);
        }
    }

    let pre_existing_safe_strms = candidate_strm_paths
        .iter()
        .filter(|p| {
            is_strm_file_path(p)
                && resolve_safe_local_deletion_path(StdPath::new(p), allowed_roots).is_some()
        })
        .cloned()
        .collect();

    DeletionArtifactSnapshot {
        candidate_strm_paths,
        pre_existing_safe_strms,
        cache_driver_keys,
        effective_cloud_path,
        pick_codes,
        extra_remote_file_ids,
    }
}

async fn apply_deletion_artifact_cleanup(
    state: &AppState,
    item: &PendingDeletionRow,
    snapshot: &DeletionArtifactSnapshot,
    allowed_roots: &[PathBuf],
) -> DeletionArtifactCleanupOutcome {
    if let Some(ref cloud_path_raw) = snapshot.effective_cloud_path {
        let norm_remote = normalize_cloud_path(cloud_path_raw);
        let no_leading = norm_remote.trim_start_matches('/');

        let _ = state.store.delete_path_pickcode_by_path(&norm_remote).await;
        if no_leading != norm_remote {
            let _ = state.store.delete_path_pickcode_by_path(no_leading).await;
        }
        for drv_key in &snapshot.cache_driver_keys {
            let _ = state
                .store
                .delete_remote_file_by_path(drv_key, &norm_remote)
                .await;
            if no_leading != norm_remote {
                let _ = state
                    .store
                    .delete_remote_file_by_path(drv_key, no_leading)
                    .await;
            }
        }
        let _ = state.store.delete_file_by_path(&norm_remote).await;
    }

    for pc in &snapshot.pick_codes {
        let _ = state.store.delete_path_pickcode_by_pick_code(pc).await;
        state.pool115.evict_direct_cache_by_pickcode(pc);
    }
    for fid in &snapshot.extra_remote_file_ids {
        for drv_key in &snapshot.cache_driver_keys {
            let _ = state
                .store
                .delete_remote_file_by_remote_id(drv_key, fid)
                .await;
        }
        let _ = state.store.delete_file_by_fid(fid).await;
    }

    if !item.remote_file_id.trim().is_empty() {
        for drv_key in &snapshot.cache_driver_keys {
            let _ = state
                .store
                .delete_remote_file_by_remote_id(drv_key, &item.remote_file_id)
                .await;
        }
        let _ = state.store.delete_file_by_fid(&item.remote_file_id).await;
    }

    let mut outcome = DeletionArtifactCleanupOutcome::default();
    for strm_path in &snapshot.candidate_strm_paths {
        let is_explicit = local_path_contains_exact(&item.local_path, strm_path);
        let is_strm = is_strm_file_path(strm_path);
        if !is_strm && !is_explicit {
            continue;
        }
        let path = StdPath::new(strm_path);
        let Some(safe_path) = resolve_safe_local_deletion_path(path, allowed_roots) else {
            match std::fs::symlink_metadata(path) {
                Ok(_) => {
                    tracing::warn!(
                        path = %strm_path,
                        "blocked pending deletion local artifact outside allowed roots or unsafe file type"
                    );
                    if is_explicit {
                        outcome.explicit_local_errors.push(format!(
                            "blocked unsafe or disallowed local deletion path: {strm_path}"
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if !crate::state::is_nonexistent_path_within_allowed_roots(path, allowed_roots)
                    {
                        tracing::warn!(
                            path = %strm_path,
                            "blocked missing pending deletion local artifact outside allowed roots or unsafe path"
                        );
                        if is_explicit {
                            outcome.explicit_local_errors.push(format!(
                                "blocked disallowed or unsafe missing local deletion path: {strm_path}"
                            ));
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        path = %strm_path,
                        error = %err,
                        "failed to inspect pending deletion local artifact"
                    );
                    if is_explicit {
                        outcome.explicit_local_errors.push(format!(
                            "failed to inspect local deletion path {strm_path}: {err}"
                        ));
                    }
                }
            }
            continue;
        };
        match tokio::fs::remove_file(&safe_path).await {
            Ok(()) => {
                if is_strm {
                    outcome.removed_strms.push(strm_path.clone());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = %strm_path,
                    error = %err,
                    "failed to remove pending deletion local artifact"
                );
                if is_explicit {
                    outcome.explicit_local_errors.push(format!(
                        "failed to remove local deletion path {strm_path}: {err}"
                    ));
                }
            }
        }
    }
    outcome
}

async fn cleanup_purged_deletion_artifacts(
    state: &AppState,
    cfg: &HexgateConfig,
    item: &PendingDeletionRow,
) -> DeletionArtifactCleanupOutcome {
    let allowed_roots = collect_allowed_local_deletion_roots(state, cfg);
    let snapshot = snapshot_deletion_artifacts(state, cfg, item, &allowed_roots).await;
    apply_deletion_artifact_cleanup(state, item, &snapshot, &allowed_roots).await
}

/// Evict `AppState::non115_url_cache` entries for a non-115 storage driver under both its raw
/// `driver_name` and resolved canonical driver key/account name (D1-P2-2).
fn evict_non115_url_cache_for_driver(
    state: &AppState,
    driver_name: &str,
    driver_opt: Option<&dyn StorageDriver>,
) {
    let trimmed = driver_name.trim();
    if let Some(driver) = driver_opt {
        if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
            return;
        }
    } else {
        if trimmed.is_empty() {
            return;
        }
        let clean = normalize_storage_id(trimmed);
        if clean.eq_ignore_ascii_case("115")
            || clean.eq_ignore_ascii_case("p115")
            || clean.eq_ignore_ascii_case("dual115")
            || clean.eq_ignore_ascii_case("115open")
            || clean
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case("115:"))
            || clean
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("p115:"))
        {
            return;
        }
    }

    let mut keys: Vec<String> = Vec::new();
    let mut push_unique = |k: &str| {
        let k = k.trim();
        if !k.is_empty() && !keys.iter().any(|existing| existing.eq_ignore_ascii_case(k)) {
            keys.push(k.to_owned());
        }
    };

    push_unique(trimmed);
    push_unique(normalize_storage_id(trimmed));
    let canonical = state
        .services
        .filemanager
        .resolve_canonical_driver_key(trimmed);
    if !canonical.is_empty() && !canonical.eq_ignore_ascii_case("default") {
        push_unique(&canonical);
    }
    if let Some(driver) = driver_opt {
        push_unique(driver.account_name());
    }

    for key in &keys {
        let _ = state.evict_non115_url_cache(Some(key));
    }
}

async fn purge_due_deletions(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<PurgeDueQuery>,
    body: Bytes,
) -> Response {
    let body_req: PurgeDueBody = serde_json::from_slice(&body).unwrap_or_default();
    let force = parse_force_flag(q.force.as_deref(), body_req.force);
    let cfg = state.config_snapshot();

    let (due_count, due_bytes) = match state.store.summarize_due_pending_deletions().await {
        Ok(summary) => summary,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    if due_count == 0 {
        return api_ok(json!({
            "purged": 0,
            "due_count": 0,
            "due_bytes": 0,
            "message": "没有到期的待删除文件",
        }));
    }

    let max_files = cfg.emby.effective_batch_limit_files() as i64;
    let max_gb = cfg.emby.effective_batch_limit_gb();
    let max_bytes = (max_gb as i64).saturating_mul(1024 * 1024 * 1024);

    if !force && (due_count > max_files || due_bytes > max_bytes) {
        let reason = if due_count > max_files {
            format!(
                "触发批量删除熔断护栏: 待清理文件数 {due_count} 超过安全上限 {max_files}，已暂停自动清理（如需强制清理请传 force=true）"
            )
        } else {
            format!(
                "触发批量删除熔断护栏: 待清理体积 {:.2} GB 超过安全上限 {max_gb} GB，已暂停自动清理（如需强制清理请传 force=true）",
                (due_bytes as f64) / (1024.0 * 1024.0 * 1024.0)
            )
        };
        state.emit_system_log(
            "warn",
            "emby",
            reason.clone(),
            Some(json!({
                "due_count": due_count,
                "due_bytes": due_bytes,
                "max_files": max_files,
                "max_gb": max_gb,
            })),
        );
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": reason,
                "circuit_breaker": true,
                "purged": 0,
                "due_count": due_count,
                "due_bytes": due_bytes,
                "max_files": max_files,
                "max_gb": max_gb,
                "max_bytes": max_bytes,
            })),
        )
            .into_response();
    }

    const CLOUD_DELETE_CHUNK: usize = 50;
    let mut purged = 0usize;
    let mut failed = 0usize;
    let mut removed_strm_paths = Vec::new();
    let mut any_remote_deleted = false;
    let mut invalidated_drivers: HashSet<String> = HashSet::new();
    let mut invalidated_non115_drivers: HashMap<String, Arc<dyn StorageDriver>> = HashMap::new();
    let mut seen_ids: HashSet<i64> = HashSet::new();

    loop {
        let due = match state.store.list_due_pending_deletions(500).await {
            Ok(rows) => rows,
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
        let batch: Vec<PendingDeletionRow> =
            due.into_iter().filter(|r| seen_ids.insert(r.id)).collect();
        if batch.is_empty() {
            break;
        }

        let mut by_driver: BTreeMap<String, Vec<PendingDeletionRow>> = BTreeMap::new();
        for item in batch {
            by_driver
                .entry(item.driver_name.clone())
                .or_default()
                .push(item);
        }

        for (driver_name, rows) in by_driver {
            // D1-P1-1: Only treat a row as `local_only` when BOTH `remote_file_id` and
            // `remote_path` are empty. Rows with an empty `remote_file_id` but a non-empty
            // `remote_path` must be resolved via the storage driver and deleted remotely,
            // never silently marked "purged" while leaving the cloud file orphaned.
            let (remote_rows, local_only): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| {
                !r.remote_file_id.trim().is_empty() || !r.remote_path.trim().is_empty()
            });

            for item in local_only {
                let outcome = cleanup_purged_deletion_artifacts(&state, &cfg, &item).await;
                removed_strm_paths.extend(outcome.removed_strms);
                if !outcome.explicit_local_errors.is_empty() {
                    let err_msg = outcome.explicit_local_errors.join("; ");
                    let _ = state
                        .store
                        .update_pending_deletion_status(item.id, "failed", &err_msg)
                        .await;
                    failed += 1;
                } else {
                    let _ = state
                        .store
                        .update_pending_deletion_status(item.id, "purged", "")
                        .await;
                    purged += 1;
                }
            }

            if remote_rows.is_empty() {
                continue;
            }

            let driver_opt = resolve_cloud_driver(&state, driver_name.trim());

            let Some(driver) = driver_opt else {
                let msg = format!("storage driver unavailable: {driver_name}");
                for item in remote_rows {
                    let _ = state
                        .store
                        .update_pending_deletion_status(item.id, "failed", &msg)
                        .await;
                    failed += 1;
                }
                continue;
            };

            let mut aborted_driver = false;
            let mut resolved_remote_rows: Vec<(PendingDeletionRow, Option<String>)> =
                Vec::with_capacity(remote_rows.len());
            for mut item in remote_rows {
                let orig_pickcode = strip_pickcode_prefix(&item.remote_path)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if !item.remote_file_id.trim().is_empty() {
                    resolved_remote_rows.push((item, orig_pickcode));
                    continue;
                }
                if aborted_driver {
                    let _ = state
                        .store
                        .update_pending_deletion_status(
                            item.id,
                            "failed",
                            "aborted due to upstream rate limit or auth error",
                        )
                        .await;
                    failed += 1;
                    continue;
                }
                match resolve_pending_deletion_remote_target(&state, &driver, &item).await {
                    Ok((fid, maybe_real_path)) => {
                        item.remote_file_id = fid;
                        if let Some(real_path) = maybe_real_path {
                            item.remote_path = real_path;
                        }
                        resolved_remote_rows.push((item, orig_pickcode));
                    }
                    Err(e) => {
                        if e.is_rate_limited_or_risk() || e.is_auth() {
                            aborted_driver = true;
                        }
                        let msg = e.to_string();
                        let _ = state
                            .store
                            .update_pending_deletion_status(item.id, "failed", &msg)
                            .await;
                        failed += 1;
                    }
                }
            }

            for chunk in resolved_remote_rows.chunks(CLOUD_DELETE_CHUNK) {
                if aborted_driver {
                    for (item, _) in chunk {
                        let _ = state
                            .store
                            .update_pending_deletion_status(
                                item.id,
                                "failed",
                                "aborted due to upstream rate limit or auth error",
                            )
                            .await;
                        failed += 1;
                    }
                    continue;
                }
                let ids: Vec<String> = chunk
                    .iter()
                    .map(|(r, _)| r.remote_file_id.trim().to_owned())
                    .collect();
                match driver.delete_files(&ids).await {
                    Ok(()) => {
                        any_remote_deleted = true;
                        invalidated_drivers.insert(driver_name.clone());
                        if !matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
                            invalidated_non115_drivers
                                .entry(driver_name.clone())
                                .or_insert_with(|| Arc::clone(&driver));
                        }
                        for (item, orig_pc) in chunk {
                            let outcome =
                                cleanup_purged_deletion_artifacts(&state, &cfg, item).await;
                            if !outcome.explicit_local_errors.is_empty() {
                                tracing::warn!(
                                    id = item.id,
                                    errors = %outcome.explicit_local_errors.join("; "),
                                    "remote deletion succeeded but skipped unsafe/disallowed local deletion artifact"
                                );
                            }
                            if let Some(pc) = orig_pc {
                                let _ = state.store.delete_path_pickcode_by_pick_code(pc).await;
                                state.pool115.evict_direct_cache_by_pickcode(pc);
                            }
                            removed_strm_paths.extend(outcome.removed_strms);
                            let _ = state
                                .store
                                .update_pending_deletion_status(item.id, "purged", "")
                                .await;
                            purged += 1;
                        }
                    }
                    Err(e) if e.is_rate_limited_or_risk() || e.is_auth() => {
                        let msg = e.to_string();
                        aborted_driver = true;
                        for (item, _) in chunk {
                            let _ = state
                                .store
                                .update_pending_deletion_status(item.id, "failed", &msg)
                                .await;
                            failed += 1;
                        }
                    }
                    Err(_) => {
                        // Partial failure fallback: attempt per-item deletion.
                        for (item, orig_pc) in chunk {
                            let fid = item.remote_file_id.trim().to_owned();
                            match driver.delete_files(std::slice::from_ref(&fid)).await {
                                Ok(()) => {
                                    any_remote_deleted = true;
                                    invalidated_drivers.insert(driver_name.clone());
                                    if !matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
                                        invalidated_non115_drivers
                                            .entry(driver_name.clone())
                                            .or_insert_with(|| Arc::clone(&driver));
                                    }
                                    let outcome =
                                        cleanup_purged_deletion_artifacts(&state, &cfg, item).await;
                                    if !outcome.explicit_local_errors.is_empty() {
                                        tracing::warn!(
                                            id = item.id,
                                            errors = %outcome.explicit_local_errors.join("; "),
                                            "remote deletion succeeded but skipped unsafe/disallowed local deletion artifact"
                                        );
                                    }
                                    if let Some(pc) = orig_pc {
                                        let _ =
                                            state.store.delete_path_pickcode_by_pick_code(pc).await;
                                        state.pool115.evict_direct_cache_by_pickcode(pc);
                                    }
                                    removed_strm_paths.extend(outcome.removed_strms);
                                    let _ = state
                                        .store
                                        .update_pending_deletion_status(item.id, "purged", "")
                                        .await;
                                    purged += 1;
                                }
                                Err(item_err) => {
                                    let msg = item_err.to_string();
                                    let _ = state
                                        .store
                                        .update_pending_deletion_status(item.id, "failed", &msg)
                                        .await;
                                    failed += 1;
                                    if item_err.is_rate_limited_or_risk() || item_err.is_auth() {
                                        aborted_driver = true;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if any_remote_deleted {
        state.pool115.clear_direct_cache();
        for drv_name in invalidated_drivers {
            let _ = state
                .services
                .filemanager
                .clear_remote_cache(&drv_name)
                .await;
        }
        for (drv_name, driver) in invalidated_non115_drivers {
            evict_non115_url_cache_for_driver(&state, &drv_name, Some(driver.as_ref()));
        }
    }
    if purged > 0 {
        notify_media_servers_best_effort(&state, &cfg, &[], &removed_strm_paths).await;
        state.emit_system_log(
            "success",
            "emby",
            format!(
                "延迟回收已清理 {purged} 个到期文件（失败 {failed}，联动清理 STRM {} 个）",
                removed_strm_paths.len()
            ),
            Some(json!({
                "purged": purged,
                "failed": failed,
                "removed_strm": removed_strm_paths.len(),
                "force": force,
            })),
        );
    }

    api_ok(json!({
        "purged": purged,
        "failed": failed,
        "due_count": due_count,
        "due_bytes": due_bytes,
        "removed_strm_count": removed_strm_paths.len(),
        "message": format!("已清理 {purged} 个到期文件"),
    }))
}

async fn restore_pending_deletion(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state
        .services
        .filemanager
        .restore_pending_deletion(id)
        .await
    {
        Ok(()) => api_ok(json!({ "restored": true, "id": id })),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn purge_single_deletion(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let cfg = state.config_snapshot();
    let item_opt = state.store.get_pending_deletion(id).await.ok().flatten();
    let allowed_roots = collect_allowed_local_deletion_roots(&state, &cfg);
    // D1-P1-2: Pre-snapshot cloud path, pick_codes, derived `.strm` candidates, and
    // pre-existing safe local `.strm` files BEFORE `filemanager` invalidates `remote_file_cache`
    // or removes `item.local_path` entries.
    let snapshot_opt = match item_opt.as_ref() {
        Some(item) => Some(snapshot_deletion_artifacts(&state, &cfg, item, &allowed_roots).await),
        None => None,
    };

    match state
        .services
        .filemanager
        .purge_single_deletion_with_allowed_roots(id, Some(&allowed_roots))
        .await
    {
        Ok(()) => {
            // D2-P0-2: Confirm remote deletion actually transitioned the row to "purged"
            // before removing any local STRM or cache artifacts.
            if let Ok(Some(after)) = state.store.get_pending_deletion(id).await
                && after.status != "purged"
            {
                let msg = if !after.error_message.trim().is_empty() {
                    after.error_message
                } else {
                    format!("pending deletion {id} failed with status {}", after.status)
                };
                return api_err(StatusCode::BAD_GATEWAY, msg);
            }
            let mut removed = Vec::new();
            let mut removed_seen = HashSet::new();
            if let (Some(item), Some(snapshot)) = (item_opt.as_ref(), snapshot_opt.as_ref()) {
                for p in &snapshot.pre_existing_safe_strms {
                    if !StdPath::new(p).exists() && removed_seen.insert(p.clone()) {
                        removed.push(p.clone());
                    }
                }
                let outcome =
                    apply_deletion_artifact_cleanup(&state, item, snapshot, &allowed_roots).await;
                if !outcome.explicit_local_errors.is_empty() {
                    tracing::warn!(
                        id,
                        errors = %outcome.explicit_local_errors.join("; "),
                        "single purge succeeded remotely but skipped unsafe/disallowed local deletion artifact"
                    );
                }
                for p in outcome.removed_strms {
                    if removed_seen.insert(p.clone()) {
                        removed.push(p);
                    }
                }
                if !item.remote_file_id.trim().is_empty() || !item.remote_path.trim().is_empty() {
                    state.pool115.clear_direct_cache();
                    let _ = state
                        .services
                        .filemanager
                        .clear_remote_cache(&item.driver_name)
                        .await;
                    let driver_opt = resolve_cloud_driver(&state, item.driver_name.trim());
                    evict_non115_url_cache_for_driver(
                        &state,
                        &item.driver_name,
                        driver_opt.as_deref(),
                    );
                }
            }
            notify_media_servers_best_effort(&state, &cfg, &[], &removed).await;
            api_ok(json!({
                "purged": true,
                "id": id,
                "removed_strm_count": removed.len(),
            }))
        }
        Err(e) => {
            let status = match e {
                HexError::NotFound(_) => StatusCode::NOT_FOUND,
                HexError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
                HexError::InvalidInput(_) => StatusCode::BAD_REQUEST,
                _ => StatusCode::BAD_GATEWAY,
            };
            api_err(status, e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, header};
    use hexgate_core::config::{LocalRootConfig, OrganizerTaskConfig, StrmTaskConfig};
    use hexgate_core::{
        BehaviorEvent, DownloadInfo, HexError, Result as HexResult, SpaceInfo, UploadOutcome,
        VfsKind,
    };
    use hexgate_db::{Database, RemoteFileCacheRow};
    use tower::ServiceExt;

    type ReceivedShareCall = (String, String, String, Option<Vec<String>>);

    struct MockCloudDriver {
        dirs: StdMutex<BTreeMap<String, String>>,
        received_shares: StdMutex<Vec<ReceivedShareCall>>,
        deleted_ids: StdMutex<Vec<String>>,
    }

    impl MockCloudDriver {
        fn new() -> Self {
            let mut dirs = BTreeMap::new();
            dirs.insert("/".into(), "0".into());
            Self {
                dirs: StdMutex::new(dirs),
                received_shares: StdMutex::new(Vec::new()),
                deleted_ids: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for MockCloudDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "115"
        }
        async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
            Ok(Vec::new())
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            let guard = self.dirs.lock().unwrap();
            if let Some(id) = guard.get(&norm) {
                return Ok(VfsFile {
                    id: id.clone(),
                    name: norm.rsplit('/').next().unwrap_or("").to_owned(),
                    path: norm,
                    is_dir: true,
                    ..Default::default()
                });
            }
            Err(HexError::NotFound(format!("dir not found: {norm}")))
        }
        async fn mkdir(&self, _parent_id: &str, name: &str) -> HexResult<String> {
            let mut guard = self.dirs.lock().unwrap();
            let id = format!("dir_{name}");
            guard.insert(format!("/{name}"), id.clone());
            Ok(id)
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
        async fn batch_rename(
            &self,
            _renames: &std::collections::HashMap<String, String>,
        ) -> HexResult<()> {
            Ok(())
        }
        async fn move_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn copy_files(&self, _target_dir_id: &str, _file_ids: &[String]) -> HexResult<()> {
            Ok(())
        }
        async fn delete_files(&self, file_ids: &[String]) -> HexResult<()> {
            self.deleted_ids
                .lock()
                .unwrap()
                .extend(file_ids.iter().cloned());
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
        async fn receive_share(
            &self,
            share_code: &str,
            receive_code: &str,
            target_dir_id: &str,
        ) -> HexResult<()> {
            self.received_shares.lock().unwrap().push((
                share_code.to_owned(),
                receive_code.to_owned(),
                target_dir_id.to_owned(),
                None,
            ));
            Ok(())
        }
        async fn receive_share_selective(
            &self,
            share_code: &str,
            receive_code: &str,
            target_dir_id: &str,
            file_ids: Option<&[String]>,
        ) -> HexResult<()> {
            self.received_shares.lock().unwrap().push((
                share_code.to_owned(),
                receive_code.to_owned(),
                target_dir_id.to_owned(),
                file_ids.map(|s| s.to_vec()),
            ));
            Ok(())
        }
    }

    async fn test_app_and_token() -> (tempfile::TempDir, AppState, Router, String) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = crate::routes::build_router(state.clone());
        let tok = crate::auth::issue_admin_token(&state.jwt_secret(), "admin").unwrap();
        (dir, state, app, tok)
    }

    async fn post_json(
        app: &Router,
        uri: &str,
        token: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (st, val)
    }

    #[tokio::test]
    async fn files_organize_local_only_organizes_selected_items() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let inbox = dir.path().join("inbox");
        let movies = dir.path().join("movies");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::create_dir_all(&movies).unwrap();
        std::fs::write(inbox.join("Dune.2021.1080p.mkv"), vec![0u8; 64]).unwrap();
        std::fs::write(inbox.join("Arrival.2016.1080p.mkv"), vec![0u8; 64]).unwrap();

        {
            let mut cfg = state.config.write();
            cfg.file_manager.local_roots = vec![LocalRootConfig {
                name: "inbox".into(),
                path: inbox.to_string_lossy().into_owned(),
                ..Default::default()
            }];
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "local-test".into(),
                enabled: true,
                task_type: "local".into(),
                local_mode: "move".into(),
                source_path: inbox.to_string_lossy().into_owned(),
                movie_dest_path: movies.to_string_lossy().into_owned(),
                tv_dest_path: movies.to_string_lossy().into_owned(),
                min_video_size_mb: 0,
                ..Default::default()
            }];
        }
        state
            .services
            .filemanager
            .set_local_roots(&state.config.read().file_manager.local_roots)
            .unwrap();

        let (st, res) = post_json(
            &app,
            "/api/files/organize",
            Some(&tok),
            json!({
                "source": "local",
                "task_index": 0,
                "root": "inbox",
                "paths": ["Dune.2021.1080p.mkv"]
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "unexpected response: {res}");
        // Unselected sibling file MUST remain untouched!
        assert!(inbox.join("Arrival.2016.1080p.mkv").exists());
        assert_eq!(res["report"]["processed"], 1);
    }

    #[tokio::test]
    async fn share_transfer_webhook_enforces_switch_accepts_link_and_creates_pipeline() {
        let (_dir, state, app, _tok) = test_app_and_token().await;
        let mock_drv = Arc::new(MockCloudDriver::new());
        state.drivers.register("115", mock_drv.clone());
        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "hook-secret".into();
            cfg.organizer.share_transfer.enabled = false;
        }

        // Disabled switch must fail closed with 403 when key is valid
        let (st_disabled, _) = post_json(
            &app,
            "/api/share-transfer?key=hook-secret",
            None,
            json!({ "link": "https://115cdn.com/s/sw12345?password=abcd" }),
        )
        .await;
        assert_eq!(st_disabled, StatusCode::FORBIDDEN);

        // Enable share transfer -> real 115 link succeeds into /HexGate收件箱 & creates pipeline job
        state.config.write().organizer.share_transfer.enabled = true;
        let (st, body) = post_json(
            &app,
            "/api/share-transfer?key=hook-secret",
            None,
            json!({
                "link": "https://115cdn.com/s/sw12345?password=abcd",
                "tmdb_id": 438631,
                "media_type": "movie",
                "title": "Dune"
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        assert_eq!(body["save_path"], DEFAULT_TRANSFER_INBOX_DIR);
        let pipe_id = body["pipeline_job_id"].as_i64().unwrap();
        assert!(pipe_id > 0);
        let job = state
            .store
            .get_media_pipeline_job(pipe_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.tmdb_id, 438631);
        assert_eq!(job.identity_mode, "locked");

        let calls = mock_drv.received_shares.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "sw12345");
        assert_eq!(calls[0].1, "abcd");
        assert_ne!(calls[0].2, "0");
    }

    #[tokio::test]
    async fn pending_deletions_purge_enforces_circuit_breaker_and_cleans_caches() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let mock_drv = Arc::new(MockCloudDriver::new());
        state.drivers.register("115", mock_drv.clone());
        let strm_out = dir.path().join("strm");
        std::fs::create_dir_all(strm_out.join("Movies")).unwrap();
        let strm_file = strm_out.join("Movies/Test1.strm");
        std::fs::write(&strm_file, "http://127.0.0.1/d/115/Movies/Test1.mkv").unwrap();

        {
            let mut cfg = state.config.write();
            cfg.emby.auto_delete_batch_limit_files = 2;
            cfg.strm.output_dir = strm_out.to_string_lossy().into_owned();
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "main".into(),
                enabled: true,
                storage_name: "115".into(),
                path: "/".into(),
                output_dir: strm_out.to_string_lossy().into_owned(),
                ..Default::default()
            }];
        }

        let past = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        for i in 1..=3 {
            let path = format!("/Movies/Test{i}.mkv");
            let pc = format!("pc_{i}");
            state
                .store
                .upsert_path_pickcodes_batch(&[(path.clone(), pc.clone())], 1)
                .await
                .unwrap();
            state
                .store
                .upsert_remote_file(&RemoteFileCacheRow {
                    driver_name: "115".into(),
                    parent_path: "/Movies".into(),
                    path: path.clone(),
                    file_id: format!("fid_{i}"),
                    parent_id: "dir_movies".into(),
                    name: format!("Test{i}.mkv"),
                    is_dir: false,
                    size: 1000,
                    pick_code: pc,
                    ..Default::default()
                })
                .await
                .unwrap();
            state
                .store
                .enqueue_pending_deletion(&PendingDeletionRow {
                    id: 0,
                    source: "wash".into(),
                    driver_name: "115".into(),
                    remote_file_id: format!("fid_{i}"),
                    remote_path: path,
                    local_path: String::new(),
                    size_bytes: 1000,
                    reason: "upgrade".into(),
                    status: "pending".into(),
                    purge_after: past.clone(),
                    error_message: String::new(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }

        // Without force -> 409 Conflict circuit breaker!
        let (st_blocked, blocked_body) =
            post_json(&app, "/api/deletions/pending/purge", Some(&tok), json!({})).await;
        assert_eq!(st_blocked, StatusCode::CONFLICT, "body={blocked_body}");
        assert_eq!(blocked_body["circuit_breaker"], true);
        assert_eq!(blocked_body["due_count"], 3);
        assert!(mock_drv.deleted_ids.lock().unwrap().is_empty());

        // With ?force=true -> purges cloud files, deletes path_pickcode, remote_file_cache, and .strm!
        let (st_ok, ok_body) = post_json(
            &app,
            "/api/deletions/pending/purge?force=true",
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK, "body={ok_body}");
        assert_eq!(ok_body["purged"], 3);
        assert_eq!(mock_drv.deleted_ids.lock().unwrap().len(), 3);
        assert!(
            state
                .store
                .get_pickcode_by_path("/Movies/Test1.mkv", 0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .store
                .get_remote_file_by_path("115", "/Movies/Test1.mkv")
                .await
                .unwrap()
                .is_none()
        );
        assert!(!strm_file.exists());
    }

    struct StatefulTreeDriver {
        kind: VfsKind,
        account: String,
        dirs: StdMutex<HashMap<String, Vec<VfsFile>>>,
        paths: StdMutex<HashMap<String, VfsFile>>,
        uploaded: StdMutex<Vec<(String, String, Vec<u8>)>>,
        deleted: StdMutex<Vec<Vec<String>>>,
        list_calls: std::sync::atomic::AtomicUsize,
        share_inject_files: StdMutex<Vec<VfsFile>>,
    }

    impl StatefulTreeDriver {
        fn new(kind: VfsKind, account: &str) -> Self {
            let mut paths = HashMap::new();
            paths.insert(
                "/".into(),
                VfsFile {
                    id: "root".into(),
                    name: "/".into(),
                    path: "/".into(),
                    is_dir: true,
                    ..Default::default()
                },
            );
            Self {
                kind,
                account: account.to_owned(),
                dirs: StdMutex::new(HashMap::new()),
                paths: StdMutex::new(paths),
                uploaded: StdMutex::new(Vec::new()),
                deleted: StdMutex::new(Vec::new()),
                list_calls: std::sync::atomic::AtomicUsize::new(0),
                share_inject_files: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for StatefulTreeDriver {
        fn kind(&self) -> VfsKind {
            self.kind
        }
        fn account_name(&self) -> &str {
            &self.account
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            if let Some(f) = self.paths.lock().unwrap().get(&norm).cloned() {
                return Ok(f);
            }
            Err(HexError::NotFound(format!("path not found: {norm}")))
        }
        async fn list_dir(&self, dir_id: &str) -> HexResult<Vec<VfsFile>> {
            self.list_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self
                .dirs
                .lock()
                .unwrap()
                .get(dir_id)
                .cloned()
                .unwrap_or_default())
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
        async fn mkdir(&self, parent_id: &str, name: &str) -> HexResult<String> {
            let new_id = format!("{parent_id}/{name}");
            let parent_path = self
                .paths
                .lock()
                .unwrap()
                .values()
                .find(|v| v.id == parent_id)
                .map(|v| v.path.clone())
                .unwrap_or_else(|| "/".into());
            let new_path = if parent_path == "/" {
                format!("/{name}")
            } else {
                format!("{parent_path}/{name}")
            };
            let entry = VfsFile {
                id: new_id.clone(),
                parent_id: parent_id.to_owned(),
                name: name.to_owned(),
                path: new_path.clone(),
                is_dir: true,
                ..Default::default()
            };
            self.paths.lock().unwrap().insert(new_path, entry.clone());
            self.dirs
                .lock()
                .unwrap()
                .entry(parent_id.to_owned())
                .or_default()
                .push(entry);
            Ok(new_id)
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
        async fn delete_files(&self, file_ids: &[String]) -> HexResult<()> {
            self.deleted.lock().unwrap().push(file_ids.to_vec());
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
            local_path: &StdPath,
            remote_dir_id: &str,
            remote_name: &str,
        ) -> HexResult<UploadOutcome> {
            let bytes = std::fs::read(local_path).unwrap();
            let size = bytes.len() as i64;
            self.uploaded.lock().unwrap().push((
                remote_dir_id.to_owned(),
                remote_name.to_owned(),
                bytes,
            ));
            self.dirs
                .lock()
                .unwrap()
                .entry(remote_dir_id.to_owned())
                .or_default()
                .push(VfsFile {
                    id: format!("{remote_dir_id}/{remote_name}"),
                    parent_id: remote_dir_id.to_owned(),
                    name: remote_name.to_owned(),
                    size,
                    is_dir: false,
                    ..Default::default()
                });
            Ok(UploadOutcome {
                rapid: remote_name.contains("rapid"),
                file_name: remote_name.to_owned(),
                file_size: size,
                sha1: String::new(),
                remote_dir_id: remote_dir_id.to_owned(),
                pick_code: Some("pc_up".into()),
            })
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
        async fn receive_share(
            &self,
            _share_code: &str,
            _receive_code: &str,
            target_dir_id: &str,
        ) -> HexResult<()> {
            let injected = self.share_inject_files.lock().unwrap().clone();
            self.dirs
                .lock()
                .unwrap()
                .entry(target_dir_id.to_owned())
                .or_default()
                .extend(injected);
            Ok(())
        }
        async fn receive_share_selective(
            &self,
            share_code: &str,
            receive_code: &str,
            target_dir_id: &str,
            _file_ids: Option<&[String]>,
        ) -> HexResult<()> {
            self.receive_share(share_code, receive_code, target_dir_id)
                .await
        }
    }

    async fn get_json(app: &Router, uri: &str, token: &str) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (st, val)
    }

    #[tokio::test]
    async fn persistent_remote_dir_cache_hit_miss_refresh_and_write_invalidation() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        let drv = Arc::new(StatefulTreeDriver::new(VfsKind::WebDav, "dav-cache"));
        drv.dirs.lock().unwrap().insert(
            "root".into(),
            vec![VfsFile {
                id: "f_1".into(),
                parent_id: "root".into(),
                name: "Movie.mkv".into(),
                path: "/Movie.mkv".into(),
                size: 2048,
                is_dir: false,
                ..Default::default()
            }],
        );
        state.drivers.register("dav-cache", drv.clone());

        // 1. First list -> live miss (cached: false, cache_source: "live")
        let (st1, res1) = get_json(
            &app,
            "/api/files/cloud/list?driver_name=dav-cache&path=/",
            &tok,
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "res1={res1}");
        assert_eq!(res1["cached"], false);
        assert_eq!(res1["cache_source"], "live");
        assert_eq!(res1["files"].as_array().unwrap().len(), 1);
        assert_eq!(drv.list_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 2. Second list -> cache hit (cached: true) without hitting driver again
        let (st2, res2) = get_json(
            &app,
            "/api/files/cloud/list?driver_name=dav-cache&path=/",
            &tok,
        )
        .await;
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(res2["cached"], true);
        assert_eq!(res2["cache_source"], "memory");
        assert_eq!(drv.list_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 3. `/api/files/list?force_refresh=true` bypasses cache -> cached: false
        let (st3, res3) = get_json(
            &app,
            "/api/files/list?storage=dav-cache&path=/&force_refresh=true",
            &tok,
        )
        .await;
        assert_eq!(st3, StatusCode::OK);
        assert_eq!(res3["cached"], false);
        assert_eq!(res3["cache_source"], "live");
        assert_eq!(drv.list_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // 4. Write op (mkdir) invalidates cache -> next list must be live again
        let (st_mk, _) = post_json(
            &app,
            "/api/files/cloud/mkdir",
            Some(&tok),
            json!({ "driver_name": "dav-cache", "path": "/", "name": "NewFolder" }),
        )
        .await;
        assert_eq!(st_mk, StatusCode::OK);

        let (st4, res4) = get_json(
            &app,
            "/api/files/cloud/list?driver_name=dav-cache&path=/",
            &tok,
        )
        .await;
        assert_eq!(st4, StatusCode::OK);
        assert_eq!(res4["cached"], false);
        assert_eq!(res4["files"].as_array().unwrap().len(), 2);
        assert_eq!(drv.list_calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn recursive_directory_bridge_copy_move_and_transfer_logs_persistence() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let local_root = dir.path().join("media_root");
        let pack_dir = local_root.join("SeriesPack");
        std::fs::create_dir_all(pack_dir.join("Season 1")).unwrap();
        std::fs::write(pack_dir.join("rapid_ep01.mkv"), b"rapid-video-bytes").unwrap();
        std::fs::write(pack_dir.join("Season 1").join("ep02.mkv"), b"normal-ep2").unwrap();

        {
            let mut cfg = state.config.write();
            cfg.file_manager.local_roots = vec![LocalRootConfig {
                name: "media".into(),
                path: local_root.to_string_lossy().into_owned(),
                ..Default::default()
            }];
        }
        state
            .services
            .filemanager
            .set_local_roots(&state.config.read().file_manager.local_roots)
            .unwrap();

        let cloud_dst = Arc::new(StatefulTreeDriver::new(VfsKind::P115, "dst-cloud"));
        cloud_dst.paths.lock().unwrap().insert(
            "/UploadDest".into(),
            VfsFile {
                id: "cid_dest".into(),
                name: "UploadDest".into(),
                path: "/UploadDest".into(),
                is_dir: true,
                ..Default::default()
            },
        );
        state.drivers.register("dst-cloud", cloud_dst.clone());

        // 1. Recursive directory bridge-copy (Local dir -> Cloud dir)
        let (st_cp, res_cp) = post_json(
            &app,
            "/api/files/bridge-copy",
            Some(&tok),
            json!({
                "source": "local",
                "target": "cloud",
                "source_root": "media",
                "target_driver_name": "dst-cloud",
                "paths": ["SeriesPack"],
                "destination": "/UploadDest"
            }),
        )
        .await;
        assert_eq!(st_cp, StatusCode::OK, "res_cp={res_cp}");
        assert_eq!(res_cp["failed"], 0);
        assert_eq!(res_cp["rapid"], 1);
        assert_eq!(res_cp["copied"], 1);
        assert!(res_cp["dirs_created"].as_u64().unwrap_or(0) >= 2);
        assert!(
            pack_dir.exists(),
            "bridge-copy must preserve local source dir"
        );

        // 2. Recursive directory bridge-move (Local dir -> Cloud dir) deletes source on clean completion
        let move_dir = local_root.join("MovePack");
        std::fs::create_dir_all(&move_dir).unwrap();
        std::fs::write(move_dir.join("clip.mkv"), b"clip-payload").unwrap();

        let (st_mv, res_mv) = post_json(
            &app,
            "/api/files/bridge-move",
            Some(&tok),
            json!({
                "source": "local",
                "target": "cloud",
                "source_root": "media",
                "target_driver_name": "dst-cloud",
                "paths": ["MovePack"],
                "destination": "/UploadDest"
            }),
        )
        .await;
        assert_eq!(st_mv, StatusCode::OK, "res_mv={res_mv}");
        assert_eq!(res_mv["failed"], 0);
        assert_eq!(res_mv["copied"], 1);
        assert_eq!(res_mv["source_deleted"], true);
        assert!(
            !move_dir.exists(),
            "bridge-move must delete local source dir when failed == 0"
        );

        // 3. Transfer logs persisted and queryable via GET /api/files/transfer-logs
        let (st_logs, res_logs) =
            get_json(&app, "/api/files/transfer-logs?limit=10&offset=0", &tok).await;
        assert_eq!(st_logs, StatusCode::OK, "res_logs={res_logs}");
        let logs = res_logs["logs"].as_array().unwrap();
        assert!(
            logs.len() >= 2,
            "expected >= 2 transfer_logs, got {}",
            logs.len()
        );
        assert_eq!(logs[0]["status"], "completed");
    }

    #[tokio::test]
    async fn p115_rapid_transfer_rejects_same_uid_across_different_account_names() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![
                hexgate_core::config::CookieAccount {
                    name: "主号终端A".into(),
                    cookie: "UID=987654_A1_1700000000; CID=cid1; SEID=seid1; KID=kid1".into(),
                    enabled: true,
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: "主号终端B".into(),
                    cookie: "UID=987654_R1_1700000001; CID=cid2; SEID=seid2; KID=kid2".into(),
                    enabled: true,
                    ..Default::default()
                },
            ];
        }

        let (st, body) = post_json(
            &app,
            "/api/files/115/rapid-transfer",
            Some(&tok),
            json!({
                "source_driver_name": "主号终端A",
                "target_driver_name": "主号终端B",
                "files": [{ "id": "f1", "name": "test.mkv", "size": 100, "sha1": "AABBCC" }],
                "destination": "/Movies"
            }),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "body={body}");
        assert!(body["error"].as_str().unwrap_or("").contains("987654"));
    }

    #[tokio::test]
    async fn share_transfer_records_original_names_for_organizer_dedupe() {
        let (_dir, state, app, _tok) = test_app_and_token().await;
        let drv = Arc::new(StatefulTreeDriver::new(VfsKind::P115, "115"));
        drv.share_inject_files.lock().unwrap().push(VfsFile {
            id: "dir_shared_pack".into(),
            name: "Dune.Part.Two.2024.2160p".into(),
            is_dir: true,
            ..Default::default()
        });
        drv.dirs.lock().unwrap().insert(
            "dir_shared_pack".into(),
            vec![VfsFile {
                id: "f_shared_mkv".into(),
                parent_id: "dir_shared_pack".into(),
                name: "Dune.Part.Two.2024.2160p.REMUX.mkv".into(),
                size: 1024 * 1024,
                is_dir: false,
                ..Default::default()
            }],
        );
        state.drivers.register("115", drv);
        {
            let mut cfg = state.config.write();
            cfg.system.webhook_api_key = "share-hook".into();
            cfg.organizer.share_transfer.enabled = true;
        }

        let (st, body) = post_json(
            &app,
            "/api/share-transfer?key=share-hook",
            None,
            json!({
                "link": "https://115cdn.com/s/swdedupe1?password=zzzz"
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "body={body}");

        // Both top-level folder and nested video file must be persisted into share_transfer_original_names!
        let found_nested = state
            .store
            .find_share_transfer_original_name("Dune.Part.Two.2024.2160p.REMUX.mkv")
            .await
            .unwrap();
        assert!(
            found_nested.is_some(),
            "nested share file original name should be recorded for Organizer deduplication"
        );
        assert_eq!(found_nested.unwrap().share_code, "swdedupe1");
    }

    #[tokio::test]
    async fn files_roots_groups_115_by_uid_and_never_duplicates_115_plugin() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        // Register runtime 115 + openlist drivers alongside configured plugins & multi-terminal cookies
        state.drivers.register(
            "115",
            Arc::new(StatefulTreeDriver::new(VfsKind::P115, "115")),
        );
        state.drivers.register(
            "家里NAS",
            Arc::new(StatefulTreeDriver::new(VfsKind::OpenList, "家里NAS")),
        );
        state.drivers.register(
            "ol-home",
            Arc::new(StatefulTreeDriver::new(VfsKind::OpenList, "ol-home")),
        );
        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![
                hexgate_core::config::CookieAccount {
                    name: "Qoo 微信小程序".into(),
                    enabled: true,
                    cookie: "UID=89231102_R1_1; CID=1; SEID=2".into(),
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: "Qoo 网页版".into(),
                    enabled: true,
                    cookie: "UID=89231102_A1_2; CID=3; SEID=4".into(),
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: "Qoo 115 iOS".into(),
                    enabled: false,
                    cookie: "UID=89231102_D1_3; CID=5; SEID=6".into(),
                    ..Default::default()
                },
            ];
            cfg.cookies.guest_cookies = vec![
                // Same UID as admin should collapse into the admin logical account
                hexgate_core::config::CookieAccount {
                    name: "Qoo TV".into(),
                    enabled: true,
                    cookie: "UID=89231102_T1_4; CID=7; SEID=8".into(),
                    ..Default::default()
                },
                // Separate guest UID with 2 terminals -> 1 logical guest account
                hexgate_core::config::CookieAccount {
                    name: "小号A QAndroid".into(),
                    enabled: true,
                    cookie: "UID=4012988_Q1_1; CID=9; SEID=10".into(),
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: "小号A TV".into(),
                    enabled: true,
                    cookie: "UID=4012988_T1_2; CID=11; SEID=12".into(),
                    ..Default::default()
                },
            ];
            cfg.plugins.instances = vec![
                PluginInstanceConfig {
                    id: "builtin-115".into(),
                    name: "115".into(),
                    plugin_type: "115".into(),
                    category: "storage".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ol-home".into(),
                    name: "家里NAS".into(),
                    plugin_type: "openlist".into(),
                    category: "storage".into(),
                    enabled: true,
                    base_url: "http://192.168.1.2:5244".into(),
                    ..Default::default()
                },
            ];
        }

        let (st, body) = get_json(&app, "/api/files/roots", &tok).await;
        assert_eq!(st, StatusCode::OK, "body={body}");

        let accounts = body["accounts_115"].as_array().unwrap();
        assert_eq!(
            accounts.len(),
            2,
            "expected 2 UID-grouped 115 accounts: {accounts:?}"
        );
        assert_eq!(accounts[0]["id"], "cookie:uid:89231102");
        assert_eq!(accounts[0]["name"], "Qoo");
        assert_eq!(accounts[0]["role"], "admin");
        assert_eq!(accounts[0]["cookie_count"], 3);
        let aliases0: Vec<&str> = accounts[0]["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            aliases0.contains(&"Qoo 115 iOS"),
            "disabled sibling alias missing: {aliases0:?}"
        );

        assert_eq!(accounts[1]["id"], "cookie:uid:4012988");
        assert_eq!(accounts[1]["name"], "小号A");
        assert_eq!(accounts[1]["role"], "guest");
        assert_eq!(accounts[1]["cookie_count"], 2);

        let storages = body["cloud_storages"].as_array().unwrap();
        let count_115 = storages
            .iter()
            .filter(|s| s["type"].as_str() == Some("115"))
            .count();
        assert_eq!(
            count_115, 2,
            "115 plugin/runtime driver must NOT be listed again alongside logical 115 accounts: {storages:?}"
        );
        let count_ol = storages
            .iter()
            .filter(|s| s["type"].as_str() == Some("openlist"))
            .count();
        assert_eq!(
            count_ol, 1,
            "plugin id/name runtime alias must NOT duplicate openlist storage: {storages:?}"
        );
        let ol = storages
            .iter()
            .find(|s| s["type"].as_str() == Some("openlist"))
            .unwrap();
        assert_eq!(ol["id"], "storage:家里NAS");
    }

    #[tokio::test]
    async fn storages_test_supports_all_driver_types_including_local_123pan_alipan_and_guangya() {
        use tokio::net::TcpListener;

        let (dir, _state, app, tok) = test_app_and_token().await;

        // 1. LocalFS ad-hoc test
        let local_test_dir = dir.path().join("local_probe");
        std::fs::create_dir_all(&local_test_dir).unwrap();
        std::fs::write(local_test_dir.join("a.mkv"), b"123").unwrap();
        let (st_local, body_local) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "LocalMedia",
                "type": "local",
                "root_path": local_test_dir.to_string_lossy()
            }),
        )
        .await;
        assert_eq!(st_local, StatusCode::OK, "body_local={body_local}");
        assert_eq!(body_local["ok"], true);
        assert_eq!(body_local["type"], "local");
        assert_eq!(body_local["root_entries"], 1);

        // 2. Mock HTTP server answering 123pan, Alipan, and Guangya root listing endpoints
        let mock_router = Router::new()
            .route(
                "/api/v2/file/list",
                get(|| async {
                    Json(json!({
                        "code": 0,
                        "message": "ok",
                        "data": {
                            "fileList": [
                                { "fileId": 1001, "filename": "Movies", "type": 1, "size": 0 }
                            ],
                            "lastFileId": -1
                        }
                    }))
                }),
            )
            .route(
                "/adrive/v1.0/openFile/list",
                post(|| async {
                    Json(json!({
                        "items": [
                            { "file_id": "65a1b2c3d4e5f60718293a4b5c6d7e8f90123456", "name": "Anime", "type": "folder" }
                        ],
                        "next_marker": ""
                    }))
                }),
            )
            .route(
                "/userres/v1/file/get_file_list",
                post(|| async {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "list": [
                                {
                                    "fileId": "550e8400-e29b-41d4-a716-446655440000",
                                    "parentId": "00000000-0000-0000-0000-000000000000",
                                    "fileName": "Shows",
                                    "fileType": 0,
                                    "fileSize": 0
                                }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/api/fs/get",
                post(|| async {
                    Json(json!({
                        "code": 200,
                        "data": { "name": "/", "is_dir": true }
                    }))
                }),
            )
            .route(
                "/api/fs/list",
                post(|| async {
                    Json(json!({
                        "code": 200,
                        "data": {
                            "content": [
                                { "name": "Movies", "is_dir": true },
                                { "name": "note.txt", "is_dir": false }
                            ]
                        }
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_router).await;
        });
        let base_url = format!("http://{addr}");

        // 2a. 123pan ad-hoc test
        let (st_123, body_123) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "my-123pan",
                "type": "123pan",
                "base_url": base_url,
                "token": "test-123-token"
            }),
        )
        .await;
        assert_eq!(st_123, StatusCode::OK, "body_123={body_123}");
        assert_eq!(body_123["ok"], true);
        assert_eq!(body_123["type"], "123pan");
        assert_eq!(body_123["root_entries"], 1);

        // 2b. Alipan ad-hoc test
        let (st_ali, body_ali) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "my-alipan",
                "type": "alipan",
                "base_url": base_url,
                "extra": {
                    "access_token": "ali-token",
                    "drive_id": "drv-1"
                }
            }),
        )
        .await;
        assert_eq!(st_ali, StatusCode::OK, "body_ali={body_ali}");
        assert_eq!(body_ali["ok"], true);
        assert_eq!(body_ali["type"], "alipan");
        assert_eq!(body_ali["root_entries"], 1);

        // 2c. OpenList ad-hoc test
        let (st_ol, body_ol) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "my-openlist",
                "type": "openlist",
                "base_url": base_url,
                "token": "ol-tok"
            }),
        )
        .await;
        assert_eq!(st_ol, StatusCode::OK, "body_ol={body_ol}");
        assert_eq!(body_ol["ok"], true);
        assert_eq!(body_ol["type"], "openlist");
        assert_eq!(body_ol["root_entries"], 2);

        // 2d. Guangya (cloud139/guangyapan) ad-hoc test
        let (st_gy, body_gy) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "my-guangya",
                "type": "guangyapan",
                "base_url": base_url,
                "extra": {
                    "access_token": "gy-token",
                    "device_id": "dev-1",
                    "root_folder_id": "00000000-0000-0000-0000-000000000000"
                }
            }),
        )
        .await;
        assert_eq!(st_gy, StatusCode::OK, "body_gy={body_gy}");
        assert_eq!(body_gy["ok"], true);
        assert_eq!(body_gy["type"], "guangyapan");
        assert_eq!(body_gy["root_entries"], 1);

        // 2e. Unsupported explicit type must fail with 502 (never silently fall back to 115)
        let (st_bad, _) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "unknown-drv",
                "type": "nonexistent_cloud_type"
            }),
        )
        .await;
        assert_eq!(st_bad, StatusCode::BAD_GATEWAY);
    }

    struct RecordingCloudDriver {
        kind: VfsKind,
        name: String,
        root_id: String,
        mkdir_calls: StdMutex<Vec<(String, String)>>,
        move_calls: StdMutex<Vec<(String, Vec<String>)>>,
        copy_calls: StdMutex<Vec<(String, Vec<String>)>>,
        list_calls: StdMutex<Vec<String>>,
    }

    impl RecordingCloudDriver {
        fn new(kind: VfsKind, name: &str, root_id: &str) -> Self {
            Self {
                kind,
                name: name.to_owned(),
                root_id: root_id.to_owned(),
                mkdir_calls: StdMutex::new(Vec::new()),
                move_calls: StdMutex::new(Vec::new()),
                copy_calls: StdMutex::new(Vec::new()),
                list_calls: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for RecordingCloudDriver {
        fn kind(&self) -> VfsKind {
            self.kind
        }
        fn account_name(&self) -> &str {
            &self.name
        }
        async fn list_dir(&self, dir_id: &str) -> HexResult<Vec<VfsFile>> {
            self.list_calls.lock().unwrap().push(dir_id.to_owned());
            Ok(vec![])
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            let norm = normalize_cloud_path(path);
            if norm == "/" {
                return Ok(VfsFile {
                    id: self.root_id.clone(),
                    name: "/".into(),
                    path: "/".into(),
                    is_dir: true,
                    ..Default::default()
                });
            }
            Err(HexError::NotFound(format!("path not found: {norm}")))
        }
        async fn mkdir(&self, parent_id: &str, name: &str) -> HexResult<String> {
            self.mkdir_calls
                .lock()
                .unwrap()
                .push((parent_id.to_owned(), name.to_owned()));
            Ok(format!("new_{name}"))
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _max_depth: Option<u8>,
        ) -> HexResult<Vec<VfsFile>> {
            Ok(vec![])
        }
        async fn resolve_download(&self, _pick_code: &str, _ua: &str) -> HexResult<DownloadInfo> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn batch_rename(&self, _renames: &HashMap<String, String>) -> HexResult<()> {
            Ok(())
        }
        async fn move_files(&self, target_dir_id: &str, file_ids: &[String]) -> HexResult<()> {
            self.move_calls
                .lock()
                .unwrap()
                .push((target_dir_id.to_owned(), file_ids.to_vec()));
            Ok(())
        }
        async fn copy_files(&self, target_dir_id: &str, file_ids: &[String]) -> HexResult<()> {
            self.copy_calls
                .lock()
                .unwrap()
                .push((target_dir_id.to_owned(), file_ids.to_vec()));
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
            Ok(vec![])
        }
        async fn upload_file(
            &self,
            _local_path: &StdPath,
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
    async fn non_numeric_cloud_dir_ids_storage_prefix_and_mkdir_driver_resolution() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        let ali_hex_id = "65a1b2c3d4e5f60718293a4b5c6d7e8f90123456";
        let guangya_uuid = "550e8400-e29b-41d4-a716-446655440000";
        let c189_root = "-11";

        let ali = Arc::new(RecordingCloudDriver::new(
            VfsKind::Alipan,
            "alipan-main",
            "root",
        ));
        let gy = Arc::new(RecordingCloudDriver::new(
            VfsKind::Guangya,
            "guangya-main",
            guangya_uuid,
        ));
        let c189 = Arc::new(RecordingCloudDriver::new(
            VfsKind::Cloud189,
            "cloud189-main",
            c189_root,
        ));
        state.drivers.register("alipan-main", ali.clone());
        state.drivers.register("guangya-main", gy.clone());
        state.drivers.register("cloud189-main", c189.clone());

        // 1. Aliyun 40-char hex target_dir_id + `storage:` prefix on move & mkdir
        let (st_ali_mv, body_ali_mv) = post_json(
            &app,
            "/api/files/cloud/move",
            Some(&tok),
            json!({
                "driver_name": "storage:alipan-main",
                "file_ids": ["file_a"],
                "target_dir_id": ali_hex_id
            }),
        )
        .await;
        assert_eq!(st_ali_mv, StatusCode::OK, "body={body_ali_mv}");
        assert_eq!(
            ali.move_calls.lock().unwrap().as_slice(),
            &[(ali_hex_id.to_owned(), vec!["file_a".to_owned()])]
        );

        let (st_ali_mk, body_ali_mk) = post_json(
            &app,
            "/api/files/cloud/mkdir",
            Some(&tok),
            json!({
                "driver_name": "storage:alipan-main",
                "parent_id": ali_hex_id,
                "name": "SubAli"
            }),
        )
        .await;
        assert_eq!(st_ali_mk, StatusCode::OK, "body={body_ali_mk}");
        assert_eq!(
            ali.mkdir_calls.lock().unwrap().as_slice(),
            &[(ali_hex_id.to_owned(), "SubAli".to_owned())]
        );

        // 2. Guangya UUID target_dir_id + `storage:` prefix on copy & mkdir
        let (st_gy_cp, body_gy_cp) = post_json(
            &app,
            "/api/files/storage:guangya-main/copy",
            Some(&tok),
            json!({
                "ids": ["gy_file_1"],
                "destination": guangya_uuid
            }),
        )
        .await;
        assert_eq!(st_gy_cp, StatusCode::OK, "body={body_gy_cp}");
        assert_eq!(
            gy.copy_calls.lock().unwrap().as_slice(),
            &[(guangya_uuid.to_owned(), vec!["gy_file_1".to_owned()])]
        );

        let (st_gy_mk, body_gy_mk) = post_json(
            &app,
            "/api/files/storage:guangya-main/mkdir",
            Some(&tok),
            json!({
                "parent_id": guangya_uuid,
                "name": "SubGY"
            }),
        )
        .await;
        assert_eq!(st_gy_mk, StatusCode::OK, "body={body_gy_mk}");
        assert_eq!(
            gy.mkdir_calls.lock().unwrap().as_slice(),
            &[(guangya_uuid.to_owned(), "SubGY".to_owned())]
        );

        // 3. Cloud189 `-11` negative root ID on move, list, and mkdir
        let (st_189_mv, body_189_mv) = post_json(
            &app,
            "/api/files/cloud/move",
            Some(&tok),
            json!({
                "driver_name": "storage:cloud189-main",
                "file_ids": ["f189"],
                "target_dir_id": c189_root
            }),
        )
        .await;
        assert_eq!(st_189_mv, StatusCode::OK, "body={body_189_mv}");
        assert_eq!(
            c189.move_calls.lock().unwrap().as_slice(),
            &[(c189_root.to_owned(), vec!["f189".to_owned()])]
        );

        let (st_189_ls, body_189_ls) = get_json(
            &app,
            "/api/files/cloud/list?driver_name=storage:cloud189-main&path=-11",
            &tok,
        )
        .await;
        assert_eq!(st_189_ls, StatusCode::OK, "body={body_189_ls}");
        assert_eq!(
            c189.list_calls.lock().unwrap().as_slice(),
            &[c189_root.to_owned()]
        );

        let (st_189_mk, body_189_mk) = post_json(
            &app,
            "/api/files/cloud/mkdir",
            Some(&tok),
            json!({
                "driver_name": "storage:cloud189-main",
                "parent_id": c189_root,
                "name": "Sub189"
            }),
        )
        .await;
        assert_eq!(st_189_mk, StatusCode::OK, "body={body_189_mk}");
        assert_eq!(
            c189.mkdir_calls.lock().unwrap().as_slice(),
            &[(c189_root.to_owned(), "Sub189".to_owned())]
        );
    }

    struct AlreadyReceivedShareDriver;

    #[async_trait]
    impl StorageDriver for AlreadyReceivedShareDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "115"
        }
        async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
            Ok(vec![VfsFile {
                id: "f_exist_1".into(),
                name: "Arrival.2016.2160p.mkv".into(),
                size: 8192,
                is_dir: false,
                ..Default::default()
            }])
        }
        async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
            Ok(VfsFile {
                id: "cid_inbox".into(),
                name: "HexGate收件箱".into(),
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
            Ok(vec![])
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
            Ok(vec![])
        }
        async fn upload_file(
            &self,
            _local_path: &StdPath,
            _remote_dir_id: &str,
            _remote_name: &str,
        ) -> HexResult<UploadOutcome> {
            Err(HexError::Unsupported("mock".into()))
        }
        async fn space_info(&self) -> HexResult<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
        async fn list_share_files(
            &self,
            _share_code: &str,
            _receive_code: &str,
            _cid: &str,
        ) -> HexResult<Vec<VfsFile>> {
            Ok(vec![VfsFile {
                id: "sh_1".into(),
                name: "Arrival.2016.2160p.mkv".into(),
                is_dir: false,
                ..Default::default()
            }])
        }
        async fn receive_share(
            &self,
            _share_code: &str,
            _receive_code: &str,
            _target_dir_id: &str,
        ) -> HexResult<()> {
            Err(HexError::Other("115 errno=4100024 文件已接收".into()))
        }
    }

    #[tokio::test]
    async fn share_transfer_tolerates_already_received_and_enforces_enabled_switch_on_authed_routes()
     {
        let (_dir, state, app, tok) = test_app_and_token().await;
        state
            .drivers
            .register("115", Arc::new(AlreadyReceivedShareDriver));
        state.config.write().organizer.share_transfer.enabled = false;

        // 1. Authed /api/organizer/share-transfer and /api/files/share-transfer MUST enforce enabled switch
        let (st_org_disabled, _) = post_json(
            &app,
            "/api/organizer/share-transfer",
            Some(&tok),
            json!({ "link": "https://115cdn.com/s/swdup1?password=abcd" }),
        )
        .await;
        assert_eq!(st_org_disabled, StatusCode::FORBIDDEN);

        let (st_files_disabled, _) = post_json(
            &app,
            "/api/files/share-transfer",
            Some(&tok),
            json!({ "link": "https://115cdn.com/s/swdup1?password=abcd" }),
        )
        .await;
        assert_eq!(st_files_disabled, StatusCode::FORBIDDEN);

        // 2. When enabled, already-received error from 115 succeeds with already_received=true & top_level recovered
        state.config.write().organizer.share_transfer.enabled = true;
        let (st_ok, body_ok) = post_json(
            &app,
            "/api/organizer/share-transfer",
            Some(&tok),
            json!({ "link": "https://115cdn.com/s/swdup1?password=abcd" }),
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK, "body_ok={body_ok}");
        assert_eq!(body_ok["already_received"], true);
        assert_eq!(body_ok["data"]["already_received"], true);
        assert_eq!(
            body_ok["data"]["top_level"],
            json!(["Arrival.2016.2160p.mkv"])
        );
        assert!(body_ok["pipeline_job_id"].as_i64().unwrap_or(0) > 0);
    }

    #[tokio::test]
    async fn rapid_transfer_rejects_unknown_explicit_account_without_primary_fallback() {
        let (_dir, state, app, tok) = test_app_and_token().await;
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
        assert!(state.pool115.primary_driver().is_some());

        // 1. resolve_rapid_transfer_files MUST reject an unknown explicit account (never fall back to primary!)
        let bad_req = RapidTransferReq {
            source_driver_name: "cookie:uid:999999".into(),
            target_driver_name: "cookie:uid:333444".into(),
            source_ids: vec!["file_1".into()],
            ..Default::default()
        };
        let err = resolve_rapid_transfer_files(&state, &bad_req)
            .await
            .unwrap_err();
        assert!(
            err.contains("999999"),
            "expected explicit unknown account error, got: {err}"
        );

        // 2. HTTP endpoint rejects unknown explicit source or target account with 400 (even when files[] is supplied)
        let (st_src_bad, body_src_bad) = post_json(
            &app,
            "/api/files/115/rapid-transfer",
            Some(&tok),
            json!({
                "source_driver_name": "cookie:uid:999999",
                "target_driver_name": "cookie:uid:333444",
                "files": [{ "id": "f1", "name": "movie.mkv", "size": 100, "sha1": "AABBCC" }],
                "destination": "/Movies"
            }),
        )
        .await;
        assert_eq!(st_src_bad, StatusCode::BAD_REQUEST, "body={body_src_bad}");
        assert!(
            body_src_bad["error"]
                .as_str()
                .unwrap_or("")
                .contains("999999")
        );

        let (st_dst_bad, body_dst_bad) = post_json(
            &app,
            "/api/files/115/rapid-transfer",
            Some(&tok),
            json!({
                "source_driver_name": "cookie:uid:111222",
                "target_driver_name": "不存在的账号",
                "files": [{ "id": "f1", "name": "movie.mkv", "size": 100, "sha1": "AABBCC" }],
                "destination": "/Movies"
            }),
        )
        .await;
        assert_eq!(st_dst_bad, StatusCode::BAD_REQUEST, "body={body_dst_bad}");
        assert!(
            body_dst_bad["error"]
                .as_str()
                .unwrap_or("")
                .contains("不存在的账号")
        );

        // 3. Same-UID guard recognizes cookie:uid:<uid> and suffix-stripped logical name as the same UID
        assert_eq!(
            resolve_115_account_uid(&state, "cookie:uid:111222").as_deref(),
            Some("111222")
        );
        assert_eq!(
            resolve_115_account_uid(&state, "张三").as_deref(),
            Some("111222")
        );
        let (st_same, body_same) = post_json(
            &app,
            "/api/files/115/rapid-transfer",
            Some(&tok),
            json!({
                "source_driver_name": "cookie:uid:111222",
                "target_driver_name": "张三",
                "files": [{ "id": "f1", "name": "movie.mkv", "size": 100, "sha1": "AABBCC" }],
                "destination": "/Movies"
            }),
        )
        .await;
        assert_eq!(st_same, StatusCode::BAD_REQUEST, "body={body_same}");
        assert!(body_same["error"].as_str().unwrap_or("").contains("111222"));

        // 4. resolve_cloud_driver never silently falls back to primary for unknown explicit names
        assert!(resolve_cloud_driver(&state, "cookie:uid:111222").is_some());
        assert!(resolve_cloud_driver(&state, "张三").is_some());
        assert!(resolve_cloud_driver(&state, "cookie:uid:999999").is_none());
    }

    #[tokio::test]
    async fn files_roots_and_cloud_driver_resolve_unnamed_115_accounts_and_legacy_aliases() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![
                hexgate_core::config::CookieAccount {
                    name: String::new(),
                    cookie: "UID=900001_A1_1; CID=c0; SEID=s0".into(),
                    enabled: false,
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: String::new(),
                    cookie: "UID=111222_A1_1; CID=c1; SEID=s1".into(),
                    enabled: true,
                    ..Default::default()
                },
            ];
            cfg.cookies.guest_cookies = vec![hexgate_core::config::CookieAccount {
                name: String::new(),
                cookie: "UID=333444_T1_1; CID=c2; SEID=s2".into(),
                enabled: true,
                ..Default::default()
            }];
        }
        state.sync_runtime_from_config().unwrap();

        let (st, body) = get_json(&app, "/api/files/roots", &tok).await;
        assert_eq!(st, StatusCode::OK, "body={body}");

        let accounts = body["accounts_115"].as_array().unwrap();
        assert_eq!(accounts.len(), 2, "accounts={accounts:?}");
        assert_eq!(accounts[0]["name"], "主账号 #2");
        assert_eq!(accounts[1]["name"], "客号 #1");

        let aliases0: Vec<&str> = accounts[0]["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(aliases0.contains(&"管理员账号 #1"), "aliases0={aliases0:?}");

        let aliases1: Vec<&str> = accounts[1]["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(aliases1.contains(&"访客账号 #1"), "aliases1={aliases1:?}");

        // Both canonical names and legacy labels resolve to the exact underlying drivers
        assert_eq!(
            resolve_cloud_driver(&state, "主账号 #2")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("主账号 #2")
        );
        assert_eq!(
            resolve_cloud_driver(&state, "管理员账号 #1")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("主账号 #2")
        );
        assert_eq!(
            resolve_cloud_driver(&state, "客号 #1")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("客号 #1")
        );
        assert_eq!(
            resolve_cloud_driver(&state, "访客账号 #1")
                .map(|d| d.account_name().to_owned())
                .as_deref(),
            Some("客号 #1")
        );
    }

    #[tokio::test]
    async fn openlist_transfer_preserves_root_slash_and_rejects_zero_mapping() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        let ol = Arc::new(RecordingCloudDriver::new(
            VfsKind::OpenList,
            "ol-root-test",
            "/",
        ));
        state.drivers.register("ol-root-test", ol.clone());

        for target in ["/", "", "0"] {
            let (st, body) = post_json(
                &app,
                "/api/files/cloud/move",
                Some(&tok),
                json!({
                    "driver_name": "storage:ol-root-test",
                    "file_ids": ["/Sub/demo.mkv"],
                    "target_dir_id": target
                }),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "target={target} body={body}");
        }

        let (st_cp, body_cp) = post_json(
            &app,
            "/api/files/storage:ol-root-test/copy",
            Some(&tok),
            json!({
                "ids": ["/Sub/demo.mkv"],
                "destination": "/"
            }),
        )
        .await;
        assert_eq!(st_cp, StatusCode::OK, "body_cp={body_cp}");

        let moves = ol.move_calls.lock().unwrap().clone();
        assert_eq!(moves.len(), 3);
        for (dst, files) in &moves {
            assert_eq!(dst, "/", "OpenList root must stay '/', never '0' or '/0'");
            assert_eq!(files, &vec!["/Sub/demo.mkv".to_owned()]);
        }
        assert_eq!(
            ol.copy_calls.lock().unwrap().as_slice(),
            &[("/".to_owned(), vec!["/Sub/demo.mkv".to_owned()])]
        );
        assert!(!looks_like_cloud_dir_id("2024", Some(VfsKind::OpenList)));
    }

    #[tokio::test]
    async fn cleanup_purged_deletion_artifacts_blocks_path_traversal_and_outside_files() {
        let (dir, state, _app, _tok) = test_app_and_token().await;
        let allowed_strm = dir.path().join("allowed_strm");
        let outside_dir = dir.path().join("outside_secret");
        std::fs::create_dir_all(allowed_strm.join("Movies")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let good_strm = allowed_strm.join("Movies/Safe.strm");
        let outside_secret = outside_dir.join("KeepMe.strm");
        std::fs::write(&good_strm, "http://127.0.0.1/strm/api/302?path=Safe.mkv").unwrap();
        std::fs::write(&outside_secret, "sensitive-do-not-delete").unwrap();

        let traversal_path = allowed_strm
            .join("Movies")
            .join("..")
            .join("..")
            .join("outside_secret")
            .join("KeepMe.strm");

        #[cfg(unix)]
        let symlink_escape = {
            let link = allowed_strm.join("Movies/escape.strm");
            std::os::unix::fs::symlink(&outside_secret, &link).unwrap();
            link
        };

        {
            let mut cfg = state.config.write();
            cfg.strm.output_dir = allowed_strm.to_string_lossy().into_owned();
            cfg.emby.hexgate_strm_path = String::new();
            cfg.file_manager.local_roots = vec![];
        }
        let cfg = state.config_snapshot();

        #[cfg(unix)]
        let combined_local = format!(
            "{}|{}|{}|{}",
            good_strm.to_string_lossy(),
            traversal_path.to_string_lossy(),
            outside_secret.to_string_lossy(),
            symlink_escape.to_string_lossy()
        );
        #[cfg(not(unix))]
        let combined_local = format!(
            "{}|{}|{}",
            good_strm.to_string_lossy(),
            traversal_path.to_string_lossy(),
            outside_secret.to_string_lossy()
        );

        let item = PendingDeletionRow {
            id: 1,
            source: "emby".into(),
            driver_name: "115".into(),
            remote_file_id: String::new(),
            remote_path: String::new(),
            local_path: combined_local,
            size_bytes: 0,
            reason: "test".into(),
            status: "pending".into(),
            purge_after: String::new(),
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let outcome = cleanup_purged_deletion_artifacts(&state, &cfg, &item).await;
        assert_eq!(
            outcome.removed_strms,
            vec![good_strm.to_string_lossy().into_owned()]
        );
        assert!(
            !outcome.explicit_local_errors.is_empty(),
            "blocked traversal/outside/symlink explicit local paths must be reported as errors"
        );
        assert!(
            !good_strm.exists(),
            "file inside allowed root should be deleted"
        );
        assert!(
            outside_secret.exists(),
            "file outside allowed root must NEVER be deleted via direct path, .. traversal, or symlink escape"
        );
    }

    #[tokio::test]
    async fn test_storage_open115_passes_custom_base_url() {
        use tokio::net::TcpListener;

        let (_dir, _state, app, tok) = test_app_and_token().await;
        let mock_router = Router::new().route(
            "/open/user/info",
            get(|| async {
                Json(json!({
                    "state": true,
                    "code": 0,
                    "data": {
                        "user_id": "556677",
                        "user_name": "OpenProxyUser",
                        "rt_space_info": {
                            "all_total": { "size": 2000 },
                            "all_use": { "size": 500 },
                            "all_remain": { "size": 1500 }
                        }
                    }
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_router).await;
        });
        let base_url = format!("http://{addr}");

        let (st, body) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "open115-custom",
                "type": "115",
                "base_url": base_url,
                "extra": {
                    "access_token": "custom-open-token"
                }
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["user_id"], "556677");
        assert_eq!(body["user_name"], "OpenProxyUser");
    }

    #[tokio::test]
    async fn canonical_cache_key_shared_across_aliases_and_numeric_cid_skips_sqlite_l2() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        let drv = Arc::new(StatefulTreeDriver::new(VfsKind::P115, "main115"));
        drv.dirs.lock().unwrap().insert(
            "root".into(),
            vec![VfsFile {
                id: "f_1".into(),
                parent_id: "root".into(),
                name: "Dune.mkv".into(),
                path: "/Dune.mkv".into(),
                size: 1024,
                is_dir: false,
                ..Default::default()
            }],
        );
        drv.dirs.lock().unwrap().insert(
            "987654".into(),
            vec![VfsFile {
                id: "f_cid_1".into(),
                parent_id: "987654".into(),
                name: "InsideCid.mkv".into(),
                path: String::new(),
                size: 512,
                is_dir: false,
                ..Default::default()
            }],
        );
        state.drivers.register("115", drv.clone());
        state.drivers.register("main115", drv.clone());

        // 1. List via alias `/api/files/115/list?path=/` populates canonical key "main115"
        let (st1, res1) = get_json(&app, "/api/files/115/list?path=/", &tok).await;
        assert_eq!(st1, StatusCode::OK, "res1={res1}");
        assert_eq!(res1["cached"], false);
        assert_eq!(drv.list_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 2. List via `storage:main115` hits the SAME canonical cache entry without extra driver call
        let (st2, res2) = get_json(
            &app,
            "/api/files/cloud/list?driver_name=storage:main115&path=/",
            &tok,
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "res2={res2}");
        assert_eq!(res2["cached"], true);
        assert_eq!(res2["cache_source"], "memory");
        assert_eq!(drv.list_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 3. Mutation via alias `"115"` invalidates canonical key `"main115"`
        let (st_mk, res_mk) = post_json(
            &app,
            "/api/files/cloud/mkdir",
            Some(&tok),
            json!({ "driver_name": "115", "path": "/", "name": "CreatedViaAlias" }),
        )
        .await;
        assert_eq!(st_mk, StatusCode::OK, "res_mk={res_mk}");

        // 4. Subsequent list via `storage:main115` must be live and observe the new directory
        let (st3, res3) = get_json(
            &app,
            "/api/files/cloud/list?driver_name=storage:main115&path=/",
            &tok,
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "res3={res3}");
        assert_eq!(res3["cached"], false);
        assert_eq!(res3["files"].as_array().unwrap().len(), 2);
        assert_eq!(drv.list_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // 5. Bare numeric `cid` listing via `/api/files/115/list?path=987654` must NOT pollute SQLite L2
        let (st_cid, res_cid) = get_json(&app, "/api/files/115/list?path=987654", &tok).await;
        assert_eq!(st_cid, StatusCode::OK, "res_cid={res_cid}");
        assert_eq!(res_cid["files"].as_array().unwrap().len(), 1);
        assert!(
            state
                .store
                .get_remote_dir_cache("main115", "987654")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .store
                .get_remote_file_dir_cache("main115", "987654")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn cleanup_purged_deletion_artifacts_purges_canonical_driver_cache_rows() {
        let (_dir, state, _app, _tok) = test_app_and_token().await;
        let drv = Arc::new(StatefulTreeDriver::new(VfsKind::P115, "main115"));
        state.drivers.register("115", drv.clone());
        state.drivers.register("main115", drv);

        state
            .store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "main115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/OldCopy.mkv".into(),
                file_id: "fid_old_1".into(),
                parent_id: "dir_movies".into(),
                name: "OldCopy.mkv".into(),
                is_dir: false,
                size: 4096,
                pick_code: "pc_old_1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            state
                .store
                .get_remote_file_by_path("main115", "/Movies/OldCopy.mkv")
                .await
                .unwrap()
                .is_some()
        );

        let cfg = state.config_snapshot();
        let item = PendingDeletionRow {
            id: 42,
            source: "wash".into(),
            driver_name: "115".into(),
            remote_file_id: "fid_old_1".into(),
            remote_path: "/Movies/OldCopy.mkv".into(),
            local_path: String::new(),
            size_bytes: 4096,
            reason: "upgrade".into(),
            status: "pending".into(),
            purge_after: String::new(),
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let _ = cleanup_purged_deletion_artifacts(&state, &cfg, &item).await;
        assert!(
            state
                .store
                .get_remote_file_by_path("main115", "/Movies/OldCopy.mkv")
                .await
                .unwrap()
                .is_none(),
            "cache row stored under canonical driver key must be deleted even when PendingDeletionRow used alias '115'"
        );
    }

    #[tokio::test]
    async fn d2_p0_2_purge_single_deletion_propagates_error_and_preserves_artifacts_on_failure() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let strm_root = dir.path().join("strm");
        std::fs::create_dir_all(&strm_root).unwrap();
        let strm_file = strm_root.join("FailMovie.strm");
        std::fs::write(&strm_file, "http://127.0.0.1:2083/d/openlist/FailMovie.mkv").unwrap();

        {
            let mut cfg = state.config_snapshot();
            cfg.emby.hexgate_strm_path = strm_root.to_string_lossy().into_owned();
            state.persist_config(None, cfg).unwrap();
        }

        // Register a mock driver whose `delete_files` always returns an upstream error
        struct FailingDeleteDriver;
        #[async_trait]
        impl StorageDriver for FailingDeleteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "faildrv"
            }
            async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> HexResult<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _m: Option<u8>,
            ) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> HexResult<DownloadInfo> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> HexResult<()> {
                Ok(())
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn copy_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
                Err(HexError::Upstream {
                    code: 500,
                    message: "remote delete 500".into(),
                })
            }
            async fn list_changes(&self, _l: usize, _p: usize) -> HexResult<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _n: &str,
            ) -> HexResult<UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn space_info(&self) -> HexResult<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }
        state
            .drivers
            .register("faildrv", Arc::new(FailingDeleteDriver));

        state
            .store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "faildrv".into(),
                parent_path: "/".into(),
                path: "/FailMovie.mkv".into(),
                file_id: "fid_fail_1".into(),
                parent_id: "0".into(),
                name: "FailMovie.mkv".into(),
                is_dir: false,
                size: 1024,
                ..Default::default()
            })
            .await
            .unwrap();

        let del_id = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "wash".into(),
                driver_name: "faildrv".into(),
                remote_file_id: "fid_fail_1".into(),
                remote_path: "/FailMovie.mkv".into(),
                local_path: strm_file.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: Utc::now().to_rfc3339(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let (st, res) = post_json(
            &app,
            &format!("/api/deletions/pending/{del_id}/purge"),
            Some(&tok),
            json!({}),
        )
        .await;
        assert!(
            !st.is_success(),
            "remote delete failure must return non-200 HTTP error, got {st}: {res}"
        );
        assert!(
            strm_file.exists(),
            "local .strm artifact must NOT be removed when remote deletion failed"
        );
        assert!(
            state
                .store
                .get_remote_file_by_path("faildrv", "/FailMovie.mkv")
                .await
                .unwrap()
                .is_some(),
            "remote file cache row must NOT be purged when remote deletion failed"
        );
    }

    #[tokio::test]
    async fn d2_p2_2_delete_storage_persists_config_removal_and_clears_caches() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let cfg_path = dir.path().join("config.yaml");

        {
            let mut cfg = state.config_snapshot();
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "openlist_del".into(),
                name: "MyOpenList".into(),
                category: "storage".into(),
                plugin_type: "openlist".into(),
                enabled: true,
                base_url: "http://127.0.0.1:5244".into(),
                ..Default::default()
            });
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "keep_source".into(),
                name: "KeepSource".into(),
                category: "source".into(),
                plugin_type: "pt".into(),
                enabled: true,
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }

        let drv = Arc::new(MockCloudDriver::new());
        state.drivers.register("openlist_del", drv.clone());
        state.drivers.register("MyOpenList", drv);
        state
            .store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "openlist_del".into(),
                parent_path: "/".into(),
                path: "/Clip.mkv".into(),
                file_id: "fid_clip".into(),
                parent_id: "0".into(),
                name: "Clip.mkv".into(),
                is_dir: false,
                size: 512,
                ..Default::default()
            })
            .await
            .unwrap();
        state.emby_source_cache.insert(
            "item-del-1".into(),
            (
                "path:openlist_del:/Clip.mkv".into(),
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            ),
        );
        state.emby_source_cache.insert(
            "item-keep-1".into(),
            (
                "path:other_storage:/Keep.mkv".into(),
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            ),
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/delete-storage/openlist_del")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Unregistered in memory
        assert!(state.drivers.get("openlist_del").is_none());
        assert!(state.drivers.get("MyOpenList").is_none());

        // Removed from live config and persisted atomically to config.yaml
        let reloaded = HexgateConfig::load_from_file(&cfg_path).unwrap();
        assert!(
            !reloaded
                .plugins
                .instances
                .iter()
                .any(|i| i.id == "openlist_del"),
            "deleted storage instance must be removed from persisted config.yaml"
        );
        assert!(
            reloaded
                .plugins
                .instances
                .iter()
                .any(|i| i.id == "keep_source"),
            "unrelated non-storage plugin instances must remain intact"
        );

        // Driver & STRM source caches cleared for the deleted storage only
        assert!(
            state
                .store
                .get_remote_file_by_path("openlist_del", "/Clip.mkv")
                .await
                .unwrap()
                .is_none()
        );
        assert!(state.emby_source_cache.get("item-del-1").is_none());
        assert!(state.emby_source_cache.get("item-keep-1").is_some());
    }

    #[test]
    fn d6_p2_3_bridge_copy_tasks_prunes_expired_and_caps_finished_preserving_running() {
        let tasks: DashMap<String, BridgeCopyEntry> = DashMap::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(3600);

        // 1. Insert 3 long-running active tasks (even with very old created_at) — must NEVER be evicted.
        for i in 0..3 {
            let id = format!("active-{i}");
            tasks.insert(
                id.clone(),
                BridgeCopyEntry {
                    status: BridgeCopyStatus {
                        task_id: id,
                        running: true,
                        ..Default::default()
                    },
                    cancel: TransferCancelToken::new(),
                    created_at: now - Duration::from_secs(7200),
                    finished_at: None,
                },
            );
        }

        // 2. Insert 5 finished tasks that have exceeded TTL — must be evicted.
        for i in 0..5 {
            let id = format!("expired-{i}");
            tasks.insert(
                id.clone(),
                BridgeCopyEntry {
                    status: BridgeCopyStatus {
                        task_id: id,
                        running: false,
                        ..Default::default()
                    },
                    cancel: TransferCancelToken::new(),
                    created_at: now - Duration::from_secs(7200),
                    finished_at: Some(now - Duration::from_secs(3700)),
                },
            );
        }

        // 3. Insert 105 fresh finished tasks (older indices finished earlier).
        for i in 0..105u64 {
            let id = format!("done-{i:03}");
            tasks.insert(
                id.clone(),
                BridgeCopyEntry {
                    status: BridgeCopyStatus {
                        task_id: id,
                        running: false,
                        ..Default::default()
                    },
                    cancel: TransferCancelToken::new(),
                    created_at: now - Duration::from_secs(200 - i),
                    finished_at: Some(now - Duration::from_secs(150 - i)),
                },
            );
        }

        prune_bridge_tasks_in(&tasks, now, ttl, MAX_BRIDGE_COPY_FINISHED_TASKS);

        // All 3 active tasks preserved
        for i in 0..3 {
            assert!(
                tasks.contains_key(&format!("active-{i}")),
                "active running task active-{i} must never be evicted"
            );
        }
        // All 5 expired finished tasks removed
        for i in 0..5 {
            assert!(!tasks.contains_key(&format!("expired-{i}")));
        }
        // Oldest 5 fresh finished tasks (done-000..done-004) evicted, newest 100 retained
        for i in 0..5u64 {
            assert!(
                !tasks.contains_key(&format!("done-{i:03}")),
                "oldest finished task done-{i:03} should be trimmed"
            );
        }
        for i in 5..105u64 {
            assert!(
                tasks.contains_key(&format!("done-{i:03}")),
                "recent finished task done-{i:03} should be retained"
            );
        }
        assert_eq!(tasks.len(), 3 + MAX_BRIDGE_COPY_FINISHED_TASKS);
    }

    #[tokio::test]
    async fn wave21_test_storage_uses_global_proxy_fallback_for_non_115_drivers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Spin up a minimal HTTP forward proxy that handles OpenList JSON and WebDAV PROPFIND.
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let seen_requests: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let seen_srv = seen_requests.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = proxy_listener.accept().await else {
                    break;
                };
                let seen = seen_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req_text.lines().next().unwrap_or("").to_owned();
                    seen.lock().unwrap().push(first_line.clone());

                    let resp = if first_line.contains("openlist.proxy-test.invalid") {
                        let body = if first_line.contains("/api/fs/list") {
                            r#"{"code":200,"message":"success","data":{"content":[],"total":0}}"#
                        } else {
                            r#"{"code":200,"message":"success","data":{"name":"","size":0,"is_dir":true,"modified":"2026-01-01T00:00:00Z"}}"#
                        };
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else if first_line.contains("webdav.proxy-test.invalid") {
                        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
                        format!(
                            "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let (_dir, state, app, tok) = test_app_and_token().await;
        let proxy_url = format!("http://{proxy_addr}");
        {
            let mut cfg = state.config_snapshot();
            cfg.system.proxy = proxy_url.clone();
            state.persist_config(None, cfg).unwrap();
        }

        // 1. OpenList test with unresolvable host and use_proxy=true routes via `system.proxy`
        let (st_ol, body_ol) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "ol-proxy",
                "type": "openlist",
                "base_url": "http://openlist.proxy-test.invalid:5244",
                "token": "tok-ol",
                "use_proxy": true
            }),
        )
        .await;
        assert_eq!(
            st_ol,
            StatusCode::OK,
            "openlist proxy fallback failed: {body_ol}"
        );
        assert_eq!(body_ol["ok"], true);

        // 2. WebDAV test with unresolvable host and use_proxy=true routes via `system.proxy`
        let (st_wd, body_wd) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "wd-proxy",
                "type": "webdav",
                "base_url": "http://webdav.proxy-test.invalid:8080",
                "use_proxy": true
            }),
        )
        .await;
        assert_eq!(
            st_wd,
            StatusCode::OK,
            "webdav proxy fallback failed: {body_wd}"
        );
        assert_eq!(body_wd["ok"], true);

        let recorded = seen_requests.lock().unwrap().clone();
        assert!(
            recorded
                .iter()
                .any(|l| l.contains("openlist.proxy-test.invalid")),
            "expected mock HTTP proxy to receive OpenList requests, got: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|l| l.contains("webdav.proxy-test.invalid")),
            "expected mock HTTP proxy to receive WebDAV requests, got: {recorded:?}"
        );

        // 3. Verify all 6 non-115 driver configs accept global proxy fallback when instance proxy is empty
        let empty_inst = PluginInstanceConfig::default();
        assert_eq!(
            hexgate_drivers::WebDavConfig::from_plugin_instance(&empty_inst)
                .with_proxy_fallback(Some(&proxy_url))
                .proxy_url,
            proxy_url
        );
        assert_eq!(
            hexgate_drivers::OpenListConfig::from_plugin_instance(&empty_inst)
                .with_proxy_fallback(Some(&proxy_url))
                .proxy_url,
            proxy_url
        );
        assert_eq!(
            hexgate_drivers::Pan123Config::from_plugin_instance(&empty_inst, None)
                .with_proxy_fallback(Some(&proxy_url))
                .proxy_url,
            proxy_url
        );
        assert_eq!(
            hexgate_drivers::AlipanConfig::from_plugin_instance(&empty_inst, None)
                .with_proxy_fallback(Some(&proxy_url))
                .proxy_url,
            proxy_url
        );
        assert_eq!(
            hexgate_drivers::Cloud189Config::from_plugin_instance(&empty_inst, None)
                .with_proxy_fallback(Some(&proxy_url))
                .proxy_url,
            proxy_url
        );
        assert_eq!(
            hexgate_drivers::GuangyaConfig::from_plugin_instance(&empty_inst, None)
                .with_proxy_fallback(Some(&proxy_url))
                .proxy_url,
            proxy_url
        );
    }

    #[tokio::test]
    async fn wave21_purge_due_deletions_resolves_remote_path_and_never_purges_unresolved() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let strm_root = dir.path().join("strm");
        std::fs::create_dir_all(&strm_root).unwrap();
        let resolvable_strm = strm_root.join("Resolvable.strm");
        let missing_strm = strm_root.join("Missing.strm");
        let local_only_strm = strm_root.join("LocalOnly.strm");
        std::fs::write(
            &resolvable_strm,
            "http://127.0.0.1:2083/d/115/Movies/Resolvable.mkv",
        )
        .unwrap();
        std::fs::write(
            &missing_strm,
            "http://127.0.0.1:2083/d/115/Movies/Missing.mkv",
        )
        .unwrap();
        std::fs::write(&local_only_strm, "http://127.0.0.1:2083/d/local").unwrap();

        {
            let mut cfg = state.config_snapshot();
            cfg.emby.hexgate_strm_path = strm_root.to_string_lossy().into_owned();
            state.persist_config(None, cfg).unwrap();
        }

        // Mock driver that resolves `/Movies/Resolvable.mkv` -> `fid_resolved_99` and fails to
        // find `/Movies/Missing.mkv`, recording all cloud `delete_files` calls.
        struct PathLookupDeleteDriver {
            deleted_ids: StdMutex<Vec<String>>,
        }
        #[async_trait]
        impl StorageDriver for PathLookupDeleteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "lookupdrv"
            }
            async fn list_dir(&self, dir_id: &str) -> HexResult<Vec<VfsFile>> {
                if dir_id == "dir_movies" {
                    return Ok(vec![VfsFile {
                        id: "fid_resolved_99".into(),
                        parent_id: "dir_movies".into(),
                        name: "Resolvable.mkv".into(),
                        path: "/Movies/Resolvable.mkv".into(),
                        size: 2048,
                        is_dir: false,
                        ..Default::default()
                    }]);
                }
                Ok(vec![])
            }
            async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
                if normalize_cloud_path(path) == "/Movies" {
                    return Ok(VfsFile {
                        id: "dir_movies".into(),
                        name: "Movies".into(),
                        path: "/Movies".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(format!("dir not found: {path}")))
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> HexResult<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _m: Option<u8>,
            ) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> HexResult<DownloadInfo> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> HexResult<()> {
                Ok(())
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn copy_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete_files(&self, file_ids: &[String]) -> HexResult<()> {
                self.deleted_ids
                    .lock()
                    .unwrap()
                    .extend(file_ids.iter().cloned());
                Ok(())
            }
            async fn list_changes(&self, _l: usize, _p: usize) -> HexResult<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _n: &str,
            ) -> HexResult<UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn space_info(&self) -> HexResult<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let drv = Arc::new(PathLookupDeleteDriver {
            deleted_ids: StdMutex::new(Vec::new()),
        });
        state.drivers.register("lookupdrv", drv.clone());

        let past_due = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        // 1. Empty `remote_file_id` + resolvable `remote_path` -> must resolve & delete remotely
        let id_resolvable = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "lookupdrv".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/Resolvable.mkv".into(),
                local_path: resolvable_strm.to_string_lossy().into_owned(),
                size_bytes: 2048,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past_due.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // 2. Empty `remote_file_id` + unresolvable `remote_path` -> MUST mark "failed" & preserve .strm
        let id_missing = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "lookupdrv".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/Missing.mkv".into(),
                local_path: missing_strm.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past_due.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // 3. Truly local-only (both `remote_file_id` and `remote_path` empty) -> clean local .strm & purge
        let id_local = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "lookupdrv".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: local_only_strm.to_string_lossy().into_owned(),
                size_bytes: 0,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past_due,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let (st, res) = post_json(
            &app,
            "/api/deletions/pending/purge-due",
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "purge-due failed: {res}");
        assert_eq!(res["purged"], 2, "res={res}");
        assert_eq!(res["failed"], 1, "res={res}");

        assert_eq!(
            *drv.deleted_ids.lock().unwrap(),
            vec!["fid_resolved_99".to_owned()],
            "resolvable remote_path must trigger cloud deletion with resolved file_id"
        );

        let row_res = state
            .store
            .get_pending_deletion(id_resolvable)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_res.status, "purged");
        assert!(!resolvable_strm.exists());

        let row_missing = state
            .store
            .get_pending_deletion(id_missing)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row_missing.status, "failed",
            "row with empty remote_file_id + non-empty unresolved remote_path must NEVER be marked purged"
        );
        assert!(!row_missing.error_message.trim().is_empty());
        assert!(
            missing_strm.exists(),
            "local .strm must be preserved when remote_path lookup fails"
        );

        let row_local = state
            .store
            .get_pending_deletion(id_local)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_local.status, "purged");
        assert!(!local_only_strm.exists());
    }

    #[tokio::test]
    async fn wave22_b2_purge_deletions_resolve_pickcode_and_clean_pickcode_caches() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let strm_root = dir.path().join("strm");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&strm_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let strm_due_cache = strm_root.join("PickDueCache.strm");
        let strm_due_files = strm_root.join("PickDueFiles.strm");
        let strm_due_decode = strm_root.join("PickDueDecode.strm");
        let strm_due_unknown = strm_root.join("PickDueUnknown.strm");
        let strm_single = strm_root.join("PickSingle.strm");
        let outside_file = outside_dir.join("do_not_delete.txt");

        for p in [
            &strm_due_cache,
            &strm_due_files,
            &strm_due_decode,
            &strm_due_unknown,
            &strm_single,
        ] {
            std::fs::write(p, "http://127.0.0.1:2083/d/pickcode/test").unwrap();
        }
        std::fs::write(&outside_file, "keep-me").unwrap();

        {
            let mut cfg = state.config_snapshot();
            cfg.emby.hexgate_strm_path = strm_root.to_string_lossy().into_owned();
            state.persist_config(None, cfg).unwrap();
        }

        struct PickcodeDeleteDriver {
            deleted_ids: StdMutex<Vec<String>>,
            dir_lookups: StdMutex<Vec<String>>,
        }
        #[async_trait]
        impl StorageDriver for PickcodeDeleteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
                self.dir_lookups.lock().unwrap().push(path.to_owned());
                Err(HexError::NotFound(format!(
                    "unexpected path lookup: {path}"
                )))
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> HexResult<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _m: Option<u8>,
            ) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> HexResult<DownloadInfo> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> HexResult<()> {
                Ok(())
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn copy_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete_files(&self, file_ids: &[String]) -> HexResult<()> {
                self.deleted_ids
                    .lock()
                    .unwrap()
                    .extend(file_ids.iter().cloned());
                Ok(())
            }
            async fn list_changes(&self, _l: usize, _p: usize) -> HexResult<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _n: &str,
            ) -> HexResult<UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn space_info(&self) -> HexResult<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let drv = Arc::new(PickcodeDeleteDriver {
            deleted_ids: StdMutex::new(Vec::new()),
            dir_lookups: StdMutex::new(Vec::new()),
        });
        state.drivers.register("115", drv.clone());

        // Seed remote_file_cache, files, and path_pickcode caches.
        state
            .store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/PickDueCache.mkv".into(),
                file_id: "fid_pc_due_1".into(),
                parent_id: "dir_movies".into(),
                name: "PickDueCache.mkv".into(),
                is_dir: false,
                size: 1024,
                pick_code: "pc_due_1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        state
            .store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/PickSingle.mkv".into(),
                file_id: "fid_pc_single_1".into(),
                parent_id: "dir_movies".into(),
                name: "PickSingle.mkv".into(),
                is_dir: false,
                size: 1024,
                pick_code: "pc_single_1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO files (fid, cid, name, path, size, is_dir, pick_code, sha1) \
             VALUES ('fid_pc_due_2', 'dir_movies', 'PickDueFiles.mkv', '/Movies/PickDueFiles.mkv', 512, 0, 'pc_due_2', '')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();
        state
            .store
            .upsert_path_pickcodes_batch(
                &[
                    ("/Movies/PickDueCache.mkv".into(), "pc_due_1".into()),
                    ("/Movies/PickDueFiles.mkv".into(), "pc_due_2".into()),
                    ("/Movies/PickDueDecode.mkv".into(), "a0xxxx".into()),
                    ("/Movies/PickSingle.mkv".into(), "pc_single_1".into()),
                ],
                1,
            )
            .await
            .unwrap();

        let past_due = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        let future_due = (Utc::now() + chrono::Duration::hours(24)).to_rfc3339();

        let id_due_cache = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "PICKCODE:pc_due_1".into(),
                local_path: strm_due_cache.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past_due.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let id_due_files = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:pc_due_2".into(),
                local_path: strm_due_files.to_string_lossy().into_owned(),
                size_bytes: 512,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past_due.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let id_due_decode = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:a0xxxx".into(),
                local_path: strm_due_decode.to_string_lossy().into_owned(),
                size_bytes: 256,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past_due.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let id_due_unknown = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:pc_unknown_xyz".into(),
                local_path: strm_due_unknown.to_string_lossy().into_owned(),
                size_bytes: 256,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past_due,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let id_single = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:pc_single_1".into(),
                local_path: format!(
                    "{}|{}",
                    strm_single.to_string_lossy(),
                    outside_file.to_string_lossy()
                ),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future_due,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // 1. Batch purge due deletions
        let (st, res) = post_json(
            &app,
            "/api/deletions/pending/purge-due",
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "purge-due failed: {res}");
        assert_eq!(res["purged"], 3, "res={res}");
        assert_eq!(res["failed"], 1, "res={res}");

        let deleted_after_due = drv.deleted_ids.lock().unwrap().clone();
        assert!(deleted_after_due.contains(&"fid_pc_due_1".to_owned()));
        assert!(deleted_after_due.contains(&"fid_pc_due_2".to_owned()));
        assert!(deleted_after_due.contains(&"15".to_owned()));
        assert!(
            drv.dir_lookups.lock().unwrap().is_empty(),
            "pickcode:<pc> must NEVER be searched under root directory '/': {:?}",
            *drv.dir_lookups.lock().unwrap()
        );

        assert_eq!(
            state
                .store
                .get_pending_deletion(id_due_cache)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );
        assert_eq!(
            state
                .store
                .get_pending_deletion(id_due_files)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );
        assert_eq!(
            state
                .store
                .get_pending_deletion(id_due_decode)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );
        assert_eq!(
            state
                .store
                .get_pending_deletion(id_due_unknown)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert!(!strm_due_cache.exists());
        assert!(!strm_due_files.exists());
        assert!(!strm_due_decode.exists());
        assert!(strm_due_unknown.exists());

        // Verify path_pickcode entries were cleaned for all purged pickcodes
        for pc in ["pc_due_1", "pc_due_2", "a0xxxx"] {
            assert!(
                state
                    .store
                    .get_path_by_pickcode(pc)
                    .await
                    .unwrap()
                    .is_none(),
                "expected path_pickcode entry for {pc} to be purged"
            );
        }

        // 2. Single purge via `/api/deletions/pending/{id}/purge`
        // Step 1's `purge-due` intentionally invalidated `remote_file_cache` for driver `"115"`;
        // re-seed `pc_single_1` in `remote_file_cache` so Step 2 independently verifies
        // single-purge pickcode resolution + cache eviction without falling back to cloud dir lookup.
        state
            .store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/PickSingle.mkv".into(),
                file_id: "fid_pc_single_1".into(),
                parent_id: "dir_movies".into(),
                name: "PickSingle.mkv".into(),
                is_dir: false,
                size: 1024,
                pick_code: "pc_single_1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (st_single, res_single) = post_json(
            &app,
            &format!("/api/deletions/pending/{id_single}/purge"),
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(
            st_single,
            StatusCode::OK,
            "single purge failed: {res_single}"
        );
        assert_eq!(res_single["purged"], true);
        assert_eq!(res_single["removed_strm_count"], 1, "res={res_single}");
        assert!(
            drv.deleted_ids
                .lock()
                .unwrap()
                .contains(&"fid_pc_single_1".to_owned()),
            "single purge must resolve and delete pickcode remote file"
        );
        assert!(
            drv.dir_lookups.lock().unwrap().is_empty(),
            "single purge with pickcode:<pc> must NEVER trigger root directory lookup"
        );
        assert!(!strm_single.exists(), "allowed local .strm must be removed");
        assert!(
            outside_file.exists(),
            "file outside allowed_roots must NOT be deleted by purge_single_deletion"
        );
        assert!(
            state
                .store
                .get_path_by_pickcode("pc_single_1")
                .await
                .unwrap()
                .is_none(),
            "single purge must clean path_pickcode for pickcode:<pc>"
        );
        assert!(
            state
                .store
                .get_remote_file_by_pick_code("pc_single_1")
                .await
                .unwrap()
                .is_none(),
            "single purge must clean remote_file_cache for pickcode:<pc>"
        );
    }

    #[tokio::test]
    async fn wave22_b2_test_storage_skips_global_proxy_for_private_or_local_urls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Unit check for private/local vs public proxy selection with use_proxy toggle
        assert_eq!(
            effective_proxy_for_storage_test(
                "http://127.0.0.1:5244",
                false,
                Some("http://127.0.0.1:7890")
            ),
            Some("direct")
        );
        assert_eq!(
            effective_proxy_for_storage_test(
                "http://192.168.1.2:5244",
                false,
                Some("http://127.0.0.1:7890")
            ),
            Some("direct")
        );
        assert_eq!(
            effective_proxy_for_storage_test(
                "http://192.168.1.2:8080/dav",
                false,
                Some("http://127.0.0.1:7890")
            ),
            Some("direct")
        );
        assert_eq!(
            effective_proxy_for_storage_test(
                "http://openlist.proxy-test.invalid:5244",
                false,
                Some("http://127.0.0.1:7890")
            ),
            None
        );
        assert_eq!(
            effective_proxy_for_storage_test(
                "http://openlist.proxy-test.invalid:5244",
                true,
                Some("http://127.0.0.1:7890")
            ),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            effective_proxy_for_storage_test(
                "http://webdav.proxy-test.invalid:8080",
                true,
                Some("http://127.0.0.1:7890")
            ),
            Some("http://127.0.0.1:7890")
        );

        // 2. Local direct OpenList server on 127.0.0.1
        let ol_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ol_addr = ol_listener.local_addr().unwrap();
        let direct_ol_hits: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let direct_ol_srv = direct_ol_hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = ol_listener.accept().await else {
                    break;
                };
                let hits = direct_ol_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req_text.lines().next().unwrap_or("").to_owned();
                    hits.lock().unwrap().push(first_line.clone());
                    let body = if first_line.contains("/api/fs/list") {
                        r#"{"code":200,"message":"success","data":{"content":[],"total":0}}"#
                    } else {
                        r#"{"code":200,"message":"success","data":{"name":"","size":0,"is_dir":true,"modified":"2026-01-01T00:00:00Z"}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        // 3. Local direct WebDAV server on 127.0.0.1
        let wd_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wd_addr = wd_listener.local_addr().unwrap();
        let direct_wd_hits: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let direct_wd_srv = direct_wd_hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = wd_listener.accept().await else {
                    break;
                };
                let hits = direct_wd_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req_text.lines().next().unwrap_or("").to_owned();
                    hits.lock().unwrap().push(first_line);
                    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
                    let resp = format!(
                        "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        // 4. Mock HTTP forward proxy
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_hits: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let proxy_srv = proxy_hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = proxy_listener.accept().await else {
                    break;
                };
                let hits = proxy_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req_text.lines().next().unwrap_or("").to_owned();
                    hits.lock().unwrap().push(first_line.clone());
                    let resp = if first_line.contains("openlist.proxy-test.invalid") {
                        let body = if first_line.contains("/api/fs/list") {
                            r#"{"code":200,"message":"success","data":{"content":[],"total":0}}"#
                        } else {
                            r#"{"code":200,"message":"success","data":{"name":"","size":0,"is_dir":true,"modified":"2026-01-01T00:00:00Z"}}"#
                        };
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else if first_line.contains("webdav.proxy-test.invalid") {
                        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/</d:href>
    <d:propstat>
      <d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
                        format!(
                            "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let (_dir, state, app, tok) = test_app_and_token().await;
        {
            let mut cfg = state.config_snapshot();
            cfg.system.proxy = format!("http://{proxy_addr}");
            state.persist_config(None, cfg).unwrap();
        }

        // Local 127.0.0.1 OpenList & WebDAV MUST bypass global proxy
        let (st_ol_local, body_ol_local) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "ol-local",
                "type": "openlist",
                "base_url": format!("http://{ol_addr}"),
                "token": "tok-local"
            }),
        )
        .await;
        assert_eq!(
            st_ol_local,
            StatusCode::OK,
            "local openlist failed: {body_ol_local}"
        );
        assert_eq!(body_ol_local["ok"], true);
        assert!(!direct_ol_hits.lock().unwrap().is_empty());

        let (st_wd_local, body_wd_local) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "wd-local",
                "type": "webdav",
                "base_url": format!("http://{wd_addr}")
            }),
        )
        .await;
        assert_eq!(
            st_wd_local,
            StatusCode::OK,
            "local webdav failed: {body_wd_local}"
        );
        assert_eq!(body_wd_local["ok"], true);
        assert!(!direct_wd_hits.lock().unwrap().is_empty());

        assert!(
            proxy_hits.lock().unwrap().is_empty(),
            "local 127.0.0.1 OpenList/WebDAV must NEVER route through global system.proxy: {:?}",
            *proxy_hits.lock().unwrap()
        );

        // Public OpenList & WebDAV with use_proxy=true route through global system.proxy
        let (st_ol_pub, body_ol_pub) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "ol-pub",
                "type": "openlist",
                "base_url": "http://openlist.proxy-test.invalid:5244",
                "token": "tok-pub",
                "use_proxy": true
            }),
        )
        .await;
        assert_eq!(
            st_ol_pub,
            StatusCode::OK,
            "public openlist failed: {body_ol_pub}"
        );
        assert_eq!(body_ol_pub["ok"], true);

        let (st_wd_pub, body_wd_pub) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "name": "wd-pub",
                "type": "webdav",
                "base_url": "http://webdav.proxy-test.invalid:8080",
                "use_proxy": true
            }),
        )
        .await;
        assert_eq!(
            st_wd_pub,
            StatusCode::OK,
            "public webdav failed: {body_wd_pub}"
        );
        assert_eq!(body_wd_pub["ok"], true);

        let recorded = proxy_hits.lock().unwrap().clone();
        assert!(
            recorded
                .iter()
                .any(|l| l.contains("openlist.proxy-test.invalid"))
        );
        assert!(
            recorded
                .iter()
                .any(|l| l.contains("webdav.proxy-test.invalid"))
        );
    }

    #[tokio::test]
    async fn wave22_b2_trigger_targeted_strm_updates_scoped_baseline() {
        let (dir, state, _app, _tok) = test_app_and_token().await;
        let out_dir = dir.path().join("strm_out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let out_dir_str = out_dir.to_string_lossy().into_owned();

        struct TargetedStrmMockDriver;
        #[async_trait]
        impl StorageDriver for TargetedStrmMockDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "Main115"
            }
            async fn list_dir(&self, dir_id: &str) -> HexResult<Vec<VfsFile>> {
                if dir_id == "dir_movies" {
                    return Ok(vec![VfsFile {
                        id: "fid_inception".into(),
                        parent_id: "dir_movies".into(),
                        name: "Inception.2010.mkv".into(),
                        path: "/Movies/Inception.2010.mkv".into(),
                        size: 4096,
                        is_dir: false,
                        pick_code: "pc_inception".into(),
                        ..Default::default()
                    }]);
                }
                Ok(vec![])
            }
            async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
                if normalize_cloud_path(path) == "/Movies" {
                    return Ok(VfsFile {
                        id: "dir_movies".into(),
                        name: "Movies".into(),
                        path: "/Movies".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> HexResult<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _m: Option<u8>,
            ) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> HexResult<DownloadInfo> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> HexResult<()> {
                Ok(())
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn copy_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete_files(&self, _file_ids: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn list_changes(&self, _l: usize, _p: usize) -> HexResult<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _n: &str,
            ) -> HexResult<UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn space_info(&self) -> HexResult<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let mut cfg = state.config_snapshot();
        cfg.system.host = "http://127.0.0.1:2083".into();
        cfg.cookies
            .main_cookies
            .push(hexgate_core::config::CookieAccount {
                name: "Main115".into(),
                enabled: true,
                cookie: "UID=556677_A1_1700000000; CID=abc; SEID=def".into(),
                ..Default::default()
            });
        cfg.strm.tasks.push(StrmTaskConfig {
            name: "MoviesTask".into(),
            path: "/Movies".into(),
            output_dir: out_dir_str.clone(),
            storage_name: "Main115".into(),
            storage_type: "115".into(),
            enabled: true,
            strip_prefix: 0,
            ..Default::default()
        });
        state.persist_config(None, cfg.clone()).unwrap();
        // Register mock driver AFTER `persist_config` so `sync_runtime_from_config()` does not overwrite it.
        state
            .drivers
            .register("Main115", Arc::new(TargetedStrmMockDriver));

        let expected_acct_key = "uid:556677";
        let expected_scoped_key = scoped_baseline_task_key_for_task(
            expected_acct_key,
            "MoviesTask",
            "/Movies",
            &out_dir_str,
        );

        let now_unix = Utc::now().timestamp();
        let initial_scoped = hexgate_strm::BaselineSnapshot {
            task_key: expected_scoped_key.clone(),
            root_path: "/Movies".into(),
            root_dir_id: "dir_movies".into(),
            cursor: "cur-1".into(),
            captured_at: now_unix,
            files: vec![],
            dir_map: HashMap::from([("dir_movies".into(), "/Movies".into())]),
            file_map: HashMap::new(),
        };
        hexgate_strm::save_baseline_snapshot(
            &state.store,
            expected_acct_key,
            &out_dir_str,
            1,
            "dir_movies",
            &initial_scoped,
        )
        .await
        .unwrap();

        // Seed a decoy legacy unscoped baseline under raw `task.name` to verify targeted STRM
        // updates ONLY the active scoped baseline key.
        let decoy_legacy = hexgate_strm::BaselineSnapshot {
            task_key: "MoviesTask".into(),
            root_path: "/Movies".into(),
            root_dir_id: "dir_movies".into(),
            cursor: "cur-legacy".into(),
            captured_at: now_unix,
            files: vec![],
            dir_map: HashMap::from([("dir_movies".into(), "/Movies".into())]),
            file_map: HashMap::new(),
        };
        hexgate_strm::save_baseline_snapshot(
            &state.store,
            expected_acct_key,
            &out_dir_str,
            1,
            "dir_movies",
            &decoy_legacy,
        )
        .await
        .unwrap();

        let written = trigger_targeted_strm_for_paths(
            &state,
            &cfg,
            None,
            "Main115",
            &["/Movies/Inception.2010.mkv".to_owned()],
        )
        .await;
        assert_eq!(written, 1, "expected 1 targeted STRM file written");
        assert!(
            out_dir.join("Inception.2010.strm").exists(),
            "expected Inception.2010.strm to be written"
        );

        let updated_scoped =
            hexgate_strm::load_baseline_snapshot(&state.store, &expected_scoped_key)
                .await
                .unwrap()
                .expect("scoped baseline must exist");
        assert!(
            updated_scoped.file_map.contains_key("fid_inception"),
            "scoped baseline must contain newly written targeted STRM file_id, got: {:?}",
            updated_scoped.file_map
        );
        assert!(
            updated_scoped
                .files
                .iter()
                .any(|f| f.path == "/Movies/Inception.2010.mkv"),
            "scoped baseline files list must contain /Movies/Inception.2010.mkv"
        );

        let untouched_legacy = hexgate_strm::load_baseline_snapshot(&state.store, "MoviesTask")
            .await
            .unwrap()
            .expect("decoy legacy baseline still exists");
        assert!(
            untouched_legacy.file_map.is_empty(),
            "legacy unscoped baseline must NOT be updated when scoped baseline key is supplied"
        );
    }

    #[tokio::test]
    async fn wave23_b2_local_only_symlink_blocked_and_marked_failed() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let allowed_strm = dir.path().join("allowed_strm");
        let media_root = dir.path().join("media_allowed");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&allowed_strm).unwrap();
        std::fs::create_dir_all(&media_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let real_media = media_root.join("RealMovie.mkv");
        std::fs::write(&real_media, "real-media-content").unwrap();
        let outside_file = outside_dir.join("OutsideSecret.strm");
        std::fs::write(&outside_file, "do-not-delete").unwrap();

        #[cfg(unix)]
        let symlink_in_allowed = {
            let link = allowed_strm.join("SneakyLink.strm");
            std::os::unix::fs::symlink(&real_media, &link).unwrap();
            link
        };

        {
            let mut cfg = state.config_snapshot();
            cfg.strm.output_dir = allowed_strm.to_string_lossy().into_owned();
            cfg.emby.hexgate_strm_path = String::new();
            cfg.file_manager.local_roots = vec![LocalRootConfig {
                name: "media".into(),
                path: media_root.to_string_lossy().into_owned(),
                ..Default::default()
            }];
            state.persist_config(None, cfg).unwrap();
        }
        let cfg = state.config_snapshot();
        let allowed_roots = collect_allowed_local_deletion_roots(&state, &cfg);

        #[cfg(unix)]
        assert!(
            resolve_safe_local_deletion_path(&symlink_in_allowed, &allowed_roots).is_none(),
            "symlink inside allowed root pointing to real media inside allowed root must be rejected"
        );
        assert!(
            resolve_safe_local_deletion_path(&outside_file, &allowed_roots).is_none(),
            "file outside allowed roots must be rejected"
        );

        #[cfg(unix)]
        let blocked_target = symlink_in_allowed.to_string_lossy().into_owned();
        #[cfg(not(unix))]
        let blocked_target = outside_file.to_string_lossy().into_owned();

        let past_due = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        let id_blocked = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "local".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: blocked_target,
                size_bytes: 0,
                reason: "test-symlink-block".into(),
                status: "pending".into(),
                purge_after: past_due.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let missing_path = allowed_strm.join("AlreadyGone.strm");
        let id_missing_ok = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "local".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: missing_path.to_string_lossy().into_owned(),
                size_bytes: 0,
                reason: "test-missing-ok".into(),
                status: "pending".into(),
                purge_after: past_due,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let (st, res) = post_json(
            &app,
            "/api/deletions/pending/purge-due",
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "purge-due failed: {res}");
        assert_eq!(res["purged"], 1, "res={res}");
        assert_eq!(res["failed"], 1, "res={res}");

        let blocked_row = state
            .store
            .get_pending_deletion(id_blocked)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            blocked_row.status, "failed",
            "local_only row blocked by safe deletion guard must be marked failed, never purged"
        );
        assert!(
            !blocked_row.error_message.trim().is_empty(),
            "failed local_only row must record error_message"
        );
        assert!(real_media.exists(), "real media target must remain intact");
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(&symlink_in_allowed).is_ok(),
            "blocked symlink must not be removed"
        );
        assert!(outside_file.exists(), "outside file must remain intact");

        let missing_row = state
            .store
            .get_pending_deletion(id_missing_ok)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            missing_row.status, "purged",
            "already-absent local_only path must still succeed as purged"
        );
    }

    #[tokio::test]
    async fn wave23_b2_purge_single_deletion_presnapshots_remote_file_cache_for_empty_local_path() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let strm_root = dir.path().join("strm_single_snap");
        std::fs::create_dir_all(&strm_root).unwrap();
        let derived_strm = strm_root.join("CacheOnlyMovie.strm");
        std::fs::write(
            &derived_strm,
            "http://127.0.0.1:2083/d/115/Movies/CacheOnlyMovie.mkv",
        )
        .unwrap();

        {
            let mut cfg = state.config_snapshot();
            cfg.strm.output_dir = strm_root.to_string_lossy().into_owned();
            cfg.strm.tasks.push(StrmTaskConfig {
                name: "MoviesSnapTask".into(),
                path: "/Movies".into(),
                output_dir: strm_root.to_string_lossy().into_owned(),
                storage_name: "115".into(),
                storage_type: "115".into(),
                enabled: true,
                strip_prefix: 0,
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }

        struct SnapDeleteDriver {
            deleted_ids: StdMutex<Vec<String>>,
            dir_lookups: StdMutex<Vec<String>>,
        }
        #[async_trait]
        impl StorageDriver for SnapDeleteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
                self.dir_lookups.lock().unwrap().push(path.to_owned());
                Err(HexError::NotFound(format!("unexpected lookup: {path}")))
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> HexResult<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _m: Option<u8>,
            ) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> HexResult<DownloadInfo> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> HexResult<()> {
                Ok(())
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn copy_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete_files(&self, file_ids: &[String]) -> HexResult<()> {
                self.deleted_ids
                    .lock()
                    .unwrap()
                    .extend(file_ids.iter().cloned());
                Ok(())
            }
            async fn list_changes(&self, _l: usize, _p: usize) -> HexResult<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _n: &str,
            ) -> HexResult<UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn space_info(&self) -> HexResult<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let drv = Arc::new(SnapDeleteDriver {
            deleted_ids: StdMutex::new(Vec::new()),
            dir_lookups: StdMutex::new(Vec::new()),
        });
        state.drivers.register("115", drv.clone());

        // Seed mapping ONLY in `remote_file_cache` (no `path_pickcode` and no `files` row).
        state
            .store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/CacheOnlyMovie.mkv".into(),
                file_id: "fid_snap_99".into(),
                parent_id: "dir_movies".into(),
                name: "CacheOnlyMovie.mkv".into(),
                is_dir: false,
                size: 2048,
                pick_code: "pc_snap_only".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let future_due = (Utc::now() + chrono::Duration::hours(24)).to_rfc3339();
        let id = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:pc_snap_only".into(),
                local_path: String::new(),
                size_bytes: 2048,
                reason: "test-single-presnapshot".into(),
                status: "pending".into(),
                purge_after: future_due,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let (st, res) = post_json(
            &app,
            &format!("/api/deletions/pending/{id}/purge"),
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "single purge failed: {res}");
        assert_eq!(res["purged"], true, "res={res}");
        assert_eq!(
            res["removed_strm_count"], 1,
            "pre-snapshotted derived .strm must be counted and removed: {res}"
        );
        assert_eq!(
            *drv.deleted_ids.lock().unwrap(),
            vec!["fid_snap_99".to_owned()]
        );
        assert!(drv.dir_lookups.lock().unwrap().is_empty());
        assert!(
            !derived_strm.exists(),
            "derived local .strm must be deleted even when local_path was empty and mapping only existed in remote_file_cache"
        );
        assert!(
            state
                .store
                .get_remote_file_by_pick_code("pc_snap_only")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            state
                .store
                .get_pending_deletion(id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );
    }

    #[tokio::test]
    async fn wave23_b2_p115_open_zero_request_offline_pickcode_decode() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        struct Open115ZeroReqDriver {
            deleted_ids: StdMutex<Vec<String>>,
            dir_lookups: StdMutex<Vec<String>>,
        }
        #[async_trait]
        impl StorageDriver for Open115ZeroReqDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115Open
            }
            fn account_name(&self) -> &str {
                "open115"
            }
            async fn list_dir(&self, _dir_id: &str) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn get_dir_by_path(&self, path: &str) -> HexResult<VfsFile> {
                self.dir_lookups.lock().unwrap().push(path.to_owned());
                Err(HexError::NotFound(format!(
                    "unexpected remote lookup: {path}"
                )))
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> HexResult<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _m: Option<u8>,
            ) -> HexResult<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> HexResult<DownloadInfo> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> HexResult<()> {
                Ok(())
            }
            async fn move_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn copy_files(&self, _t: &str, _f: &[String]) -> HexResult<()> {
                Ok(())
            }
            async fn delete_files(&self, file_ids: &[String]) -> HexResult<()> {
                self.deleted_ids
                    .lock()
                    .unwrap()
                    .extend(file_ids.iter().cloned());
                Ok(())
            }
            async fn list_changes(&self, _l: usize, _p: usize) -> HexResult<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn upload_file(
                &self,
                _l: &std::path::Path,
                _r: &str,
                _n: &str,
            ) -> HexResult<UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn space_info(&self) -> HexResult<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let drv = Arc::new(Open115ZeroReqDriver {
            deleted_ids: StdMutex::new(Vec::new()),
            dir_lookups: StdMutex::new(Vec::new()),
        });
        let dyn_drv: Arc<dyn StorageDriver> = drv.clone();
        state.drivers.register("open115", dyn_drv.clone());

        let item = PendingDeletionRow {
            id: 1,
            source: "emby".into(),
            driver_name: "open115".into(),
            remote_file_id: String::new(),
            remote_path: "PICKCODE:a0xxxx".into(),
            local_path: String::new(),
            size_bytes: 0,
            reason: "test-open115-offline".into(),
            status: "pending".into(),
            purge_after: String::new(),
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let (fid, real_path) = resolve_pending_deletion_remote_target(&state, &dyn_drv, &item)
            .await
            .expect("P115Open must decode pickcode offline with zero requests");
        assert_eq!(fid, "15");
        assert!(real_path.is_none());
        assert!(drv.dir_lookups.lock().unwrap().is_empty());

        // Also verify end-to-end via purge-due
        let past_due = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        let id = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                purge_after: past_due,
                remote_path: "pickcode:fa0xxxx".into(),
                ..item
            })
            .await
            .unwrap();

        let (st, res) = post_json(
            &app,
            "/api/deletions/pending/purge-due",
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "purge-due failed: {res}");
        assert_eq!(res["purged"], 1, "res={res}");
        assert_eq!(res["failed"], 0, "res={res}");
        assert_eq!(*drv.deleted_ids.lock().unwrap(), vec!["15".to_owned()]);
        assert!(drv.dir_lookups.lock().unwrap().is_empty());
        assert_eq!(
            state
                .store
                .get_pending_deletion(id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );
    }

    #[tokio::test]
    async fn wave23_b2_exact_pipe_local_path_matching_avoids_prefix_substring() {
        let local_path = "/strm/Movies/Avatar.2009.mkv|/strm/Movies/Other.strm";
        assert!(local_path_contains_exact(
            local_path,
            "/strm/Movies/Avatar.2009.mkv"
        ));
        assert!(local_path_contains_exact(
            local_path,
            "/strm/Movies/Other.strm"
        ));
        assert!(
            !local_path_contains_exact(local_path, "/strm/Movies/Avatar"),
            "prefix substring must NOT match exact pipe-separated local_path"
        );
        assert!(
            !local_path_contains_exact(local_path, "/strm/Movies/Other"),
            "prefix substring must NOT match exact pipe-separated local_path"
        );
        assert!(!local_path_contains_exact(local_path, "Avatar.2009"));
        assert!(local_path_contains_exact(
            " /strm/A.mkv | /strm/B.mkv ",
            "/strm/B.mkv"
        ));
        assert!(!local_path_contains_exact("", ""));

        let (dir, state, _app, _tok) = test_app_and_token().await;
        let allowed_dir = dir.path().join("media");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        let prefix_file = allowed_dir.join("Avatar");
        let exact_file = allowed_dir.join("Avatar.2009.mkv");
        std::fs::write(&prefix_file, "keep-prefix-file").unwrap();
        std::fs::write(&exact_file, "delete-exact-file").unwrap();

        {
            let mut cfg = state.config.write();
            cfg.file_manager.local_roots = vec![LocalRootConfig {
                name: "media".into(),
                path: allowed_dir.to_string_lossy().into_owned(),
                ..Default::default()
            }];
        }
        let cfg = state.config_snapshot();
        let allowed_roots = collect_allowed_local_deletion_roots(&state, &cfg);

        let item = PendingDeletionRow {
            id: 7,
            source: "emby".into(),
            driver_name: "local".into(),
            remote_file_id: String::new(),
            remote_path: String::new(),
            local_path: exact_file.to_string_lossy().into_owned(),
            size_bytes: 0,
            reason: "test-exact-pipe".into(),
            status: "pending".into(),
            purge_after: String::new(),
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let snapshot = DeletionArtifactSnapshot {
            candidate_strm_paths: vec![
                prefix_file.to_string_lossy().into_owned(),
                exact_file.to_string_lossy().into_owned(),
            ],
            ..Default::default()
        };

        let outcome =
            apply_deletion_artifact_cleanup(&state, &item, &snapshot, &allowed_roots).await;
        assert!(outcome.explicit_local_errors.is_empty());
        assert!(
            prefix_file.exists(),
            "non-.strm candidate that is only a prefix substring of item.local_path must NOT be deleted"
        );
        assert!(
            !exact_file.exists(),
            "exact explicit path in item.local_path should be deleted"
        );
    }

    #[test]
    fn wave23_b2_effective_proxy_for_storage_test_returns_direct_for_private_urls() {
        for priv_url in [
            "http://127.0.0.1:5244",
            "http://localhost:8080/dav",
            "http://192.168.1.2:5244",
            "http://10.0.0.5:8080/dav",
            "http://nas.local:5244",
            "http://[::1]:5244",
        ] {
            assert_eq!(
                effective_proxy_for_storage_test(priv_url, false, Some("http://127.0.0.1:7890")),
                Some("direct"),
                "private URL {priv_url} with use_proxy=false must force explicit direct override"
            );
            assert_eq!(
                effective_proxy_for_storage_test(priv_url, false, None),
                Some("direct"),
                "private URL {priv_url} without global proxy must still force direct to block env HTTP_PROXY"
            );
        }

        assert_eq!(
            effective_proxy_for_storage_test(
                "https://openlist.example.com",
                false,
                Some("http://127.0.0.1:7890")
            ),
            None
        );
        assert_eq!(
            effective_proxy_for_storage_test(
                "https://openlist.example.com",
                true,
                Some("http://127.0.0.1:7890")
            ),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            effective_proxy_for_storage_test("https://openlist.example.com", true, Some("   ")),
            None
        );
        assert_eq!(
            effective_proxy_for_storage_test("https://openlist.example.com", true, None),
            None
        );

        // Verify fallback preserves explicit per-instance proxy while defaulting private URLs to "direct"
        let inst_default = PluginInstanceConfig {
            id: "wd-lan".into(),
            plugin_type: "webdav".into(),
            base_url: "http://192.168.1.2:8080/dav".into(),
            ..Default::default()
        };
        let mut wd_default = hexgate_drivers::WebDavConfig::from_plugin_instance(&inst_default);
        if let Some(p) = effective_proxy_for_storage_test(
            &inst_default.base_url,
            false,
            Some("http://127.0.0.1:7890"),
        ) {
            wd_default = wd_default.with_proxy_fallback(Some(p));
        }
        assert_eq!(wd_default.proxy_url, "direct");

        let mut extra = BTreeMap::new();
        extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://corp-proxy:3128".into()),
        );
        let inst_explicit = PluginInstanceConfig {
            id: "wd-lan-explicit".into(),
            plugin_type: "webdav".into(),
            base_url: "http://192.168.1.2:8080/dav".into(),
            extra,
            ..Default::default()
        };
        let mut wd_explicit = hexgate_drivers::WebDavConfig::from_plugin_instance(&inst_explicit);
        if let Some(p) = effective_proxy_for_storage_test(
            &inst_explicit.base_url,
            false,
            Some("http://127.0.0.1:7890"),
        ) {
            wd_explicit = wd_explicit.with_proxy_fallback(Some(p));
        }
        assert_eq!(wd_explicit.proxy_url, "http://corp-proxy:3128");
    }

    #[tokio::test]
    async fn wave24_b3_not_found_outside_local_path_marks_local_only_failed() {
        let (dir, state, app, tok) = test_app_and_token().await;
        let real_strm = dir.path().join("real_strm");
        std::fs::create_dir_all(&real_strm).unwrap();

        #[cfg(unix)]
        let configured_strm = {
            let link = dir.path().join("strm_link");
            std::os::unix::fs::symlink(&real_strm, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let configured_strm = real_strm.clone();

        {
            let mut cfg = state.config.write();
            cfg.strm.output_dir = configured_strm.to_string_lossy().into_owned();
            cfg.file_manager.local_roots.clear();
        }

        let past_due = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        let outside_missing = "/etc/missing".to_owned();
        let traversal_missing = format!("{}/../outside/missing.strm", configured_strm.display());
        let valid_symlink_missing = configured_strm
            .join("Movies")
            .join("AlreadyDeleted.strm")
            .to_string_lossy()
            .into_owned();

        let mk_row = |local_path: String, reason: &str| PendingDeletionRow {
            id: 0,
            source: "emby".into(),
            driver_name: "local".into(),
            remote_file_id: String::new(),
            remote_path: String::new(),
            local_path,
            size_bytes: 0,
            reason: reason.into(),
            status: "pending".into(),
            purge_after: past_due.clone(),
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let id_outside = state
            .store
            .enqueue_pending_deletion(&mk_row(outside_missing.clone(), "outside-missing"))
            .await
            .unwrap();
        let id_traversal = state
            .store
            .enqueue_pending_deletion(&mk_row(traversal_missing.clone(), "traversal-missing"))
            .await
            .unwrap();
        let id_valid_symlink = state
            .store
            .enqueue_pending_deletion(&mk_row(
                valid_symlink_missing.clone(),
                "symlink-root-missing",
            ))
            .await
            .unwrap();

        let (st, res) = post_json(
            &app,
            "/api/deletions/pending/purge-due",
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "purge-due failed: {res}");
        assert_eq!(res["purged"], 1, "res={res}");
        assert_eq!(res["failed"], 2, "res={res}");

        let row_outside = state
            .store
            .get_pending_deletion(id_outside)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row_outside.status, "failed",
            "missing outside path /etc/missing must mark local_only row failed"
        );
        assert!(!row_outside.error_message.trim().is_empty());

        let row_traversal = state
            .store
            .get_pending_deletion(id_traversal)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row_traversal.status, "failed",
            "missing .. traversal path must mark local_only row failed"
        );
        assert!(!row_traversal.error_message.trim().is_empty());

        let row_valid = state
            .store
            .get_pending_deletion(id_valid_symlink)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row_valid.status, "purged",
            "missing file inside legitimate symlinked STRM root must be allowed idempotently"
        );

        // Fail-closed check when allowed_roots is empty
        let empty_item = mk_row(valid_symlink_missing.clone(), "empty-roots");
        let empty_snap = DeletionArtifactSnapshot {
            candidate_strm_paths: vec![valid_symlink_missing],
            ..Default::default()
        };
        let empty_outcome =
            apply_deletion_artifact_cleanup(&state, &empty_item, &empty_snap, &[]).await;
        assert!(
            !empty_outcome.explicit_local_errors.is_empty(),
            "missing explicit local_path must be rejected when allowed_roots is empty"
        );
    }

    #[tokio::test]
    async fn wave24_b3_test_storage_115_cookie_honors_instance_proxy_override() {
        // 1. Direct helper coverage: proxy_url > proxy > (use_proxy ? global_proxy : None), plus direct/none/off overrides
        let mut extra_url = BTreeMap::new();
        extra_url.insert("proxy_url".into(), json!("http://127.0.0.1:8888"));
        extra_url.insert("proxy".into(), json!("http://127.0.0.1:9999"));
        assert_eq!(
            effective_proxy_for_115_cookie_test(&extra_url, false, Some("http://127.0.0.1:7890"))
                .as_deref(),
            Some("http://127.0.0.1:8888")
        );

        let mut extra_alias = BTreeMap::new();
        extra_alias.insert("proxy_url".into(), json!("   "));
        extra_alias.insert("proxy".into(), json!("http://127.0.0.1:9999"));
        assert_eq!(
            effective_proxy_for_115_cookie_test(&extra_alias, false, Some("http://127.0.0.1:7890"))
                .as_deref(),
            Some("http://127.0.0.1:9999")
        );

        for direct_val in ["direct", "DIRECT", "none", "off"] {
            let mut extra_direct = BTreeMap::new();
            extra_direct.insert("proxy_url".into(), json!(direct_val));
            let resolved = effective_proxy_for_115_cookie_test(
                &extra_direct,
                true,
                Some("://bad-global-proxy"),
            );
            assert_eq!(resolved.as_deref(), Some(direct_val));
            // Driver115 must accept the direct override without inheriting the malformed global proxy
            let drv_res = Driver115::new_with_pacer_registry(
                "115-direct-test",
                "UID=123456_A1_1; CID=testcid; SEID=testseid",
                resolved.as_deref(),
                Default::default(),
                None,
                1.0,
                1.0,
                0,
            );
            assert!(
                drv_res.is_ok(),
                "Driver115 must accept {direct_val} override, got {:?}",
                drv_res.err()
            );
        }

        let empty_extra = BTreeMap::new();
        assert_eq!(
            effective_proxy_for_115_cookie_test(&empty_extra, false, Some("http://127.0.0.1:7890")),
            None
        );
        assert_eq!(
            effective_proxy_for_115_cookie_test(&empty_extra, true, Some("http://127.0.0.1:7890"))
                .as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            effective_proxy_for_115_cookie_test(&empty_extra, true, Some("  ")),
            None
        );
        assert_eq!(
            effective_proxy_for_115_cookie_test(&empty_extra, true, None),
            None
        );

        // 2. End-to-end `/api/storages/test` route verification (zero external network IO via invalid proxy sentinels)
        let (_dir, state, app, tok) = test_app_and_token().await;
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "://bad-global-proxy".into();
        }

        // Instance extra.proxy_url overrides cfg.system.proxy
        let (st1, j1) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "type": "115",
                "storage": "main115",
                "cookie": "UID=123456_A1_1; CID=testcid; SEID=testseid",
                "extra": {
                    "proxy_url": "://bad-instance-proxy",
                    "proxy": "://bad-alias-proxy"
                }
            }),
        )
        .await;
        assert_eq!(st1, StatusCode::BAD_GATEWAY, "j1={j1}");
        let err1 = j1["error"].as_str().unwrap_or_default();
        assert!(
            err1.contains("://bad-instance-proxy"),
            "expected instance extra.proxy_url to take precedence, got: {err1}"
        );

        // Instance extra.proxy overrides cfg.system.proxy when extra.proxy_url is blank
        let (st2, j2) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "type": "115",
                "storage": "main115",
                "cookie": "UID=123456_A1_1; CID=testcid; SEID=testseid",
                "extra": {
                    "proxy_url": "  ",
                    "proxy": "://bad-alias-proxy"
                }
            }),
        )
        .await;
        assert_eq!(st2, StatusCode::BAD_GATEWAY, "j2={j2}");
        let err2 = j2["error"].as_str().unwrap_or_default();
        assert!(
            err2.contains("://bad-alias-proxy"),
            "expected instance extra.proxy to take precedence, got: {err2}"
        );

        // Empty instance proxy with use_proxy=true falls back to global cfg.system.proxy
        let (st3, j3) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "type": "115",
                "storage": "main115",
                "cookie": "UID=123456_A1_1; CID=testcid; SEID=testseid",
                "use_proxy": true,
                "extra": {}
            }),
        )
        .await;
        assert_eq!(st3, StatusCode::BAD_GATEWAY, "j3={j3}");
        let err3 = j3["error"].as_str().unwrap_or_default();
        assert!(
            err3.contains("://bad-global-proxy"),
            "expected fallback to cfg.system.proxy when use_proxy=true, got: {err3}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave25_d4_test_storage_routes_stopped_external_uds_storage_plugin() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_dir, state, app, tok) = test_app_and_token().await;
        let drivers_dir = state.data_dir().join("plugins").join("drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();
        let bin_path = drivers_dir.join("hexgate-driver-customvfs");
        std::fs::write(&bin_path, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Plugin process is NOT running, yet `test_storage` must recognize it via
        // `resolve_external_category` and attempt RemoteVfsDriver (NOT reject as unsupported type).
        let (st, body) = post_json(
            &app,
            "/api/storages/test",
            Some(&tok),
            json!({
                "type": "customvfs",
                "storage": "customvfs-probe",
                "base_url": "https://storage.example.org"
            }),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_GATEWAY,
            "stopped external UDS storage plugin must route to RemoteVfsDriver instead of 400 unsupported, got: {body}"
        );
        let err_msg = body["error"].as_str().unwrap_or_default();
        assert!(
            !err_msg.contains("不支持的存储类型"),
            "must not fall through to unsupported storage type error: {err_msg}"
        );
    }

    #[tokio::test]
    async fn wave26_d1_manual_purge_evicts_non115_url_cache() {
        use crate::state::CachedNon115Url;
        use hexgate_core::StreamResolution;

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(&base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = crate::routes::build_router(state.clone());
        let tok = crate::auth::issue_admin_token(&state.jwt_secret(), "admin").unwrap();

        let dav_drv = Arc::new(StatefulTreeDriver::new(VfsKind::WebDav, "dav-canonical"));
        let alist_drv = Arc::new(StatefulTreeDriver::new(
            VfsKind::OpenList,
            "alist-canonical",
        ));
        let p115_drv = Arc::new(StatefulTreeDriver::new(VfsKind::P115, "main115"));
        state.drivers.register("dav-alias", dav_drv.clone());
        state.drivers.register("alist-alias", alist_drv.clone());
        state.drivers.register("main115", p115_drv.clone());

        let mk_cached = |url: &str| CachedNon115Url {
            resolution: StreamResolution {
                url: url.into(),
                ..Default::default()
            },
            created_at: Instant::now(),
            expires_at: Instant::now() + Duration::from_secs(120),
        };
        state.non115_url_cache.insert(
            "dav-alias|/Movies/Single.mkv|EmbyUA".into(),
            mk_cached("https://dav.example/Movies/Single.mkv"),
        );
        state.non115_url_cache.insert(
            "dav-canonical|/Movies/Single.mkv|EmbyUA".into(),
            mk_cached("https://dav.example/Movies/Single.mkv"),
        );
        state.non115_url_cache.insert(
            "alist-alias|/TV/Due.mkv|EmbyUA".into(),
            mk_cached("https://alist.example/TV/Due.mkv"),
        );
        state.non115_url_cache.insert(
            "alist-canonical|/TV/Due.mkv|EmbyUA".into(),
            mk_cached("https://alist.example/TV/Due.mkv"),
        );
        state.non115_url_cache.insert(
            "other-cloud|/Movies/Keep.mkv|EmbyUA".into(),
            mk_cached("https://other.example/Movies/Keep.mkv"),
        );

        let past_due = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();

        // 1. Single purge (`POST /api/deletions/pending/{id}/purge`) evicts both raw alias & canonical keys
        let id_single = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "dav-alias".into(),
                remote_file_id: "fid_dav_1".into(),
                remote_path: "/Movies/Single.mkv".into(),
                local_path: String::new(),
                size_bytes: 1024,
                reason: "wave26-d1-single".into(),
                status: "pending".into(),
                purge_after: past_due.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let (st_single, res_single) = post_json(
            &app,
            &format!("/api/deletions/pending/{id_single}/purge"),
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(
            st_single,
            StatusCode::OK,
            "single purge failed: {res_single}"
        );
        assert_eq!(res_single["purged"], true, "res_single={res_single}");
        assert!(
            !state
                .non115_url_cache
                .contains_key("dav-alias|/Movies/Single.mkv|EmbyUA")
        );
        assert!(
            !state
                .non115_url_cache
                .contains_key("dav-canonical|/Movies/Single.mkv|EmbyUA")
        );
        assert!(
            state
                .non115_url_cache
                .contains_key("alist-alias|/TV/Due.mkv|EmbyUA")
        );
        assert!(
            state
                .non115_url_cache
                .contains_key("alist-canonical|/TV/Due.mkv|EmbyUA")
        );
        assert!(
            state
                .non115_url_cache
                .contains_key("other-cloud|/Movies/Keep.mkv|EmbyUA")
        );

        // 2. Batch due purge (`POST /api/deletions/pending/purge-due`) evicts purged non-115 driver
        //    entries while preserving unrelated non-115 entries (and ignoring 115 drivers).
        let _id_due_alist = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "alist-alias".into(),
                remote_file_id: "fid_alist_1".into(),
                remote_path: "/TV/Due.mkv".into(),
                local_path: String::new(),
                size_bytes: 2048,
                reason: "wave26-d1-due".into(),
                status: "pending".into(),
                purge_after: past_due.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let _id_due_115 = state
            .store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "emby".into(),
                driver_name: "main115".into(),
                remote_file_id: "fid_115_1".into(),
                remote_path: "/Movies/P115.mkv".into(),
                local_path: String::new(),
                size_bytes: 4096,
                reason: "wave26-d1-due-115".into(),
                status: "pending".into(),
                purge_after: past_due,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let (st_due, res_due) = post_json(
            &app,
            "/api/deletions/pending/purge-due",
            Some(&tok),
            json!({}),
        )
        .await;
        assert_eq!(st_due, StatusCode::OK, "purge-due failed: {res_due}");
        assert_eq!(res_due["purged"], 2, "res_due={res_due}");
        assert_eq!(res_due["failed"], 0, "res_due={res_due}");
        assert!(
            !state
                .non115_url_cache
                .contains_key("alist-alias|/TV/Due.mkv|EmbyUA")
        );
        assert!(
            !state
                .non115_url_cache
                .contains_key("alist-canonical|/TV/Due.mkv|EmbyUA")
        );
        assert!(
            state
                .non115_url_cache
                .contains_key("other-cloud|/Movies/Keep.mkv|EmbyUA")
        );
        assert_eq!(state.non115_url_cache.len(), 1);
        assert_eq!(
            *dav_drv.deleted.lock().unwrap(),
            vec![vec!["fid_dav_1".to_owned()]]
        );
        assert_eq!(
            *alist_drv.deleted.lock().unwrap(),
            vec![vec!["fid_alist_1".to_owned()]]
        );
        assert_eq!(
            *p115_drv.deleted.lock().unwrap(),
            vec![vec!["fid_115_1".to_owned()]]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave27_d4_list_storages_includes_external_storage_plugin_with_empty_or_other_category()
    {
        use std::os::unix::fs::PermissionsExt as _;

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(&base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = crate::routes::build_router(state.clone());
        let tok = crate::auth::issue_admin_token(&state.jwt_secret(), "admin").unwrap();

        let drivers_dir = state.data_dir().join("plugins").join("drivers");
        let sources_dir = state.data_dir().join("plugins").join("sources");
        std::fs::create_dir_all(&drivers_dir).unwrap();
        std::fs::create_dir_all(&sources_dir).unwrap();

        let drv_bin = drivers_dir.join("hexgate-driver-extstorage");
        std::fs::write(&drv_bin, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&drv_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let src_bin = sources_dir.join("hexgate-source-extsrc");
        std::fs::write(&src_bin, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&src_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        {
            let mut cfg = state.config.write();
            cfg.plugins.instances = vec![
                PluginInstanceConfig {
                    id: "ext-empty-cat".into(),
                    name: "External Empty Cat".into(),
                    plugin_type: "extstorage".into(),
                    category: String::new(),
                    enabled: true,
                    base_url: "https://ext1.example.org".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ext-other-cat".into(),
                    name: "External Other Cat".into(),
                    plugin_type: "extstorage".into(),
                    category: "other".into(),
                    enabled: false,
                    base_url: "https://ext2.example.org".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ext-source-other".into(),
                    name: "External Source".into(),
                    plugin_type: "extsrc".into(),
                    category: "other".into(),
                    enabled: true,
                    base_url: "https://src.example.org".into(),
                    ..Default::default()
                },
            ];
        }

        let (st, body) = get_json(&app, "/api/storages", &tok).await;
        assert_eq!(st, StatusCode::OK, "list_storages failed: {body}");
        let storages = body["storages"]
            .as_array()
            .expect("response must include storages array");
        let ids: Vec<&str> = storages
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"ext-empty-cat"),
            "external storage plugin with empty category must appear in list_storages, got: {ids:?}"
        );
        assert!(
            ids.contains(&"ext-other-cat"),
            "external storage plugin with 'other' category must appear in list_storages, got: {ids:?}"
        );
        assert!(
            !ids.contains(&"ext-source-other"),
            "external source plugin must not appear in list_storages, got: {ids:?}"
        );
    }
}
